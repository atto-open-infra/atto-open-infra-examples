//! Paired pilot qualification. Inputs are observations from a trusted collector,
//! not guest claims. This does not authenticate collectors or execute CI jobs.
#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Cohort {
    Cold,
    Warm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Hosted,
    Atto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Success,
    Failed,
    Cancelled,
    TimedOut,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub repository_id: u64,
    pub revision: String,
    pub source_tree: String,
    pub lock_sha256: String,
    pub pipeline_sha256: String,
    pub toolchain_sha256: String,
    pub resource_profile_sha256: String,
    pub cache_policy_sha256: String,
}

fn hex(s: &str, n: usize) -> bool {
    s.len() == n && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && s.bytes().any(|b| b != b'0')
}

impl Identity {
    fn valid(&self) -> bool {
        self.repository_id != 0
            && hex(&self.revision, 40)
            && hex(&self.source_tree, 40)
            && [
                &self.lock_sha256,
                &self.pipeline_sha256,
                &self.toolchain_sha256,
                &self.resource_profile_sha256,
                &self.cache_policy_sha256,
            ]
            .iter()
            .all(|s| hex(s, 64))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    pub pair: u32,
    pub cohort: Cohort,
    pub backend: Backend,
    /// Collector-derived globally unique execution identity digest.
    pub execution_id: String,
    pub identity: Identity,
    pub outcome: Outcome,
    /// Queue, provision, source/dependency stage, command execution,
    /// collect, report; non-overlapping monotonic durations in milliseconds.
    pub phases_ms: [u64; 6],
    pub end_to_end_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    InvalidPlan,
    InvalidIdentity,
    InvalidTiming,
    DuplicateExecution,
    DuplicateSlot,
    OutOfPlan,
    MismatchedIdentity,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Summary {
    pub planned_pairs: u32,
    pub complete_pairs: u32,
    pub hosted_failures: u32,
    pub atto_failures: u32,
    pub hosted_missing: u32,
    pub atto_missing: u32,
    /// Only published when every planned observation is present and successful.
    pub comparison: Option<Comparison>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Comparison {
    pub hosted_p50_ms: u64,
    pub atto_p50_ms: u64,
    pub hosted_p95_ms: u64,
    pub atto_p95_ms: u64,
    /// Median of the pairwise hosted/Atto end-to-end ratios.
    pub median_speedup: f64,
}

pub struct Study {
    identity: Identity,
    planned: u32,
    ids: BTreeSet<String>,
    slots: BTreeMap<(Cohort, u32, u8), Observation>,
}

fn nearest_rank<T: Copy>(sorted: &[T], percentile: usize) -> T {
    sorted[(sorted.len() * percentile).div_ceil(100) - 1]
}

impl Study {
    /// Freeze the exact test identity and pair count before collecting results.
    pub fn new(identity: Identity, pairs_per_cohort: u32) -> Result<Self, Error> {
        if !(20..=10_000).contains(&pairs_per_cohort) {
            return Err(Error::InvalidPlan);
        }
        if !identity.valid() {
            return Err(Error::InvalidIdentity);
        }
        Ok(Self {
            identity,
            planned: pairs_per_cohort,
            ids: BTreeSet::new(),
            slots: BTreeMap::new(),
        })
    }

    pub fn record(&mut self, o: Observation) -> Result<(), Error> {
        if o.identity != self.identity {
            return Err(Error::MismatchedIdentity);
        }
        if !hex(&o.execution_id, 64) {
            return Err(Error::InvalidIdentity);
        }
        if o.pair == 0 || o.pair > self.planned {
            return Err(Error::OutOfPlan);
        }
        if o.end_to_end_ms == 0
            || o.phases_ms.iter().try_fold(0u64, |a, b| a.checked_add(*b))
                != Some(o.end_to_end_ms)
        {
            return Err(Error::InvalidTiming);
        }
        let key = (o.cohort, o.pair, if o.backend == Backend::Hosted { 0 } else { 1 });
        if self.slots.contains_key(&key) {
            return Err(Error::DuplicateSlot);
        }
        if !self.ids.insert(o.execution_id.clone()) {
            return Err(Error::DuplicateExecution);
        }
        self.slots.insert(key, o);
        Ok(())
    }

    pub fn summarize(&self, cohort: Cohort) -> Summary {
        let mut s = Summary {
            planned_pairs: self.planned,
            complete_pairs: 0,
            hosted_failures: 0,
            atto_failures: 0,
            hosted_missing: 0,
            atto_missing: 0,
            comparison: None,
        };
        let (mut hosted, mut atto, mut ratios) = (Vec::new(), Vec::new(), Vec::new());
        for p in 1..=self.planned {
            let h = self.slots.get(&(cohort, p, 0));
            let a = self.slots.get(&(cohort, p, 1));
            match h {
                None => s.hosted_missing += 1,
                Some(o) if o.outcome != Outcome::Success => s.hosted_failures += 1,
                _ => (),
            }
            match a {
                None => s.atto_missing += 1,
                Some(o) if o.outcome != Outcome::Success => s.atto_failures += 1,
                _ => (),
            }
            if let (Some(h), Some(a)) = (h, a) {
                s.complete_pairs += 1;
                if h.outcome == Outcome::Success && a.outcome == Outcome::Success {
                    hosted.push(h.end_to_end_ms);
                    atto.push(a.end_to_end_ms);
                    ratios.push(h.end_to_end_ms as f64 / a.end_to_end_ms as f64);
                }
            }
        }
        if hosted.len() == self.planned as usize {
            hosted.sort_unstable();
            atto.sort_unstable();
            ratios.sort_by(f64::total_cmp);
            s.comparison = Some(Comparison {
                hosted_p50_ms: nearest_rank(&hosted, 50),
                atto_p50_ms: nearest_rank(&atto, 50),
                hosted_p95_ms: nearest_rank(&hosted, 95),
                atto_p95_ms: nearest_rank(&atto, 95),
                median_speedup: nearest_rank(&ratios, 50),
            });
        }
        s
    }

    /// Overall qualification requires *both* independent cold/warm cohorts.
    pub fn qualified(&self) -> bool {
        self.summarize(Cohort::Cold).comparison.is_some()
            && self.summarize(Cohort::Warm).comparison.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn identity() -> Identity {
        Identity {
            repository_id: 42,
            revision: "a".repeat(40),
            source_tree: "b".repeat(40),
            lock_sha256: "c".repeat(64),
            pipeline_sha256: "d".repeat(64),
            toolchain_sha256: "e".repeat(64),
            resource_profile_sha256: "f".repeat(64),
            cache_policy_sha256: "1".repeat(64),
        }
    }
    fn obs(cohort: Cohort, backend: Backend, pair: u32) -> Observation {
        let slot = pair * 4 + if cohort == Cohort::Warm { 2 } else { 0 }
            + if backend == Backend::Atto { 1 } else { 0 };
        let ms = if backend == Backend::Hosted { 200 } else { 100 };
        Observation {
            pair,
            cohort,
            backend,
            execution_id: format!("{slot:064x}"),
            identity: identity(),
            outcome: Outcome::Success,
            phases_ms: [10, 10, 10, ms - 50, 10, 10],
            end_to_end_ms: ms,
        }
    }
    #[test]
    fn requires_both_complete_cohorts() {
        let mut study = Study::new(identity(), 20).unwrap();
        for cohort in [Cohort::Cold, Cohort::Warm] {
            for pair in 1..=20 {
                for backend in [Backend::Hosted, Backend::Atto] {
                    study.record(obs(cohort, backend, pair)).unwrap();
                }
            }
            let c = study.summarize(cohort).comparison.unwrap();
            assert_eq!(c.median_speedup, 2.0);
            assert_eq!(c.hosted_p95_ms, 200);
            assert_eq!(study.qualified(), cohort == Cohort::Warm);
        }
    }
    #[test]
    fn missing_and_failed_observations_cannot_be_hidden() {
        let mut study = Study::new(identity(), 20).unwrap();
        for pair in 1..=20 {
            study.record(obs(Cohort::Cold, Backend::Hosted, pair)).unwrap();
            if pair != 2 {
                let mut a = obs(Cohort::Cold, Backend::Atto, pair);
                if pair == 1 {
                    a.outcome = Outcome::TimedOut;
                }
                study.record(a).unwrap();
            }
        }
        let s = study.summarize(Cohort::Cold);
        assert_eq!((s.atto_missing, s.atto_failures, s.complete_pairs), (1, 1, 19));
        assert!(s.comparison.is_none());
        assert!(!study.qualified());
    }
    #[test]
    fn rejects_identity_drift_and_replays() {
        let mut study = Study::new(identity(), 20).unwrap();
        let o = obs(Cohort::Cold, Backend::Hosted, 1);
        study.record(o.clone()).unwrap();
        assert_eq!(study.record(o.clone()), Err(Error::DuplicateSlot));
        let mut replay = o;
        replay.pair = 2;
        assert_eq!(study.record(replay), Err(Error::DuplicateExecution));
        let mut drift = obs(Cohort::Cold, Backend::Atto, 1);
        drift.identity.pipeline_sha256 = "2".repeat(64);
        assert_eq!(study.record(drift), Err(Error::MismatchedIdentity));
    }
    #[test]
    fn rejects_invalid_plan_and_overflow_or_missing_phase() {
        assert!(matches!(Study::new(identity(), 19), Err(Error::InvalidPlan)));
        let mut study = Study::new(identity(), 20).unwrap();
        let mut o = obs(Cohort::Cold, Backend::Atto, 1);
        o.phases_ms[0] = u64::MAX;
        assert_eq!(study.record(o), Err(Error::InvalidTiming));
        let mut o = obs(Cohort::Cold, Backend::Atto, 1);
        o.end_to_end_ms += 1;
        assert_eq!(study.record(o), Err(Error::InvalidTiming));
    }
}
