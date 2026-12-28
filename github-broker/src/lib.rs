//! GitHub.com-only, opt-in shadow-check publisher. App JWT signing/key custody
//! and authenticated scheduler/outbox integration are delegated to a trusted host.
//! Never give these credentials to build guests. One publisher per job.
#![forbid(unsafe_code)]
use chrono::DateTime;
use serde_json::{json, Value};
use std::{collections::BTreeMap, time::Duration};
const BASE:&str="https://api.github.com";
const NAME:&str="atto-ci/shadow";
#[derive(Debug,PartialEq,Eq)]
pub enum Error { Invalid, Transport, Http(u16), InvalidResponse, Scope, Ambiguous, Stale }
type Result<T>=std::result::Result<T,Error>;
#[derive(Debug,Clone,PartialEq,Eq,PartialOrd,Ord)]
pub struct Scope { pub installation:u64,pub repository:u64,pub app:u64,pub owner:String,pub repo:String }
impl Scope {
    fn valid(&self)->bool {
        fn component(s:&str)->bool { !s.is_empty() && s.len()<=100 && s!="." && s!=".." &&
            s.bytes().all(|b|b.is_ascii_alphanumeric()||b"_.-".contains(&b)) }
        self.installation>0 && self.repository>0 && self.app>0 && component(&self.owner) && component(&self.repo)
    }
}
#[derive(Debug,Clone,Copy,PartialEq,Eq,PartialOrd,Ord)]
pub enum Permission { Checks, Contents }
impl Permission {
    fn key(self)->(&'static str,&'static str) {match self{Self::Checks=>("checks","write"),Self::Contents=>("contents","read")}}
}
/// Do not implement Debug for credentials or request headers.
pub struct Token { value:String, expires:i64 }
impl Token { fn usable(&self,now:i64)->bool { now.checked_add(120).is_some_and(|x|x<self.expires) } }
pub trait Api {
    fn call(&mut self,method:&str,path:&str,bearer:&str,body:Option<Value>)->Result<Value>;
}
pub struct Http { client:reqwest::blocking::Client }
impl Http {
    pub fn new()->Result<Self> {
        let client=reqwest::blocking::Client::builder().redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(20)).no_proxy().build().map_err(|_|Error::Transport)?;
        Ok(Self{client})
    }
}
impl Api for Http {
    fn call(&mut self,method:&str,path:&str,bearer:&str,body:Option<Value>)->Result<Value> {
        if !path.starts_with('/') || path.starts_with("//") {return Err(Error::Invalid);}
        let method=reqwest::Method::from_bytes(method.as_bytes()).map_err(|_|Error::Invalid)?;
        let mut req=self.client.request(method,format!("{BASE}{path}")).bearer_auth(bearer)
            .header("Accept","application/vnd.github+json").header("X-GitHub-Api-Version","2026-03-10")
            .header("User-Agent","atto-ci-shadow");
        if let Some(body)=body {req=req.json(&body);}
        let response=req.send().map_err(|_|Error::Transport)?;
        if !response.status().is_success(){return Err(Error::Http(response.status().as_u16()));}
        use std::io::Read;
        let mut bytes=Vec::new();
        response.take(2_097_153).read_to_end(&mut bytes).map_err(|_|Error::Transport)?;
        if bytes.len()>2_097_152 {return Err(Error::InvalidResponse);}
        serde_json::from_slice(&bytes).map_err(|_|Error::InvalidResponse)
    }
}
#[derive(Default)]
pub struct Broker { tokens:BTreeMap<(Scope,Permission),Token> }
impl Broker {
    /// JWT is issued by independent App signing service; never persisted here.
    /// Tokens are scoped to exactly one allowlisted repo and one permission.
    pub fn token<'a>(&'a mut self,api:&mut impl Api,scope:&Scope,permission:Permission,jwt:&str,now:i64)->Result<&'a Token> {
        if !scope.valid() || jwt.is_empty() || now<0 {return Err(Error::Invalid);}
        let key=(scope.clone(),permission);
        if !self.tokens.get(&key).is_some_and(|t|t.usable(now)) {
            self.tokens.remove(&key);
            let (p,v)=permission.key();
            let mut perms=serde_json::Map::new(); perms.insert(p.into(),json!(v));
            let res=api.call("POST",&format!("/app/installations/{}/access_tokens",scope.installation),jwt,
                Some(json!({"repository_ids":[scope.repository],"permissions":perms})))?;
            let repos=res["repositories"].as_array().ok_or(Error::InvalidResponse)?;
            if repos.len()!=1 || repos[0]["id"].as_u64()!=Some(scope.repository) {return Err(Error::Scope);}
            let actual=res["permissions"].as_object().ok_or(Error::InvalidResponse)?;
            if actual.get(p).and_then(Value::as_str)!=Some(v) ||
                actual.iter().any(|(k,val)| k!=p && !(k=="metadata" && val.as_str()==Some("read"))) {
                return Err(Error::Scope);
            }
            let expires=DateTime::parse_from_rfc3339(res["expires_at"].as_str().ok_or(Error::InvalidResponse)?)
                .map_err(|_|Error::InvalidResponse)?.timestamp();
            let value=res["token"].as_str().filter(|s|!s.is_empty()).ok_or(Error::InvalidResponse)?.to_owned();
            let token=Token{value,expires};
            if !token.usable(now) || expires>now.checked_add(3700).ok_or(Error::Invalid)? {return Err(Error::InvalidResponse);}
            self.tokens.insert(key.clone(),token);
        }
        self.tokens.get(&key).ok_or(Error::InvalidResponse)
    }
    pub fn invalidate(&mut self,scope:&Scope,permission:Permission){self.tokens.remove(&(scope.clone(),permission));}
}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum Status { Queued, Running, Built, Failed, Cancelled }
impl Status {
    fn remote(self)->(&'static str,Option<&'static str>){match self{
        Self::Queued=>("queued",None),Self::Running=>("in_progress",None),
        Self::Built=>("completed",Some("success")),Self::Failed=>("completed",Some("failure")),
        Self::Cancelled=>("completed",Some("cancelled"))}}
    fn summary(self)->&'static str {match self{
        Self::Queued=>"Build queued.",Self::Running=>"Build running.",
        Self::Built=>"Build succeeded. Not release authorization.",
        Self::Failed=>"Build failed. Private logs retained locally.",
        Self::Cancelled=>"Build cancelled."}}
}
pub struct Intent { pub job:u64,pub revision:[u8;20],pub status:Status }
fn sha(bytes:&[u8])->String { use std::fmt::Write; let mut s=String::new(); for b in bytes { let _=write!(&mut s,"{b:02x}"); } s }
/// Serialized publisher: on ambiguous POST outcome, re-list before retry.
/// A bounded list refuses ambiguous or truncated results. Never assumes
/// external_id is a server-enforced idempotency key. Do not use as required check.
pub fn publish(api:&mut impl Api,broker:&mut Broker,scope:&Scope,jwt:&str,controller:&str,now:i64,intent:&Intent)->Result<u64>{
    if !scope.valid() || intent.job==0 || intent.revision==[0;20] || controller.is_empty() ||
       controller.len()>64 || !controller.bytes().all(|b|b.is_ascii_alphanumeric()||b==b'-') {return Err(Error::Invalid);}
    let check_id=format!("atto-shadow:{controller}:{}",intent.job);
    let revision=sha(&intent.revision);
    let path=format!("/repos/{}/{}",scope.owner,scope.repo);
    let res={
        let token=broker.token(api,scope,Permission::Checks,jwt,now)?;
        let token=&token.value;
        let listed=api.call("GET",&format!("{path}/commits/{revision}/check-runs?filter=all&per_page=100&app_id={}",scope.app),token,None)?;
        let checks=listed["check_runs"].as_array().ok_or(Error::InvalidResponse)?;
        if listed["total_count"].as_u64().ok_or(Error::InvalidResponse)?>checks.len() as u64 {return Err(Error::Ambiguous);}
        let matching:Vec<_>=checks.iter().filter(|c|c["external_id"].as_str()==Some(check_id.as_str())).collect();
        if matching.len()>1 {return Err(Error::Ambiguous);}
        let (state,conclusion)=intent.status.remote();
        let mut body=json!({"name":NAME,"status":state,"output":{"title":"Atto shadow CI","summary":intent.status.summary()}});
        if let Some(c)=conclusion {body["conclusion"]=json!(c);}
        if let Some(c)=matching.first(){
            if c["app"]["id"].as_u64()!=Some(scope.app) || c["head_sha"].as_str()!=Some(revision.as_str()) ||
                c["name"].as_str()!=Some(NAME) {return Err(Error::Scope);}
            let id=c["id"].as_u64().filter(|i|*i>0).ok_or(Error::InvalidResponse)?;
            let remote=c["status"].as_str().ok_or(Error::InvalidResponse)?;
            if remote==state && c["conclusion"].as_str()==conclusion {return Ok(id);}
            if remote=="completed" || (remote=="in_progress" && state=="queued") {return Err(Error::Stale);}
            let updated=api.call("PATCH",&format!("{path}/check-runs/{id}"),token,Some(body))?;
            if updated["id"].as_u64()!=Some(id){return Err(Error::Scope);}
            updated
        }else{
            body["external_id"]=json!(check_id); body["head_sha"]=json!(revision);
            api.call("POST",&format!("{path}/check-runs"),token,Some(body))?
        }
    };
    if res["app"]["id"].as_u64()!=Some(scope.app) || res["head_sha"].as_str()!=Some(revision.as_str()) ||
       res["external_id"].as_str()!=Some(check_id.as_str()) || res["name"].as_str()!=Some(NAME) {return Err(Error::Scope);}
    let (expected_status,expected_conclusion)=intent.status.remote();
    if res["status"].as_str()!=Some(expected_status) || res["conclusion"].as_str()!=expected_conclusion {
        return Err(Error::InvalidResponse);
    }
    res["id"].as_u64().filter(|i|*i>0).ok_or(Error::InvalidResponse)
}
#[cfg(test)]
mod tests{
    use super::*; use std::collections::VecDeque;
    struct Fake { answers:VecDeque<Value>, calls:Vec<(String,String,Option<Value>)> }
    impl Api for Fake { fn call(&mut self,m:&str,p:&str,_:&str,b:Option<Value>)->Result<Value>{
        self.calls.push((m.into(),p.into(),b)); self.answers.pop_front().ok_or(Error::Transport)
    }}
    fn scope()->Scope{Scope{installation:1,repository:2,app:3,owner:"example".into(),repo:"compiler".into()}}
    fn issued()->Value{json!({"token":"fixture","expires_at":"1970-01-01T01:00:00Z","repositories":[{"id":2}],"permissions":{"checks":"write","metadata":"read"}})}
    fn fake(answers:Vec<Value>)->Fake{Fake{answers:answers.into(),calls:vec![]}}
    fn remote(state:&str,conclusion:Option<&str>)->Value{json!({"id":17,"app":{"id":3},"head_sha":"04".repeat(20),"external_id":"atto-shadow:node-1:7","name":NAME,"status":state,"conclusion":conclusion})}
    fn input(status:Status)->Intent{Intent{job:7,revision:[4;20],status}}
    #[test] fn scope_and_expiry_cache(){
        let mut api=fake(vec![issued(),issued()]);let mut b=Broker::default();
        b.token(&mut api,&scope(),Permission::Checks,"jwt",0).unwrap();
        b.token(&mut api,&scope(),Permission::Checks,"jwt",10).unwrap();
        assert_eq!(api.calls.len(),1);
        assert_eq!(api.calls[0].2.as_ref().unwrap()["repository_ids"],json!([2]));
        b.invalidate(&scope(),Permission::Checks);
        b.token(&mut api,&scope(),Permission::Checks,"jwt",10).unwrap();assert_eq!(api.calls.len(),2);
        let mut broad=issued();broad["permissions"]["contents"]=json!("write");
        let mut api=fake(vec![broad]);let mut b=Broker::default();
        assert!(matches!(b.token(&mut api,&scope(),Permission::Checks,"jwt",0),Err(Error::Scope)));
    }
    #[test] fn creates_exact_sha_with_sanitized_output(){
        let mut api=fake(vec![issued(),json!({"total_count":0,"check_runs":[]}),remote("completed",Some("success"))]);
        let mut b=Broker::default();assert_eq!(publish(&mut api,&mut b,&scope(),"jwt","node-1",0,&input(Status::Built)),Ok(17));
        let body=api.calls[2].2.as_ref().unwrap();
        assert_eq!(body["head_sha"],json!("04".repeat(20)));
        assert_eq!(body["conclusion"],"success"); assert!(body.get("details_url").is_none());
    }
    #[test] fn reconciles_existing_and_rejects_regression(){
        let completed=remote("completed",Some("success"));
        let list=json!({"total_count":1,"check_runs":[completed]});
        let mut api=fake(vec![issued(),list.clone(),list]);let mut b=Broker::default();
        assert_eq!(publish(&mut api,&mut b,&scope(),"jwt","node-1",0,&input(Status::Built)),Ok(17));
        assert_eq!(publish(&mut api,&mut b,&scope(),"jwt","node-1",0,&input(Status::Queued)),Err(Error::Stale));
        assert_eq!(api.calls.len(),3);
    }
    #[test] fn mismatched_remote_write_response_is_not_acknowledgeable(){
        let mut api=fake(vec![issued(),json!({"total_count":0,"check_runs":[]}),remote("in_progress",None)]);
        let mut b=Broker::default();
        assert_eq!(publish(&mut api,&mut b,&scope(),"jwt","node-1",0,&input(Status::Built)),Err(Error::InvalidResponse));
        let list=json!({"total_count":1,"check_runs":[remote("in_progress",None)]});
        let mut wrong=remote("completed",Some("success"));wrong["id"]=json!(18);
        let mut api=fake(vec![issued(),list,wrong]);let mut b=Broker::default();
        assert_eq!(publish(&mut api,&mut b,&scope(),"jwt","node-1",0,&input(Status::Built)),Err(Error::Scope));
    }
    #[test] fn ambiguous_create_refuses_multiple_or_truncated(){
        let mut api=fake(vec![issued(),json!({"total_count":101,"check_runs":[]})]);let mut b=Broker::default();
        assert_eq!(publish(&mut api,&mut b,&scope(),"jwt","node-1",0,&input(Status::Queued)),Err(Error::Ambiguous));
    }
}
