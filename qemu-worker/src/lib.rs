//! Native Linux QEMU adapter/reference. VM exit is not build evidence.
//! Trusted host creates private raw image, directory and deadline. Production
//! additionally needs external cgroup/supervisor reaping, source/collector and quotas.
#![forbid(unsafe_code)]
#[cfg(not(target_os="linux"))] compile_error!("Linux worker adapter only");
use std::{fs,io,os::unix::fs::{OpenOptionsExt,PermissionsExt},path::{Path,PathBuf},process::{Child,Command,Stdio},thread,time::{Duration,Instant}};
#[derive(Debug)]
pub enum Error{Io(io::Error),Invalid,UnsafePath}
impl From<io::Error> for Error{fn from(e:io::Error)->Self{Self::Io(e)}}
type Result<T>=std::result::Result<T,Error>;
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Accelerator{Kvm,TcgFixture}
#[derive(Debug,PartialEq,Eq)]
pub enum Observation{Exited(Option<i32>),TimedOut}
pub struct Worker{binary:PathBuf,work:PathBuf,accel:Accelerator}
fn absolute_safe(p:&Path)->Result<String>{
    let s=p.to_str().ok_or(Error::UnsafePath)?;
    if !p.is_absolute()||s.bytes().any(|b|!(b.is_ascii_alphanumeric()||b"/_.-".contains(&b))){return Err(Error::UnsafePath);}
    Ok(s.into())
}
impl Worker{
    /// Only trusted deployment config can construct the worker. Work directory
    /// must be exclusive to one attempt and not writable by a guest or other tenant.
    pub fn new(binary:&Path,work:&Path,accel:Accelerator)->Result<Self>{
        let binary=fs::canonicalize(binary)?;let work=fs::canonicalize(work)?;
        absolute_safe(&binary)?;absolute_safe(&work)?;
        if !fs::metadata(&binary)?.is_file()||!fs::metadata(&work)?.is_dir()||
            fs::metadata(&work)?.permissions().mode()&0o077!=0{return Err(Error::UnsafePath);}
        Ok(Self{binary,work,accel})
    }
    fn args(&self,image:&Path,log:&Path)->Result<Vec<String>>{
        let image=absolute_safe(image)?;let log=absolute_safe(log)?;
        let accel=match self.accel{Accelerator::Kvm=>"kvm",Accelerator::TcgFixture=>"tcg"};
        Ok(["-machine".into(),format!("pc,accel={accel}"),"-m".into(),"128".into(),"-smp".into(),"1".into(),
            "-nodefaults".into(),"-no-user-config".into(),"-no-reboot".into(),"-display".into(),"none".into(),
            "-monitor".into(),"none".into(),"-nic".into(),"none".into(),
            "-sandbox".into(),"on,obsolete=deny,elevateprivileges=deny,spawn=deny,resourcecontrol=deny".into(),
            "-drive".into(),format!("file={image},format=raw,if=virtio,readonly=on"),
            "-boot".into(),"c".into(),"-serial".into(),format!("file:{log}")].to_vec())
    }
    /// One disposable RAM-only VM, read-only disk, no networks or host shares.
    /// Serial output is private and never sent to GitHub. An external per-attempt
    /// filesystem quota is REQUIRED for untrusted guests; this does not bound logs.
    /// Deadline is trusted monotonic duration; a trusted external reaper must
    /// enforce it even when this controller process crashes or is killed.
    pub fn run(&self,raw_disk:&Path,ttl:Duration)->Result<Observation>{
        if ttl.is_zero()||ttl>Duration::from_secs(3600){return Err(Error::Invalid);}
        let image=fs::canonicalize(raw_disk)?;
        if !image.starts_with(&self.work)||!fs::metadata(&image)?.is_file(){return Err(Error::UnsafePath);}
        let log=self.work.join("serial.log");
        let _log=fs::OpenOptions::new().create_new(true).write(true).mode(0o600).open(&log)?;
        let hypervisor=fs::OpenOptions::new().create_new(true).write(true).mode(0o600).open(self.work.join("hypervisor.log"))?;
        let args=self.args(&image,&log)?;
        let child=Command::new(&self.binary).args(args).current_dir(&self.work).env_clear()
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::from(hypervisor)).spawn()?;
        let mut child=ChildGuard(child);let start=Instant::now();
        loop{
            if let Some(status)=child.0.try_wait()?{return Ok(Observation::Exited(status.code()));}
            if start.elapsed()>=ttl{
                match child.0.kill(){
                    Ok(())=>(),
                    Err(e)=>{if child.0.try_wait()?.is_none(){return Err(Error::Io(e));}}
                }
                child.0.wait()?;return Ok(Observation::TimedOut);
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}
/// Handles unwinding; SIGKILL/controller crash still requires independent reaper.
struct ChildGuard(Child);
impl Drop for ChildGuard{fn drop(&mut self){if self.0.try_wait().ok().flatten().is_none(){let _=self.0.kill();let _=self.0.wait();}}}
#[cfg(test)]
mod tests{
    use super::*;
    fn private_tmp()->tempfile::TempDir{
        let d=tempfile::tempdir_in("/tmp").unwrap();
        fs::set_permissions(d.path(),fs::Permissions::from_mode(0o700)).unwrap();
        d
    }
    #[test]fn command_has_isolation_and_no_shell(){
        let d=private_tmp();
        let w=Worker::new(Path::new("/bin/true"),d.path(),Accelerator::Kvm).unwrap();
        let a=w.args(&d.path().join("raw.img"),&d.path().join("serial.log")).unwrap();
        assert!(a.windows(2).any(|x|x[0]=="-nic"&&x[1]=="none"));
        assert!(a.iter().any(|x|x.contains("format=raw,if=virtio,readonly=on")));
        assert!(!a.iter().any(|x|x.contains("9p")||x.contains("virtfs")||x.contains("user,hostfwd")));
        assert!(matches!(absolute_safe(Path::new("/tmp/a,b")),Err(Error::UnsafePath)));
    }
    #[test]fn private_directory_and_image_scope(){
        let d=private_tmp();let other=private_tmp();
        let outside=other.path().join("disk");fs::write(&outside,[0]).unwrap();
        let w=Worker::new(Path::new("/bin/true"),d.path(),Accelerator::Kvm).unwrap();
        assert!(matches!(w.run(&outside,Duration::from_secs(1)),Err(Error::UnsafePath)));
        fs::set_permissions(d.path(),fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(Worker::new(Path::new("/bin/true"),d.path(),Accelerator::Kvm),Err(Error::UnsafePath)));
    }
    /// Real TCG fixture: bare boot sector writes a serial marker then halts.
    /// Fixture tests actual VM execution and host-side timeout, not security isolation.
    #[test]#[ignore]fn real_qemu_boot_and_timeout(){
        let d=private_tmp();let disk=d.path().join("fixture.img");
        let mut bytes=vec![0u8;16*1024*1024];
        // Initialize COM1, write "ATTO", then halt forever.
        let code=[0xfa,0xba,0xfb,0x03,0xb0,0x80,0xee,0xba,0xf8,0x03,0xb0,0x01,0xee,
          0xba,0xf9,0x03,0x30,0xc0,0xee,0xba,0xfb,0x03,0xb0,0x03,0xee,0xba,0xf8,0x03,
          0xb0,0x41,0xee,0xb0,0x54,0xee,0xb0,0x54,0xee,0xb0,0x4f,0xee,0xfa,0xf4,0xeb,0xfd];
        bytes[..code.len()].copy_from_slice(&code);bytes[510]=0x55;bytes[511]=0xaa;fs::write(&disk,&bytes).unwrap();
        let w=Worker::new(Path::new("/usr/bin/qemu-system-x86_64"),d.path(),Accelerator::TcgFixture).unwrap();
        let observation=w.run(&disk,Duration::from_secs(8)).unwrap();
        assert_eq!(observation,Observation::TimedOut,"fixture QEMU stderr: {}",fs::read_to_string(d.path().join("hypervisor.log")).unwrap_or_default());
        let log=fs::read(d.path().join("serial.log")).unwrap();assert!(log.windows(4).any(|b|b==b"ATTO"),"no guest serial marker");
        assert_eq!(fs::read(&disk).unwrap(),bytes);
        assert!(w.run(&disk,Duration::from_secs(1)).is_err(),"attempt log must not be reused");
    }
}
