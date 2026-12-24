//! The routes the macOS and Windows backends install, read back from the real kernel.
//!
//! The backends are otherwise tested against captured text, which cannot show that a command does
//! what the text assumes. No peer is attached, so this shows which interface the kernel picks and
//! not that a cable carries the traffic (`docs/hardware-verification.md`).
//!
//! It needs root or Administrator and changes the host's interfaces and routes, so it is ignored
//! by default and run explicitly on a disposable machine:
//! `cargo test -p linkd --test kernel_routes -- --ignored`.
#![cfg(any(target_os = "macos", windows))]

use link_core::reconcile::Backend;
use link_core::system::System;
use link_core::{Action, RouteEntry, journal};
use link_host::Host;
use std::net::Ipv4Addr;

fn route(destination: [u8; 4], via: [u8; 4], interface: &str) -> RouteEntry {
    RouteEntry {
        destination: Ipv4Addr::from(destination),
        via: Ipv4Addr::from(via),
        interface: interface.to_owned(),
    }
}

/// The routes the backend reads back as linkd's own, in a stable order.
fn owned(backend: &mut impl Backend) -> Vec<RouteEntry> {
    let mut routes = backend.inventory().unwrap().routes;
    routes.sort();
    routes
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use link_core::{NextHop, SpreadRoute};
    use link_macos::MacBackend;
    use std::collections::BTreeMap;
    use std::net::{TcpStream, UdpSocket};
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};
    use std::sync::{Mutex, MutexGuard, PoisonError};
    use std::time::Duration;

    const CABLES: [(&str, &str); 2] = [("feth70", "feth71"), ("feth72", "feth73")];

    /// The tests share the host's interfaces, routes and journal, so one runs at a time.
    static HOST: Mutex<()> = Mutex::new(());

    /// Two pairs of joined virtual Ethernet interfaces, removed at the end.
    struct Cables {
        _host: MutexGuard<'static, ()>,
    }

    fn unplug((near, far): (&str, &str)) {
        for interface in [near, far] {
            let _ = Host.run(&["ifconfig", interface, "destroy"]);
        }
    }

    impl Cables {
        fn plug() -> Self {
            let cables = Cables {
                _host: HOST.lock().unwrap_or_else(PoisonError::into_inner),
            };
            for (index, (near, far)) in CABLES.iter().enumerate() {
                for argv in [
                    vec!["ifconfig", near, "create"],
                    vec!["ifconfig", far, "create"],
                    vec!["ifconfig", near, "peer", far],
                    vec!["ifconfig", far, "up"],
                    vec![
                        "ifconfig",
                        near,
                        "inet",
                        ["169.254.70.1/16", "169.254.72.1/16"][index],
                        "up",
                    ],
                ] {
                    Host.run(&argv).unwrap();
                }
            }
            cables
        }
    }

    impl Drop for Cables {
        fn drop(&mut self) {
            for cable in CABLES {
                unplug(cable);
            }
        }
    }

    /// The interface the kernel sends traffic for an address out of.
    fn interface_to(address: Ipv4Addr) -> String {
        Host.run(&["route", "-n", "get", &address.to_string()])
            .unwrap()
            .lines()
            .find_map(|line| line.trim().strip_prefix("interface: "))
            .unwrap()
            .to_owned()
    }

    /// Records the packets a `tcpdump` expression selects that arrive at one end of a cable.
    fn record(interface: &str, packets: &str) -> Child {
        Command::new("tcpdump")
            .args(["-n", "-q", "-l", "--immediate-mode", "-i", interface])
            .arg(packets)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    /// How many of the packets that `send` causes and the `tcpdump` expression selects arrive on each
    /// cable, by source port.
    fn arrivals(packets: &str, send: impl FnOnce()) -> [BTreeMap<String, usize>; 2] {
        let recorders = CABLES.map(|(_, far)| record(far, packets));
        std::thread::sleep(Duration::from_secs(2));
        send();
        std::thread::sleep(Duration::from_secs(1));
        recorders.map(|mut recorder| {
            recorder.kill().unwrap();
            let output = recorder.wait_with_output().unwrap();
            let mut ports = BTreeMap::new();
            for line in String::from_utf8_lossy(&output.stdout).lines() {
                // `<time> IP <address>.<port> > <address>.<port>: <protocol and length>`
                let from = line.split(' ').nth(2).unwrap();
                let (_, port) = from.rsplit_once('.').unwrap();
                *ports.entry(port.to_owned()).or_default() += 1;
            }
            ports
        })
    }

    /// Opens `count` connections to an address where nobody answers. macOS asks again after a second,
    /// so each connection sends more than one packet.
    fn connections(address: Ipv4Addr, count: usize) -> [BTreeMap<String, usize>; 2] {
        let openings = format!("tcp[tcpflags] & tcp-syn != 0 and dst host {address}");
        arrivals(&openings, || {
            std::thread::scope(|scope| {
                for _ in 0..count {
                    scope.spawn(|| {
                        let to = (address, 9000).into();
                        TcpStream::connect_timeout(&to, Duration::from_millis(2500)).unwrap_err()
                    });
                }
            });
        })
    }

    /// Sends three datagrams to an address from each of `count` sockets, every socket in turn.
    fn datagrams(address: Ipv4Addr, count: usize) -> [BTreeMap<String, usize>; 2] {
        arrivals(&format!("udp and dst host {address}"), || {
            let sockets: Vec<UdpSocket> = (0..count)
                .map(|_| UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap())
                .collect();
            for _ in 0..3 {
                for socket in &sockets {
                    socket.send_to(b"linkd", (address, 9000)).unwrap();
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        })
    }

    fn filter_status() -> String {
        let info = Host.run(&["pfctl", "-s", "info"]).unwrap();
        info.split_whitespace().nth(1).unwrap().to_owned()
    }

    /// Sends a number of flows to an address and returns the packets of each on each cable.
    type Sender = fn(Ipv4Addr, usize) -> [BTreeMap<String, usize>; 2];

    const SENDERS: [(&str, Sender); 2] = [("TCP", connections), ("UDP", datagrams)];

    /// The peer's address on each cable.
    const PEER: [[u8; 4]; 2] = [[169, 254, 70, 9], [169, 254, 72, 9]];

    /// Routes each of the peer's addresses over its own cable, and returns those routes with a spread
    /// of the first address over both.
    fn pin(backend: &mut MacBackend<Host>) -> (Vec<RouteEntry>, SpreadRoute) {
        let [(first, _), (second, _)] = CABLES;
        let [near, far] = PEER;
        let pins = [route(near, near, first), route(far, far, second)];
        for pin in &pins {
            backend.apply(&Action::AddRoute(pin.clone())).unwrap();
            // Nobody is at the far end to answer for the address. `arp` takes an entry for an address
            // that has a route of its own only when it is told the interface.
            let address = pin.destination.to_string();
            let mac = "02:00:00:00:00:01";
            Host.run(&["arp", "-s", &address, mac, "ifscope", &pin.interface])
                .unwrap();
        }
        let spread = SpreadRoute {
            destination: near.into(),
            hops: pins
                .iter()
                .map(|pin| NextHop {
                    via: pin.via,
                    interface: pin.interface.clone(),
                })
                .collect(),
        };
        (pins.to_vec(), spread)
    }

    #[test]
    #[ignore = "needs root; creates interfaces and changes routes and packet filter rules"]
    fn the_flows_to_one_address_use_both_cables_and_each_keeps_to_its_own() {
        const FLOWS: usize = 32;
        let _cables = Cables::plug();
        let near = PEER[0].into();
        let filter = filter_status();
        let mut backend = MacBackend::new(Host);
        let (pins, spread) = pin(&mut backend);
        for (protocol, send) in SENDERS {
            let [on_first, on_second] = send(near, FLOWS);
            assert_eq!((on_first.len(), on_second.len()), (FLOWS, 0), "{protocol}");
        }

        backend
            .apply(&Action::AddSpreadRoute(spread.clone()))
            .unwrap();
        assert_eq!(backend.inventory().unwrap().spread, [spread]);
        assert_eq!(owned(&mut backend), pins, "the routes stay under the rules");
        for (protocol, send) in SENDERS {
            let [on_first, on_second] = send(near, FLOWS);
            assert_eq!(
                (on_first.len(), on_second.len()),
                (FLOWS / 2, FLOWS / 2),
                "{protocol}: {on_first:?} {on_second:?}"
            );
            assert!(
                on_first.keys().all(|port| !on_second.contains_key(port)),
                "a {protocol} flow changed cables: {on_first:?} {on_second:?}"
            );
            assert!(
                on_first.values().chain(on_second.values()).all(|n| *n > 1),
                "a {protocol} flow sent only one packet, so nothing shows that it keeps to its cable"
            );
        }

        journal::revert(&mut Host, &mut backend, link_macos::JOURNAL_PATH).unwrap();
        assert_eq!(backend.inventory().unwrap().spread, []);
        assert_eq!(owned(&mut backend), []);
        assert_eq!(filter_status(), filter, "the filter is left as it was");
    }

    /// The user's own packet filter rules, loaded after macOS's. The system's rules come back at the end,
    /// with the filter off.
    struct UsersRules {
        file: PathBuf,
    }

    impl UsersRules {
        fn load(rules: &str) -> Self {
            let users = UsersRules {
                file: std::env::temp_dir().join("linkd-users-pf.conf"),
            };
            let system = std::fs::read_to_string("/etc/pf.conf").unwrap();
            std::fs::write(&users.file, format!("{system}\n{rules}\n")).unwrap();
            Host.run(&["pfctl", "-f", users.file.to_str().unwrap()])
                .unwrap();
            users
        }
    }

    impl Drop for UsersRules {
        fn drop(&mut self) {
            let _ = Host.run(&["pfctl", "-d"]);
            let _ = Host.run(&["pfctl", "-f", "/etc/pf.conf"]);
            let _ = std::fs::remove_file(&self.file);
        }
    }

    #[test]
    #[ignore = "needs root; creates interfaces and changes routes and packet filter rules"]
    fn a_revert_leaves_the_filter_on_or_off_and_the_users_rules_as_they_were() {
        let _cables = Cables::plug();
        let far = PEER[1].into();
        let _rules = UsersRules::load(&format!(
            "block drop out quick inet proto udp from any to {far}"
        ));
        // Whether the user's rule is enforced: it blocks what the route sends over the second cable.
        let blocked = || {
            let [on_first, on_second] = datagrams(far, 4);
            assert_eq!(on_first.len(), 0);
            on_second.is_empty()
        };
        let main_rules = || Host.run(&["pfctl", "-s", "rules"]).unwrap();
        let rules = main_rules();
        for on in [false, true] {
            if on {
                Host.run(&["pfctl", "-e"]).unwrap();
            }
            let status = filter_status();
            assert_eq!(status, if on { "Enabled" } else { "Disabled" });
            let mut backend = MacBackend::new(Host);
            let (_, spread) = pin(&mut backend);
            assert_eq!(blocked(), on);
            backend
                .apply(&Action::AddSpreadRoute(spread.clone()))
                .unwrap();
            assert_eq!(backend.inventory().unwrap().spread, [spread]);
            assert!(blocked(), "a filter that is on enforces every rule loaded");

            // The rules of the user's that are loaded outlast the revert, and so does what they do.
            journal::revert(&mut Host, &mut backend, link_macos::JOURNAL_PATH).unwrap();
            assert_eq!(filter_status(), status);
            assert_eq!(main_rules(), rules);
            pin(&mut backend);
            assert_eq!(blocked(), on);
            journal::revert(&mut Host, &mut backend, link_macos::JOURNAL_PATH).unwrap();
        }
    }

    #[test]
    #[ignore = "needs root; creates interfaces and changes routes"]
    fn each_neighbour_and_what_is_behind_it_leaves_by_its_own_cable() {
        let _cables = Cables::plug();
        let [(first, _), (second, _)] = CABLES;
        let (near, far) = ([169, 254, 70, 9], [169, 254, 72, 9]);
        let routes = [
            route(near, near, first),
            route([169, 254, 80, 1], near, first),
            route(far, far, second),
            route([169, 254, 80, 2], far, second),
        ];
        assert_eq!(
            interface_to(near.into()),
            interface_to(far.into()),
            "without routes one interface takes the whole link-local network"
        );
        let mut backend = MacBackend::new(Host);
        assert_eq!(owned(&mut backend), []);
        for wanted in &routes {
            backend.apply(&Action::AddRoute(wanted.clone())).unwrap();
        }
        for wanted in &routes {
            assert_eq!(interface_to(wanted.destination), wanted.interface);
        }
        let mut installed = routes.to_vec();
        installed.sort();
        assert_eq!(owned(&mut backend), installed);
        let refused = backend.apply(&Action::AddRoute(routes[0].clone()));
        assert!(refused.is_err(), "the route is already there");
        // The addresses behind one neighbour can be shared out over its cables, which is what the two
        // gateway routes above do, but one of those addresses cannot have an ordinary route over both.
        let both = backend.apply(&Action::AddRoute(route([169, 254, 80, 1], far, second)));
        assert!(both.is_err(), "a destination has one ordinary route");
        assert_eq!(interface_to([169, 254, 80, 1].into()), first);
        for unwanted in routes {
            backend.apply(&Action::RemoveRoute(unwanted)).unwrap();
        }
        assert_eq!(owned(&mut backend), []);

        // One cable goes with routes of both in the kernel, and the journal holds every change above.
        for wanted in [route(near, near, first), route(far, far, second)] {
            backend.apply(&Action::AddRoute(wanted)).unwrap();
        }
        let journalled = Host.read(link_macos::JOURNAL_PATH).unwrap().lines().count();
        unplug(CABLES[0]);
        let reverted = journal::revert(&mut Host, &mut backend, link_macos::JOURNAL_PATH);
        assert_eq!(reverted, Ok(journalled));
        assert_eq!(owned(&mut backend), []);
    }
}

#[cfg(windows)]
mod windows {
    use super::*;
    use link_core::AddressSource;
    use link_windows::WindowsBackend;

    fn powershell(script: &str) -> String {
        Host.run(&[
            "powershell",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            script,
        ])
        .unwrap()
        .trim()
        .to_owned()
    }

    #[test]
    #[ignore = "needs Administrator; changes addresses and routes"]
    fn linkds_routes_are_told_from_the_ones_windows_keeps_for_the_hosts_own_addresses() {
        // A virtual adapter of the host's own that is up and does not carry the default route, so the
        // host stays reachable. A virtual function under the host's network adapter is no use: IPv4 is
        // unbound from it at a moment of Windows' choosing.
        let adapter = powershell(
            "$uplinks = (Get-NetRoute -DestinationPrefix 0.0.0.0/0).InterfaceIndex; \
             (Get-NetAdapter | Where-Object { $_.Status -eq 'Up' -and $_.InterfaceDescription -like 'Hyper-V Virtual Ethernet Adapter*' -and $_.ifIndex -notin $uplinks } | Select-Object -First 1).Name",
        );
        assert!(!adapter.is_empty(), "no adapter to test with");
        powershell(&format!(
            "New-NetIPAddress -InterfaceAlias '{adapter}' -IPAddress 169.254.70.1 -PrefixLength 16 -PolicyStore ActiveStore"
        ));
        let mut backend = WindowsBackend::new(Host);
        let inventory = backend.inventory().unwrap();
        let interface = inventory.interfaces.iter().find(|i| i.name == adapter);
        let address = interface.and_then(|i| i.address);
        let before = owned(&mut backend);
        let near = [169, 254, 70, 9];
        let routes = [
            route(near, near, &adapter),
            route([169, 254, 80, 1], near, &adapter),
        ];
        for wanted in &routes {
            backend.apply(&Action::AddRoute(wanted.clone())).unwrap();
        }
        let after = owned(&mut backend);
        for unwanted in routes.clone() {
            backend.apply(&Action::RemoveRoute(unwanted)).unwrap();
        }
        let removed = owned(&mut backend);
        // An adapter that is gone cannot be told from one that never was. The route is refused, and
        // its entry is in the journal because it is written first.
        backend.apply(&Action::AddRoute(routes[0].clone())).unwrap();
        let gone = backend.apply(&Action::AddRoute(route(near, near, "linkd-gone")));
        let journalled = Host
            .read(link_windows::JOURNAL_PATH)
            .unwrap()
            .lines()
            .count();
        let reverted = journal::revert(&mut Host, &mut backend, link_windows::JOURNAL_PATH);
        let left = owned(&mut backend);
        powershell(&format!(
            "Remove-NetIPAddress -InterfaceAlias '{adapter}' -IPAddress 169.254.70.1 -Confirm:$false"
        ));
        assert!(
            matches!(address, Some((_, AddressSource::Manual))),
            "every address of the adapter is set by hand, yet it reads as {address:?}"
        );
        assert_eq!(before, [], "the host's own address is no route of linkd's");
        assert_eq!(after, routes);
        assert_eq!(removed, []);
        assert!(gone.is_err(), "there is no such adapter");
        assert_eq!(reverted, Ok(journalled));
        assert_eq!(left, []);
    }
}
