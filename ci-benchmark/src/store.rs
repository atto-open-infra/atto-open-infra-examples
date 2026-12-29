//! Durable benchmark observations signed by the trusted collector. The guest
//! never receives the signing key. SQLite files belong to the operator.
#![forbid(unsafe_code)]

#[path = "lib.rs"]
pub mod model;

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use model::{Backend, Cohort, Identity, Observation, Outcome, Study};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use std::{path::Path, time::Duration};

#[derive(Debug)]
pub enum Error {
    Sql(rusqlite::Error),
    Model(model::Error),
    InvalidStudy,
    WrongPlan,
    InvalidSignature,
    CorruptEvidence,
    UnsafeDirectory,
}
impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sql(e)
    }
}
impl From<model::Error> for Error {
    fn from(e: model::Error) -> Self {
        Self::Model(e)
    }
}
type Result<T> = std::result::Result<T, Error>;

#[derive(Clone)]
pub struct Plan {
    pub study_id: String,
    pub identity: Identity,
    pub pairs_per_cohort: u32,
}

fn valid_id(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && s.bytes().any(|b| b != b'0')
}

fn plan_bytes(p: &Plan, key: &VerifyingKey) -> Result<Vec<u8>> {
    Study::new(p.identity.clone(), p.pairs_per_cohort)?;
    if !valid_id(&p.study_id) {
        return Err(Error::InvalidStudy);
    }
    let mut b = Vec::new();
    b.extend_from_slice(b"atto-ci-benchmark-plan-v1\0");
    b.extend_from_slice(p.study_id.as_bytes());
    b.extend_from_slice(&p.pairs_per_cohort.to_be_bytes());
    b.extend_from_slice(&p.identity.repository_id.to_be_bytes());
    for s in [
        &p.identity.revision,
        &p.identity.source_tree,
        &p.identity.lock_sha256,
        &p.identity.pipeline_sha256,
        &p.identity.toolchain_sha256,
        &p.identity.resource_profile_sha256,
        &p.identity.cache_policy_sha256,
    ] {
        b.extend_from_slice(s.as_bytes());
    }
    b.extend_from_slice(key.as_bytes());
    Ok(b)
}

fn cohort(c: Cohort) -> u8 {
    match c {
        Cohort::Cold => 0,
        Cohort::Warm => 1,
    }
}
fn backend(b: Backend) -> u8 {
    match b {
        Backend::Hosted => 0,
        Backend::Atto => 1,
    }
}
fn outcome(o: Outcome) -> u8 {
    match o {
        Outcome::Success => 0,
        Outcome::Failed => 1,
        Outcome::Cancelled => 2,
        Outcome::TimedOut => 3,
    }
}
const BODY_LEN: usize = 4 + 3 + 64 + 7 * 8;

fn body(p: &Plan, o: &Observation) -> Result<Vec<u8>> {
    let mut s = Study::new(p.identity.clone(), p.pairs_per_cohort)?;
    s.record(o.clone())?;
    let mut b = Vec::with_capacity(BODY_LEN);
    b.extend_from_slice(&o.pair.to_be_bytes());
    b.extend_from_slice(&[cohort(o.cohort), backend(o.backend), outcome(o.outcome)]);
    b.extend_from_slice(o.execution_id.as_bytes());
    for n in o.phases_ms.iter().chain(std::iter::once(&o.end_to_end_ms)) {
        b.extend_from_slice(&n.to_be_bytes());
    }
    Ok(b)
}

