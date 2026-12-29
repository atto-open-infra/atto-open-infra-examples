//! One order per fresh namespace. Every worker starts with a private empty disk.
use atto_consensus::etcd::EtcdStore;
use atto_fencing::authority::{self, Record};
use atto_object_store::{Condition, ObjectStore};
use atto_storage_sqlite::{messaging::Receipt, snapshot::Snapshot, Store};
use std::process::Command;
use std::{env, fs, thread, time::Duration};

const ORDER: &str = "shop/order-42";
const ID: &str = "charge-42";
const PAYMENT: &str = "payments/shop/order-42/charge-42";
const AMOUNT: &[u8] = b"USD 500";

fn encode(s: Snapshot) -> Vec<u8> {
    [
        binding().as_slice(),
        &s.epoch.to_be_bytes(),
        &s.position.to_be_bytes(),
        &s.bytes,
    ]
    .concat()
}
fn decode(bytes: &[u8]) -> Option<Snapshot> {
    let bytes = bytes.strip_prefix(binding().as_slice())?;
    let epoch = i64::from_be_bytes(bytes.get(..8)?.try_into().ok()?);
    let position = u64::from_be_bytes(bytes.get(8..16)?.try_into().ok()?);
    (epoch > 0 && bytes.len() > 16).then(|| Snapshot {
        epoch,
        position,
        bytes: bytes[16..].to_vec(),
    })
}

// Keep a missing receiver configuration from silently switching payment backends.
fn provider() -> &'static [u8] {
    if env::var_os("ATTO_FIXTURE_DB").is_some() {
        b"SIM1"
    } else {
        b"ORD1"
    }
}

fn binding() -> Vec<u8> {
    if provider() == b"ORD1" {
        return provider().to_vec();
    }
    [provider(), fixture_identity()].concat()
}

fn fixture_identity() -> &'static [u8] {
    static IDENTITY: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    IDENTITY.get_or_init(|| {
        let result = Command::new(env::current_exe().unwrap())
            .arg("fixture-id")
            .output()
            .unwrap();
        assert!(result.status.success() && !result.stdout.is_empty());
        result.stdout
    })
}

