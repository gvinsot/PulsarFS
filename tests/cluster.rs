//! End-to-end tests use separate, abruptly stopped processes and real volumes.
//! No /dev/fuse, privilege or network access required.
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::sync::Barrier;
use std::thread;
use tempfile::tempdir;

const BIN: &str = env!("CARGO_BIN_EXE_pulsarfs");

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start(root: &Path, args: &[&str]) -> Server {
    let child = Command::new(BIN)
        .current_dir(root)
        .args(args)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut server = Server(child);
    let mut line = String::new();
    BufReader::new(server.0.stderr.as_mut().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert!(line.starts_with(args[0]), "startup failed: {line}");
    server
}

fn replica(root: &Path) -> Server {
    start(root, &["replica", "b", "lab"])
}

fn primary(root: &Path) -> Server {
    start(root, &["primary", "a", "lab", "b/replica.sock"])
}

fn run(root: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .current_dir(root)
        .arg(args[0])
        .arg("a/api.sock")
        .args(&args[1..])
        .output()
        .unwrap()
}

fn ok(root: &Path, args: &[&str]) -> Vec<u8> {
    let out = run(root, args);
    assert!(
        out.status.success(),
        "{args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn logs(root: &Path, name: &str) -> Vec<Vec<u8>> {
    let mut paths: Vec<_> = fs::read_dir(root.join(name))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "log"))
        .collect();
    paths.sort();
    paths.iter().map(|p| fs::read(p).unwrap()).collect()
}

#[test]
fn exclusive_create_has_one_winner_and_concurrent_appends_are_preserved() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let _b = replica(root);
    let _a = primary(root);
    let barrier = Barrier::new(12);
    thread::scope(|s| {
        let workers: Vec<_> = (0..12)
            .map(|_| {
                s.spawn(|| {
                    barrier.wait();
                    run(root, &["create", "lock"])
                })
            })
            .collect();
        let mut winners = 0;
        for handle in workers {
            let out = handle.join().unwrap();
            if out.status.success() {
                winners += 1;
            } else {
                assert!(String::from_utf8_lossy(&out.stderr).contains("AlreadyExists"));
            }
        }
        assert_eq!(winners, 1);
    });
    let letters = b"abcdefghijkl";
    thread::scope(|s| {
        for letter in letters {
            s.spawn(move || ok(root, &["append", "lock", &char::from(*letter).to_string()]));
        }
    });
    let mut bytes = ok(root, &["cat", "/lock"]);
    bytes.sort();
    assert_eq!(bytes, letters);
    assert_eq!(logs(root, "a").len(), 13);
    assert_eq!(logs(root, "a"), logs(root, "b"));
}

#[test]
fn partition_refuses_io_then_restart_replays_and_catches_up_a_prefix() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let b = replica(root);
    let a = primary(root);
    ok(root, &["mkdir", "docs"]);
    ok(root, &["create", "/docs/note"]);
    ok(root, &["write", "/docs/note", "1", "data"]);
    ok(root, &["mv", "docs/note", "/result"]);
    ok(root, &["rmdir", "docs"]);
    ok(root, &["sync"]);
    let before = logs(root, "a");
    assert_eq!(before, logs(root, "b"));
    drop(b);
    for args in [&["create", "missing"][..], &["cat", "result"], &["sync"]] {
        assert!(!run(root, args).status.success());
    }
    assert_eq!(before, logs(root, "a"));
    drop(a);
    // Simulate restoring B from a backup at sequence 2.
    for seq in 3..=5 {
        fs::remove_file(root.join(format!("b/{seq:016x}.log"))).unwrap();
    }
    let _a = primary(root);
    let _b = replica(root);
    assert_eq!(ok(root, &["ls", "/"]), b"result\n");
    assert_eq!(ok(root, &["cat", "/result"]), b"\0data");
    assert_eq!(before, logs(root, "b"));
    ok(root, &["rm", "result"]);
    assert_eq!(logs(root, "a"), logs(root, "b"));
}

