//! Trusted host stages opaque inputs. Never extract archives in the host.
//! The host's input/output directories must be exclusively trusted.
#![forbid(unsafe_code)]
#![cfg(unix)]

use sha2::{Digest, Sha256};
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

const NAMES: [&str; 4] = [
    "source.tar",
    "dependencies.tar",
    "toolchain.tar",
    "rootfs.img",
];
const READY: &str = "READY";
const MAX_TOTAL: u64 = 64 * 1024 * 1024 * 1024;

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    BadPlan,
    UnsafePath,
    DigestMismatch,
    UnexpectedEntry,
    NotReady,
}
impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}
type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Debug)]
pub struct Blob {
    pub sha256: [u8; 32],
    pub bytes: u64,
}
#[derive(Clone, Debug)]
pub struct Plan {
    pub attempt_id: String,
    /// Order is source, dependencies, toolchain, guest root image.
    pub inputs: [Blob; 4],
    /// Lower trusted deployment-specific quota; never supplied by a guest.
    pub max_bytes: u64,
}

fn private_dir(p: &Path) -> Result<()> {
    let md = fs::symlink_metadata(p)?;
    if !md.is_dir() || md.permissions().mode() & 0o077 != 0 {
        return Err(Error::UnsafePath);
    }
    Ok(())
}
fn regular(p: &Path) -> Result<()> {
    if !fs::symlink_metadata(p)?.is_file() {
        return Err(Error::UnsafePath);
    }
    Ok(())
}
fn validate(plan: &Plan) -> Result<()> {
    let id = &plan.attempt_id;
    if id.len() != 64
        || !id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || id.bytes().all(|b| b == b'0')
        || plan.max_bytes == 0
        || plan.max_bytes > MAX_TOTAL
        || plan
            .inputs
            .iter()
            .any(|b| b.bytes == 0 || b.sha256 == [0; 32])
    {
        return Err(Error::BadPlan);
    }
    let sum = plan
        .inputs
        .iter()
        .try_fold(0u64, |n, b| n.checked_add(b.bytes));
    if !matches!(sum, Some(n) if n <= plan.max_bytes) {
        return Err(Error::BadPlan);
    }
    Ok(())
}
fn manifest(plan: &Plan) -> String {
    use std::fmt::Write as _;
    let mut s = format!("atto-offline-stage-v1\nattempt {}\n", plan.attempt_id);
    for (name, b) in NAMES.iter().zip(&plan.inputs) {
        write!(s, "{name} {} ", b.bytes).unwrap();
        for v in b.sha256 {
            write!(s, "{v:02x}").unwrap();
        }
        s.push('\n');
    }
    s
}

fn check_copy(src: &Path, expected: &Blob, mut output: Option<&mut File>) -> Result<()> {
    regular(src)?;
    let mut f = File::open(src)?;
    if f.metadata()?.len() != expected.bytes {
        return Err(Error::DigestMismatch);
    }
    let mut h = Sha256::new();
    let mut remain = expected.bytes;
    let mut buf = [0u8; 65536];
    while remain > 0 {
        let n = remain.min(buf.len() as u64) as usize;
        let got = f.read(&mut buf[..n])?;
        if got == 0 {
            return Err(Error::DigestMismatch);
        }
        h.update(&buf[..got]);
        if let Some(out) = output.as_mut() {
            out.write_all(&buf[..got])?;
        }
        remain -= got as u64;
    }
    let mut extra = [0u8; 1];
    if f.read(&mut extra)? != 0 || <[u8; 32]>::from(h.finalize()) != expected.sha256 {
        return Err(Error::DigestMismatch);
    }
    Ok(())
}

/// The exact four opaque blobs are copied and verified before a durable READY
/// marker appears. A crash or any error leaves a quarantined, unready attempt.
/// Attempt directories are never reused or automatically recursively deleted.
pub fn stage(input: &Path, output_root: &Path, plan: &Plan) -> Result<PathBuf> {
    validate(plan)?;
    private_dir(input)?;
    private_dir(output_root)?;
    let attempt = output_root.join(&plan.attempt_id);
    DirBuilder::new().mode(0o700).create(&attempt)?;
    File::open(output_root)?.sync_all()?;
    for (name, b) in NAMES.iter().zip(&plan.inputs) {
        let mut out = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o400)
            .open(attempt.join(name))?;
        check_copy(&input.join(name), b, Some(&mut out))?;
        out.sync_all()?;
    }
    File::open(&attempt)?.sync_all()?;
    // Publish atomically after fsync: verify() refuses any extra entries.
    let tmp = attempt.join(".ready.tmp");
    let mut marker = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o400)
        .open(&tmp)?;
    marker.write_all(manifest(plan).as_bytes())?;
    marker.sync_all()?;
    fs::rename(&tmp, attempt.join(READY))?;
    File::open(&attempt)?.sync_all()?;
    Ok(attempt)
}

