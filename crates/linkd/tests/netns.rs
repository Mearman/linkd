//! Two real `linkd` processes in Linux network namespaces, joined by virtual Ethernet pairs.
//!
//! This puts the kernel's multicast delivery and the source scope id of each received frame under
//! the real transport, which the in-process simulations and the loopback tests cannot. It is not
//! a physical cable, a physical NIC, or another operating system: those stay hardware checks
//! (`docs/hardware-verification.md`).
//!
//! It needs root, `ip` and `unshare`, and it creates and removes namespaces, so it is ignored by
//! default and run explicitly: `sudo cargo test -p linkd --test netns -- --ignored`.
#![cfg(target_os = "linux")]

use link_status::{NeighbourStatus, Status};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const LINKD: &str = env!("CARGO_BIN_EXE_linkd");
const SEED_A: &str = "0101010101010101010101010101010101010101010101010101010101010101";
const SEED_B: &str = "0202020202020202020202020202020202020202020202020202020202020202";
/// How long a daemon gets to reach the state the test is waiting for. The daemons tick every
/// `TICK_MS`, so this is many ticks, and a failure prints what the daemon last reported.
const DEADLINE: Duration = Duration::from_secs(30);
const TICK_MS: u64 = 200;

fn run(argv: &[&str]) -> String {
    let output = Command::new(argv[0])
        .args(&argv[1..])
        .output()
        .unwrap_or_else(|e| panic!("{}: {e}", argv[0]));
    assert!(
        output.status.success(),
        "{} failed: {}",
        argv.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// One daemon in a namespace of its own, with the files it reads and writes.
struct Daemon {
    machine: &'static str,
    status: PathBuf,
    log: PathBuf,
    child: Child,
}

struct Lab {
    directory: PathBuf,
    namespaces: Vec<String>,
    daemons: Vec<Daemon>,
}

impl Drop for Lab {
    fn drop(&mut self) {
        for daemon in &mut self.daemons {
            let _ = daemon.child.kill();
            let _ = daemon.child.wait();
        }
        for namespace in &self.namespaces {
            let _ = Command::new("ip")
                .args(["netns", "del", namespace])
                .status();
        }
        let _ = fs::remove_dir_all(&self.directory);
    }
}

fn status_of(path: &Path) -> Option<Status> {
    Status::from_json(&fs::read_to_string(path).ok()?).ok()
}

impl Daemon {
    fn neighbours(&self) -> Vec<(String, String)> {
        status_of(&self.status)
            .map(|s| {
                s.neighbours
                    .into_iter()
                    .filter(|n: &NeighbourStatus| n.up)
                    .map(|n| (n.interface, n.peer))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Waits until this daemon's neighbours are exactly `expected`, or fails with what it last
    /// reported and what it logged.
    fn expect_neighbours(&self, expected: &[(&str, &str)]) {
        let expected: Vec<(String, String)> = expected
            .iter()
            .map(|(i, p)| ((*i).to_owned(), (*p).to_owned()))
            .collect();
        let start = Instant::now();
        while start.elapsed() < DEADLINE {
            if self.neighbours() == expected {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!(
            "{}: expected neighbours {expected:?}, last status {:?}, log:\n{}",
            self.machine,
            status_of(&self.status),
            fs::read_to_string(&self.log).unwrap_or_default()
        );
    }
}

fn config(
    machine: &str,
    seed_file: &Path,
    status: &Path,
    interfaces: &[&str],
    peer: Option<(&str, &str)>,
) -> String {
    let links: Vec<String> = interfaces
        .iter()
        .map(|i| format!(r#"{{"interface":"{i}","medium":"direct_ethernet"}}"#))
        .collect();
    let peers = peer
        .map(|(name, key)| format!(r#"{{"machine":"{name}","public_key":"{key}"}}"#))
        .unwrap_or_default();
    format!(
        r#"{{"machine":"{machine}","signing_key_file":"{}","peers":[{peers}],"tick_ms":{TICK_MS},"status_file":"{}","links":[{}]}}"#,
        seed_file.display(),
        status.display(),
        links.join(",")
    )
}

fn public_key(config: &Path) -> String {
    run(&[LINKD, "pubkey", &config.to_string_lossy()])
        .trim()
        .to_owned()
}

#[test]
#[ignore = "needs root, ip and unshare; creates network namespaces"]
fn each_daemon_hears_its_peer_on_the_cabled_interfaces_and_no_other() {
    assert_eq!(
        run(&["id", "-u"]).trim(),
        "0",
        "this test configures network namespaces and needs root"
    );
    let id = std::process::id();
    let directory = std::env::temp_dir().join(format!("linkd-netns-{id}"));
    fs::create_dir_all(&directory).unwrap();
    let names = [format!("linkd-t{id}-a"), format!("linkd-t{id}-b")];
    let mut lab = Lab {
        directory: directory.clone(),
        namespaces: names.to_vec(),
        daemons: Vec::new(),
    };
    for name in &names {
        run(&["ip", "netns", "add", name]);
    }
    let [a, b] = &names;

    // Two cabled pairs the daemons are told about, and a third they are not.
    for pair in ["cab0", "cab1", "decoy"] {
        run(&[
            "ip",
            "-n",
            a,
            "link",
            "add",
            &format!("{pair}a"),
            "type",
            "veth",
            "peer",
            "name",
            &format!("{pair}b"),
            "netns",
            b,
        ]);
        run(&["ip", "-n", a, "link", "set", &format!("{pair}a"), "up"]);
        run(&["ip", "-n", b, "link", "set", &format!("{pair}b"), "up"]);
    }

    // The journal path is fixed in the Linux backend and the namespaces share the file system, so
    // each daemon gets its own tmpfs over it in a private mount namespace.
    run(&["mkdir", "-p", "/var/lib/linkd"]);
    let machines = [("A", SEED_A, a, "a"), ("B", SEED_B, b, "b")];
    let mut keys = Vec::new();
    for (machine, seed, _, tag) in &machines {
        let seed_file = directory.join(format!("seed-{tag}"));
        fs::write(&seed_file, seed).unwrap();
        let bare = directory.join(format!("bare-{tag}.json"));
        fs::write(
            &bare,
            config(machine, &seed_file, &directory.join("unused"), &[], None),
        )
        .unwrap();
        keys.push(public_key(&bare));
    }
    for (index, (machine, _, namespace, tag)) in machines.iter().enumerate() {
        let other = &machines[1 - index];
        let interfaces: Vec<String> = ["cab0", "cab1"]
            .iter()
            .map(|p| format!("{p}{tag}"))
            .collect();
        let interfaces: Vec<&str> = interfaces.iter().map(String::as_str).collect();
        let status = directory.join(format!("status-{tag}.json"));
        let path = directory.join(format!("config-{tag}.json"));
        fs::write(
            &path,
            config(
                machine,
                &directory.join(format!("seed-{tag}")),
                &status,
                &interfaces,
                Some((other.0, &keys[1 - index])),
            ),
        )
        .unwrap();
        let log = directory.join(format!("log-{tag}"));
        let child = Command::new("ip")
            .args(["netns", "exec", namespace, "unshare", "-m", "sh", "-c"])
            .arg(r#"mount -t tmpfs tmpfs /var/lib/linkd && exec "$0" "$@""#)
            .arg(LINKD)
            .arg(&path)
            .stdout(Stdio::null())
            .stderr(fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        lab.daemons.push(Daemon {
            machine,
            status,
            log,
            child,
        });
    }

    // Both declared cables carry the peer, each attributed to its own interface, and the third
    // pair, which the daemons were not told about, is never used though frames could cross it.
    lab.daemons[0].expect_neighbours(&[("cab0a", "B"), ("cab1a", "B")]);
    lab.daemons[1].expect_neighbours(&[("cab0b", "A"), ("cab1b", "A")]);
    let seen = status_of(&lab.daemons[0].status).unwrap();
    let decoy = seen.interfaces.iter().find(|i| i.name == "decoya").unwrap();
    assert_eq!(
        decoy.medium, None,
        "the decoy is seen but not treated as a link"
    );

    // Unplugging one cable leaves exactly the other, so the attribution follows the interface.
    run(&["ip", "-n", a, "link", "del", "cab0a"]);
    lab.daemons[0].expect_neighbours(&[("cab1a", "B")]);
    lab.daemons[1].expect_neighbours(&[("cab1b", "A")]);
    run(&["ip", "-n", a, "link", "del", "cab1a"]);
    lab.daemons[0].expect_neighbours(&[]);
    lab.daemons[1].expect_neighbours(&[]);
}
