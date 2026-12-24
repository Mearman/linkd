//! UDP transport over IPv6 link-local multicast.
//!
//! One socket receives for every interface. A frame is attributed to the interface named by the
//! scope id of its source address, which the kernel sets for link-local sources, so no
//! per-interface binding or `unsafe` is needed. Interface indexes are read through [`System`]:
//! sysfs on Linux and the `scopeid` on the bridge's inet6 line from `ifconfig` on macOS.
//!
//! The index lookup and the frame attribution are tested here. Whether two real hosts exchange
//! frames through their kernels is only shown by running two daemons on cabled hosts.

use crate::runtime::Transport;
use link_core::system::System;
use std::collections::BTreeMap;
use std::net::{Ipv6Addr, SocketAddr, SocketAddrV6, UdpSocket};

/// The link-local multicast group linkd peers join on each interface.
pub const GROUP: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0x6c6b, 0x6401);

/// The UDP port linkd peers use.
pub const PORT: u16 = 41643;

/// The kernel index of a Linux interface, from sysfs.
pub fn linux_index(system: &impl System, interface: &str) -> Option<u32> {
    system
        .read(&format!("/sys/class/net/{interface}/ifindex"))?
        .trim()
        .parse()
        .ok()
}

/// The kernel index of a macOS interface, from the `scopeid` on its inet6 line in `ifconfig`.
pub fn macos_index(ifconfig: &str) -> Option<u32> {
    let line = ifconfig
        .lines()
        .find(|l| l.trim_start().starts_with("inet6 "))?;
    let scope = line
        .split_whitespace()
        .skip_while(|w| *w != "scopeid")
        .nth(1)?;
    u32::from_str_radix(scope.trim_start_matches("0x"), 16).ok()
}

/// Resolves an interface name to the kernel index its link-local scope id carries. A name that
/// resolves to nothing is an interface that is not there, which the transport reports.
pub trait InterfaceIndex {
    fn index(&mut self, interface: &str) -> Option<u32>;
}

/// What bringing the set of joined interfaces to the wanted set takes.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SyncPlan {
    /// Interfaces to join, or to join again because their index changed.
    pub join: Vec<(String, u32)>,
    /// Interfaces no longer wanted, or whose index changed, to leave first.
    pub leave: Vec<(String, u32)>,
    /// Wanted interfaces that have no index.
    pub unresolved: Vec<String>,
}

/// Compares what is joined with what is wanted, each wanted interface paired with its index now.
pub fn plan_sync(joined: &BTreeMap<String, u32>, wanted: &[(String, Option<u32>)]) -> SyncPlan {
    let mut plan = SyncPlan::default();
    for (name, index) in wanted {
        match (index, joined.get(name)) {
            (None, _) => plan.unresolved.push(name.clone()),
            (Some(now), Some(then)) if now == then => {}
            (Some(now), then) => {
                if let Some(then) = then {
                    plan.leave.push((name.clone(), *then));
                }
                plan.join.push((name.clone(), *now));
            }
        }
    }
    for (name, index) in joined {
        if !wanted.iter().any(|(wanted_name, _)| wanted_name == name) {
            plan.leave.push((name.clone(), *index));
        }
    }
    plan
}

pub struct UdpTransport<I: InterfaceIndex> {
    socket: UdpSocket,
    indexer: I,
    joined: BTreeMap<String, u32>,
    by_index: BTreeMap<u32, String>,
}

impl<I: InterfaceIndex> UdpTransport<I> {
    /// Opens the shared socket, non-blocking. It serves no interface until [`Transport::sync`]
    /// names some.
    pub fn open(indexer: I) -> std::io::Result<Self> {
        let socket = UdpSocket::bind(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, PORT, 0, 0))?;
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            indexer,
            joined: BTreeMap::new(),
            by_index: BTreeMap::new(),
        })
    }

    /// The interface a frame from `source` arrived on, if its scope names one linkd serves.
    pub fn attribute(&self, source: SocketAddr) -> Option<String> {
        match source {
            SocketAddr::V6(v6) => self.by_index.get(&v6.scope_id()).cloned(),
            SocketAddr::V4(_) => None,
        }
    }
}

impl<I: InterfaceIndex> Transport for UdpTransport<I> {
    fn sync(&mut self, interfaces: &[String]) -> Vec<String> {
        let wanted: Vec<(String, Option<u32>)> = interfaces
            .iter()
            .map(|name| (name.clone(), self.indexer.index(name)))
            .collect();
        let plan = plan_sync(&self.joined, &wanted);
        let mut failures: Vec<String> = plan
            .unresolved
            .iter()
            .map(|name| format!("{name}: no interface index"))
            .collect();
        for (name, index) in plan.leave {
            // The kernel already dropped the membership of an interface that disappeared, so a
            // failed leave says nothing the next join does not.
            let _ = self.socket.leave_multicast_v6(&GROUP, index);
            self.joined.remove(&name);
            self.by_index.remove(&index);
        }
        for (name, index) in plan.join {
            match self.socket.join_multicast_v6(&GROUP, index) {
                Ok(()) => {
                    self.joined.insert(name.clone(), index);
                    self.by_index.insert(index, name);
                }
                Err(e) => failures.push(format!("{name}: join the multicast group: {e}")),
            }
        }
        failures
    }

