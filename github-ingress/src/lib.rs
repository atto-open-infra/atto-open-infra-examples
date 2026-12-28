//! Push-only GitHub webhook validation. No HTTP server, app token or executor.
//! The trusted caller supplies one installation-scoped secret and allowlist.
//! Persist the replay key transactionally before enqueueing. Never log raw payloads.
#![forbid(unsafe_code)]
use hmac::{Hmac, Mac};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

type HmacSha256 = Hmac<Sha256>;
const MAX_BODY: usize = 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub enum Reject { Size, Secret, Signature, UnsupportedEvent, Payload, Scope, Deleted }
#[derive(Deserialize)]
struct Id { id: u64 }
#[derive(Deserialize)]
struct Push {
    installation: Id,
    repository: Id,
    #[serde(rename = "ref")]
    git_ref: String,
    before: String,
    after: String,
    deleted: bool,
}
#[derive(Debug, PartialEq, Eq)]
pub struct VerifiedPush {
    installation: u64,
    repository: u64,
    git_ref: String,
    revision: [u8; 20],
    body_digest: [u8; 32],
}
impl VerifiedPush {
    pub fn installation(&self) -> u64 { self.installation }
    pub fn repository(&self) -> u64 { self.repository }
    pub fn git_ref(&self) -> &str { &self.git_ref }
    pub fn revision(&self) -> [u8; 20] { self.revision }
    /// Header X-GitHub-Delivery is not covered by the body MAC. Deduplicate
    /// signed payloads independently of this caller-supplied header.
    pub fn replay_key(&self) -> (u64, u64, [u8; 32]) {
        (self.installation, self.repository, self.body_digest)
    }
}
fn hex<const N: usize>(s: &str) -> Option<[u8; N]> {
    let bytes = s.as_bytes();
    if bytes.len() != N * 2 { return None; }
    let mut out = [0; N];
    fn digit(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
    for i in 0..N {
        out[i] = (digit(bytes[2*i])? << 4) | digit(bytes[2*i+1])?;
    }
    Some(out)
}
/// `event` must be the single X-GitHub-Event header; `signature` the single
/// X-Hub-Signature-256 header. HTTP adapter must reject duplicates and enforce
/// the same length limit while streaming, before buffering the request.
pub fn validate(secret: &[u8], event: &str, signature: &str, body: &[u8],
                allowed: &BTreeSet<(u64, u64, String)>) -> Result<VerifiedPush, Reject> {
    if body.is_empty() || body.len() > MAX_BODY { return Err(Reject::Size); }
    if secret.len() < 32 { return Err(Reject::Secret); }
    let tag = signature.strip_prefix("sha256=").and_then(hex::<32>).ok_or(Reject::Signature)?;
    let mut mac = HmacSha256::new_from_slice(secret).map_err(|_| Reject::Secret)?;
    mac.update(body);
    mac.verify_slice(&tag).map_err(|_| Reject::Signature)?;
    if event != "push" { return Err(Reject::UnsupportedEvent); }
    let push: Push = serde_json::from_slice(body).map_err(|_| Reject::Payload)?;
    let revision = hex::<20>(&push.after).ok_or(Reject::Payload)?;
    hex::<20>(&push.before).ok_or(Reject::Payload)?;
    if push.deleted || revision == [0; 20] { return Err(Reject::Deleted); }
    if push.installation.id == 0 || push.repository.id == 0 ||
        !push.git_ref.starts_with("refs/heads/") ||
        !allowed.contains(&(push.installation.id, push.repository.id, push.git_ref.clone())) {
        return Err(Reject::Scope);
    }
    Ok(VerifiedPush {
        installation: push.installation.id, repository: push.repository.id,
        git_ref: push.git_ref, revision, body_digest: Sha256::digest(body).into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    const KEY: &[u8] = b"test-only-fixture-key-32-bytes-long";
    const BODY: &[u8] = br#"{"installation":{"id":1},"repository":{"id":2},"ref":"refs/heads/main","before":"1111111111111111111111111111111111111111","after":"2222222222222222222222222222222222222222","deleted":false}"#;
    fn signed(body: &[u8]) -> String {
        let mut h = HmacSha256::new_from_slice(KEY).unwrap();
        h.update(body);
        let mut s = "sha256=".to_owned();
        for b in h.finalize().into_bytes() {
            use std::fmt::Write;
            write!(&mut s, "{:02x}", b).unwrap();
        }
        s
    }
    fn allowed() -> BTreeSet<(u64, u64, String)> {
        [(1, 2, "refs/heads/main".to_owned())].into_iter().collect()
    }
    #[test]
    fn authenticated_push_and_stable_replay_key() {
        let sig = signed(BODY);
        let first = validate(KEY, "push", &sig, BODY, &allowed()).unwrap();
        let second = validate(KEY, "push", &sig, BODY, &allowed()).unwrap();
        assert_eq!(first.revision(), [0x22; 20]);
        assert_eq!(first.replay_key(), second.replay_key());
        assert_eq!(first.installation(), 1);
        assert_eq!(first.repository(), 2);
    }
    #[test]
    fn forged_and_mutated_body_rejected() {
        let sig = signed(BODY);
        let wrong = b"wrong".repeat(10);
        assert_eq!(validate(&wrong, "push", &sig, BODY, &allowed()), Err(Reject::Signature));
        let mut body = BODY.to_vec();
        body.push(b' ');
        assert_eq!(validate(KEY, "push", &sig, &body, &allowed()), Err(Reject::Signature));
        assert_eq!(validate(KEY, "push", "", BODY, &allowed()), Err(Reject::Signature));
    }
    #[test]
    fn signed_but_disallowed_and_wrong_event_rejected() {
        let sig = signed(BODY);
        assert_eq!(validate(KEY, "pull_request", &sig, BODY, &allowed()), Err(Reject::UnsupportedEvent));
        assert_eq!(validate(KEY, "push", &sig, BODY, &BTreeSet::new()), Err(Reject::Scope));
        let nonsense = b"{}";
        assert_eq!(validate(KEY, "push", &signed(nonsense), nonsense, &allowed()), Err(Reject::Payload));
    }
    #[test]
    fn bound_body_and_short_secret_rejected() {
        let huge = vec![0; MAX_BODY + 1];
        assert_eq!(validate(KEY, "push", "", &huge, &allowed()), Err(Reject::Size));
        assert_eq!(validate(b"short", "push", "", BODY, &allowed()), Err(Reject::Secret));
    }
}
