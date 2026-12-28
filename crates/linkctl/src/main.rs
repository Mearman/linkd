//! Wires `linkctl` to the backend for the operating system it runs on.

use link_host::Host;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut host = Host;

    if args == ["--version"] {
        println!("linkctl {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    if args.first().map(String::as_str) == Some("notify") {
        return notify(&args[1..], &mut host);
    }
    if args.first().map(String::as_str) == Some("measure") {
        let rest: Vec<&str> = args[1..].iter().map(String::as_str).collect();
        return report(linkctl::measure::run(&rest, &mut host));
    }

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

    report(linkctl::run(&args, &mut backend, &mut host, journal_path))
}

/// The machine id that makes a host's link-local addresses distinct from its peers'.
#[cfg(target_os = "linux")]
fn machine_id() -> String {
    use link_core::system::System;
    Host.read("/etc/machine-id")
        .map(|id| id.trim().to_owned())
        .expect("/etc/machine-id exists on a systemd host")
}

/// `linkctl notify ...`: the per-user notifier, which exists for macOS only.
#[cfg(target_os = "macos")]
fn notify(args: &[String], host: &mut Host) -> ExitCode {
    let home = match std::env::var("HOME") {
        Ok(home) => home,
        Err(error) => {
            eprintln!("linkctl: HOME: {error}");
            return ExitCode::FAILURE;
        }
    };
    let program = match std::env::current_exe() {
        Ok(path) => path.to_string_lossy().into_owned(),
        Err(error) => {
            eprintln!("linkctl: cannot find this program: {error}");
            return ExitCode::FAILURE;
        }
    };
    let environment = linkctl::notify::Environment {
        status_file: link_status::DEFAULT_PATH.to_owned(),
        notified_file: format!("{home}/Library/Application Support/linkd/notified"),
        agent_plist: format!(
            "{home}/Library/LaunchAgents/{}.plist",
            linkctl::notify::LABEL
        ),
        program,
    };
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    report(linkctl::notify::run(&args, host, &environment))
}

#[cfg(not(target_os = "macos"))]
fn notify(_: &[String], _: &mut Host) -> ExitCode {
    eprintln!("linkctl: notify is implemented for macOS only");
    ExitCode::FAILURE
}

fn report(result: Result<String, String>) -> ExitCode {
    match result {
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
