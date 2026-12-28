//! Integration reference for Atto control-plane actors. Real VM isolation,
//! transport authentication and signing key custody remain external adapters.
//! No local-shell fallback, no production release capability, no secrets in guests.
#![forbid(unsafe_code)]
use atto_scheduler::{Scheduler,JobSpec,Claimed};
use atto_github_ingress_reference as ingress;
use atto_github_broker_reference as github;
use std::collections::BTreeSet;
#[derive(Debug)]
pub enum Error{Invalid,Ingress(ingress::Reject),Store(atto_scheduler::Error),GitHub(github::Error),Worker}
impl From<atto_scheduler::Error> for Error{fn from(e:atto_scheduler::Error)->Self{Self::Store(e)}}
impl From<github::Error> for Error{fn from(e:github::Error)->Self{Self::GitHub(e)}}
type Result<T>=std::result::Result<T,Error>;
pub struct PilotScope{pub github:github::Scope,pub git_ref:String,pub pipeline:[u8;32]}
impl PilotScope{
    fn ids(&self)->Result<(i64,i64)>{
        let a=i64::try_from(self.github.installation).map_err(|_|Error::Invalid)?;
        let b=i64::try_from(self.github.repository).map_err(|_|Error::Invalid)?;
        if a<=0||b<=0||self.pipeline==[0;32]||!self.git_ref.starts_with("refs/heads/"){return Err(Error::Invalid);}
        Ok((a,b))
    }
}
/// This entry point accepts raw bytes and never persists them; signed-body
/// identity and immutable commit are durably admitted with job+outbox.
pub fn admit(s:&mut Scheduler,scope:&PilotScope,secret:&[u8],event:&str,signature:&str,body:&[u8])->Result<i64>{
    let (installation,repository)=scope.ids()?;
    let allowed=BTreeSet::from([(scope.github.installation,scope.github.repository,scope.git_ref.clone())]);
    let p=ingress::validate(secret,event,signature,body,&allowed).map_err(Error::Ingress)?;
    let (_,_,digest)=p.replay_key();
    Ok(s.submit(&JobSpec{installation,repository,signed_body:digest,revision:p.revision(),pipeline:scope.pipeline})?)
}
#[derive(Debug,PartialEq,Eq)]
pub enum Build{Built([u8;32]),Failed}
/// Trusted hypervisor-side provider, NOT guest. retire_older and retire must
/// confirm VM termination and credential revocation; errors fail closed.
/// execute must use immutable source/approved image and enforce expires even
/// if the controller crashes. Artifact digest is measured outside the guest.
pub trait VmProvider{
    fn retire_older(&mut self,attempt:&Claimed)->Result<()>;
    fn execute(&mut self,attempt:&Claimed)->Result<Build>;
    fn retire(&mut self,attempt:&Claimed)->Result<()>;
}
/// One job from this allowlisted repo. A new epoch may not launch before old
/// attempts are retired. A cleanup failure cannot mark success.
pub fn run_one(s:&mut Scheduler,scope:&PilotScope,vm:&mut impl VmProvider,worker:i64,ttl:i64,mut clock:impl FnMut()->i64)->Result<Option<i64>>{
    let (a,b)=scope.ids()?;
    if ttl<=0||ttl>3600{return Err(Error::Invalid);}
    let Some(attempt)=s.claim_for(a,b,worker,clock(),ttl)? else{return Ok(None)};
    // Do not execute an old pipeline after a trusted configuration rotation.
    if attempt.spec.pipeline!=scope.pipeline{return Err(Error::Invalid);}
    vm.retire_older(&attempt)?;
    let outcome=vm.execute(&attempt);
    vm.retire(&attempt)?;
    let artifact=match outcome?{Build::Built(d)=>Some(d),Build::Failed=>None};
    s.complete(attempt.lease,clock(),artifact)?;
    Ok(Some(attempt.lease.job))
}
/// Serialize publisher per repository/job externally; late ack cannot clear
/// new generation. No raw logs or user-supplied output. No production check.
pub fn publish_one(s:&mut Scheduler,scope:&PilotScope,api:&mut impl github::Api,broker:&mut github::Broker,
                   jwt:&str,controller:&str,now:i64)->Result<Option<u64>>{
    let(a,b)=scope.ids()?;
    let Some(p)=s.pending_for(a,b)?.into_iter().next() else{return Ok(None)};
    let status=match p.status.as_str(){
        "queued"=>github::Status::Queued,"running"=>github::Status::Running,
        "built"=>github::Status::Built,"failed"=>github::Status::Failed,"cancelled"=>github::Status::Cancelled,
        _=>return Err(Error::Invalid)
    };
    let intent=github::Intent{job:u64::try_from(p.job).map_err(|_|Error::Invalid)?,
       revision:p.revision.try_into().map_err(|_|Error::Invalid)?,status};
    let result=github::publish(api,broker,&scope.github,jwt,controller,now,&intent);
    if matches!(&result,Err(github::Error::Http(401))){broker.invalidate(&scope.github,github::Permission::Checks);}
    let id=result?;
    s.acknowledge(p.job,p.generation)?;
    Ok(Some(id))
}
#[cfg(test)]
mod tests{
    use super::*;use hmac::{Hmac,Mac};use sha2::Sha256;use serde_json::{json,Value};
    use std::collections::VecDeque;
    const SECRET:&[u8]=b"fixture-only-secret-not-for-production";
    const BODY:&[u8]=br#"{"installation":{"id":1},"repository":{"id":2},"ref":"refs/heads/main","before":"1111111111111111111111111111111111111111","after":"2222222222222222222222222222222222222222","deleted":false}"#;
    fn sig()->String{let mut mac=Hmac::<Sha256>::new_from_slice(SECRET).unwrap();mac.update(BODY);
        format!("sha256={}",mac.finalize().into_bytes().iter().map(|b|format!("{b:02x}")).collect::<Vec<_>>().join(""))}
    fn scope()->PilotScope{PilotScope{github:github::Scope{installation:1,repository:2,app:3,owner:"example".into(),repo:"compiler".into()},
        git_ref:"refs/heads/main".into(),pipeline:[4;32]}}
    struct FakeVm{calls:Vec<&'static str>,cleanup:bool,execute_ok:bool}
    impl VmProvider for FakeVm{
        fn retire_older(&mut self,_:&Claimed)->Result<()>{self.calls.push("fence");Ok(())}
        fn execute(&mut self,a:&Claimed)->Result<Build>{self.calls.push("execute");assert_eq!(a.spec.revision,[0x22;20]);
            if self.execute_ok{Ok(Build::Built([9;32]))}else{Err(Error::Worker)}}
        fn retire(&mut self,_:&Claimed)->Result<()>{self.calls.push("retire");if self.cleanup{Ok(())}else{Err(Error::Worker)}}
    }
    struct FakeApi{responses:VecDeque<Value>,request:Vec<(String,String,Option<Value>)>}
    impl github::Api for FakeApi{
        fn call(&mut self,m:&str,p:&str,_:&str,b:Option<Value>)->std::result::Result<Value,github::Error>{
            self.request.push((m.into(),p.into(),b));self.responses.pop_front().ok_or(github::Error::Transport)
        }
    }
    #[test]fn admitted_event_recovers_runs_and_publishes_exact_sha(){
        let d=tempfile::tempdir().unwrap();let path=d.path().join("db");let scope=scope();
        let mut s=Scheduler::open(&path).unwrap();let id=admit(&mut s,&scope,SECRET,"push",&sig(),BODY).unwrap();
        assert!(admit(&mut s,&scope,SECRET,"push","bad",BODY).is_err());drop(s);
        let mut s=Scheduler::open(&path).unwrap();assert_eq!(admit(&mut s,&scope,SECRET,"push",&sig(),BODY).unwrap(),id);
        let mut vm=FakeVm{calls:vec![],cleanup:true,execute_ok:true};
        assert_eq!(run_one(&mut s,&scope,&mut vm,1,100,||10).unwrap(),Some(id));
        assert_eq!(vm.calls,vec!["fence","execute","retire"]);
        let issued=json!({"token":"fixture","expires_at":"1970-01-01T01:00:00Z","repositories":[{"id":2}],"permissions":{"checks":"write","metadata":"read"}});
        let check=json!({"id":17,"app":{"id":3},"head_sha":"22".repeat(20),"external_id":format!("atto-shadow:pilot:{id}"),"name":"atto-ci/shadow","status":"completed","conclusion":"success"});
        let mut api=FakeApi{responses:vec![issued,json!({"total_count":0,"check_runs":[]}),check].into(),request:vec![]};
        assert_eq!(publish_one(&mut s,&scope,&mut api,&mut github::Broker::default(),"fixture-jwt","pilot",0).unwrap(),Some(17));
        assert_eq!(api.request[2].2.as_ref().unwrap()["head_sha"],json!("22".repeat(20)));
        assert!(s.pending_for(1,2).unwrap().is_empty());
    }
    #[test]fn failed_retirement_never_reports_success(){
        let d=tempfile::tempdir().unwrap();let mut s=Scheduler::open(d.path().join("db")).unwrap();let scope=scope();
        admit(&mut s,&scope,SECRET,"push",&sig(),BODY).unwrap();
        let mut vm=FakeVm{calls:vec![],cleanup:false,execute_ok:true};
        assert!(matches!(run_one(&mut s,&scope,&mut vm,1,100,||10),Err(Error::Worker)));
        assert_eq!(s.pending_for(1,2).unwrap()[0].status,"running");
    }
    #[test]fn execution_error_still_retires_attempt(){
        let d=tempfile::tempdir().unwrap();let mut s=Scheduler::open(d.path().join("db")).unwrap();let scope=scope();
        admit(&mut s,&scope,SECRET,"push",&sig(),BODY).unwrap();
        let mut vm=FakeVm{calls:vec![],cleanup:true,execute_ok:false};
        assert!(matches!(run_one(&mut s,&scope,&mut vm,1,100,||10),Err(Error::Worker)));
        assert_eq!(vm.calls,vec!["fence","execute","retire"]);assert_eq!(s.pending_for(1,2).unwrap()[0].status,"running");
    }
}
