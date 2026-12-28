//! Exercise the real standby service and count traffic on the replacement tunnel.
mod lab;
use lab::*;
use std::fs;
use std::io::{self, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

fn cli(c: &Cluster, args: &[&str]) -> Output {
    Command::new(BIN)
        .current_dir(c.root.path())
        .arg("standby")
        .args(args)
        .output()
        .unwrap()
}

fn ok(c: &Cluster, args: &[&str]) -> String {
    let out = cli(c, args);
    assert!(out.status.success(), "{args:?} {out:?}\n{}", c.logs());
    String::from_utf8(out.stdout).unwrap().trim().into()
}

fn prepare(c: &Cluster, name: &str, preload: bool) -> String {
    let mut args = vec![
        "prepare",
        name,
        "lab",
        "a/peer.sock",
        "b/peer.sock",
        "c/witness.sock",
    ];
    if preload {
        args.push("4M");
    }
    ok(c, &args)
}

fn monitor(c: &Cluster) -> String {
    ok(c, &["status", "c/witness.sock", "lab"])
}

fn wait(c: &Cluster, text: &str) -> String {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let status = monitor(c);
        if status.contains(text) {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "missing {text}: {status} {:?}\n{}",
            fs::read_to_string(c.path("d/service.log")),
            c.logs()
        );
        thread::sleep(Duration::from_millis(100));
    }
}

fn run(c: &Cluster) -> Server {
    let service = Server(
        Command::new(BIN)
            .current_dir(c.root.path())
            .args(["standby", "run", "d"])
            .env("PULSARFS_FAILPOINT", c.path("d.fail"))
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + PATIENCE;
    while UnixStream::connect(c.path("d/peer.sock")).is_err() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(50));
    }
    service
}

#[test]
fn reservations_are_idempotent_and_never_part_of_quorum() {
    let mut c = Cluster::new();
    let primary = c.writable();
    let term = c.term(primary);
    c.ok(primary, &["create", "f"]);
    thread::scope(|scope| {
        let writes = scope.spawn(|| {
            for _ in 0..20 {
                c.ok(primary, &["append", "f", "x"]);
            }
        });
        let disk = prepare(&c, "d", true);
        assert_eq!(prepare(&c, "d", true), disk);
        let other = prepare(&c, "e", false);
        assert_ne!(other, disk);
        assert_eq!(monitor(&c).lines().count(), 2);
        assert!(!c.path("d/api.sock").exists());
        assert!(!c.path("d/mandate").exists());
        ok(&c, &["stop", "d"]);
        writes.join().unwrap();
        for id in [&disk, &other] {
            ok(&c, &["remove", "c/witness.sock", "lab", id]);
        }
        assert_eq!(monitor(&c), "");
        assert!(!cli(&c, &["check", "d"]).status.success());
    });
    c.ok(primary, &["sync"]);
    assert_eq!(c.journal("a"), c.journal("b"));
    assert_eq!(c.term(primary), term);
    c.stop("c");
    c.ok(primary, &["append", "f", "y"]);
    assert_eq!(c.ok(primary, &["cat", "f"]), format!("{}y", "x".repeat(20)));
}

