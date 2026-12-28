//! Two copies and a witness as separate processes. The tests stop them at
//! exact steps, and check what the elected copy shows and accepts.
#![allow(dead_code)]
use std::fs::{self, File};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::{TempDir, tempdir, tempdir_in};

pub const BIN: &str = env!("CARGO_BIN_EXE_pulsarfs");
pub const PATIENCE: Duration = Duration::from_secs(40);

pub struct Server(pub Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub struct Cluster {
    pub root: TempDir,
    pub a: Option<Server>,
    pub b: Option<Server>,
    pub witness: Option<Server>,
}

/// A promotion synchronizes a few small files. On a busy disk each one can take
/// many seconds, which hides the delay of the protocol. Processes that stop do
/// not lose data in memory. Set `TMPDIR` to use a disk.
pub fn directory() -> TempDir {
    let memory = Path::new("/dev/shm");
    if std::env::var_os("TMPDIR").is_none() && memory.is_dir() {
        return tempdir_in(memory).unwrap();
    }
    tempdir().unwrap()
}

pub fn other(name: &'static str) -> &'static str {
    if name == "a" { "b" } else { "a" }
}

impl Cluster {
    /// Start everything and wait until changes are possible.
    pub fn new() -> Self {
        Self::at(directory())
    }

    pub fn at(root: TempDir) -> Self {
        let mut cluster = Self {
            root,
            a: None,
            b: None,
            witness: None,
        };
        cluster.start("c");
        cluster.start("a");
        cluster.start("b");
        cluster.writable();
        cluster
    }

    /// The same, but with the given copy as primary.
    pub fn led_by(name: &'static str) -> Self {
        let mut cluster = Self::new();
        let first = cluster.writable();
        if first != name {
            cluster.stop(first);
            cluster.wait(name, "role=primary");
            cluster.start(first);
            assert_eq!(cluster.writable(), name);
        }
        cluster
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    pub fn slot(&mut self, name: &str) -> &mut Option<Server> {
        match name {
            "a" => &mut self.a,
            "b" => &mut self.b,
            _ => &mut self.witness,
        }
    }

    pub fn start(&mut self, name: &str) {
        let args = match name {
            "c" => ["witness", "c", "lab"].map(String::from).to_vec(),
            _ => {
                let peer = if name == "a" { "b" } else { "a" };
                self.connect(name, peer);
                let links = [format!("{name}-{peer}"), format!("{name}-c")];
                ["node", name, "lab", name, &links[0], &links[1]]
                    .map(String::from)
                    .to_vec()
            }
        };
        let log = File::options()
            .create(true)
            .append(true)
            .open(self.path(&format!("{name}.err")))
            .unwrap();
        let child = Command::new(BIN)
            .current_dir(self.root.path())
            .args(args)
            .env("PULSARFS_FAILPOINT", self.path(&format!("{name}.fail")))
            .stderr(log)
            .spawn()
            .unwrap();
        *self.slot(name) = Some(Server(child));
    }

    /// Each copy reaches the others through links, like through tunnels.
    pub fn connect(&self, name: &str, peer: &str) {
        for (link, target) in [
            (format!("{name}-{peer}"), format!("{peer}/peer.sock")),
            (format!("{name}-c"), "c/witness.sock".into()),
        ] {
            if !self.path(&link).is_symlink() {
                symlink(target, self.path(&link)).unwrap();
            }
        }
    }

    /// Cut all connections of a copy, which keeps running.
    pub fn isolate(&self, name: &'static str) {
        for link in [
            format!("{name}-c"),
            format!("{name}-{}", other(name)),
            format!("{}-{name}", other(name)),
        ] {
            fs::remove_file(self.path(&link)).unwrap();
        }
    }

    /// Like a power failure of the process: SIGKILL.
    pub fn stop(&mut self, name: &str) {
        self.slot(name).take().expect("not running");
    }

    pub fn signal(&mut self, name: &str, signal: &str) {
        let pid = self.slot(name).as_ref().unwrap().0.id().to_string();
        let status = Command::new("kill").args([signal, &pid]).status();
        assert!(status.unwrap().success());
    }

    pub fn arm(&self, name: &str, step: &str) {
        fs::write(self.path(&format!("{name}.fail")), step).unwrap();
    }

    /// Wait for the process to reach the armed step, then disarm it.
    pub fn crashed(&mut self, name: &str) {
        let deadline = Instant::now() + PATIENCE;
        let mut server = self.slot(name).take().unwrap();
        let status = loop {
            if let Some(status) = server.0.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "{name} did not reach the step");
            thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(status.code(), Some(99), "{}", self.logs());
        fs::remove_file(self.path(&format!("{name}.fail"))).unwrap();
    }

    pub fn run(&self, name: &str, args: &[&str]) -> Output {
        Command::new(BIN)
            .current_dir(self.root.path())
            .arg(args[0])
            .arg(format!("{name}/api.sock"))
            .args(&args[1..])
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    pub fn ok(&self, name: &str, args: &[&str]) -> String {
        let out = self.run(name, args);
        assert!(
            out.status.success(),
            "{name} {args:?}: {}\n{}",
            String::from_utf8_lossy(&out.stderr),
            self.logs()
        );
        String::from_utf8(out.stdout).unwrap()
    }

    pub fn refused(&self, name: &str, args: &[&str]) {
        let out = self.run(name, args);
        assert!(!out.status.success(), "{name} {args:?} succeeded");
    }

    /// Empty if the node is not running.
    pub fn status(&self, name: &str) -> String {
        String::from_utf8(self.run(name, &["status"]).stdout).unwrap()
    }

    pub fn wait(&self, name: &str, text: &str) -> String {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let status = self.status(name);
            if status.contains(text) {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "no {text:?} on {name}: {status}\n{}",
                self.logs()
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    pub fn primaries(&self) -> Vec<&'static str> {
        let statuses = ["a", "b"].map(|name| (name, self.status(name)));
        let primary = |status: &str| status.contains("role=primary");
        let found = statuses.iter().filter(|(_, status)| primary(status));
        found.map(|(name, _)| *name).collect()
    }

    /// Wait until exactly one copy accepts changes, and return it.
    pub fn writable(&self) -> &'static str {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let primaries = self.primaries();
            assert!(primaries.len() < 2, "two primaries\n{}", self.logs());
            if let [name] = primaries[..]
                && self.status(name).contains("access=write")
            {
                return name;
            }
            assert!(Instant::now() < deadline, "not writable\n{}", self.logs());
            thread::sleep(Duration::from_millis(50));
        }
    }

    pub fn logs(&self) -> String {
        ["a", "b", "c"]
            .map(|name| {
                let log = fs::read_to_string(self.path(&format!("{name}.err")));
                format!("--- {name}: {}\n{}", self.status(name), log.unwrap())
            })
            .concat()
    }

    pub fn journal(&self, name: &str) -> Vec<(PathBuf, Vec<u8>)> {
        let mut files: Vec<_> = fs::read_dir(self.path(name))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "log"))
            .map(|path| {
                let bytes = fs::read(&path).unwrap();
                (path.file_name().unwrap().into(), bytes)
            })
            .collect();
        files.sort();
        files
    }

    pub fn format(&self, name: &str) -> Vec<u8> {
        fs::read(self.path(name).join("format")).unwrap()
    }

    /// Wait until the external proof covers the last change.
    pub fn proven(&self, name: &str) {
        self.wait(name, "access=write");
        let seq = self.journal(name).len() as u64;
        let deadline = Instant::now() + PATIENCE;
        // Checksum, then the sequence number as a single byte.
        while fs::read(self.path("c/proof"))
            .ok()
            .map(|b| u64::from(b[32]))
            != Some(seq)
        {
            assert!(Instant::now() < deadline, "no proof\n{}", self.logs());
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Reports take at most one second plus the time to store them.
    pub fn proven_after_compaction(&self) {
        thread::sleep(Duration::from_secs(3));
    }

    pub fn term(&self, name: &str) -> u64 {
        field(&self.status(name), "term").parse().unwrap()
    }

    pub fn disk(&self, name: &str) -> String {
        field(&self.status(name), "disk").into()
    }

    /// Accept the new disk that this copy reports.
    pub fn authorize(&self, primary: &str, name: &str) {
        self.wait(primary, "role=primary");
        self.wait(name, "disk=");
        self.replace(primary, name, &self.disk(name));
    }

    /// A slow disk can end the mandate before the answer. Like an operator,
    /// repeat the command: it completes whatever is missing.
    pub fn replace(&self, primary: &str, name: &str, disk: &str) {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let out = self.run(primary, &["replace", name, disk]);
            if out.status.success() {
                return;
            }
            let error = String::from_utf8_lossy(&out.stderr);
            assert!(
                error.contains("repeat the same command") && Instant::now() < deadline,
                "{error}\n{}",
                self.logs()
            );
            thread::sleep(Duration::from_millis(500));
        }
    }
}

pub fn last(dir: &Path) -> PathBuf {
    let logs = fs::read_dir(dir).unwrap().map(|e| e.unwrap().path());
    logs.filter(|p| p.extension().is_some_and(|ext| ext == "log"))
        .max()
        .unwrap()
}

pub fn field<'a>(status: &'a str, name: &str) -> &'a str {
    let start = status.find(&format!(" {name}=")).unwrap() + name.len() + 2;
    status[start..].split(' ').next().unwrap()
}