fn decode(p: &Plan, b: &[u8]) -> Result<Observation> {
    if b.len() != BODY_LEN {
        return Err(Error::CorruptEvidence);
    }
    let pair = u32::from_be_bytes(b[..4].try_into().map_err(|_| Error::CorruptEvidence)?);
    let cohort = match b[4] {
        0 => Cohort::Cold,
        1 => Cohort::Warm,
        _ => return Err(Error::CorruptEvidence),
    };
    let backend = match b[5] {
        0 => Backend::Hosted,
        1 => Backend::Atto,
        _ => return Err(Error::CorruptEvidence),
    };
    let outcome = match b[6] {
        0 => Outcome::Success,
        1 => Outcome::Failed,
        2 => Outcome::Cancelled,
        3 => Outcome::TimedOut,
        _ => return Err(Error::CorruptEvidence),
    };
    let execution_id = std::str::from_utf8(&b[7..71])
        .map_err(|_| Error::CorruptEvidence)?
        .to_owned();
    let mut values = [0u64; 7];
    for (slot, bytes) in values.iter_mut().zip(b[71..].chunks_exact(8)) {
        *slot = u64::from_be_bytes(bytes.try_into().map_err(|_| Error::CorruptEvidence)?);
    }
    let phases_ms = values[..6].try_into().map_err(|_| Error::CorruptEvidence)?;
    Ok(Observation {
        pair,
        cohort,
        backend,
        execution_id,
        identity: p.identity.clone(),
        outcome,
        phases_ms,
        end_to_end_ms: values[6],
    })
}

fn message(plan: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut msg = b"atto-ci-benchmark-observation-v1\0".to_vec();
    msg.extend_from_slice(plan);
    msg.extend_from_slice(payload);
    msg
}

/// Only run in the trusted evidence collector, not the build guest.
pub fn sign(p: &Plan, o: &Observation, key: &SigningKey) -> Result<Signature> {
    Ok(key.sign(&message(
        &plan_bytes(p, &key.verifying_key())?,
        &body(p, o)?,
    )))
}

pub struct Store {
    db: Connection,
    plan: Plan,
    encoded_plan: Vec<u8>,
    key: VerifyingKey,
}

