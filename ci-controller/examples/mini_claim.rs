//! Host-only diagnostic with synthetic admission and a real SQLite lease.
//! The isolated fixture database has no publisher or deployment authority.
#![forbid(unsafe_code)]
use atto_scheduler::{JobSpec, Scheduler};
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{self, OpenOptions},
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}
fn main() {
    let id = env::args().nth(1).expect("attempt");
    assert!(id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()));
    let root = Path::new("/var/lib/atto-ci/attempts").join(&id);
    let mut manifest = String::new();
    for name in [
        "vmlinuz",
        "reference.o",
        "source.tar",
        "dependencies.tar",
        "toolchain.tar",
        "rootfs.img",
    ] {
        let path = if name == "reference.o" {
            root.join(name)
        } else {
            root.join("input").join(name)
        };
        let mut f = fs::File::open(path).unwrap();
        let mut sha = Sha256::new();
        let n = io::copy(&mut f, &mut sha).unwrap();
        assert!(n > 0);
        manifest.push_str(&format!(" {:x}", sha.finalize()));
        if name.ends_with(".tar") || name == "rootfs.img" {
            manifest.push_str(&format!(" {n}"));
        }
    }
    let mut db = Scheduler::open(root.join("diagnostic.sqlite3")).unwrap();
    let spec = JobSpec {
        installation: 1,
        repository: 1485964769,
        signed_body: Sha256::digest(id.as_bytes()).into(),
        revision: [
            0x83, 0x46, 0xd5, 0x2c, 0xa4, 0xa9, 0x6c, 0x71, 0x68, 0x88, 0xa9, 0x93, 0x84, 0x09,
            0xdb, 0x21, 0x1b, 0x61, 0x69, 0x81,
        ],
        pipeline: Sha256::digest(manifest.as_bytes()).into(),
    };
    let job = db.submit(&spec).unwrap();
    let attempt = db
        .claim_for(spec.installation, spec.repository, 1, now(), 180)
        .unwrap()
        .unwrap();
    assert_eq!(attempt.spec, spec);
    assert_eq!(attempt.lease.job, job);
    let path = root.join("lease");
    let mut lease = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o400)
        .open(&path)
        .unwrap();
    writeln!(
        lease,
        "v1 {id} {job} {} {}{manifest}",
        attempt.lease.epoch, attempt.expires
    )
    .unwrap();
    lease.sync_all().unwrap();
    drop(lease);
    let status = Command::new("ci-offline-stage/target/debug/atto-ci-verified-worker")
        .arg(id)
        .env_clear()
        .status();
    fs::remove_file(path).unwrap();
    // A diagnostic serial marker is insufficient to authorize a successful build.
    db.cancel(job).unwrap();
    assert!(matches!(
        db.complete(attempt.lease, now(), Some([1; 32])),
        Err(atto_scheduler::Error::Stale)
    ));
    assert!(status.unwrap().success());
    println!("Scoped SQLite claim retired and stale completion rejected");
}