// Optional process boundary for the local lost-response drill.
fn fixture(action: &str) {
    use atto_storage_sqlite::cas::SqliteCas;
    let path = std::path::PathBuf::from(config("ATTO_FIXTURE_DB"));
    assert!(path.is_absolute());
    let key = format!(
        "{}/{}/{}",
        config("ATTO_CLUSTER_ID"),
        config("ATTO_NAMESPACE"),
        PAYMENT
    );
    let mut store = SqliteCas::open(path).unwrap();
    if action == "fixture-init" {
        store.put("identity", vec![1], Condition::Absent).unwrap();
        return;
    }
    let identity = store.get("identity").unwrap().unwrap();
    if action == "fixture-id" {
        println!("{}", identity.version.0);
        return;
    }
    assert_eq!(
        config("ATTO_EXPECT_RECEIVER").trim_end(),
        identity.version.0
    );
    if action == "fixture-charge" {
        let created = store.put(&key, AMOUNT.to_vec(), Condition::Absent).is_ok();
        if created && env::var_os("ATTO_DROP_RECEIPT").is_some() {
            // Simulate receiver failure after its durable transaction, before replying.
            std::process::exit(75);
        }
    }
    let receipt = store.get(&key).unwrap().unwrap();
    assert_eq!(receipt.bytes, AMOUNT);
    println!("receipt {} {}", key, receipt.version.0);
}
fn invoke(action: &str) -> std::process::Output {
    Command::new(env::current_exe().unwrap())
        .arg(action)
        .env(
            "ATTO_EXPECT_RECEIVER",
            std::str::from_utf8(fixture_identity()).unwrap(),
        )
        .output()
        .unwrap()
}
fn receipt(remote: &impl ObjectStore) {
    if provider() == b"SIM1" {
        let result = invoke("fixture-read");
        assert!(result.status.success(), "unknown receiver outcome");
        assert!(!result.stdout.is_empty());
    } else {
        assert_eq!(remote.get(PAYMENT).unwrap().unwrap().bytes, AMOUNT);
    }
}
fn deliver(remote: &mut impl ObjectStore) {
    if provider() == b"SIM1" {
        let result = invoke("fixture-charge");
        if !result.status.success() {
            assert_eq!(result.status.code(), Some(75), "receiver failed");
            println!("lost payment response");
            std::process::exit(75);
        }
        receipt(remote);
    } else {
        let created = pay(remote);
        println!("payment created={created}");
    }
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

fn recover(
    db: &mut Store,
    remote: &mut impl ObjectStore,
    old: &Record,
    new_owner: &str,
    after_claim: impl FnOnce(),
) -> Record {
    let s = decode(&old.payload).expect("invalid envelope");
    assert!(u64::try_from(s.epoch).unwrap() <= old.epoch);
    let epoch = i64::try_from(old.epoch.checked_add(1).unwrap()).unwrap();
    // Validate on a disposable disk before claiming ownership.
    db.restore_snapshot(ORDER, epoch, &s).unwrap();
    assert_eq!(submit(db, epoch), Receipt::Duplicate(1));
    let pending = check_pending(db, epoch);
    let current = authority::transfer(remote, ORDER, &old.guard(), new_owner).unwrap();
    assert_eq!(current.epoch, epoch as u64);
    after_claim();
    assert_eq!(
        authority::commit(remote, ORDER, &old.guard(), old.payload.clone()).unwrap_err(),
        authority::Error::Stale
    );
    if pending {
        deliver(remote);
        db.acknowledge_message(ORDER, epoch, ID).unwrap();
    } else {
        receipt(remote);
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
    let mode = env::args().nth(1);
    match mode.as_deref() {
        Some(action @ ("fixture-charge" | "fixture-read" | "fixture-init" | "fixture-id")) => {
            return fixture(action)
        }
        Some("supervise") => {
            // A failed attempt may have committed. Each fresh attempt rereads the record.
            for attempt in 1..=12 {
                let result = Command::new(env::current_exe().unwrap())
                    .arg("standby")
                    .status()
                    .unwrap();
                if result.success() {
                    return;
                }
                eprintln!("standby attempt {attempt} failed");
                if attempt < 12 {
                    thread::sleep(Duration::from_secs(2));
                }
            }
            std::process::exit(1);
        }
        _ => {}
    }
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
    match mode.as_deref() {
        Some("submit" | "pause-after-payment") => {
            let initial = seed(&mut db, &mut remote);
            deliver(&mut remote);
            if mode.as_deref() == Some("pause-after-payment") {
                pause("payment durable, withholding acknowledgement");
            }
            db.acknowledge_message(ORDER, 1, ID).unwrap();
            authority::commit(
                &mut remote,
                ORDER,
                &initial.guard(),
                encode(db.snapshot(ORDER, 1).unwrap()),
            )
            .unwrap();
        }
        Some("standby" | "pause-after-claim") => {
            let old = authority::read(&remote, ORDER).unwrap();
            let s = decode(&old.payload).unwrap();
            if s.position == 2 {
                verify(&mut db, &remote);
                return;
            }
            assert_eq!(s.position, 1);
            println!("watching {}", old.owner);
            thread::sleep(Duration::from_secs(8));
            // Elapsed time only authorizes an attempt. Never overwrite a changed guard.
            if authority::read(&remote, ORDER).unwrap().guard() != old.guard() {
                verify(&mut db, &remote);
                return;
            }
            let next = format!("standby-{}", old.epoch.checked_add(1).unwrap());
            let settled = recover(&mut db, &mut remote, &old, &next, || {
                if mode.as_deref() == Some("pause-after-claim") {
                    pause("claim durable")
                }
            });
            println!("settled epoch {}", settled.epoch);
        }
        Some("verify") => verify(&mut db, &remote),
        _ => panic!("expected submit, standby, verify or a test pause mode"),
    }
}
fn pause(message: &str) -> ! {
    println!("{message}");
    loop {
        thread::park()
    }
}
fn verify(db: &mut Store, remote: &impl ObjectStore) {
    let old = authority::read(remote, ORDER).unwrap();
    receipt(remote);
    let s = decode(&old.payload).unwrap();
    assert_eq!(u64::try_from(s.epoch).unwrap(), old.epoch);
    assert_eq!(s.position, 2);
    let next = s.epoch.checked_add(1).unwrap();
    db.restore_snapshot(ORDER, next, &s).unwrap();
    assert_eq!(submit(db, next), Receipt::Duplicate(1));
    assert!(!check_pending(db, next));
    assert_eq!(authority::read(remote, ORDER).unwrap().guard(), old.guard());
    println!("verified one settled order at epoch {}", old.epoch);
}
#[cfg(test)]
mod tests {
    use super::*;
    use atto_object_store::MemoryStore;
    #[test]
    fn lost_before_payment_and_after_transfer() {
        let root = tempfile::tempdir().unwrap();
        let disk = |name: &str| Store::open(root.path().join(name)).unwrap();
        let mut remote = MemoryStore::default();
        let first = seed(&mut disk("a"), &mut remote);
        let second = authority::transfer(&mut remote, ORDER, &first.guard(), "b").unwrap();
        let third = recover(&mut disk("c"), &mut remote, &second, "c", || {});
        assert_eq!(third.epoch, 3);
        let version = remote.get(PAYMENT).unwrap().unwrap().version;
        recover(&mut disk("d"), &mut remote, &third, "d", || {});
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