impl Store {
    /// Operator supplies a private, exclusive directory and pinned plan/key.
    /// This reference does not defend against the host administrator or
    /// filesystem rollback. No network endpoint is provided.
    pub fn open(dir: &Path, plan: Plan, key: VerifyingKey) -> Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = std::fs::symlink_metadata(dir).map_err(|_| Error::UnsafeDirectory)?;
            if !m.is_dir() || m.permissions().mode() & 0o077 != 0 {
                return Err(Error::UnsafeDirectory);
            }
        }
        #[cfg(not(unix))]
        return Err(Error::UnsafeDirectory);
        let encoded_plan = plan_bytes(&plan, &key)?;
        // The trusted directory cannot be writable by guests or other tenants.
        for basename in [
            "evidence.sqlite3",
            "evidence.sqlite3-wal",
            "evidence.sqlite3-shm",
            "evidence.sqlite3-journal",
        ] {
            match std::fs::symlink_metadata(dir.join(basename)) {
                Ok(m) if !m.is_file() => return Err(Error::UnsafeDirectory),
                Ok(_) => (),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(_) => return Err(Error::UnsafeDirectory),
            }
        }
        let mut db = Connection::open(dir.join("evidence.sqlite3"))?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        let mode: String = db.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
        if mode.to_ascii_lowercase() != "wal" {
            return Err(Error::WrongPlan);
        }
        db.pragma_update(None, "synchronous", "FULL")?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS plan (
           singleton INTEGER PRIMARY KEY CHECK(singleton=1), bytes BLOB NOT NULL);
          CREATE TABLE IF NOT EXISTS observations (
           cohort INTEGER NOT NULL CHECK(cohort IN (0,1)),
           pair INTEGER NOT NULL CHECK(pair>0),
           backend INTEGER NOT NULL CHECK(backend IN (0,1)),
           execution_id TEXT NOT NULL UNIQUE,
           payload BLOB NOT NULL, signature BLOB NOT NULL,
           PRIMARY KEY(cohort,pair,backend));",
        )?;
        let stored: Option<Vec<u8>> = tx
            .query_row("SELECT bytes FROM plan WHERE singleton=1", [], |r| r.get(0))
            .optional()?;
        match stored {
            Some(v) if v != encoded_plan => return Err(Error::WrongPlan),
            Some(_) => (),
            None => {
                let rows: i64 =
                    tx.query_row("SELECT count(*) FROM observations", [], |r| r.get(0))?;
                if rows != 0 {
                    return Err(Error::CorruptEvidence);
                }
                tx.execute(
                    "INSERT INTO plan(singleton,bytes) VALUES(1,?1)",
                    [&encoded_plan],
                )?;
            }
        }
        tx.commit()?;
        Ok(Self {
            db,
            plan,
            encoded_plan,
            key,
        })
    }

    fn verify(&self, payload: &[u8], sig: &Signature) -> Result<()> {
        self.key
            .verify_strict(&message(&self.encoded_plan, payload), sig)
            .map_err(|_| Error::InvalidSignature)
    }

    /// A single INSERT transaction enforces immutable slots and global
    /// execution identity uniqueness, including across process restarts.
    pub fn record(&mut self, o: &Observation, sig: &Signature) -> Result<()> {
        let b = body(&self.plan, o)?;
        self.verify(&b, sig)?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO observations(cohort,pair,backend,execution_id,payload,signature)
            VALUES (?1,?2,?3,?4,?5,?6)",
            params![
                cohort(o.cohort),
                o.pair,
                backend(o.backend),
                o.execution_id,
                b,
                sig.to_bytes().as_slice()
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Reconstruct and revalidate the entire bounded study on every report.
    /// Missing rows prevent qualification; invalid signatures fail closed.
    pub fn load(&self) -> Result<Study> {
        let mut study = Study::new(self.plan.identity.clone(), self.plan.pairs_per_cohort)?;
        let mut stmt = self.db.prepare(
            "SELECT cohort,pair,backend,execution_id,payload,signature FROM observations",
        )?;
        let mut rows = stmt.query([])?;
        let mut count = 0usize;
        while let Some(r) = rows.next()? {
            count += 1;
            if count > self.plan.pairs_per_cohort as usize * 4 {
                return Err(Error::CorruptEvidence);
            }
            let c: u8 = r.get(0)?;
            let p: u32 = r.get(1)?;
            let k: u8 = r.get(2)?;
            let id: String = r.get(3)?;
            let b: Vec<u8> = r.get(4)?;
            let s: Vec<u8> = r.get(5)?;
            let sig = Signature::from_slice(&s).map_err(|_| Error::CorruptEvidence)?;
            self.verify(&b, &sig)?;
            let o = decode(&self.plan, &b)?;
            if c != cohort(o.cohort)
                || p != o.pair
                || k != backend(o.backend)
                || id != o.execution_id
            {
                return Err(Error::CorruptEvidence);
            }
            study.record(o)?;
        }
        Ok(study)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn plan() -> Plan {
        Plan {
            study_id: "1".repeat(64),
            pairs_per_cohort: 20,
            identity: Identity {
                repository_id: 42,
                revision: "a".repeat(40),
                source_tree: "b".repeat(40),
                lock_sha256: "c".repeat(64),
                pipeline_sha256: "d".repeat(64),
                toolchain_sha256: "e".repeat(64),
                resource_profile_sha256: "f".repeat(64),
                cache_policy_sha256: "2".repeat(64),
            },
        }
    }
    fn dir() -> tempfile::TempDir {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        d
    }
    fn obs(p: &Plan, pair: u32, cohort: Cohort, backend: Backend) -> Observation {
        Observation {
            pair,
            cohort,
            backend,
            execution_id: format!(
                "{:064x}",
                pair * 4 + super::cohort(cohort) as u32 * 2 + super::backend(backend) as u32
            ),
            identity: p.identity.clone(),
            outcome: Outcome::Success,
            phases_ms: [1, 2, 3, 4, 5, 6],
            end_to_end_ms: 21,
        }
    }
    #[test]
    fn reopen_verified_complete_study_and_reject_duplicate() {
        let d = dir();
        let p = plan();
        let key = SigningKey::from_bytes(&[7; 32]);
        let mut s = Store::open(d.path(), p.clone(), key.verifying_key()).unwrap();
        for c in [Cohort::Cold, Cohort::Warm] {
            for i in 1..=20 {
                for b in [Backend::Hosted, Backend::Atto] {
                    let o = obs(&p, i, c, b);
                    s.record(&o, &sign(&p, &o, &key).unwrap()).unwrap();
                }
            }
        }
        assert!(s.load().unwrap().qualified());
        drop(s);
        let mut s = Store::open(d.path(), p.clone(), key.verifying_key()).unwrap();
        assert!(s.load().unwrap().qualified());
        let o = obs(&p, 1, Cohort::Cold, Backend::Hosted);
        assert!(s.record(&o, &sign(&p, &o, &key).unwrap()).is_err());
        let mut replay = o.clone();
        replay.pair = 2;
        replay.backend = Backend::Atto;
        assert!(s
            .record(&replay, &sign(&p, &replay, &key).unwrap())
            .is_err());
    }
    #[test]
    fn wrong_key_study_and_mutated_duration_refused() {
        let d = dir();
        let p = plan();
        let key = SigningKey::from_bytes(&[7; 32]);
        let other = SigningKey::from_bytes(&[8; 32]);
        let mut s = Store::open(d.path(), p.clone(), key.verifying_key()).unwrap();
        let o = obs(&p, 1, Cohort::Cold, Backend::Hosted);
        assert!(matches!(
            s.record(&o, &sign(&p, &o, &other).unwrap()),
            Err(Error::InvalidSignature)
        ));
        let mut p2 = p.clone();
        p2.study_id = "2".repeat(64);
        assert!(matches!(
            s.record(&o, &sign(&p2, &o, &key).unwrap()),
            Err(Error::InvalidSignature)
        ));
        let sig = sign(&p, &o, &key).unwrap();
        let mut altered = o.clone();
        altered.phases_ms[0] += 1;
        altered.end_to_end_ms += 1;
        assert!(matches!(
            s.record(&altered, &sig),
            Err(Error::InvalidSignature)
        ));
        drop(s);
        assert!(matches!(
            Store::open(d.path(), p2, key.verifying_key()),
            Err(Error::WrongPlan)
        ));
        assert!(matches!(
            Store::open(d.path(), p, other.verifying_key()),
            Err(Error::WrongPlan)
        ));
    }
    #[test]
    fn corrupt_persisted_payload_and_slot_refused() {
        let d = dir();
        let p = plan();
        let key = SigningKey::from_bytes(&[7; 32]);
        let mut s = Store::open(d.path(), p.clone(), key.verifying_key()).unwrap();
        let o = obs(&p, 1, Cohort::Cold, Backend::Hosted);
        s.record(&o, &sign(&p, &o, &key).unwrap()).unwrap();
        s.db.execute("UPDATE observations SET pair=2", []).unwrap();
        assert!(matches!(s.load(), Err(Error::CorruptEvidence)));
        s.db.execute("UPDATE observations SET pair=1,payload=zeroblob(127)", [])
            .unwrap();
        assert!(matches!(s.load(), Err(Error::InvalidSignature)));
    }
    #[test]
    fn failure_and_missing_evidence_survive_reopen() {
        let d = dir();
        let p = plan();
        let key = SigningKey::from_bytes(&[7; 32]);
        let mut s = Store::open(d.path(), p.clone(), key.verifying_key()).unwrap();
        let mut o = obs(&p, 1, Cohort::Cold, Backend::Atto);
        o.outcome = Outcome::TimedOut;
        s.record(&o, &sign(&p, &o, &key).unwrap()).unwrap();
        drop(s);
        let s = Store::open(d.path(), p, key.verifying_key()).unwrap();
        let sum = s.load().unwrap().summarize(Cohort::Cold);
        assert_eq!(sum.atto_failures, 1);
        assert_eq!(sum.hosted_missing, 20);
        assert!(sum.comparison.is_none());
    }
}