/// Re-check every blob against an independently trusted plan before boot.
/// The READY file is not itself an authorization or proof of source identity.
pub fn verify(attempt: &Path, plan: &Plan) -> Result<()> {
    validate(plan)?;
    private_dir(attempt)?;
    if attempt.file_name().and_then(|n| n.to_str()) != Some(plan.attempt_id.as_str()) {
        return Err(Error::BadPlan);
    }
    let marker = attempt.join(READY);
    regular(&marker).map_err(|_| Error::NotReady)?;
    let want = manifest(plan);
    let mut got = Vec::new();
    File::open(&marker)?
        .take(want.len() as u64 + 1)
        .read_to_end(&mut got)?;
    if got != want.as_bytes() {
        return Err(Error::NotReady);
    }
    for e in fs::read_dir(attempt)? {
        let entry = e?;
        let name = entry.file_name();
        if !NAMES.iter().any(|&n| name == n) && name != READY {
            return Err(Error::UnexpectedEntry);
        }
    }
    for (name, b) in NAMES.iter().zip(&plan.inputs) {
        check_copy(&attempt.join(name), b, None)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn dir() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        fs::set_permissions(d.path(), fs::Permissions::from_mode(0o700)).unwrap();
        d
    }
    fn fixture() -> (tempfile::TempDir, tempfile::TempDir, Plan) {
        let input = dir();
        let output = dir();
        let inputs = std::array::from_fn(|i| {
            let b = vec![i as u8 + 1; 32 + i];
            fs::write(input.path().join(NAMES[i]), &b).unwrap();
            Blob {
                sha256: Sha256::digest(&b).into(),
                bytes: b.len() as u64,
            }
        });
        (
            input,
            output,
            Plan {
                attempt_id: "a".repeat(64),
                inputs,
                max_bytes: 1024,
            },
        )
    }
    #[test]
    fn valid_stage_reverify_and_reject_reuse() {
        let (input, output, p) = fixture();
        let a = stage(input.path(), output.path(), &p).unwrap();
        verify(&a, &p).unwrap();
        assert!(stage(input.path(), output.path(), &p).is_err());
        fs::set_permissions(a.join(NAMES[0]), fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(a.join(NAMES[0]), [8; 32]).unwrap();
        assert!(matches!(verify(&a, &p), Err(Error::DigestMismatch)));
    }
    #[test]
    fn bad_digest_never_publishes_ready() {
        let (input, output, p) = fixture();
        fs::write(input.path().join(NAMES[1]), [9; 33]).unwrap();
        assert!(matches!(
            stage(input.path(), output.path(), &p),
            Err(Error::DigestMismatch)
        ));
        let a = output.path().join(&p.attempt_id);
        assert!(!a.join(READY).exists());
        assert!(matches!(verify(&a, &p), Err(Error::NotReady)));
    }
    #[test]
    fn bounds_paths_and_symlinks_refused() {
        let (input, output, mut p) = fixture();
        p.max_bytes = 1;
        assert!(matches!(
            stage(input.path(), output.path(), &p),
            Err(Error::BadPlan)
        ));
        p.max_bytes = 1024;
        p.attempt_id = "../evil".into();
        assert!(matches!(
            stage(input.path(), output.path(), &p),
            Err(Error::BadPlan)
        ));
        p.attempt_id = "b".repeat(64);
        let file = input.path().join(NAMES[0]);
        fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(input.path().join(NAMES[1]), file).unwrap();
        assert!(matches!(
            stage(input.path(), output.path(), &p),
            Err(Error::UnsafePath)
        ));
    }
    #[test]
    fn extra_file_or_changed_manifest_refused() {
        let (input, output, p) = fixture();
        let a = stage(input.path(), output.path(), &p).unwrap();
        fs::write(a.join("unexpected"), [1]).unwrap();
        assert!(matches!(verify(&a, &p), Err(Error::UnexpectedEntry)));
        fs::remove_file(a.join("unexpected")).unwrap();
        let mut other = p.clone();
        other.inputs[0].sha256 = [1; 32];
        assert!(matches!(verify(&a, &other), Err(Error::NotReady)));
    }
}
