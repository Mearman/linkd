//! The `linkd` process: reads its configuration, opens the UDP transport and runs the loop.
//!
//! Starting this configures network interfaces and joins multicast groups on a real host, so it is
//! never run from tests.

use link_core::probe::Sample;
use link_core::reconcile::Backend;
use link_core::system::System;
use link_host::Host;
use linkd::Node;
use linkd::config::Config;
use linkd::daemon::{Daemon, Prober};
use linkd::runtime::{Clock, Runtime};
use linkd::udp::UdpTransport;
#[cfg(target_os = "linux")]
use linkd::udp::linux_index;
#[cfg(target_os = "macos")]
use linkd::udp::macos_index;
use std::process::ExitCode;
use std::time::{Duration, Instant};

struct Monotonic(Instant);

impl Clock for Monotonic {
    fn now_ms(&self) -> u64 {
        u64::try_from(self.0.elapsed().as_millis()).unwrap_or(u64::MAX)
    }
}

/// Liveness only: a neighbour is reachable while the interface has a peer present, measured at the
/// interface's negotiated speed when the backend reports one. It does not run a throughput test.
struct CarrierProber {
    speeds: std::collections::BTreeMap<String, (bool, u32)>,
}

impl Prober for CarrierProber {
    fn probe(&mut self, interface: &str, _peer: &str) -> Sample {
        match self.speeds.get(interface) {
            Some(&(true, mbps)) => Sample::Reached { mbps },
            _ => Sample::Lost,
        }
    }
}

/// `linkd pubkey <config.json>`: prints the public key peers must pin, from the configured seed.
fn print_public_key(path: &str) -> Result<(), String> {
    let host = Host;
    let config = Config::parse(&host.read(path).ok_or(format!("{path}: cannot read"))?)?;
    let seed = host
        .read(&config.signing_key_file)
        .ok_or(format!("{}: cannot read", config.signing_key_file))?;
    println!("{}", linkd::config::public_key_hex(&seed)?);
    Ok(())
}

fn start() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let first = args
        .next()
        .ok_or("usage: linkd <config.json> | linkd pubkey <config.json>")?;
    if first == "pubkey" {
        return print_public_key(&args.next().ok_or("usage: linkd pubkey <config.json>")?);
    }
    let path = first;
    let host = Host;
    let config = Config::parse(&host.read(&path).ok_or(format!("{path}: cannot read"))?)?;
    let seed = host
        .read(&config.signing_key_file)
        .ok_or(format!("{}: cannot read", config.signing_key_file))?;
    // Peers drop frames not newer than the last they accepted, so a restart resumes above the
    // previous run's sequence numbers: milliseconds since the Unix epoch, each tick of which the
    // node's counter stays well below.
    let epoch_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| format!("clock: {e}"))?
        .as_millis();
    let node = Node::new(
        &config.machine,
        config.signing_key(&seed)?,
        config.peer_keys()?,
    )
    .with_seq_floor(u64::try_from(epoch_ms).map_err(|e| format!("clock: {e}"))?);

    #[cfg(target_os = "macos")]
    let mut backend = link_macos::MacBackend::new(Host);
    #[cfg(target_os = "linux")]
    let mut backend = link_linux::LinuxBackend::new(Host, config.machine.clone());
    #[cfg(windows)]
    let mut backend = link_windows::WindowsBackend::new(Host);

    let inventory = backend.inventory().map_err(|e| e.0)?;
    let mut indexed = Vec::new();
    let mut speeds = std::collections::BTreeMap::new();
    for interface in inventory.interfaces.iter().filter(|i| i.medium.is_some()) {
        #[cfg(target_os = "linux")]
        let index = linux_index(&host, &interface.name);
        #[cfg(target_os = "macos")]
        let index = Host
            .clone()
            .run(&["ifconfig", &interface.name])
            .ok()
            .and_then(|text| macos_index(&text));
        #[cfg(windows)]
        let index = link_windows::adapter_index(&mut Host.clone(), &interface.name).ok();
        let index = index.ok_or(format!("{}: no interface index", interface.name))?;
        indexed.push((interface.name.clone(), index));
        speeds.insert(
            interface.name.clone(),
            (interface.carrier, interface.speed_mbps.unwrap_or(1_000)),
        );
    }
    let transport = UdpTransport::open(&indexed).map_err(|e| format!("transport: {e}"))?;
    let daemon = Daemon::new(node, backend, CarrierProber { speeds });
    let mut runtime = Runtime::new(daemon, transport, Monotonic(Instant::now()), config.tick_ms);
    loop {
        runtime.step().map_err(|e| e.0)?;
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn main() -> ExitCode {
    match start() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("linkd: {message}");
            ExitCode::FAILURE
        }
    }
}