struct Counter(UnixStream, Arc<AtomicU64>);
impl Write for Counter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        // Model a 4 MiB/s link for bulk traffic, leaving tiny control frames alone.
        if data.len() >= 1024 {
            thread::sleep(Duration::from_secs_f64(data.len() as f64 / 4194304.0));
        }
        let n = self.0.write(data)?;
        self.1.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn route(c: &Cluster, survivor: &'static str) -> Arc<AtomicU64> {
    let path = c.path(&format!("{survivor}-{}", other(survivor)));
    fs::remove_file(&path).unwrap();
    let listener = UnixListener::bind(&path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let total = Arc::new(AtomicU64::default());
    let bytes = total.clone();
    let target = c.path("d/peer.sock");
    thread::spawn(move || {
        while path.exists() {
            if let Ok((mut from, _)) = listener.accept() {
                let Ok(to) = UnixStream::connect(&target) else {
                    continue;
                };
                let (mut output, mut input) = (from.try_clone().unwrap(), to.try_clone().unwrap());
                let mut counter = Counter(to, bytes.clone());
                thread::spawn(move || {
                    let _ = io::copy(&mut input, &mut output);
                    let _ = output.shutdown(Shutdown::Write);
                });
                thread::spawn(move || {
                    let _ = io::copy(&mut from, &mut counter);
                    let _ = counter.0.shutdown(Shutdown::Write);
                });
            } else {
                thread::sleep(Duration::from_millis(2));
            }
        }
    });
    total
}

fn image(c: &Cluster) -> PathBuf {
    fs::read_dir(c.path("d"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|s| s == "image"))
        .unwrap()
}

const LARGE: usize = 8 * 1024 * 1024;

fn replacement(survivor: &'static str, preload: bool, stale: bool) -> u64 {
    // Keep only one large pair in the lab at once on a 64 MiB tmpfs.
    static LARGE_LAB: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _lab = LARGE_LAB.lock().unwrap_or_else(|e| e.into_inner());
    let mut c = Cluster::new();
    let primary = c.writable();
    let lost = other(survivor);
    let mut data = vec![0; LARGE];
    blake3::Hasher::new().finalize_xof().fill(&mut data);
    c.ok(primary, &["create", "f"]);
    let mut child = Command::new(BIN)
        .current_dir(c.root.path())
        .args(["append", &format!("{primary}/api.sock"), "f"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&data).unwrap();
    assert!(child.wait().unwrap().success());
    c.ok(primary, &["compact"]);
    let started = Instant::now();
    let disk = prepare(&c, "d", preload);
    if preload {
        let status = wait(&c, "preparation=ready");
        assert!(started.elapsed() >= Duration::from_secs(2));
        assert!(status.contains("lag=0 ") && !status.contains("verified_at=0 "));
        let first = image(&c);
        c.ok(primary, &["append", "f", "refresh"]);
        data.extend_from_slice(b"refresh");
        let deadline = Instant::now() + PATIENCE;
        while first.exists() {
            assert!(Instant::now() < deadline, "{}", monitor(&c));
            thread::sleep(Duration::from_millis(100));
        }
        let status = wait(&c, "preparation=ready");
        assert!(field(&status, "received_bytes").parse::<u64>().unwrap() < LARGE as u64 + 65536);
    }
    ok(&c, &["stop", "d"]);
    data[501..505].copy_from_slice(b"edit");
    c.ok(primary, &["write", "f", "501", "edit"]);
    if stale {
        c.ok(primary, &["compact", "--keep-digests", "1"]);
    }
    c.proven_after_compaction();
    c.stop(lost);
    c.wait(survivor, "role=primary");
    c.wait(survivor, "copies=1");
    let count = route(&c, survivor);
    c.refused(survivor, &["replace", lost, &disk]);
    let _service = run(&c);
    let started = Instant::now();
    let message = c.ok(survivor, &["replace", lost, &disk]);
    assert!(
        message.contains(if !preload || stale {
            "full rebuild"
        } else {
            "incremental"
        }),
        "{message}"
    );
    c.wait(survivor, "copies=2");
    let bytes = count.load(Ordering::Relaxed);
    eprintln!(
        "lost={lost} preload={preload} stale={stale} bytes={bytes} elapsed={:?}",
        started.elapsed()
    );
    assert_eq!(c.disk("d"), disk);
    let suffix = c.journal("d/member");
    assert!(c.journal(survivor).ends_with(&suffix));
    c.stop(survivor);
    c.wait("d", "role=primary");
    let out = c.run("d", &["cat", "f"]);
    assert!(out.status.success() && out.stdout == data);
    bytes
}

#[test]
fn only_missing_records_cross_the_replacement_link() {
    let cold = replacement("a", false, false);
    let warm = replacement("b", true, false);
    assert!(
        cold >= LARGE as u64 && warm < 65536,
        "cold {cold} warm {warm}"
    );
}

#[test]
fn a_compaction_gap_rebuilds_on_fresh_storage() {
    assert!(replacement("a", true, true) >= LARGE as u64);
}

#[test]
fn corrupted_or_foreign_content_never_changes_membership() {
    let mut c = Cluster::new();
    let primary = c.writable();
    let lost = other(primary);
    c.ok(primary, &["create", "f"]);
    c.ok(primary, &["append", "f", "before"]);
    c.ok(primary, &["compact"]);
    let old = c.format(primary);
    c.ok(primary, &["append", "f", "after"]);
    let disk = prepare(&c, "d", true);
    wait(&c, "preparation=ready");
    ok(&c, &["stop", "d"]);
    let checkpoint = image(&c);
    let mut damaged = fs::read(&checkpoint).unwrap();
    *damaged.last_mut().unwrap() ^= 1;
    c.proven_after_compaction();
    c.stop(lost);
    c.wait(primary, "copies=1");
    let _count = route(&c, primary);
    let before = fs::read(c.path("c/mandate")).unwrap();
    for invalid in [damaged, old] {
        fs::write(&checkpoint, &invalid).unwrap();
        let _d = run(&c);
        assert!(!cli(&c, &["check", "d"]).status.success());
        c.refused(primary, &["replace", lost, &disk]);
        assert_eq!(fs::read(c.path("c/mandate")).unwrap(), before);
        assert!(!c.path("d/member").exists());
        assert_eq!(fs::read(&checkpoint).unwrap(), invalid);
    }
    assert_eq!(c.ok(primary, &["cat", "f"]), "beforeafter");
}

#[cfg(debug_assertions)]
#[test]
fn a_reserved_disk_cannot_vote_or_serve_before_final_admission() {
    let mut c = Cluster::new();
    let primary = c.writable();
    let lost = other(primary);
    c.ok(primary, &["create", "f"]);
    let disk = prepare(&c, "d", true);
    wait(&c, "preparation=ready");
    ok(&c, &["stop", "d"]);
    c.proven(primary);
    c.stop(lost);
    c.wait(primary, "copies=1");
    let _count = route(&c, primary);
    c.arm("d", "pause verified");
    let _d = run(&c);
    c.replace(primary, lost, &disk);
    let deadline = Instant::now() + PATIENCE;
    while fs::read_to_string(c.path("d.fail")).unwrap() != "paused" {
        assert!(Instant::now() < deadline, "{}", c.logs());
        thread::sleep(Duration::from_millis(25));
    }
    assert!(c.status("d").contains("role=rebuilding"));
    assert!(c.status(primary).contains("copies=1"));
    c.refused("d", &["cat", "f"]);
    c.stop("c");
    c.wait(primary, "access=none");
    assert!(c.status("d").contains("access=none"));
    fs::remove_file(c.path("d.fail")).unwrap();
    c.start("c");
    c.wait(primary, "copies=2");
}
