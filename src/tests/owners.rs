//! Owners and permission bits. The kernel enforces them on each node, so all
//! nodes must see the same values, also after a restart or a compaction.
use super::*;
use crate::fs::Limits;
use std::io::Read;

const APP: Ids = Ids {
    uid: 1000,
    gid: 1001,
};

fn make(parent: u64, name: &[u8], new: New, mode: u16, owner: Ids) -> Change {
    Change::Make {
        entry: entry(parent, name),
        new,
        mode,
        owner,
    }
}

fn set(ino: u64, mode: Option<u16>, uid: Option<u32>, gid: Option<u32>) -> Change {
    Change::SetAttr {
        ino,
        size: None,
        mode,
        mtime: None,
        uid,
        gid,
        unowned: Some(OWNER),
    }
}

/// Mode and owner of the inode in the reply.
fn rights<E: std::fmt::Debug>(reply: Result<Reply, E>) -> (u16, Option<(u32, u32)>) {
    let Reply::Attr(attr) = reply.unwrap() else {
        panic!("expected attribute")
    };
    (attr.mode, attr.owner.map(|o| (o.uid, o.gid)))
}

#[test]
fn new_inodes_keep_their_owner_and_group_directories_pass_theirs_on() {
    let mut t = Tree::new();
    let app = Some((1000, 1001));
    let volume = New::Volume(Limits::default());
    let reply = t.apply(make(ROOT, b"v", volume, 0o1770, APP), 1); // 2
    assert_eq!(rights(reply), (0o1770, app));
    let reply = t.apply(make(2, b"f", New::File, 0o600, APP), 1); // 3
    assert_eq!(rights(reply), (0o600, app));
    let link = New::Symlink(b"f".to_vec());
    let reply = t.apply(make(2, b"l", link, 0, APP), 1); // 4
    assert_eq!(rights(reply), (0o777, app));

    // A shared directory of group 50.
    let team = Ids { uid: 0, gid: 50 };
    t.apply(make(2, b"team", New::Directory, 0o2770, team), 1)
        .unwrap(); // 5
    let reply = t.apply(make(5, b"sub", New::Directory, 0o700, APP), 1);
    assert_eq!(rights(reply), (0o2700, Some((1000, 50))));
    // Do not lend the group's identity to a caller outside the group.
    let reply = t.apply(make(5, b"tool", New::File, 0o2755, APP), 1);
    assert_eq!(rights(reply), (0o755, Some((1000, 50))));
    let member = Ids { uid: 7, gid: 50 };
    let reply = t.apply(make(5, b"own", New::File, 0o2755, member), 1);
    assert_eq!(rights(reply), (0o2755, Some((7, 50))));

    for owner in [
        Ids {
            uid: u32::MAX,
            gid: 0,
        },
        Ids {
            uid: 0,
            gid: u32::MAX,
        },
    ] {
        let reply = t.apply(make(2, b"x", New::File, 0o600, owner), 1);
        assert_eq!(reply.unwrap_err(), libc::EINVAL);
    }
    let long = New::Symlink(vec![b'x'; 4096]);
    assert!(t.apply(make(2, b"x", long, 0, APP), 1).is_err());
    assert!(t.valid());
}

#[test]
fn owner_changes_are_partial_and_claim_inodes_from_earlier_versions() {
    let mut t = Tree::new();
    t.apply(create(ROOT, b"f", false), 1).unwrap();
    let stat = |t: &Tree| rights(t.query(Request::Stat(2)));
    assert_eq!(stat(&t), (0o700, None));
    // Other attributes do not decide who owns the file.
    t.apply(truncate(5), 2).unwrap();
    t.apply(set(2, None, None, None), 2).unwrap();
    assert_eq!(stat(&t), (0o700, None));

    let mine = (OWNER.uid, OWNER.gid);
    t.apply(set(2, Some(0o640), None, None), 2).unwrap();
    assert_eq!(stat(&t), (0o640, Some(mine)));
    t.apply(set(2, None, Some(1000), None), 2).unwrap();
    assert_eq!(stat(&t), (0o640, Some((1000, mine.1))));
    t.apply(set(2, Some(0o7777), None, Some(9)), 2).unwrap();
    assert_eq!(stat(&t), (0o7777, Some((1000, 9))));
    // A refused change must not apply in part.
    let refused = t.apply(set(2, Some(0), None, Some(u32::MAX)), 2);
    assert_eq!(refused.unwrap_err(), libc::EINVAL);
    assert_eq!(stat(&t), (0o7777, Some((1000, 9))));

    let link = New::Symlink(b"f".to_vec());
    t.apply(make(ROOT, b"l", link, 0, APP), 1).unwrap(); // 3
    let reply = t.apply(set(3, None, Some(5), None), 2);
    assert_eq!(rights(reply), (0o777, Some((5, 1001))));
    let refused = t.apply(set(3, Some(0o600), None, None), 2);
    assert_eq!(refused.unwrap_err(), libc::EOPNOTSUPP);
}

fn truncate(size: u64) -> Change {
    Change::Set {
        ino: 2,
        size: Some(size),
        mode: None,
        mtime: None,
    }
}

#[test]
fn owners_survive_replay_compaction_and_transfer_to_an_empty_replica() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("a");
    let open = || Volume::open(&dir, "test", "primary");
    let check = |v: &Volume| {
        assert_eq!(rights(v.query(Request::Stat(ROOT))), (0o700, None));
        assert_eq!(rights(v.query(Request::Stat(2))), (0o700, None));
        let app = Some((1000, 1001));
        assert_eq!(rights(v.query(Request::Stat(3))), (0o1600, app));
    };
    let mut v = open().unwrap();
    commit(&mut v, create(ROOT, b"old", false));
    v.compact(None).unwrap();
    // Without owners the volume stays readable for earlier versions.
    let marker = fs::read(dir.join("format")).unwrap();
    assert!(marker.starts_with(b"PulsarFS/2 "));
    commit(&mut v, make(ROOT, b"f", New::File, 0o600, APP));
    commit(&mut v, set(3, Some(0o1600), None, None));
    check(&v);
    drop(v);

    let mut v = open().unwrap();
    check(&v);
    v.compact(None).unwrap();
    let mut image = Vec::new();
    v.image().unwrap().read_to_end(&mut image).unwrap();
    drop(v);
    check(&open().unwrap());

    let mut b = Volume::open(&tmp.path().join("b"), "test", "replica").unwrap();
    b.install(image.as_slice()).unwrap();
    check(&b);

    let mut marker = fs::read(dir.join("format")).unwrap();
    assert!(marker.starts_with(b"PulsarFS/8 "));
    marker[9] = b'7';
    fs::write(dir.join("format"), marker).unwrap();
    assert!(open().is_err());
}
