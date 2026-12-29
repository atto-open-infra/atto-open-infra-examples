use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};
struct Process {
    child: Child,
    reader: BufReader<ChildStdout>,
    input: Option<ChildStdin>,
}
impl Process {
    fn spawn(args: &[&str]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_atto-open-infra-examples"))
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let reader = BufReader::new(child.stdout.take().unwrap());
        let input = child.stdin.take();
        Self {
            child,
            reader,
            input,
        }
    }
    fn line(&mut self) -> String {
        let mut l = String::new();
        assert!(self.reader.read_line(&mut l).unwrap() > 0, "process exited");
        l.trim().into()
    }
    fn cmd(&mut self, line: &str) -> String {
        let stdin = self.input.as_mut().unwrap();
        writeln!(stdin, "{line}").unwrap();
        stdin.flush().unwrap();
        self.line()
    }
    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        self.stop()
    }
}
#[test]
fn three_process_handoff_crash_and_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("authority.db");
    let db = db.to_str().unwrap();
    let mut server = Process::spawn(&["server", db, "127.0.0.1:0"]);
    let addr = server.line();
    let mut one = Process::spawn(&["worker", &addr, "n1"]);
    let mut two = Process::spawn(&["worker", &addr, "n2"]);
    let mut three = Process::spawn(&["worker", &addr, "n3"]);
    assert_eq!(one.cmd("create 0"), "OK n1 1 0 Active 0");
    assert_eq!(one.cmd("commit 41"), "OK n1 1 1 Active 41");
    assert_eq!(two.cmd("take n1 1 1"), "OK n2 2 1 Active 41");
    assert!(one.cmd("commit wrong").starts_with("ERR Stale"));
    assert_eq!(two.cmd("commit 42"), "OK n2 2 2 Active 42");
    two.stop();
    server.stop();
    // Real process termination, then reopen the persisted SQLite authority.
    let mut restarted = Process::spawn(&["server", db, &addr]);
    assert_eq!(restarted.line(), addr);
    assert_eq!(three.cmd("read"), "OK n2 2 2 Active 42");
    assert_eq!(three.cmd("take n2 2 2"), "OK n3 3 2 Active 42");
    assert!(one.cmd("commit stale").starts_with("ERR Stale"));
    assert_eq!(three.cmd("sleep"), "OK n3 3 2 Hibernated 42");
    assert!(three.cmd("commit wrong").starts_with("ERR WrongPhase"));
    assert_eq!(one.cmd("wake"), "OK n1 4 2 Active 42");
    assert!(three.cmd("commit stale").starts_with("ERR Stale"));
    assert_eq!(one.cmd("commit 43"), "OK n1 4 3 Active 43");
}