#[test]
fn sparse_ranges_survive_restart_and_replica_catch_up() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let b = replica(root);
    let a = primary(root);
    ok(root, &["create", "f"]);
    ok(root, &["truncate", "f", "12288"]);
    assert_eq!(ok(root, &["stat", "f"]), b"size=12288 blocks=0\n");
    ok(root, &["write", "f", "4095", "ab"]);
    ok(root, &["write", "f", "8192", "cd"]);
    assert_eq!(ok(root, &["stat", "f"]), b"size=12288 blocks=24\n");
    assert!(!run(root, &["punch", "f", "0", "0"]).status.success());
    ok(root, &["punch", "f", "4096", "4096"]);
    let expected = logs(root, "a");
    assert_eq!(expected.len(), 5);
    assert_eq!(expected, logs(root, "b"));
    drop(a);
    drop(b);

    // Restore the replica to the state just before deallocation.
    fs::remove_file(root.join("b/0000000000000005.log")).unwrap();
    let _b = replica(root);
    let _a = primary(root);
    assert_eq!(ok(root, &["stat", "f"]), b"size=12288 blocks=16\n");
    assert_eq!(ok(root, &["seek", "f", "1", "hole"]), b"4096\n");
    assert_eq!(ok(root, &["seek", "f", "4096", "data"]), b"8192\n");
    let mut bytes = vec![0; 12288];
    bytes[4095] = b'a';
    bytes[8192..8194].copy_from_slice(b"cd");
    assert_eq!(ok(root, &["cat", "f"]), bytes);
    assert_eq!(expected, logs(root, "a"));
    assert_eq!(expected, logs(root, "b"));
}

#[test]
fn compact_both_journals_restart_and_restore_an_older_replica() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let b = replica(root);
    let a = primary(root);
    ok(root, &["compact"]); // An empty journal needs no checkpoint.
    ok(root, &["create", "f"]);
    let old_marker = fs::read(root.join("b/format")).unwrap();
    let first = logs(root, "b").remove(0);
    let block = "x".repeat(4096);
    for _ in 0..4 {
        ok(root, &["write", "f", "4096", &block]);
    }
    let before: usize = logs(root, "a").iter().map(Vec::len).sum();
    ok(root, &["compact"]);
    ok(root, &["compact"]); // A retry must not advance the journal.
    for name in ["a", "b"] {
        assert!(logs(root, name).is_empty());
        assert!(fs::read(root.join(name).join("format")).unwrap().len() < before);
    }
    ok(root, &["append", "f", "!"]);
    assert!(root.join("a/0000000000000006.log").exists());
    drop(a);
    drop(b);

    // Restore B from a backup that predates the first compaction.
    fs::remove_file(root.join("b/0000000000000006.log")).unwrap();
    fs::write(root.join("b/format"), old_marker).unwrap();
    fs::write(root.join("b/0000000000000001.log"), first).unwrap();
    let a = primary(root);
    assert!(!run(root, &["compact"]).status.success());
    assert_eq!(logs(root, "a").len(), 1);
    let b = replica(root);
    ok(root, &["sync"]);
    assert_eq!(logs(root, "a"), logs(root, "b"));
    ok(root, &["compact"]);
    drop(a);
    drop(b);

    let _b = replica(root);
    let _a = primary(root);
    assert_eq!(ok(root, &["seek", "f", "0", "data"]), b"4096\n");
    let mut expected = vec![0; 4096];
    expected.extend_from_slice(block.as_bytes());
    expected.push(b'!');
    assert_eq!(ok(root, &["cat", "f"]), expected);
    assert!(logs(root, "a").is_empty());
    assert!(logs(root, "b").is_empty());
}

