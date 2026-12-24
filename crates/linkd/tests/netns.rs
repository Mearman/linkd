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

use link_core::reconcile::Backend;
use link_core::{Action, NextHop, RouteEntry, SpreadRoute, journal};
use link_host::Host;
use link_linux::LinuxBackend;
use link_status::{NeighbourStatus, Status};
use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const LINKD: &str = env!("CARGO_BIN_EXE_linkd");
const SEED_A: &str = "0101010101010101010101010101010101010101010101010101010101010101";
const SEED_B: &str = "0202020202020202020202020202020202020202020202020202020202020202";
const SEED_C: &str = "0303030303030303030303030303030303030303030303030303030303030303";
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

impl Lab {
    /// Starts a daemon in a namespace. The journal path is fixed in the Linux backend and the
    /// namespaces share the file system, so each daemon gets its own tmpfs over it in a private
    /// mount namespace, where `mounts` puts anything else the test wants it to see.
    fn start(
        &mut self,
        machine: &'static str,
        namespace: &str,
        mounts: &str,
        config: &Path,
        status: PathBuf,
        log: PathBuf,
    ) {
        let child = Command::new("ip")
            .args(["netns", "exec", namespace, "unshare", "-m", "sh", "-c"])
            .arg(format!(
                r#"set -e; mount -t tmpfs tmpfs /var/lib/linkd; {mounts} exec "$0" "$@""#
            ))
            .arg(LINKD)
            .arg(config)
            .env("DBUS_SYSTEM_BUS_ADDRESS", bus_address(&self.directory))
            .stdout(Stdio::null())
            .stderr(fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        self.daemons.push(Daemon {
            machine,
            status,
            log,
            child,
        });
    }
}

/// The message bus of the network manager a test runs, if it runs one. The tools a daemon starts
/// look for the manager there, so they never find the one of the host the test runs on.
fn bus_address(directory: &Path) -> String {
    format!("unix:path={}/bus", directory.display())
}

impl Drop for Lab {
    fn drop(&mut self) {
        if std::thread::panicking() {
            for file in fs::read_dir(&self.directory)
                .into_iter()
                .flatten()
                .flatten()
            {
                let name = file.file_name().to_string_lossy().into_owned();
                if name.starts_with("log-") {
                    let log = fs::read_to_string(file.path()).unwrap_or_default();
                    eprintln!("{name}:\n{log}");
                }
            }
        }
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
    peers: &[(&str, &str)],
    extra: &str,
) -> String {
    let links: Vec<String> = interfaces
        .iter()
        .map(|i| {
            let medium = if i.starts_with("lan") {
                "lan"
            } else {
                "direct_ethernet"
            };
            format!(r#"{{"interface":"{i}","medium":"{medium}"}}"#)
        })
        .collect();
    let peers: Vec<String> = peers
        .iter()
        .map(|(name, key)| format!(r#"{{"machine":"{name}","public_key":"{key}"}}"#))
        .collect();
    format!(
        r#"{{"machine":"{machine}","signing_key_file":"{}","peers":[{}],"tick_ms":{TICK_MS},"status_file":"{}","links":[{}]{extra}}}"#,
        seed_file.display(),
        peers.join(","),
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

    run(&["mkdir", "-p", "/var/lib/linkd"]);
    let machines = [("A", SEED_A, a, "a"), ("B", SEED_B, b, "b")];
    let mut keys = Vec::new();
    for (machine, seed, _, tag) in &machines {
        let seed_file = directory.join(format!("seed-{tag}"));
        fs::write(&seed_file, seed).unwrap();
        let bare = directory.join(format!("bare-{tag}.json"));
        fs::write(
            &bare,
            config(machine, &seed_file, &directory.join("unused"), &[], &[], ""),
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
                &[(other.0, &keys[1 - index])],
                "",
            ),
        )
        .unwrap();
        let log = directory.join(format!("log-{tag}"));
        lab.start(machine, namespace, "", &path, status, log);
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

/// The routes the namespace holds that linkd installed, as `ip` prints them.
fn owned_routes(namespace: &str) -> Vec<serde_json::Value> {
    serde_json::from_str(&run(&[
        "ip", "-n", namespace, "-j", "route", "show", "proto", "99",
    ]))
    .unwrap()
}

/// The next hops of a multipath route, as (device, gateway) sorted.
fn nexthops(route: &serde_json::Value) -> Vec<(String, String)> {
    let mut hops: Vec<(String, String)> = route["nexthops"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|h| {
                    (
                        h["dev"].as_str().unwrap().to_owned(),
                        h["gateway"].as_str().unwrap().to_owned(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    hops.sort();
    hops
}

/// The IPv4 address of an interface, which linkd assigned.
fn address_of(namespace: &str, interface: &str) -> String {
    let addrs: Vec<serde_json::Value> = serde_json::from_str(&run(&[
        "ip", "-n", namespace, "-j", "addr", "show", "dev", interface,
    ]))
    .unwrap();
    addrs[0]["addr_info"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["family"] == "inet")
        .and_then(|i| i["local"].as_str())
        .unwrap()
        .to_owned()
}

/// Whether a ping from the namespace to an address is answered.
fn reaches(namespace: &str, address: &str) -> bool {
    Command::new("ip")
        .args(["netns", "exec", namespace, "ping", "-c", "1", "-W", "1"])
        .arg(address)
        .stdout(Stdio::null())
        .status()
        .unwrap()
        .success()
}

fn wait_for(what: &str, lab: &Lab, mut ready: impl FnMut() -> bool) {
    let start = Instant::now();
    while start.elapsed() < DEADLINE {
        if ready() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let logs: Vec<String> = lab
        .daemons
        .iter()
        .map(|d| {
            format!(
                "{}:\n{}",
                d.machine,
                fs::read_to_string(&d.log).unwrap_or_default()
            )
        })
        .collect();
    panic!("timed out waiting for {what}; logs:\n{}", logs.join("\n"));
}

#[test]
#[ignore = "needs root, ip and unshare; creates network namespaces"]
fn traffic_to_a_peer_and_through_it_is_spread_over_the_cables_that_measured_a_gain() {
    assert_eq!(
        run(&["id", "-u"]).trim(),
        "0",
        "this test configures network namespaces and needs root"
    );
    let id = std::process::id();
    let directory = std::env::temp_dir().join(format!("linkd-netns-spread-{id}"));
    fs::create_dir_all(&directory).unwrap();
    let names = [
        format!("linkd-s{id}-a"),
        format!("linkd-s{id}-b"),
        format!("linkd-s{id}-c"),
    ];
    let mut lab = Lab {
        directory: directory.clone(),
        namespaces: names.to_vec(),
        daemons: Vec::new(),
    };
    for name in &names {
        run(&["ip", "netns", "add", name]);
    }
    let [a, b, c] = &names;

    // A and B share two cables and a LAN; B and C share one cable. A reaches C only through B.
    for (left, right, pair) in [
        (a, b, "cab0"),
        (a, b, "cab1"),
        (b, c, "cab2"),
        (a, b, "lan0"),
    ] {
        run(&[
            "ip",
            "-n",
            left,
            "link",
            "add",
            &format!("{pair}l"),
            "type",
            "veth",
            "peer",
            "name",
            &format!("{pair}r"),
            "netns",
            right,
        ]);
        run(&["ip", "-n", left, "link", "set", &format!("{pair}l"), "up"]);
        run(&["ip", "-n", right, "link", "set", &format!("{pair}r"), "up"]);
    }
    for (namespace, interface, address) in
        [(a, "lan0l", "192.0.2.1/24"), (b, "lan0r", "192.0.2.2/24")]
    {
        run(&[
            "ip", "-n", namespace, "addr", "add", address, "dev", interface,
        ]);
    }
    run(&["mkdir", "-p", "/var/lib/linkd"]);

    // What `linkctl measure bundle` records for B: the two cables carried more together than one.
    let measurements = directory.join("measurements.json");
    fs::write(
        &measurements,
        r#"{"B":{"alone":[10000,10000],"together":19000}}"#,
    )
    .unwrap();

    let machines = [
        ("A", SEED_A, a, "a", vec!["cab0l", "cab1l", "lan0l"]),
        (
            "B",
            SEED_B,
            b,
            "b",
            vec!["cab0r", "cab1r", "cab2l", "lan0r"],
        ),
        ("C", SEED_C, c, "c", vec!["cab2r"]),
    ];
    let mut keys = Vec::new();
    for (machine, seed, _, tag, _) in &machines {
        let seed_file = directory.join(format!("seed-{tag}"));
        fs::write(&seed_file, seed).unwrap();
        let bare = directory.join(format!("bare-{tag}.json"));
        fs::write(
            &bare,
            config(machine, &seed_file, &directory.join("unused"), &[], &[], ""),
        )
        .unwrap();
        keys.push(public_key(&bare));
    }
    for (index, (machine, _, namespace, tag, interfaces)) in machines.iter().enumerate() {
        let peers: Vec<(&str, &str)> = machines
            .iter()
            .enumerate()
            .filter(|(other, _)| *other != index)
            .map(|(other, m)| (m.0, keys[other].as_str()))
            .collect();
        let status = directory.join(format!("status-{tag}.json"));
        let path = directory.join(format!("config-{tag}.json"));
        let extra = if *machine == "A" {
            format!(
                r#","lan_discovery":true,"measurements_file":"{}""#,
                measurements.display()
            )
        } else if *machine == "B" {
            r#","lan_discovery":true"#.to_owned()
        } else {
            String::new()
        };
        fs::write(
            &path,
            config(
                machine,
                &directory.join(format!("seed-{tag}")),
                &status,
                interfaces,
                &peers,
                &extra,
            ),
        )
        .unwrap();
        let log = directory.join(format!("log-{tag}"));
        lab.start(machine, namespace, "", &path, status, log);
    }

    // A holds one multipath route to each address of B and to C behind it: a next hop through each
    // cable to B, B's address on each. The LAN is heard too, and is a next hop of none of them.
    let destinations = || {
        let mut addresses = vec![
            address_of(b, "cab0r"),
            address_of(b, "cab1r"),
            address_of(b, "cab2l"),
            address_of(c, "cab2r"),
        ];
        addresses.sort();
        addresses
    };
    wait_for("A to hear B on the LAN as well", &lab, || {
        lab.daemons[0]
            .neighbours()
            .contains(&("lan0l".to_owned(), "B".to_owned()))
    });
    wait_for("A's routes to B and C", &lab, || {
        let mut routed: Vec<String> = owned_routes(a)
            .iter()
            .filter(|route| nexthops(route).len() == 2)
            .map(|route| route["dst"].as_str().unwrap().to_owned())
            .collect();
        routed.sort();
        routed == destinations()
    });
    let mut expected = vec![
        ("cab0l".to_owned(), address_of(b, "cab0r")),
        ("cab1l".to_owned(), address_of(b, "cab1r")),
    ];
    expected.sort();
    for route in owned_routes(a) {
        assert_eq!(nexthops(&route), expected, "{route}");
    }
    assert_eq!(
        run(&[
            "ip",
            "netns",
            "exec",
            a,
            "sysctl",
            "-n",
            "net.ipv4.fib_multipath_hash_policy"
        ])
        .trim(),
        "1",
        "flows are hashed on their ports, or every flow to C would take one next hop"
    );

    // The relay has a cable to each of its neighbours and the same link-local network on all of
    // them, so it reaches C only if its route to C's address names C's own cable.
    wait_for("B to reach C over their cable", &lab, || {
        reaches(b, &address_of(c, "cab2r"))
    });
    wait_for("A to reach C through B", &lab, || {
        reaches(a, &address_of(c, "cab2r"))
    });

    // Real connections to one address of B leave over both cables, and every byte arrives.
    let _server = serve(b);
    let peer = format!("{}:{PORT}", address_of(b, "cab0r"));
    let sent = |interface: &str| transmitted(a, interface);
    let before = [sent("cab0l"), sent("cab1l"), sent("lan0l")];
    send(a, &peer);
    for (index, cable) in ["cab0l", "cab1l"].into_iter().enumerate() {
        assert!(
            sent(cable) - before[index] >= FLOW_BYTES,
            "{cable} carried none of the {FLOWS} connections"
        );
    }
    assert!(
        sent("lan0l") - before[2] < FLOW_BYTES,
        "the LAN carried a connection though both cables are up"
    );

    // Later rounds find the routes already in place, so none is replaced or duplicated.
    let settled = owned_routes(a);
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(owned_routes(a), settled);

    // With one cable gone everything goes through the other, over ordinary routes.
    run(&["ip", "-n", a, "link", "del", "cab0l"]);
    wait_for(
        "A's single routes through the remaining cable",
        &lab,
        || {
            let routes = owned_routes(a);
            routes.len() == 3
                && routes
                    .iter()
                    .all(|route| nexthops(route).is_empty() && route["dev"] == "cab1l")
        },
    );
    send(a, &format!("{}:{PORT}", address_of(b, "cab1r")));
    wait_for("A to reach C over the remaining cable", &lab, || {
        reaches(a, &address_of(c, "cab2r"))
    });
}

/// A pair of machines on one cable, for the tests that put DHCP on it. A's end is what a plain
/// Ethernet NIC looks like to linkd, which its configuration says nothing about; B's end is declared.
struct Plain {
    lab: Lab,
    a: String,
    b: String,
}

const NIC: &str = "nic0";
const FAR: &str = "far0";
/// Addresses the DHCP server hands out, in the network its own address is in.
const DHCP_RANGE: &str = "192.0.2.10,192.0.2.50,1h";
const DHCP_SERVER: &str = "192.0.2.1/24";

impl Plain {
    fn new(name: &str) -> Self {
        assert_eq!(
            run(&["id", "-u"]).trim(),
            "0",
            "this test configures network namespaces and needs root"
        );
        let id = std::process::id();
        let directory = std::env::temp_dir().join(format!("linkd-netns-{name}-{id}"));
        fs::create_dir_all(&directory).unwrap();
        let (a, b) = (format!("linkd-{name}{id}-a"), format!("linkd-{name}{id}-b"));
        let lab = Lab {
            directory: directory.clone(),
            namespaces: vec![a.clone(), b.clone()],
            daemons: Vec::new(),
        };
        run(&["ip", "netns", "add", &a]);
        run(&["ip", "netns", "add", &b]);
        run(&[
            "ip", "-n", &a, "link", "add", NIC, "type", "veth", "peer", "name", FAR, "netns", &b,
        ]);
        run(&["ip", "-n", &a, "link", "set", NIC, "up"]);
        run(&["ip", "-n", &b, "link", "set", FAR, "up"]);
        run(&["mkdir", "-p", "/var/lib/linkd"]);
        for (tag, seed) in [("a", SEED_A), ("b", SEED_B)] {
            fs::write(directory.join(format!("seed-{tag}")), seed).unwrap();
        }
        // What sysfs says about a NIC with hardware behind it, which a virtual pair has not.
        let nic = directory.join("sys");
        fs::create_dir_all(nic.join("device")).unwrap();
        let index = run(&[
            "ip",
            "netns",
            "exec",
            &a,
            "cat",
            &format!("/sys/class/net/{NIC}/ifindex"),
        ]);
        for (file, contents) in [
            ("ifindex", index.as_str()),
            ("type", "1\n"),
            ("uevent", "INTERFACE=nic0\n"),
            ("speed", "1000\n"),
            ("device/uevent", "DRIVER=example\n"),
        ] {
            fs::write(nic.join(file), contents).unwrap();
        }
        Self { lab, a, b }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.lab.directory.join(name)
    }

    /// Starts both daemons, A first, with `mounts` in A's mount namespace beside the NIC's sysfs.
    fn start(&mut self, mounts: &str) {
        let key = |tag: &str| {
            let bare = self.path(&format!("bare-{tag}.json"));
            let seed = self.path(&format!("seed-{tag}"));
            fs::write(
                &bare,
                config("X", &seed, &self.path("unused"), &[], &[], ""),
            )
            .unwrap();
            public_key(&bare)
        };
        let sides = [
            ("A", "a", vec![], ("B", key("b"))),
            ("B", "b", vec![FAR], ("A", key("a"))),
        ];
        for (machine, tag, interfaces, (peer, key)) in sides {
            let status = self.path(&format!("status-{tag}.json"));
            let path = self.path(&format!("config-{tag}.json"));
            let seed = self.path(&format!("seed-{tag}"));
            fs::write(
                &path,
                config(machine, &seed, &status, &interfaces, &[(peer, &key)], ""),
            )
            .unwrap();
            let log = self.path(&format!("log-{tag}"));
            let (namespace, mounts) = if machine == "A" {
                let nic = format!(
                    "mount --bind {} /sys/devices/virtual/net/{NIC}; {mounts}",
                    self.path("sys").display()
                );
                (self.a.clone(), nic)
            } else {
                (self.b.clone(), String::new())
            };
            self.lab
                .start(machine, &namespace, &mounts, &path, status, log);
        }
    }

    /// Puts a DHCP server on B's end of the cable.
    fn serve_dhcp(&self) -> Helper {
        run(&["ip", "-n", &self.b, "addr", "add", DHCP_SERVER, "dev", FAR]);
        let child = Command::new("ip")
            .args(["netns", "exec", &self.b, "dnsmasq", "--keep-in-foreground"])
            .args(["--conf-file=/dev/null", "--port=0", "--user=root"])
            .args(["--bind-interfaces", &format!("--interface={FAR}")])
            .args([&format!("--dhcp-range={DHCP_RANGE}"), "--pid-file"])
            .arg(format!(
                "--dhcp-leasefile={}",
                self.path("leases").display()
            ))
            .stderr(fs::File::create(self.path("log-dhcp")).unwrap())
            .spawn()
            .unwrap();
        Helper(child)
    }

    /// The IPv4 addresses on A's NIC.
    fn addresses(&self) -> Vec<Ipv4Addr> {
        let addrs: Vec<serde_json::Value> = serde_json::from_str(&run(&[
            "ip", "-n", &self.a, "-j", "addr", "show", "dev", NIC,
        ]))
        .unwrap();
        addrs[0]["addr_info"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["family"] == "inet")
            .map(|i| i["local"].as_str().unwrap().parse().unwrap())
            .collect()
    }

    /// Whether the DHCP server gave out one of the addresses on A's NIC.
    fn has_lease(&self) -> bool {
        let leases = fs::read_to_string(self.path("leases")).unwrap_or_default();
        self.addresses()
            .iter()
            .any(|a| leases.contains(&format!(" {a} ")))
    }
}

#[test]
#[ignore = "needs root, ip, unshare, dnsmasq and dhcpcd; creates network namespaces"]
fn a_lease_that_arrives_during_a_transfer_does_not_interrupt_it() {
    let mut plain = Plain::new("lease");
    plain.start("");
    plain.lab.daemons[0].expect_neighbours(&[(NIC, "B")]);
    plain.lab.daemons[1].expect_neighbours(&[(FAR, "A")]);
    let own = plain.addresses();
    assert!(
        matches!(own.as_slice(), [a] if a.is_link_local()),
        "linkd's address alone: {own:?}"
    );

    // Every address the NIC loses from here on is recorded.
    let changes = plain.path("addresses");
    let _monitor = Helper(
        Command::new("ip")
            .args(["-n", &plain.a, "monitor", "address"])
            .stdout(fs::File::create(&changes).unwrap())
            .spawn()
            .unwrap(),
    );
    let deleted = || fs::read_to_string(&changes).unwrap().contains("Deleted");

    // One connection between the link-local addresses, open until this test ends it.
    let _server = serve(&plain.b);
    let stop = plain.path("stop");
    let to = format!("{}:{PORT}", address_of(&plain.b, FAR));
    let transfer = helper_command(&plain.a, &format!("stream {to} {}", stop.display()))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let start = transmitted(&plain.a, NIC);
    wait_for("the transfer to be running", &plain.lab, || {
        transmitted(&plain.a, NIC) - start > FLOW_BYTES
    });

    // A real server and a real client on the same cable: the client puts the lease on the NIC.
    let _dhcp = plain.serve_dhcp();
    let _client = Helper(
        Command::new("ip")
            .args(["netns", "exec", &plain.a, "dhcpcd", "--nobackground"])
            .args([
                "--ipv4only",
                "--noipv4ll",
                "--noarp",
                "--script",
                "/bin/true",
            ])
            .args(["--config", "/dev/null", NIC])
            .stdout(Stdio::null())
            .stderr(fs::File::create(plain.path("log-client")).unwrap())
            .spawn()
            .unwrap(),
    );
    wait_for("the lease", &plain.lab, || plain.has_lease());

    // The connection goes on well past the lease, and the daemons through many more rounds.
    let leased = transmitted(&plain.a, NIC);
    std::thread::sleep(Duration::from_millis(10 * TICK_MS));
    wait_for("the transfer to go on after the lease", &plain.lab, || {
        transmitted(&plain.a, NIC) - leased > FLOW_BYTES
    });
    plain.lab.daemons[0].expect_neighbours(&[(NIC, "B")]);
    assert!(plain.addresses().contains(&own[0]));
    assert!(plain.has_lease());
    fs::write(&stop, "").unwrap();
    let output = transfer.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "the transfer: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !deleted(),
        "an address was taken away: {}",
        fs::read_to_string(&changes).unwrap()
    );

    // The record would have shown it.
    let cidr = format!("{}/16", own[0]);
    run(&["ip", "-n", &plain.a, "addr", "del", &cidr, "dev", NIC]);
    wait_for("the monitor to see a deletion", &plain.lab, deleted);
}

#[test]
#[ignore = "needs root, ip, unshare, dnsmasq and NetworkManager; creates network namespaces"]
fn a_nic_moved_from_a_peer_to_a_lan_gets_a_lease_from_the_network_manager() {
    let mut plain = Plain::new("move");
    let conf = plain.path("conf.d");
    let profiles = plain.path("profiles");
    fs::create_dir_all(&conf).unwrap();
    fs::create_dir_all(&profiles).unwrap();
    // Some distributions ship a file of this name that has the manager leave every wired NIC alone; an
    // empty one here takes its place.
    fs::write(conf.join("10-globally-managed-devices.conf"), "").unwrap();
    // The manager and linkd share a configuration directory that is not the host's.
    let shared = format!(
        "mount --bind {} /etc/NetworkManager/conf.d;",
        conf.display()
    );
    // An ordinary DHCP profile. It gives up sooner than by default so that the test does not wait.
    let profile = profiles.join("nic0.nmconnection");
    fs::write(
        &profile,
        format!(
            "[connection]\nid=nic0\nuuid=00000000-0000-4000-8000-000000000001\ntype=ethernet\n\
             interface-name={NIC}\nautoconnect-retries=1\n\
             [ipv4]\nmethod=auto\ndhcp-timeout=3\n[ipv6]\nmethod=auto\nra-timeout=3\n"
        ),
    )
    .unwrap();
    run(&["chmod", "600", &profile.to_string_lossy()]);
    let settings = plain.path("NetworkManager.conf");
    fs::write(
        &settings,
        format!(
            "[main]\nplugins=keyfile\nauth-polkit=false\ndns=none\nsystemd-resolved=false\n\
             [device-nic]\nmatch-device=interface-name:{NIC}\nmanaged=1\n"
        ),
    )
    .unwrap();
    let bus = plain.path("bus.conf");
    fs::write(
        &bus,
        format!(
            r#"<busconfig><listen>{}</listen><auth>EXTERNAL</auth><policy context="default"><allow user="*"/><allow own="*"/><allow send_destination="*"/><allow receive_sender="*"/></policy></busconfig>"#,
            bus_address(&plain.lab.directory)
        ),
    )
    .unwrap();
    let _bus = Helper(
        Command::new("dbus-daemon")
            .args(["--nofork", "--nopidfile", "--config-file"])
            .arg(&bus)
            .spawn()
            .unwrap(),
    );
    wait_for("the message bus", &plain.lab, || plain.path("bus").exists());
    // sysfs is read-only there, which tells the manager that no udev describes the interfaces.
    let manager_log = plain.path("log-manager");
    let _manager = Helper(
        Command::new("ip")
            .args(["netns", "exec", &plain.a, "unshare", "-m", "sh", "-c"])
            .arg(format!(
                "set -e; {shared} mount --bind {} /etc/NetworkManager/system-connections; \
                 mkdir -p /run/NetworkManager /var/lib/NetworkManager; \
                 mount -t tmpfs tmpfs /run/NetworkManager; \
                 mount -t tmpfs tmpfs /var/lib/NetworkManager; mount -o remount,ro /sys; \
                 exec NetworkManager --debug --log-level=INFO --config {}",
                profiles.display(),
                settings.display()
            ))
            .env("DBUS_SYSTEM_BUS_ADDRESS", bus_address(&plain.lab.directory))
            .stdout(Stdio::null())
            .stderr(fs::File::create(&manager_log).unwrap())
            .spawn()
            .unwrap(),
    );
    let bus = bus_address(&plain.lab.directory);
    let state = || {
        let output = Command::new("nmcli")
            .args(["-t", "-f", "DEVICE,STATE", "device"])
            .env("DBUS_SYSTEM_BUS_ADDRESS", &bus)
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .find_map(|l| l.strip_prefix("nic0:").map(str::to_owned))
            .unwrap_or_default()
    };
    let expect_state = |wanted: &str| {
        let start = Instant::now();
        while state() != wanted {
            assert!(
                start.elapsed() < DEADLINE,
                "the manager reports nic0 as {:?}, not {wanted}; its log:\n{}",
                state(),
                fs::read_to_string(&manager_log).unwrap()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    expect_state("connecting (getting IP configuration)");

    // The cable leads to a peer. The manager finds no DHCP there and gives up, and linkd takes over.
    let drop_in = conf.join("90-linkd-nic0.conf");
    plain.start(&shared);
    plain.lab.daemons[0].expect_neighbours(&[(NIC, "B")]);
    expect_state("unmanaged");
    assert!(drop_in.exists());
    assert!(plain.addresses().iter().all(Ipv4Addr::is_link_local));

    // The same NIC is cabled to a LAN: no linkd at the far end, and a DHCP server.
    let mut peer = plain.lab.daemons.pop().unwrap();
    peer.child.kill().unwrap();
    peer.child.wait().unwrap();
    run(&["ip", "-n", &plain.b, "link", "set", FAR, "down"]);
    plain.lab.daemons[0].expect_neighbours(&[]);
    run(&["ip", "-n", &plain.b, "addr", "flush", "dev", FAR]);
    let _dhcp = plain.serve_dhcp();
    run(&["ip", "-n", &plain.b, "link", "set", FAR, "up"]);
    expect_state("connected");
    assert!(!drop_in.exists());
    assert!(plain.has_lease());
    assert!(
        plain.addresses().iter().all(|a| !a.is_link_local()),
        "linkd's address is gone: {:?}",
        plain.addresses()
    );

    // And it stays the manager's: linkd does not take a NIC that is in use.
    std::thread::sleep(Duration::from_millis(2 * HANDOVER_MS));
    assert_eq!(state(), "connected");
    assert!(!drop_in.exists());
}

/// How long a daemon leaves a NIC to the network manager once it has given it back.
const HANDOVER_MS: u64 = linkd::handover::HANDOVER_TICKS as u64 * TICK_MS;

/// How many connections a traffic check opens at once, and what each carries. The kernel picks a
/// next hop per connection by a hash of its ports, so all of them on one of two cables has a
/// chance of one in 2^(FLOWS - 1).
const FLOWS: usize = 32;
const FLOW_BYTES: u64 = 256 * 1024;
const PORT: u16 = 41700;

/// What this test binary does when a test starts it again inside a namespace: `serve` answers
/// each connection with the number of bytes it received, and `send <address>` opens [`FLOWS`]
/// connections there and checks each answer. `stream <address> <file>` sends over one connection
/// until the file exists, and checks the answer.
const ROLE: &str = "LINKD_NETNS_ROLE";

/// A process that is stopped when the test is done with it.
struct Helper(Child);

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// This test binary in a namespace, running only [`helper`] in the given role.
fn helper_command(namespace: &str, role: &str) -> Command {
    let mut command = Command::new("ip");
    command
        .args(["netns", "exec", namespace])
        .arg(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "helper", "--nocapture"])
        .env(ROLE, role);
    command
}

/// Starts the server and returns once it accepts connections.
fn serve(namespace: &str) -> Helper {
    let child = helper_command(namespace, "serve")
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while !run(&["ip", "netns", "exec", namespace, "ss", "-Hltn"]).contains(&format!(":{PORT} ")) {
        assert!(start.elapsed() < DEADLINE, "the server never listened");
        std::thread::sleep(Duration::from_millis(100));
    }
    Helper(child)
}

fn send(namespace: &str, to: &str) {
    let output = helper_command(namespace, &format!("send {to}"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "sending to {to}: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[ignore = "needs root, ip and unshare; creates network namespaces"]
fn a_revert_undoes_the_older_changes_though_a_cable_has_gone_since() {
    for role in ["revert unplugged", "revert replugged"] {
        let output = Command::new("unshare")
            .args(["--net", "--mount", "sh", "-c"])
            .arg(r#"set -e; mkdir -p /var/lib/linkd; mount -t tmpfs tmpfs /var/lib/linkd; exec "$0" "$@""#)
            .arg(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "helper", "--nocapture"])
            .env(ROLE, role)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{role}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

/// Makes every kind of change linkd makes to addresses, routes and forwarding on two cables, takes
/// one cable away and reverts. A cable that is plugged in again is a new interface, which has
/// neither the address nor the routes of the one before it.
fn revert_after_a_cable_went(replugged: bool) {
    const FORWARDING: &str = "net.ipv4.ip_forward";
    let plug = |cable: &str| {
        let far = format!("{cable}p");
        run(&[
            "ip", "link", "add", cable, "type", "veth", "peer", "name", &far,
        ]);
        run(&["ip", "link", "set", cable, "up"]);
        run(&["ip", "link", "set", &far, "up"]);
    };
    plug("stays");
    plug("goes");
    let before = run(&["sysctl", "-n", FORWARDING]);
    let mut backend = LinuxBackend::new(Host, "machine");
    let hop = |last: u8, interface: &str| NextHop {
        via: Ipv4Addr::new(169, 254, 9, last),
        interface: interface.to_owned(),
    };
    let route = |last: u8, hop: &NextHop| RouteEntry {
        destination: Ipv4Addr::new(169, 254, 80, last),
        via: hop.via,
        interface: hop.interface.clone(),
    };
    let (stays, goes) = (hop(1, "stays"), hop(2, "goes"));
    let spread = SpreadRoute {
        destination: Ipv4Addr::new(169, 254, 81, 1),
        hops: vec![stays.clone(), goes.clone()],
    };
    let changes = [
        Action::SetForwarding {
            enabled: before.trim() != "1",
        },
        Action::AssignLinkLocal {
            interface: "stays".into(),
        },
        Action::AddRoute(route(1, &stays)),
        Action::AssignLinkLocal {
            interface: "goes".into(),
        },
        Action::AddRoute(route(2, &goes)),
        Action::AddRoute(route(3, &goes)),
        Action::RemoveRoute(route(3, &goes)),
        Action::AddSpreadRoute(spread.clone()),
        Action::RemoveSpreadRoute(spread.clone()),
        Action::AddSpreadRoute(spread),
    ];
    for change in &changes {
        backend.apply(change).unwrap();
    }
    assert_ne!(run(&["sysctl", "-n", FORWARDING]), before);
    run(&["ip", "link", "del", "goes"]);
    if replugged {
        plug("goes");
    }

    let reverted = journal::revert(&mut Host, &mut backend, link_linux::JOURNAL_PATH);
    assert_eq!(reverted, Ok(changes.len()));
    assert_eq!(run(&["sysctl", "-n", FORWARDING]), before);
    assert_eq!(run(&["ip", "-4", "-o", "addr", "show", "dev", "stays"]), "");
    assert_eq!(
        run(&["ip", "route", "show", "proto", link_linux::ROUTE_PROTOCOL]),
        ""
    );
}

/// The bytes an interface has sent.
fn transmitted(namespace: &str, interface: &str) -> u64 {
    let links: Vec<serde_json::Value> = serde_json::from_str(&run(&[
        "ip", "-n", namespace, "-s", "-j", "link", "show", "dev", interface,
    ]))
    .unwrap();
    links[0]["stats64"]["tx"]["bytes"].as_u64().unwrap()
}

#[test]
#[ignore = "a part of the other tests, which start it inside a namespace"]
fn helper() {
    let Ok(role) = std::env::var(ROLE) else {
        return;
    };
    match role.split(' ').collect::<Vec<_>>().as_slice() {
        ["revert", cable] => revert_after_a_cable_went(*cable == "replugged"),
        ["serve"] => {
            let listener = TcpListener::bind(("0.0.0.0", PORT)).unwrap();
            for connection in listener.incoming() {
                std::thread::spawn(move || {
                    let mut connection = connection.unwrap();
                    let received = std::io::copy(&mut connection, &mut std::io::sink()).unwrap();
                    connection.write_all(&received.to_be_bytes()).unwrap();
                });
            }
        }
        ["stream", to, stop] => {
            let mut connection = TcpStream::connect(to).unwrap();
            connection.set_write_timeout(Some(DEADLINE)).unwrap();
            connection.set_read_timeout(Some(DEADLINE)).unwrap();
            let chunk = [0; 16 * 1024];
            let mut sent = 0u64;
            while !Path::new(stop).exists() {
                connection.write_all(&chunk).unwrap();
                sent += chunk.len() as u64;
                std::thread::sleep(Duration::from_millis(1));
            }
            connection.shutdown(Shutdown::Write).unwrap();
            let mut answer = [0; 8];
            connection.read_exact(&mut answer).unwrap();
            assert_eq!(u64::from_be_bytes(answer), sent);
        }
        ["send", to] => {
            let flows: Vec<_> = (0..FLOWS)
                .map(|_| {
                    let to = (*to).to_owned();
                    std::thread::spawn(move || {
                        let mut connection = TcpStream::connect(to).unwrap();
                        let size = usize::try_from(FLOW_BYTES).unwrap();
                        connection.write_all(&vec![0; size]).unwrap();
                        connection.shutdown(Shutdown::Write).unwrap();
                        let mut answer = [0; 8];
                        connection.read_exact(&mut answer).unwrap();
                        assert_eq!(u64::from_be_bytes(answer), FLOW_BYTES);
                    })
                })
                .collect();
            for flow in flows {
                flow.join().unwrap();
            }
        }
        other => panic!("no such role: {other:?}"),
    }
}
