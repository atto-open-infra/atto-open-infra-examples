//! One order per fresh namespace. Every worker starts with a private empty disk.
use atto_consensus::etcd::EtcdStore;
use atto_fencing::authority::{self, Record};
use atto_object_store::{Condition, ObjectStore};
use atto_storage_sqlite::{messaging::Receipt, snapshot::Snapshot, Store};
use std::{env, fs, thread, time::Duration};

const ORDER: &str = "shop/order-42";
const ID: &str = "charge-42";
const PAYMENT: &str = "payments/shop/order-42/charge-42";
const AMOUNT: &[u8] = b"USD 500";

fn encode(s: Snapshot) -> Vec<u8> {
    [
        b"ORD1".as_slice(),
        &s.epoch.to_be_bytes(),
        &s.position.to_be_bytes(),
        &s.bytes,
    ]
    .concat()
}
fn decode(bytes: &[u8]) -> Option<Snapshot> {
    let bytes = bytes.strip_prefix(b"ORD1")?;
    let epoch = i64::from_be_bytes(bytes.get(..8)?.try_into().ok()?);
    let position = u64::from_be_bytes(bytes.get(8..16)?.try_into().ok()?);
    (epoch > 0 && bytes.len() > 16).then(|| Snapshot {
        epoch,
        position,
        bytes: bytes[16..].to_vec(),
    })
}

// The conditional receipt IS the simulated payment. Never trigger a separate
// irreversible side effect between the get and put.
fn pay(remote: &mut impl ObjectStore) -> bool {
    let created = remote
        .put(PAYMENT, AMOUNT.to_vec(), Condition::Absent)
        .is_ok();
    let receipt = remote
        .get(PAYMENT)
        .expect("unknown payment")
        .expect("no payment");
    assert_eq!(receipt.bytes, AMOUNT, "conflicting payment");
    created
}
fn check_pending(db: &mut Store, epoch: i64) -> bool {
    let effects = db.pending_messages(ORDER, epoch, 2).unwrap();
    if effects.is_empty() {
        return false;
    }
    assert_eq!(effects.len(), 1);
    assert_eq!(effects[0].message, ID);
    assert_eq!(effects[0].payload, AMOUNT);
    true
}
fn submit(db: &mut Store, epoch: i64) -> Receipt {
    db.apply_message(ORDER, epoch, 0, ID, b"submit", b"awaiting", AMOUNT)
        .unwrap()
}
fn seed(db: &mut Store, remote: &mut impl ObjectStore) -> Record {
    let epoch = db.acquire(ORDER).unwrap().epoch;
    assert_eq!(epoch, 1);
    assert_eq!(submit(db, epoch), Receipt::Applied(1));
    assert!(check_pending(db, epoch));
    authority::create(
        remote,
        ORDER,
        "a",
        encode(db.snapshot(ORDER, epoch).unwrap()),
    )
    .unwrap()
}

