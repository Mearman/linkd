//! Wires `linkctl` to the backend for the operating system it runs on.

use link_host::Host;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut host = Host;

    #[cfg(target_os = "macos")]
    let (mut backend, journal_path) = (link_macos::MacBackend::new(Host), link_macos::JOURNAL_PATH);
    #[cfg(target_os = "linux")]
    let (mut backend, journal_path) = (
        link_linux::LinuxBackend::new(Host, machine_id()),
        link_linux::JOURNAL_PATH,
    );
    #[cfg(windows)]
    let (mut backend, journal_path) = (
        link_windows::WindowsBackend::new(Host),
        link_windows::JOURNAL_PATH,
    );

    match linkctl::run(&args, &mut backend, &mut host, journal_path) {
        Ok(out) => {
            print!("{out}");
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("linkctl: {message}");
            ExitCode::FAILURE
        }
    }
}

/// The machine id that makes a host's link-local addresses distinct from its peers'.
#[cfg(target_os = "linux")]
fn machine_id() -> String {
    use link_core::system::System;
    Host.read("/etc/machine-id")
        .map(|id| id.trim().to_owned())
        .expect("/etc/machine-id exists on a systemd host")
}