    fn send(&mut self, interface: &str, bytes: &[u8]) {
        if let Some(&index) = self.joined.get(interface) {
            // A send that fails (the link just went away) is the same as a frame lost on the
            // wire; the hello and probe cycle recovers or marks the link down.
            let _ = self
                .socket
                .send_to(bytes, SocketAddrV6::new(GROUP, PORT, 0, index));
        }
    }

    fn recv(&mut self) -> Option<(String, Vec<u8>)> {
        let mut buffer = [0u8; 2048];
        loop {
            let (len, source) = self.socket.recv_from(&mut buffer).ok()?;
            if let Some(interface) = self.attribute(source) {
                return Some((interface, buffer[..len].to_vec()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap as Map;

    struct Files(Map<String, String>);
    impl System for Files {
        fn read(&self, path: &str) -> Option<String> {
            self.0.get(path).cloned()
        }
        fn write(&mut self, _: &str, _: &str) -> Result<(), String> {
            Err("read-only".into())
        }
        fn run(&mut self, _: &[&str]) -> Result<String, String> {
            Err("no commands".into())
        }
    }

    #[test]
    fn a_linux_index_is_read_from_sysfs_and_a_missing_interface_has_none() {
        let files = Files(Map::from([(
            "/sys/class/net/enx1/ifindex".into(),
            "7\n".into(),
        )]));
        assert_eq!(linux_index(&files, "enx1"), Some(7));
        assert_eq!(linux_index(&files, "enx2"), None);
    }

    #[test]
    fn a_macos_index_is_the_scopeid_on_the_inet6_line() {
        // As `ifconfig bridge0` prints it on a Mac: the scopeid is hexadecimal.
        let text = "bridge0: flags=8863<UP>\n\tinet6 fe80::1%bridge0 prefixlen 64 secured scopeid 0xd \n\tinet 192.0.2.4 netmask 0xffffff00\n";
        assert_eq!(macos_index(text), Some(13));
        assert_eq!(macos_index("no inet6 here\n"), None);
    }

    #[test]
    fn a_frame_is_attributed_by_the_scope_of_its_source_and_unknown_scopes_are_ignored() {
        // Loopback: a socket on an ephemeral port, no multicast join, so nothing leaves the host.
        struct Nothing;
        impl InterfaceIndex for Nothing {
            fn index(&mut self, _: &str) -> Option<u32> {
                None
            }
        }
        let transport = UdpTransport {
            socket: UdpSocket::bind("[::1]:0").unwrap(),
            indexer: Nothing,
            joined: Map::from([("bridge0".into(), 13)]),
            by_index: Map::from([(13, "bridge0".into())]),
        };
        let known = SocketAddr::V6(SocketAddrV6::new("fe80::1".parse().unwrap(), 1, 0, 13));
        let unknown = SocketAddr::V6(SocketAddrV6::new("fe80::1".parse().unwrap(), 1, 0, 99));
        assert_eq!(transport.attribute(known), Some("bridge0".into()));
        assert_eq!(transport.attribute(unknown), None);
        assert_eq!(transport.attribute("127.0.0.1:9".parse().unwrap()), None);
    }

    fn wanted(items: &[(&str, Option<u32>)]) -> Vec<(String, Option<u32>)> {
        items.iter().map(|(n, i)| ((*n).to_owned(), *i)).collect()
    }

    #[test]
    fn a_sync_joins_what_is_new_leaves_what_is_gone_and_reports_what_has_no_index() {
        let joined = Map::from([("old".to_owned(), 3), ("kept".to_owned(), 4)]);
        let plan = plan_sync(
            &joined,
            &wanted(&[("kept", Some(4)), ("new", Some(9)), ("ghost", None)]),
        );
        assert_eq!(plan.join, vec![("new".to_owned(), 9)]);
        assert_eq!(plan.leave, vec![("old".to_owned(), 3)]);
        assert_eq!(plan.unresolved, vec!["ghost".to_owned()]);
    }

    #[test]
    fn an_interface_recreated_under_the_same_name_is_joined_again_on_its_new_index() {
        let joined = Map::from([("enx1".to_owned(), 7)]);
        let plan = plan_sync(&joined, &wanted(&[("enx1", Some(12))]));
        assert_eq!(plan.leave, vec![("enx1".to_owned(), 7)]);
        assert_eq!(plan.join, vec![("enx1".to_owned(), 12)]);
        assert_eq!(
            plan_sync(&joined, &wanted(&[("enx1", Some(7))])),
            SyncPlan::default()
        );
    }
}