fn recover(db: &mut Store, remote: &mut impl ObjectStore, old: &Record, new_owner: &str) -> Record {
    let s = decode(&old.payload).expect("invalid envelope");
    assert!(u64::try_from(s.epoch).unwrap() <= old.epoch);
    let epoch = i64::try_from(old.epoch.checked_add(1).unwrap()).unwrap();
    // Validate on a disposable disk before claiming ownership.
    db.restore_snapshot(ORDER, epoch, &s).unwrap();
    assert_eq!(submit(db, epoch), Receipt::Duplicate(1));
    let pending = check_pending(db, epoch);
    let current = authority::transfer(remote, ORDER, &old.guard(), new_owner).unwrap();
    assert_eq!(current.epoch, epoch as u64);
    assert_eq!(
        authority::commit(remote, ORDER, &old.guard(), old.payload.clone()).unwrap_err(),
        authority::Error::Stale
    );
    if pending {
        let created = pay(remote);
        println!("payment created={created}");
        db.acknowledge_message(ORDER, epoch, ID).unwrap();
    } else {
        assert_eq!(remote.get(PAYMENT).unwrap().unwrap().bytes, AMOUNT);
        println!("already settled");
    }
    assert!(!check_pending(db, epoch));
    authority::commit(
        remote,
        ORDER,
        &current.guard(),
        encode(db.snapshot(ORDER, epoch).unwrap()),
    )
    .unwrap()
}
fn config(name: &str) -> String {
    env::var(name).expect(name)
}
fn main() {
    let endpoints: Vec<_> = config("ATTO_ENDPOINTS")
        .split(',')
        .map(String::from)
        .collect();
    let mut remote = EtcdStore::connect(
        &endpoints,
        config("ATTO_CLUSTER_ID").parse().unwrap(),
        &config("ATTO_NAMESPACE"),
        &fs::read(config("ATTO_CA")).unwrap(),
        &fs::read(config("ATTO_CERT")).unwrap(),
        &fs::read(config("ATTO_KEY")).unwrap(),
    )
    .expect("cluster unavailable");
    let root = tempfile::tempdir().unwrap();
    let mut db = Store::open(root.path().join("worker.db")).unwrap();
    match env::args().nth(1).as_deref() {
        Some("submit") => {
            seed(&mut db, &mut remote);
            assert!(pay(&mut remote));
            println!("payment durable, withholding acknowledgement");
            loop {
                thread::park()
            }
        }
        Some("standby") => {
            let old = authority::read(&remote, ORDER).unwrap();
            assert_eq!((&*old.owner, old.epoch), ("a", 1));
            // This one-shot workload has a fixed progress deadline. The timeout
            // permits an attempt only. The exact guard decides who can take over.
            println!("watching a");
            thread::sleep(Duration::from_secs(8));
            let settled = recover(&mut db, &mut remote, &old, "b");
            assert_eq!(settled.epoch, 2);
        }
        Some("verify") => {
            let old = authority::read(&remote, ORDER).unwrap();
            assert_eq!((&*old.owner, old.epoch), ("b", 2));
            let receipt = remote.get(PAYMENT).unwrap().unwrap();
            let s = decode(&old.payload).unwrap();
            assert_eq!(s.epoch, 2);
            db.restore_snapshot(ORDER, 3, &s).unwrap();
            assert_eq!(submit(&mut db, 3), Receipt::Duplicate(1));
            assert!(!check_pending(&mut db, 3));
            assert_eq!(receipt.bytes, AMOUNT);
            assert_eq!(
                authority::read(&remote, ORDER).unwrap().guard(),
                old.guard()
            );
            println!("verified one settled order");
        }
        _ => panic!("expected submit, standby or verify"),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use atto_object_store::MemoryStore;
    fn disk() -> Store {
        Store::open(":memory:").unwrap()
    }
    #[test]
    fn lost_before_payment_and_after_transfer() {
        let mut remote = MemoryStore::default();
        let first = seed(&mut disk(), &mut remote);
        let second = authority::transfer(&mut remote, ORDER, &first.guard(), "b").unwrap();
        let third = recover(&mut disk(), &mut remote, &second, "c");
        assert_eq!(third.epoch, 3);
        let version = remote.get(PAYMENT).unwrap().unwrap().version;
        recover(&mut disk(), &mut remote, &third, "d");
        assert_eq!(remote.get(PAYMENT).unwrap().unwrap().version, version);
    }
    #[test]
    fn truncated_envelope() {
        let bytes = encode(Snapshot {
            epoch: 1,
            position: 1,
            bytes: vec![42],
        });
        for n in 0..bytes.len() {
            assert!(decode(&bytes[..n]).is_none())
        }
    }
    #[test]
    #[should_panic(expected = "conflicting payment")]
    fn conflicting_payment() {
        let mut remote = MemoryStore::default();
        remote
            .put(PAYMENT, b"USD 1".to_vec(), Condition::Absent)
            .unwrap();
        pay(&mut remote);
    }
}
