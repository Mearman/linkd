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
    use link_macos::MacBackend;

    const CABLES: [(&str, &str); 2] = [("feth70", "feth71"), ("feth72", "feth73")];

    /// Two pairs of joined virtual Ethernet interfaces, removed at the end.
    struct Cables;

    fn unplug((near, far): (&str, &str)) {
        for interface in [near, far] {
            let _ = Host.run(&["ifconfig", interface, "destroy"]);
        }
    }

    impl Cables {
        fn plug() -> Self {
            let cables = Cables;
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
        // gateway routes above do, but one of those addresses cannot have both cables.
        let both = backend.apply(&Action::AddRoute(route([169, 254, 80, 1], far, second)));
        assert!(both.is_err(), "a destination has one gateway");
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