#[test]
fn hard_links_survive_replay_checkpoint_transfer_and_replacement() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let b = replica(root);
    let a = primary(root);
    let old_marker = fs::read(root.join("b/format")).unwrap();
    ok(root, &["mkdir", "d"]);
    ok(root, &["create", "f"]);
    ok(root, &["ln", "f", "d/alias"]);
    assert!(!run(root, &["ln", "f", "d/alias"]).status.success());
    assert!(!run(root, &["ln", "d", "other"]).status.success());
    assert_eq!(logs(root, "a").len(), 3);
    assert_eq!(logs(root, "a"), logs(root, "b"));
    drop(a);
    drop(b);

    let b = replica(root);
    let a = primary(root);
    let ino = ok(root, &["stat", "f", "ino"]);
    assert_eq!(ok(root, &["stat", "d/alias", "ino"]), ino);
    assert_eq!(ok(root, &["stat", "f", "links"]), b"2\n");
    ok(root, &["append", "d/alias", "shared"]);
    assert_eq!(ok(root, &["cat", "f"]), b"shared");
    ok(root, &["compact"]);
    drop(a);
    drop(b);

    // B must install the checkpoint containing both names before it can
    // replay a rename that replaces one of them with an unrelated inode.
    fs::write(root.join("b/format"), old_marker).unwrap();
    let b = replica(root);
    let a = primary(root);
    ok(root, &["create", "other"]);
    ok(root, &["mv", "other", "d/alias"]);
    assert_eq!(ok(root, &["stat", "f", "links"]), b"1\n");
    assert_eq!(ok(root, &["stat", "f", "ino"]), ino);
    assert_ne!(ok(root, &["stat", "d/alias", "ino"]), ino);
    ok(root, &["rm", "d/alias"]);
    ok(root, &["rmdir", "d"]);
    ok(root, &["compact"]);
    drop(a);
    drop(b);

    let _b = replica(root);
    let _a = primary(root);
    assert_eq!(ok(root, &["cat", "f"]), b"shared");
    assert_eq!(ok(root, &["ls", "/"]), b"f\n");
}

#[test]
fn symbolic_links_survive_replay_and_checkpoint_transfer() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let b = replica(root);
    let a = primary(root);
    let old_marker = fs::read(root.join("b/format")).unwrap();
    ok(root, &["mkdir", "docs"]);
    ok(root, &["symlink", "/docs", "dir"]);
    ok(root, &["symlink", "../note", "dir/current"]);
    assert_eq!(ok(root, &["readlink", "docs/current"]), b"../note\n");
    assert_eq!(ok(root, &["stat", "dir/current"]), b"size=7 blocks=0\n");
    assert!(!run(root, &["cat", "dir/current"]).status.success());
    assert!(
        !run(root, &["symlink", "other", "dir/current"])
            .status
            .success()
    );
    assert_eq!(logs(root, "a").len(), 3);
    assert_eq!(logs(root, "a"), logs(root, "b"));
    drop(a);
    drop(b);

    let b = replica(root);
    let a = primary(root);
    ok(root, &["create", "note"]);
    ok(root, &["append", "dir/current", "shared"]);
    assert_eq!(ok(root, &["cat", "note"]), b"shared");
    ok(root, &["ln", "dir/current", "docs/alias"]);
    assert_eq!(ok(root, &["stat", "docs/current", "links"]), b"2\n");
    assert_eq!(ok(root, &["stat", "note", "links"]), b"1\n");
    ok(root, &["compact"]);
    ok(root, &["mv", "docs/current", "dir/last"]);
    drop(a);
    drop(b);

    // Restore B from before the links existed. It needs both the checkpoint
    // and the subsequent rename to apply the next unlink.
    fs::write(root.join("b/format"), old_marker).unwrap();
    fs::remove_file(root.join("b/0000000000000007.log")).unwrap();
    let b = replica(root);
    let a = primary(root);
    assert_eq!(ok(root, &["readlink", "dir/last"]), b"../note\n");
    assert_eq!(ok(root, &["cat", "docs/alias"]), b"shared");
    assert_eq!(logs(root, "a"), logs(root, "b"));
    ok(root, &["rm", "dir/last"]);
    ok(root, &["rm", "dir"]);
    drop(a);
    drop(b);

    let _b = replica(root);
    let _a = primary(root);
    assert_eq!(ok(root, &["ls", "/"]), b"docs\nnote\n");
    assert_eq!(ok(root, &["readlink", "docs/alias"]), b"../note\n");
    assert_eq!(ok(root, &["cat", "note"]), b"shared");
}

#[test]
fn wrong_pair_never_gets_a_copy_and_duplicate_process_cannot_take_over() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let _b = start(root, &["replica", "b", "other"]);
    let _a = primary(root);
    assert!(!run(root, &["create", "secret"]).status.success());
    let duplicate = Command::new(BIN)
        .current_dir(root)
        .args(["primary", "a", "lab", "b/replica.sock"])
        .output()
        .unwrap();
    assert!(!duplicate.status.success());
    assert!(logs(root, "a").is_empty());
    assert!(logs(root, "b").is_empty());
}
