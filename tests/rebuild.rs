//! Replace the disk of either copy, from the copy that remains.
mod lab;

use lab::*;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::tempdir;

const MIB: usize = 1024 * 1024;

fn pulsarfs(c: &Cluster, args: &[&str]) -> Output {
    Command::new(BIN)
        .current_dir(c.root.path())
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn success(c: &Cluster, args: &[&str]) -> String {
    let out = pulsarfs(c, args);
    assert!(out.status.success(), "{args:?}: {out:?}\n{}", c.logs());
    String::from_utf8(out.stdout).unwrap().trim().into()
}

fn failure(c: &Cluster, args: &[&str]) -> String {
    let out = pulsarfs(c, args);
    assert!(!out.status.success(), "{args:?} succeeded\n{}", c.logs());
    String::from_utf8(out.stderr).unwrap()
}

fn feed(c: &Cluster, name: &str, file: &str, data: &[u8]) {
    let mut child = Command::new(BIN)
        .current_dir(c.root.path())
        .args(["append", &format!("{name}/api.sock"), file])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(data).unwrap();
    assert!(child.wait().unwrap().success(), "{}", c.logs());
}

/// Bytes that are different in each block.
fn noise(len: usize, seed: u8) -> Vec<u8> {
    let mut bytes = vec![0; len];
    blake3::Hasher::new()
        .update(&[seed])
        .finalize_xof()
        .fill(&mut bytes);
    bytes
}

fn raw(c: &Cluster, name: &str, body: &[u8]) -> Vec<u8> {
    let mut stream = UnixStream::connect(c.path(name).join("api.sock")).unwrap();
    stream.write_all(b"PF14").unwrap();
    stream
        .write_all(&(body.len() as u32).to_be_bytes())
        .unwrap();
    stream.write_all(body).unwrap();
    let mut reply = Vec::new();
    stream.read_to_end(&mut reply).unwrap();
    // Magic, length, and the tag of a successful result.
    assert_eq!(reply[8], 0, "{reply:?}");
    reply.split_off(9)
}

/// Hold a lock like a mount does.
fn lock(c: &Cluster, name: &str, ino: u64) {
    // Request::OpenLocks answers with a tag and the session.
    let session = raw(c, name, &[13]);
    let (id, _): (u128, _) = postcard::take_from_bytes(&session[1..]).unwrap();
    let owner = (ino, false, 7u64);
    let lock = (owner, 10u64, 19u64, true, 42u32);
    // Request::Change(Change::SetLock { id, serial, lock, unlock })
    let change = (0u8, 12u8, id, 1u64, lock, false);
    raw(c, name, &postcard::to_stdvec(&change).unwrap());
}

fn locks(c: &Cluster, name: &str) -> String {
    let list = c.ok(name, &["sessions"]);
    list.split(" last_seen").next().unwrap().into()
}

/// Contents, links, permissions, limits, holes and locks.
fn fill(c: &Cluster, name: &str) {
    c.ok(name, &["volume", "v", "8M", "100"]);
    c.ok(name, &["create", "v/file"]);
    c.ok(name, &["append", "v/file", "hello"]);
    c.ok(name, &["ln", "v/file", "v/hard"]);
    c.ok(name, &["symlink", "v/file", "soft"]);
    c.ok(name, &["mkdir", "dir"]);
    c.ok(name, &["chmod", "dir", "1750"]);
    c.ok(name, &["chown", "v/file", "1234:4321"]);
    c.ok(name, &["chmod", "v/file", "640"]);
    c.ok(name, &["create", "sparse"]);
    c.ok(name, &["write", "sparse", "1048576", "end"]);
    let ino = c.ok(name, &["stat", "v/file", "ino"]);
    lock(c, name, ino.trim().parse().unwrap());
}

fn describe(c: &Cluster, name: &str) -> Vec<String> {
    let mut found = vec![locks(c, name)];
    for args in [
        &["ls", "/"][..],
        &["ls", "v"],
        &["cat", "v/hard"],
        &["readlink", "soft"],
        &["stat", "v/file", "ino"],
        &["stat", "v/hard", "ino"],
        &["stat", "v/file", "links"],
        &["stat", "v/file", "owner"],
        &["stat", "v/file", "mode"],
        &["stat", "dir", "mode"],
        &["stat", "sparse"],
        &["seek", "sparse", "0", "data"],
        &["quota"],
        &["quota", "v"],
    ] {
        found.push(c.ok(name, args));
    }
    found
}

/// The checkpoint without its header, which contains the original role.
fn image(c: &Cluster, name: &str) -> Vec<u8> {
    let format = c.format(name);
    let end = format.iter().position(|&b| b == b'\n').unwrap();
    format[end + 1..].to_vec()
}

fn same(c: &Cluster) {
    assert_eq!(c.journal("a"), c.journal("b"));
    assert!(image(c, "a") == image(c, "b"), "different checkpoints");
}

fn wipe(c: &Cluster, name: &str) {
    fs::remove_dir_all(c.path(name)).unwrap();
}

/// Create the new directory, start it and authorize it on the primary.
fn replace(c: &mut Cluster, primary: &str, name: &str) {
    let disk = success(c, &["prepare", name, "lab", name]);
    // Repeating the command does not change the identity.
    assert_eq!(success(c, &["prepare", name, "lab", name]), disk);
    c.start(name);
    c.wait(name, "role=new");
    c.wait(primary, "has a new disk");
    c.replace(primary, name, &disk);
}

/// Wait for two copies, and check that neither side announces them early.
fn rebuilt(c: &Cluster, primary: &str, name: &str) {
    let deadline = Instant::now() + PATIENCE;
    loop {
        // Look at the primary first: the new copy only makes progress.
        let status = c.status(primary);
        let copy = c.status(name);
        if status.contains("copies=2") {
            assert!(!copy.contains("role=new"), "{copy}");
            assert!(!copy.contains("role=rebuilding"), "{copy}");
            return;
        }
        assert!(Instant::now() < deadline, "{status}{}", c.logs());
        thread::sleep(Duration::from_millis(20));
    }
}

/// Lose the disk of a copy, as primary or replica, with a limited history.
fn lose_disk(lost: &'static str, leads: bool) {
    let survivor = other(lost);
    let mut c = Cluster::led_by(if leads { lost } else { survivor });
    let first = if leads { lost } else { survivor };
    fill(&c, first);
    c.ok(first, &["compact", "--keep-digests", "1"]);
    c.ok(first, &["append", "v/file", " world"]);
    c.ok(first, &["degraded", "allow", "1h"]);
    c.proven_after_compaction();
    c.stop(lost);
    wipe(&c, lost);
    c.wait(survivor, "access=write copies=1");
    // Acknowledged on one disk only.
    c.ok(survivor, &["append", "v/file", "!"]);
    let expected = describe(&c, survivor);
    assert!(expected[0].contains("locks=1"), "{expected:?}");

    replace(&mut c, survivor, lost);
    rebuilt(&c, survivor, lost);
    let status = c.status(survivor);
    assert!(status.contains("unreplicated=0"), "{status}");
    assert!(status.contains("transfer=-"), "{status}");
    same(&c);
    // Synchronous again: the permission is not necessary any more.
    c.ok(survivor, &["degraded", "deny"]);
    c.ok(survivor, &["append", "v/file", "?"]);
    c.ok(survivor, &["compact"]);
    same(&c);

    // The new copy has a vote and everything else that it needs.
    c.proven_after_compaction();
    c.stop(survivor);
    c.wait(lost, "role=primary");
    let mut found = describe(&c, lost);
    assert_eq!(found[3], "hello world!?");
    found[3].pop();
    // The quota includes the additional byte.
    assert_eq!(found[..13], expected[..13]);
    c.start(survivor);
    c.wait(lost, "copies=2");
    c.ok(lost, &["append", "v/file", "."]);
    same(&c);
}

#[test]
fn replica_a_is_rebuilt() {
    lose_disk("a", false);
}

#[test]
fn replica_b_is_rebuilt() {
    lose_disk("b", false);
}

#[test]
fn former_primary_a_is_rebuilt() {
    lose_disk("a", true);
}

#[test]
fn former_primary_b_is_rebuilt() {
    lose_disk("b", true);
}

/// A primary with a checkpoint of several frames, and a stopped, empty copy.
fn large() -> (Cluster, &'static str, &'static str, Vec<u8>) {
    let mut c = Cluster::at(tempdir().unwrap());
    let primary = c.writable();
    let lost = other(primary);
    let data = noise(4 * MIB, 1);
    c.ok(primary, &["create", "f"]);
    feed(&c, primary, "f", &data);
    c.ok(primary, &["compact"]);
    c.ok(primary, &["append", "f", "tail"]);
    c.ok(primary, &["degraded", "allow", "1h"]);
    c.stop(lost);
    wipe(&c, lost);
    c.wait(primary, "access=write copies=1");
    (c, primary, lost, [&data[..], b"tail"].concat())
}

fn contents(c: &Cluster, name: &str) -> Vec<u8> {
    let out = c.run(name, &["cat", "f"]);
    assert!(out.status.success(), "{}", c.logs());
    out.stdout
}

/// Take over from the new copy alone, with the vote of the witness.
fn verify_alone(c: &mut Cluster, primary: &str, lost: &str, data: &[u8]) {
    c.ok(primary, &["sync"]);
    same(c);
    c.proven_after_compaction();
    c.stop(primary);
    c.wait(lost, "role=primary");
    assert!(contents(c, lost) == data);
}

#[cfg(debug_assertions)]
#[test]
fn clients_continue_during_a_transfer_that_survives_both_restarts() {
    let (mut c, primary, lost, mut data) = large();
    c.arm(lost, "received");
    replace(&mut c, primary, lost);
    c.crashed(lost);
    let partial = fs::metadata(c.path(lost).join(".transfer")).unwrap().len();
    assert!(partial > MIB as u64);

    // Suspend the copy after the next piece. The clients do not wait for it.
    c.arm(lost, "pause received");
    c.start(lost);
    let paused = |c: &Cluster| {
        let deadline = Instant::now() + PATIENCE;
        let path = c.path(&format!("{lost}.fail"));
        while fs::read_to_string(&path).unwrap() != "paused" {
            assert!(Instant::now() < deadline, "{}", c.logs());
            thread::sleep(Duration::from_millis(20));
        }
    };
    paused(&c);
    assert!(c.logs().contains("the transfer resumes at byte"));
    let begin = Instant::now();
    c.ok(primary, &["append", "f", "during"]);
    data.extend(b"during");
    assert!(contents(&c, primary) == data);
    let delay = begin.elapsed();
    assert!(delay < Duration::from_secs(4), "{delay:?}");
    let status = c.status(primary);
    assert!(status.contains("access=write copies=1"), "{status}");
    assert!(!status.contains("transfer=-"), "{status}");
    let copy = c.status(lost);
    assert!(copy.contains("role=rebuilding"), "{copy}");
    assert!(copy.contains("access=none copies=0"), "{copy}");
    assert!(!copy.contains("transfer=-"), "{copy}");
    // Compaction would remove what the transfer reads.
    c.refused(primary, &["compact"]);

    // The sender fails as well.
    c.stop(primary);
    c.start(primary);
    fs::write(c.path(&format!("{lost}.fail")), "").unwrap();
    rebuilt(&c, primary, lost);
    verify_alone(&mut c, primary, lost, &data);
}

/// Lose the new copy at the later steps, and compare after each restart.
#[cfg(debug_assertions)]
fn interrupt(step: &str) {
    let (mut c, primary, lost, data) = large();
    c.arm(lost, step);
    replace(&mut c, primary, lost);
    c.crashed(lost);
    let status = c.wait(primary, "copies=1");
    assert!(status.contains("access=write"), "{status}");
    c.start(lost);
    rebuilt(&c, primary, lost);
    verify_alone(&mut c, primary, lost, &data);
}

#[cfg(debug_assertions)]
#[test]
fn interrupted_before_the_checkpoint_is_installed() {
    interrupt("transferred");
}

#[cfg(debug_assertions)]
#[test]
fn interrupted_after_the_checkpoint_is_installed() {
    interrupt("installed");
}

#[cfg(debug_assertions)]
#[test]
fn interrupted_after_the_verification() {
    interrupt("verified");
}

#[cfg(debug_assertions)]
#[test]
fn interrupted_after_the_admission() {
    interrupt("admitted");
}

#[cfg(debug_assertions)]
#[test]
fn a_damaged_partial_transfer_starts_again() {
    let (mut c, primary, lost, data) = large();
    c.arm(lost, "received");
    replace(&mut c, primary, lost);
    c.crashed(lost);
    let path = c.path(lost).join(".transfer");
    let mut bytes = fs::read(&path).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 1;
    fs::write(&path, bytes).unwrap();
    c.start(lost);
    rebuilt(&c, primary, lost);
    assert!(c.logs().contains("transfer interrupted"), "{}", c.logs());
    verify_alone(&mut c, primary, lost, &data);
}

#[test]
fn a_full_target_reports_the_problem_and_continues_later() {
    let (mut c, primary, lost, data) = large();
    let disk = success(&c, &["prepare", lost, "lab", lost]);
    // Every file on this "disk" is limited to 2 MiB.
    let links = [format!("{lost}-{primary}"), format!("{lost}-c")];
    let child = Command::new("sh")
        .current_dir(c.root.path())
        .args(["-c", "trap '' XFSZ; ulimit -f 4096; exec \"$@\"", "sh", BIN])
        .args(["node", lost, "lab", lost, &links[0], &links[1]])
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    *c.slot(lost) = Some(Server(child));
    c.wait(primary, "has a new disk");
    c.replace(primary, lost, &disk);
    let status = c.wait(primary, "cannot store the checkpoint");
    assert!(status.contains("access=write copies=1"), "{status}");
    let status = c.wait(lost, "cannot store the checkpoint");
    assert!(status.contains("role=rebuilding"), "{status}");
    c.stop(lost);
    // It did not keep the space that its votes need.
    assert!(!c.path(lost).join(".transfer").exists());
    c.start(lost);
    rebuilt(&c, primary, lost);
    verify_alone(&mut c, primary, lost, &data);
}

#[test]
fn only_the_named_empty_disk_of_the_same_pair_can_join() {
    let mut c = Cluster::new();
    let primary = c.writable();
    let lost = other(primary);
    c.ok(primary, &["create", "f"]);
    c.ok(primary, &["append", "f", "data"]);
    c.proven(primary);
    c.stop(lost);
    fs::rename(c.path(lost), c.path("old")).unwrap();

    // A directory with contents cannot be prepared, and does not change.
    let before = c.journal("old");
    failure(&c, &["prepare", "old", "lab", lost]);
    assert_eq!(c.journal("old"), before);
    failure(&c, &["replace", &format!("{primary}/api.sock"), lost, "1"]);

    // Another pair in the same place.
    success(&c, &["prepare", lost, "other", lost]);
    failure(&c, &["prepare", lost, "lab", lost]);
    let links = [format!("{lost}-{primary}"), format!("{lost}-c")];
    let args = ["node", lost, "other", lost, &links[0], &links[1]];
    let child = Command::new(BIN)
        .current_dir(c.root.path())
        .args(args)
        .stderr(Stdio::null())
        .spawn();
    *c.slot(lost) = Some(Server(child.unwrap()));
    c.wait(lost, "role=new");
    c.refused(primary, &["replace", lost, &c.disk(lost)]);
    c.stop(lost);
    wipe(&c, lost);

    // Without authorization, nothing is sent.
    let disk = success(&c, &["prepare", lost, "lab", lost]);
    c.start(lost);
    c.wait(primary, "has a new disk");
    thread::sleep(Duration::from_secs(2));
    assert!(c.journal(lost).is_empty());
    let wrong = format!("{:032x}", u128::from_str_radix(&disk, 16).unwrap() ^ 1);
    c.refused(primary, &["replace", lost, &wrong]);
    c.refused(primary, &["replace", primary, &disk]);
    c.refused(lost, &["replace", lost, &disk]);
    c.stop("c");
    c.refused(primary, &["replace", lost, &disk]);
    c.start("c");
    c.wait(primary, "access=read");
    assert!(c.journal(lost).is_empty());
    c.replace(primary, lost, &disk);
    rebuilt(&c, primary, lost);
    c.replace(primary, lost, &disk);
    same(&c);

    // The old disk was not broken after all. It gets no vote, even while the
    // primary is away.
    c.ok(primary, &["append", "f", "!"]);
    c.proven(primary);
    c.stop(lost);
    c.stop(primary);
    fs::rename(c.path(lost), c.path("kept")).unwrap();
    fs::rename(c.path("old"), c.path(lost)).unwrap();
    c.start(lost);
    c.wait(lost, "is not the authorized disk");
    let end = Instant::now() + Duration::from_secs(7);
    while Instant::now() < end {
        assert!(c.primaries().is_empty(), "{}", c.logs());
        thread::sleep(Duration::from_millis(200));
    }
    c.start(primary);
    c.wait(primary, "is not the authorized disk");
    assert_eq!(c.journal(lost), before);
}

/// A copy without memory must not help an outdated one to become primary.
#[test]
fn an_empty_copy_has_no_vote() {
    let mut c = Cluster::led_by("a");
    c.ok("a", &["create", "f"]);
    c.ok("a", &["degraded", "allow", "1h"]);
    c.stop("b");
    c.ok("a", &["append", "f", "only on a"]);
    c.stop("a");
    c.stop("c");
    fs::rename(c.path("a"), c.path("kept")).unwrap();
    c.start("a");
    c.start("b");
    c.wait("b", "has a new disk");
    let end = Instant::now() + Duration::from_secs(8);
    while Instant::now() < end {
        assert!(c.primaries().is_empty(), "{}", c.logs());
        thread::sleep(Duration::from_millis(200));
    }
    // Everything is still there.
    c.stop("a");
    wipe(&c, "a");
    fs::rename(c.path("kept"), c.path("a")).unwrap();
    c.start("c");
    c.start("a");
    c.wait("a", "copies=2");
    assert_eq!(c.ok("a", &["cat", "f"]), "only on a");
}

#[test]
fn an_older_checkpoint_reduces_the_transfer() {
    let (mut c, primary, lost, mut data) = large();
    let backup = c.path("backup");
    fs::copy(c.path(primary).join("format"), &backup).unwrap();
    // Older than the primary, which has other changes since then.
    replace(&mut c, primary, lost);
    rebuilt(&c, primary, lost);
    c.ok(primary, &["append", "f", "more"]);
    data.extend(b"more");
    c.ok(primary, &["compact"]);
    c.stop(lost);
    wipe(&c, lost);
    failure(&c, &["prepare", "x", "other", lost, "backup"]);
    let mut bytes = fs::read(&backup).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(c.path("damaged"), bytes).unwrap();
    failure(&c, &["prepare", "y", "lab", lost, "damaged"]);

    let disk = success(&c, &["prepare", lost, "lab", lost, "backup"]);
    c.start(lost);
    let status = c.wait(lost, "role=new");
    assert!(!status.contains(" seq=0 "), "{status}");
    c.wait(primary, "has a new disk");
    c.replace(primary, lost, &disk);
    rebuilt(&c, primary, lost);

    // This backup is older than the history that the primary keeps. Nothing
    // proves that it is a prefix, so it stays as it is.
    c.ok(primary, &["append", "f", "end"]);
    data.extend(b"end");
    c.ok(primary, &["compact", "--keep-digests", "1"]);
    c.stop(lost);
    wipe(&c, lost);
    let disk = success(&c, &["prepare", lost, "lab", lost, "backup"]);
    let before = image(&c, lost);
    c.start(lost);
    c.wait(primary, "has a new disk");
    c.replace(primary, lost, &disk);
    c.wait(primary, "predates the first retained digest");
    assert!(image(&c, lost) == before);
    c.stop(lost);
    fs::rename(c.path(lost), c.path("unproven")).unwrap();
    replace(&mut c, primary, lost);
    rebuilt(&c, primary, lost);
    verify_alone(&mut c, primary, lost, &data);
}

#[cfg(debug_assertions)]
#[test]
fn an_interrupted_authorization_can_be_repeated() {
    let mut c = Cluster::new();
    let primary = c.writable();
    let lost = other(primary);
    c.ok(primary, &["create", "f"]);
    c.proven(primary);
    c.stop(lost);
    wipe(&c, lost);
    let disk = success(&c, &["prepare", lost, "lab", lost]);
    c.start(lost);
    c.wait(primary, "has a new disk");
    c.arm(primary, "replacing");
    c.refused(primary, &["replace", lost, &disk]);
    c.crashed(primary);
    c.start(primary);
    c.wait(primary, "has a new disk");
    c.replace(primary, lost, &disk);
    rebuilt(&c, primary, lost);
    same(&c);
}

/// The survivor cannot know whether the lost disk had its last change.
#[cfg(debug_assertions)]
#[test]
fn an_uncertain_change_is_copied_to_the_new_disk() {
    let mut c = Cluster::new();
    let primary = c.writable();
    let lost = other(primary);
    c.ok(primary, &["create", "f"]);
    c.ok(primary, &["append", "f", "one"]);
    c.arm(primary, "published");
    c.refused(primary, &["append", "f", "two"]);
    c.crashed(primary);
    c.stop(lost);
    wipe(&c, lost);
    c.start(primary);
    c.wait(primary, "uncertain history");
    c.refused(primary, &["cat", "f"]);
    replace(&mut c, primary, lost);
    rebuilt(&c, primary, lost);
    assert_eq!(c.ok(primary, &["cat", "f"]), "onetwo");
    same(&c);
}

#[test]
fn a_moved_pair_accepts_a_new_disk() {
    let mut c = Cluster::new();
    let primary = c.writable();
    c.ok(primary, &["create", "f"]);
    c.ok(primary, &["append", "f", "data"]);
    c.proven(primary);
    for name in ["a", "b", "c"] {
        c.stop(name);
        success(
            &c,
            &["reconfigure", name, "lab", "3", "east", "west", "north"],
        );
    }
    let lost = other(primary);
    wipe(&c, lost);
    c.start("c");
    c.start(primary);
    c.wait(primary, "access=read");
    replace(&mut c, primary, lost);
    rebuilt(&c, primary, lost);
    c.proven(primary);
    c.stop(primary);
    c.wait(lost, "role=primary");
    assert!(c.term(lost) > 3 << 32);
    assert_eq!(c.ok(lost, &["cat", "f"]), "data");
}

#[cfg(debug_assertions)]
fn snapshot(dir: &std::path::Path) -> Vec<(String, Vec<u8>)> {
    let entries = fs::read_dir(dir).unwrap().map(|e| e.unwrap());
    let mut files: Vec<_> = entries
        .filter(|e| e.file_type().unwrap().is_file())
        .map(|e| {
            let name = e.file_name().into_string().unwrap();
            (name, fs::read(e.path()).unwrap())
        })
        .collect();
    files.sort();
    files
}

#[cfg(debug_assertions)]
#[test]
fn a_divergent_branch_is_kept_and_compared_without_changes() {
    let mut c = Cluster::new();
    let old = c.writable();
    let new = other(old);
    c.ok(old, &["create", "f"]);
    c.ok(old, &["degraded", "allow", "1h"]);
    c.ok(old, &["append", "f", "one"]);
    c.ok(old, &["compact"]);
    c.proven_after_compaction();
    c.arm(old, "published");
    c.refused(old, &["append", "f", "secret"]);
    c.crashed(old);
    c.wait(new, "access=write");
    c.ok(new, &["mkdir", "d"]);
    c.ok(new, &["append", "f", "two"]);
    c.start(old);
    c.wait(new, "divergent");
    // A running copy could change during the comparison.
    let busy = failure(&c, &["diagnose", old, "lab", new]);
    assert!(busy.contains("stop its service"), "{busy}");

    c.stop(old);
    fs::rename(c.path(old), c.path("kept")).unwrap();
    replace(&mut c, new, old);
    rebuilt(&c, new, old);
    c.stop(old);
    let before = [snapshot(&c.path("kept")), snapshot(&c.path(old))];
    let report = success(&c, &["diagnose", "kept", "lab", old]);
    assert!(
        report.contains("common=2 relation=divergent files=different"),
        "{report}\n{}",
        c.logs()
    );
    assert!(report.contains("only=\"kept\" seq=3"), "{report}");
    assert!(report.contains("change=Write"), "{report}");
    assert!(report.contains("change=Make"), "{report}");
    assert!(!report.contains("secret"), "{report}");
    failure(&c, &["diagnose", "kept", "other"]);
    let after = [snapshot(&c.path("kept")), snapshot(&c.path(old))];
    assert!(before == after);
    assert_eq!(c.ok(new, &["cat", "f"]), "onetwo");

    let path = c.path("kept").join("0000000000000003.log");
    let mut bytes = fs::read(&path).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(&path, bytes).unwrap();
    let report = success(&c, &["diagnose", "kept", "lab", old]);
    assert!(report.contains("record 3: checksum mismatch"), "{report}");
    assert!(
        report.contains("relation=first-is-older files=unknown"),
        "{report}"
    );
}

#[test]
fn a_known_copy_with_many_missing_changes_catches_up() {
    let mut c = Cluster::new();
    let primary = c.writable();
    let behind = other(primary);
    c.ok(primary, &["create", "f"]);
    c.ok(primary, &["degraded", "allow", "1h"]);
    c.stop(behind);
    c.wait(primary, "access=write copies=1");
    for _ in 0..100 {
        c.ok(primary, &["append", "f", "x"]);
    }
    c.start(behind);
    rebuilt(&c, primary, behind);
    assert!(c.logs().contains("sending"), "{}", c.logs());
    same(&c);
    c.proven_after_compaction();
    c.stop(primary);
    c.wait(behind, "role=primary");
    assert_eq!(c.ok(behind, &["cat", "f"]), "x".repeat(100));
}
