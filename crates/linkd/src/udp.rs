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

pub struct UdpTransport {
    socket: UdpSocket,
    by_name: BTreeMap<String, u32>,
    by_index: BTreeMap<u32, String>,
}

impl UdpTransport {
    /// Opens the shared socket, non-blocking, and joins the group on each named interface.
    pub fn open(interfaces: &[(String, u32)]) -> std::io::Result<Self> {
        let socket = UdpSocket::bind(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, PORT, 0, 0))?;
        socket.set_nonblocking(true)?;
        for (_, index) in interfaces {
            socket.join_multicast_v6(&GROUP, *index)?;
        }
        Ok(Self {
            socket,
            by_name: interfaces.iter().cloned().collect(),
            by_index: interfaces.iter().map(|(n, i)| (*i, n.clone())).collect(),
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

impl Transport for UdpTransport {
    fn send(&mut self, interface: &str, bytes: &[u8]) {
        if let Some(&index) = self.by_name.get(interface) {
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
        // Taken from `ifconfig bridge0` on a Mac: the scopeid is hexadecimal.
        let text = "bridge0: flags=8863<UP>\n\tinet6 fe80::14ad:1ae2:d5e:6c30%bridge0 prefixlen 64 secured scopeid 0xd \n\tinet 10.42.0.4 netmask 0xffffff00\n";
        assert_eq!(macos_index(text), Some(13));
        assert_eq!(macos_index("no inet6 here\n"), None);
    }

    #[test]
    fn a_frame_is_attributed_by_the_scope_of_its_source_and_unknown_scopes_are_ignored() {
        // Loopback: a socket on an ephemeral port, no multicast join, so nothing leaves the host.
        let transport = UdpTransport {
            socket: UdpSocket::bind("[::1]:0").unwrap(),
            by_name: Map::from([("bridge0".into(), 13)]),
            by_index: Map::from([(13, "bridge0".into())]),
        };
        let known = SocketAddr::V6(SocketAddrV6::new("fe80::1".parse().unwrap(), 1, 0, 13));
        let unknown = SocketAddr::V6(SocketAddrV6::new("fe80::1".parse().unwrap(), 1, 0, 99));
        assert_eq!(transport.attribute(known), Some("bridge0".into()));
        assert_eq!(transport.attribute(unknown), None);
        assert_eq!(transport.attribute("127.0.0.1:9".parse().unwrap()), None);
    }
}
