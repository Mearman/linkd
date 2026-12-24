//! `linkctl measure`: what parallel cables to one peer carry, recorded for the daemon.
//!
//! `serve` runs on the far machine and `bundle` on this one: it sends data to the server over each
//! cable alone and then over all of them at once, and records the result in the file `linkd`
//! reads (`measurements_file`). Each address names one cable. An IPv6 link-local address with its
//! numeric scope id (`[fe80::1%3]:41644`) pins the transfer to the cable that scope belongs to,
//! which is what makes the figure per cable; an address that routes over any cable measures
//! whichever the host picks.

use link_core::system::System;
use link_measure::{PORT, bundle, record};
use std::net::{SocketAddr, TcpListener};

const USAGE: &str = "usage: linkctl measure <serve [port]|bundle <measurements-file> <peer> <megabytes> <address>...>";

pub fn run(args: &[&str], system: &mut impl System) -> Result<String, String> {
    match args {
        ["serve"] => serve(PORT),
        ["serve", port] => serve(port.parse().map_err(|e| format!("port: {e}"))?),
        ["bundle", file, peer, megabytes, addresses @ ..] if addresses.len() >= 2 => {
            let megabytes: u64 = megabytes.parse().map_err(|e| format!("megabytes: {e}"))?;
            if megabytes == 0 {
                return Err("megabytes must be at least 1".into());
            }
            let members = addresses
                .iter()
                .map(|a| a.parse::<SocketAddr>().map_err(|e| format!("{a}: {e}")))
                .collect::<Result<Vec<_>, _>>()?;
            let measurement = bundle(&members, megabytes * 1_000_000).map_err(|e| e.to_string())?;
            let text = record(system.read(file).as_deref(), peer, &measurement)?;
            system.write(file, &text)?;
            Ok(format!(
                "{peer}: alone {:?} Mbit/s, together {} Mbit/s, {:?}\n",
                measurement.alone,
                measurement.together,
                link_core::bundle::decide(&measurement)
            ))
        }
        ["bundle", ..] => Err("a bundle needs at least two addresses, one per cable".into()),
        _ => Err(USAGE.into()),
    }
}

fn serve(port: u16) -> Result<String, String> {
    let listener = TcpListener::bind(("::", port)).map_err(|e| format!("port {port}: {e}"))?;
    link_measure::serve(&listener).map_err(|e| e.to_string())?;
    Ok(String::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::thread;

    #[derive(Default)]
    struct Files(BTreeMap<String, String>);

    impl System for Files {
        fn read(&self, path: &str) -> Option<String> {
            self.0.get(path).cloned()
        }
        fn write(&mut self, path: &str, contents: &str) -> Result<(), String> {
            self.0.insert(path.into(), contents.into());
            Ok(())
        }
        fn run(&mut self, _: &[&str]) -> Result<String, String> {
            Err("measure runs no commands".into())
        }
    }

    fn server() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        thread::spawn(move || link_measure::serve(&listener));
        address
    }

    #[test]
    fn a_bundle_is_measured_and_recorded_for_the_daemon_to_read() {
        let mut files = Files::default();
        let (a, b) = (server(), server());
        let out = run(&["bundle", "m.json", "B", "1", &a, &b], &mut files).unwrap();
        assert!(out.starts_with("B: alone ["), "{out}");
        let read = link_measure::parse(&files.0["m.json"]).unwrap();
        assert_eq!(read["B"].alone.len(), 2);
    }

    #[test]
    fn a_second_peer_is_added_without_losing_the_first() {
        let mut files = Files::default();
        let (a, b) = (server(), server());
        run(&["bundle", "m.json", "B", "1", &a, &b], &mut files).unwrap();
        run(&["bundle", "m.json", "C", "1", &a, &b], &mut files).unwrap();
        let read = link_measure::parse(&files.0["m.json"]).unwrap();
        assert_eq!(read.keys().collect::<Vec<_>>(), ["B", "C"]);
    }

    #[test]
    fn a_scoped_link_local_address_parses_as_one() {
        let address: SocketAddr = "[fe80::1%3]:41644".parse().unwrap();
        let SocketAddr::V6(v6) = address else {
            panic!("an IPv6 address");
        };
        assert_eq!(v6.scope_id(), 3);
    }

    #[test]
    fn a_single_address_or_a_bad_one_is_refused_and_nothing_is_written() {
        let mut files = Files::default();
        let a = server();
        assert!(run(&["bundle", "m.json", "B", "1", &a], &mut files).is_err());
        assert!(
            run(
                &["bundle", "m.json", "B", "1", &a, "not-an-address"],
                &mut files
            )
            .is_err()
        );
        assert!(run(&["bundle", "m.json", "B", "0", &a, &a], &mut files).is_err());
        assert!(files.0.is_empty());
    }
}
