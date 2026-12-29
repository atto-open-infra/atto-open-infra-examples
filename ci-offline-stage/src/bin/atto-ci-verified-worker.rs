//! Linux direct-boot diagnostic. Only the trusted supervisor writes the lease.
#![forbid(unsafe_code)]
use atto_ci_offline_stage::{stage, verify, Blob, Plan};
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}
fn hex(s: &str) -> Result<[u8; 32]> {
    if s.len() != 64
        || !s
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err("invalid digest".into());
    }
    let mut d = [0; 32];
    for (i, x) in d.iter_mut().enumerate() {
        *x = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16)?;
    }
    if d == [0; 32] {
        return Err("zero identity".into());
    }
    Ok(d)
}
fn lease(path: &Path) -> Result<String> {
    let m = fs::symlink_metadata(path)?;
    if !m.is_file() || m.len() > 2048 || m.permissions().mode() & 0o022 != 0 {
        return Err("unsafe lease".into());
    }
    Ok(fs::read_to_string(path)?)
}
fn fresh(original: &str, path: &Path, expires: u64) -> Result<()> {
    if now()? >= expires || lease(path)? != original {
        return Err("expired or replaced lease".into());
    }
    Ok(())
}
fn collect(bytes: &[u8], expected: [u8; 32]) -> Result<Vec<u8>> {
    let report = std::str::from_utf8(bytes)?;
    let mut frames = report
        .lines()
        .filter_map(|s| s.trim_end().strip_prefix("ATTO_OBJECT_HEX "));
    let data = frames.next().ok_or("missing artifact")?;
    if frames.next().is_some()
        || data.is_empty()
        || data.len() > 262144
        || data.len() % 2 != 0
        || !data.bytes().all(|c| c.is_ascii_hexdigit())
    {
        return Err("invalid artifact frame".into());
    }
    let object = (0..data.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&data[i..i + 2], 16))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if <[u8; 32]>::from(Sha256::digest(&object)) != expected {
        return Err("artifact mismatch".into());
    }
    Ok(object)
}
fn main() -> Result<()> {
    let id = env::args().nth(1).ok_or("missing attempt")?;
    hex(&id)?;
    if env::args().len() != 2 {
        return Err("one attempt required".into());
    }
    let root = Path::new("/var/lib/atto-ci/attempts").join(&id);
    let input = root.join("input");
    let output = root.join("output");
    let authority = root.join("lease");
    let original = lease(&authority)?;
    let fields: Vec<_> = original.split_whitespace().collect();
    if fields.len() != 15
        || fields[0] != "v1"
        || fields[1] != id
        || fields[2].parse::<u64>()? == 0
        || fields[3].parse::<u64>()? == 0
    {
        return Err("invalid claim".into());
    }
    let expires = fields[4].parse::<u64>()?;
    let ttl = expires
        .checked_sub(now()?)
        .filter(|t| (1..=895).contains(t))
        .ok_or("lease outside runtime limit")?;
    let deadline = Instant::now() + Duration::from_secs(ttl);
    let kernel = input.join("vmlinuz");
    let metadata = fs::symlink_metadata(&kernel)?;
    if !metadata.is_file() || metadata.len() > 64 * 1024 * 1024 {
        return Err("invalid kernel".into());
    }
    let mut sha = Sha256::new();
    io::copy(&mut File::open(&kernel)?, &mut sha)?;
    if <[u8; 32]>::from(sha.finalize()) != hex(fields[5])? {
        return Err("kernel mismatch".into());
    }
    let expected = hex(fields[6])?;
    let mut blobs = Vec::new();
    for pair in fields[7..].chunks_exact(2) {
        blobs.push(Blob {
            sha256: hex(pair[0])?,
            bytes: pair[1].parse()?,
        })
    }
    let plan = Plan {
        attempt_id: id.clone(),
        inputs: blobs.try_into().map_err(|_| "invalid input count")?,
        max_bytes: 512 * 1024 * 1024,
    };
    let dir = stage(&input, &output, &plan).map_err(|_| "staging failed")?;
    verify(&dir, &plan).map_err(|_| "verification failed")?;
    let log = output.join("serial.log");
    let serial = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&log)?;
    let stderr = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(output.join("qemu.log"))?;
    let accel = if cfg!(feature = "tcg-fixture") {
        "pc,accel=tcg"
    } else {
        "pc,accel=kvm"
    };
    let mut cmd = Command::new("/usr/bin/qemu-system-x86_64");
    cmd.env_clear()
        .current_dir(&output)
        .stdin(Stdio::null())
        .stdout(serial)
        .stderr(stderr)
        .args([
            "-machine",
            accel,
            "-cpu",
            if cfg!(feature = "tcg-fixture") {
                "max"
            } else {
                "host"
            },
            "-m",
            "768",
            "-smp",
            "1",
            "-nodefaults",
            "-no-user-config",
            "-no-reboot",
            "-display",
            "none",
            "-monitor",
            "none",
            "-nic",
            "none",
            "-serial",
            "stdio",
            "-sandbox",
            "on,obsolete=deny,elevateprivileges=deny,spawn=deny,resourcecontrol=deny",
            "-kernel",
        ])
        .arg(kernel)
        .arg("-initrd")
        .arg(dir.join("rootfs.img"))
        .args(["-append", "console=ttyS0 quiet panic=1 rdinit=/init"]);
    fresh(&original, &authority, expires)?;
    if Instant::now() >= deadline {
        return Err("deadline exceeded".into());
    }
    let mut child = cmd.spawn()?;
    let status = loop {
        if Instant::now() >= deadline || fresh(&original, &authority, expires).is_err() {
            let _ = child.kill();
            child.wait()?;
            return Err("worker fenced".into());
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => thread::sleep(Duration::from_millis(100)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e.into());
            }
        }
    };
    fresh(&original, &authority, expires)?;
    if !status.success() {
        return Err("hypervisor failed".into());
    }
    let mut bytes = Vec::new();
    File::open(log)?.take(1048577).read_to_end(&mut bytes)?;
    if bytes.len() > 1048576 {
        return Err("serial quota".into());
    }
    let artifact = collect(&bytes, expected)?;
    fresh(&original, &authority, expires)?;
    let mut out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o400)
        .open(output.join("guest.o"))?;
    std::io::Write::write_all(&mut out, &artifact)?;
    out.sync_all()?;
    fresh(&original, &authority, expires)?;
    println!("Host verified {} guest object bytes", artifact.len());
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn artifact_frames() {
        let d = Sha256::digest([0xab, 0xcd]).into();
        assert_eq!(
            collect(b"ATTO_OBJECT_HEX abcd\r\n", d).unwrap(),
            [0xab, 0xcd]
        );
        for bad in [
            "ATTO_OBJECT_OK abcd",
            "ATTO_OBJECT_HEX abce",
            "ATTO_OBJECT_HEX abc",
            "ATTO_OBJECT_HEX abcd\nATTO_OBJECT_HEX abcd",
            "ATTO_OBJECT_HEX xxxx",
        ] {
            assert!(collect(bad.as_bytes(), d).is_err());
        }
        assert!(collect(
            format!("ATTO_OBJECT_HEX {}", "aa".repeat(131073)).as_bytes(),
            d
        )
        .is_err());
    }
    #[test]
    fn rejects_unsafe_identity() {
        for id in ["../escape", "é", &"0".repeat(64), &"X".repeat(64)] {
            assert!(hex(id).is_err())
        }
    }
    #[test]
    fn fences_replaced_and_expired_claim() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("lease");
        fs::write(&path, "old").unwrap();
        fresh("old", &path, now().unwrap() + 60).unwrap();
        assert!(fresh("old", &path, now().unwrap()).is_err());
        fs::write(&path, "new").unwrap();
        assert!(fresh("old", &path, now().unwrap() + 60).is_err());
    }
}
