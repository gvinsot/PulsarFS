//! Mounts keep their open files while all roles move to other hosts.
use super::*;
use crate::mandate::Access;
use std::process::{Child, Command};

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

const NAME: &str = "tests::mount::pool::mounts_follow_all_roles_of_a_pool";
const HOSTS: [&str; 4] = ["h1", "h2", "h3", "h4"];

#[test]
fn mounts_follow_all_roles_of_a_pool() {
    if let Ok(name) = std::env::var("PULSARFS_TEST_HOST") {
        let args = ["host", &name, "pair", &name, "pool"];
        return service::run(args.map(Into::into).to_vec()).unwrap();
    }
    let tmp = tempfile::tempdir_in("/dev/shm")
        .or_else(|_| tempdir())
        .unwrap();
    let dir = tmp.path();
    let mut list = "set stable 1s\nset reserve 1M\n".to_string();
    for name in HOSTS {
        list += &format!("{name} {name} data,arbiter {name}\n");
    }
    let file = dir.join("pool");
    fs::write(&file, list).unwrap();
    let _hosts = HOSTS.map(|name| {
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture"])
            .current_dir(dir)
            .env("PULSARFS_TEST_HOST", name)
            .spawn();
        Server(child.unwrap())
    });
    let begun = Instant::now();
    let until = |what: &str, check: &dyn Fn() -> bool| {
        while !check() {
            assert!(begun.elapsed() < Duration::from_secs(60), "no {what}");
            thread::sleep(Duration::from_millis(50));
        }
    };
    let api = |name: &str| dir.join(name).join("api.sock");
    let primary = || {
        HOSTS.into_iter().find(|name| {
            matches!(
                rpc::call(&api(name), Request::Status),
                Ok(Reply::Status(status)) if status.access == Access::Write && status.copies == 2
            )
        })
    };
    until("host", &|| rpc::call(&api("h1"), Request::Form).is_ok());
    until("primary", &|| primary().is_some());

    // The path of the list is all that a client needs to know.
    let connect = || Kernel::connect(&rpc::Client::pooled("pair", &file).unwrap());
    let (x, y) = (connect(), connect());
    let ino = x.create("log");
    assert_eq!(y.open(ino), Ok(ino));
    let mut expected = Vec::new();
    for (n, host) in HOSTS.into_iter().chain(["h1"]).enumerate() {
        // Each host once leaves the pool, whatever it does at the moment.
        let request = |on| Request::Evacuate(host.into(), on);
        until("evacuation", &|| {
            primary().is_some_and(|name| rpc::call(&api(name), request(true)).is_ok())
        });
        until("new holders", &|| {
            let Some(name) = primary() else {
                return false;
            };
            let Ok(Reply::Roles(roles)) = rpc::call(&api(name), Request::Roles) else {
                return false;
            };
            let seats: Vec<_> = roles
                .lines
                .iter()
                .filter(|l| l.starts_with("seat"))
                .collect();
            let held = format!("host={host} ");
            seats
                .iter()
                .all(|l| l.contains("vote=yes") && !l.contains(&held))
        });
        for client in [&x, &y] {
            // EROFS is a refusal before the change, so it is safe to repeat.
            until("write", &|| match ha::append(client, ino, n as u8) {
                Ok(()) => true,
                Err(errno) => {
                    assert_eq!(errno, libc::EROFS);
                    false
                }
            });
            expected.push(n as u8);
        }
        assert_eq!(x.read(ino, 64).unwrap(), expected);
        assert_eq!(y.read(ino, 64).unwrap(), expected);
        until("return", &|| {
            primary().is_some_and(|name| rpc::call(&api(name), request(false)).is_ok())
        });
    }
}
