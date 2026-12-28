//! The `linkd` process: reads its configuration, opens the UDP transport and runs the loop.
//!
//! Starting this configures network interfaces and joins multicast groups on a real host, so it is
//! never run from tests.

use link_core::system::System;
use link_host::Host;
use linkd::Node;
use linkd::config::Config;
use linkd::daemon::{CarrierProber, Daemon};
use linkd::declared::Declared;
use linkd::runtime::{Clock, Runtime};
#[cfg(target_os = "linux")]
use linkd::udp::linux_index;
#[cfg(target_os = "macos")]
use linkd::udp::macos_index;
use linkd::udp::{InterfaceIndex, UdpTransport};
use std::collections::BTreeMap;
use std::process::ExitCode;
use std::time::{Duration, Instant};

struct Monotonic(Instant);

impl Clock for Monotonic {
    fn now_ms(&self) -> u64 {
        u64::try_from(self.0.elapsed().as_millis()).unwrap_or(u64::MAX)
    }
}

/// The kernel index of an interface on this host, read each time it is asked because an interface
/// that is unplugged and plugged in again gets a new one.
struct HostIndex(Host);

impl InterfaceIndex for HostIndex {
    fn index(&mut self, interface: &str) -> Option<u32> {
        #[cfg(target_os = "linux")]
        {
            linux_index(&self.0, interface)
        }
        #[cfg(target_os = "macos")]
        {
            self.0
                .run(&["ifconfig", interface])
                .ok()
                .and_then(|text| macos_index(&text))
        }
        #[cfg(windows)]
        {
            link_windows::adapter_index(&mut self.0, interface).ok()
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
        .ok_or("usage: linkd <config.json> | linkd pubkey <config.json> | linkd --version")?;
    if first == "pubkey" {
        return print_public_key(&args.next().ok_or("usage: linkd pubkey <config.json>")?);
    }
    if first == "--version" {
        println!("linkd {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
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
    let backend = link_macos::MacBackend::new(Host);
    #[cfg(target_os = "linux")]
    let backend = link_linux::LinuxBackend::new(Host, config.machine.clone());
    #[cfg(windows)]
    let backend = link_windows::WindowsBackend::new(Host);

    let backend = Declared::new(backend, config.links.clone());
    let transport = UdpTransport::open(HostIndex(Host)).map_err(|e| format!("transport: {e}"))?;
    let measurements = match &config.measurements_file {
        Some(file) => link_measure::parse(&host.read(file).ok_or(format!("{file}: cannot read"))?)?,
        None => BTreeMap::new(),
    };
    let daemon = Daemon::new(node, backend, CarrierProber::default())
        .with_lan_discovery(config.lan_discovery)
        .with_measurements(measurements);
    let mut runtime = Runtime::new(daemon, transport, Monotonic(Instant::now()), config.tick_ms);
    let mut reported = Vec::new();
    let mut round_failure: Option<String> = None;
    let mut published = None;
    let mut publish_error = None;
    loop {
        runtime.step();
        // Tools on this host read the status file, so it is replaced whenever the status changes. A
        // failure to write it does not stop the daemon, which still serves its links, but is said
        // once per distinct error.
        let status = runtime.status();
        if published.as_ref() != Some(&status) {
            match link_status::publish(&config.status_file, &status) {
                Ok(()) => {
                    published = Some(status);
                    publish_error = None;
                }
                Err(error) if publish_error.as_ref() != Some(&error) => {
                    eprintln!("linkd: {error}");
                    publish_error = Some(error);
                }
                Err(_) => {}
            }
        }
        // A failed round is tried again on the next tick, so say so once per distinct failure.
        let failure = runtime.daemon().round_failure();
        if failure != round_failure.as_deref() {
            if let Some(failure) = failure {
                eprintln!("linkd: {failure}");
            }
            round_failure = failure.map(str::to_owned);
        }
        // An interface the transport cannot serve is retried every tick, so say so once per change.
        if runtime.transport_failures() != reported.as_slice() {
            reported = runtime.transport_failures().to_vec();
            for failure in &reported {
                eprintln!("linkd: {failure}");
            }
        }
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
