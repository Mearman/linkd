//! `linkctl notify`: tells the logged-in user about what the daemon could not fix itself.
//!
//! The daemon runs as root and cannot answer a dialog or show a notification in a user's session,
//! so it publishes its status to a file (`link-status`) and this command, run as the user, reads
//! it. Today that is the macOS accessory that waits for approval: the notification names the step.
//! `notify install` registers the command as a per-user LaunchAgent that runs it periodically.
//!
//! Everything goes through [`System`], so the logic is tested with fakes; showing a real
//! notification and loading a real LaunchAgent need a Mac and a person at it.

use link_core::system::System;
use link_status::Status;
use std::fmt::Write as _;

/// The LaunchAgent label, and the plist's file stem.
pub const LABEL: &str = "io.github.mearman.linkd.notify";

/// Seconds between runs of the one-shot notifier under the LaunchAgent.
pub const INTERVAL_SECONDS: u32 = 30;

const USAGE: &str = "usage: linkctl notify [install|uninstall] [status-file]";

/// Where the notifier reads and writes on this host.
pub struct Environment {
    /// The status file the daemon publishes, unless the command line names another.
    pub status_file: String,
    /// Remembers which accessories the user has already been told about.
    pub notified_file: String,
    /// The LaunchAgent plist `install` writes.
    pub agent_plist: String,
    /// The `linkctl` binary the LaunchAgent runs.
    pub program: String,
}

fn xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The LaunchAgent that runs `program notify [status_file]` at load and every
/// [`INTERVAL_SECONDS`].
pub fn agent_plist(program: &str, status_file: Option<&str>) -> String {
    let mut arguments = format!(
        "    <string>{}</string>\n    <string>notify</string>\n",
        xml(program)
    );
    if let Some(file) = status_file {
        let _ = writeln!(arguments, "    <string>{}</string>", xml(file));
    }
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
         \x20 <key>Label</key>\n\
         \x20 <string>{LABEL}</string>\n\
         \x20 <key>ProgramArguments</key>\n\
         \x20 <array>\n{arguments}  </array>\n\
         \x20 <key>RunAtLoad</key>\n\
         \x20 <true/>\n\
         \x20 <key>StartInterval</key>\n\
         \x20 <integer>{INTERVAL_SECONDS}</integer>\n\
         </dict>\n\
         </plist>\n"
    )
}

/// The arguments that show one notification. The text goes in as arguments after `--`, never
/// spliced into the script: a device name comes from the USB bus and is not trusted.
pub fn notification_argv(title: &str, text: &str) -> Vec<String> {
    [
        "osascript",
        "-e",
        "on run argv",
        "-e",
        "display notification (item 2 of argv) with title (item 1 of argv)",
        "-e",
        "end run",
        "--",
        title,
        text,
    ]
    .map(str::to_owned)
    .to_vec()
}

fn blocked_text(device: &str) -> String {
    format!(
        "{device} is waiting for approval. Approve the accessory prompt, or change Allow accessories to connect in System Settings, Privacy and Security."
    )
}

/// Shows a notification for each blocked accessory the user has not been told about, and records
/// the set now blocked so one that goes away and returns is announced again. A notification that
/// cannot be shown is an error and is not recorded, so the next run tries again.
fn notify_once(
    system: &mut impl System,
    status_file: &str,
    env: &Environment,
) -> Result<String, String> {
    let text = system.read(status_file).ok_or(format!(
        "{status_file}: no status file; is linkd running on this host?"
    ))?;
    let status = Status::from_json(&text)?;
    let told: Vec<String> = system
        .read(&env.notified_file)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect();
    let mut out = String::new();
    for device in status
        .blocked_accessories
        .iter()
        .filter(|d| !told.contains(d))
    {
        let argv = notification_argv("Accessory blocked", &blocked_text(device));
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        system.run(&argv)?;
        let _ = writeln!(out, "notified: {device}");
    }
    let now: String = status
        .blocked_accessories
        .iter()
        .map(|d| format!("{d}\n"))
        .collect();
    if now != told.iter().map(|d| format!("{d}\n")).collect::<String>() {
        system.write(&env.notified_file, &now)?;
    }
    if out.is_empty() {
        out.push_str("nothing new to report\n");
    }
    Ok(out)
}

fn install(
    system: &mut impl System,
    status_file: Option<&str>,
    env: &Environment,
) -> Result<String, String> {
    let uid = system.run(&["id", "-u"])?.trim().to_owned();
    system.write(&env.agent_plist, &agent_plist(&env.program, status_file))?;
    let domain = format!("gui/{uid}");
    // A loaded copy of an earlier version would keep running with the old arguments.
    let _ = system.run(&["launchctl", "bootout", &format!("{domain}/{LABEL}")]);
    system.run(&["launchctl", "bootstrap", &domain, &env.agent_plist])?;
    Ok(format!(
        "installed {}; it runs every {INTERVAL_SECONDS} seconds\n",
        env.agent_plist
    ))
}

fn uninstall(system: &mut impl System, env: &Environment) -> Result<String, String> {
    let uid = system.run(&["id", "-u"])?.trim().to_owned();
    // Not loaded is the state being asked for, so a failure to unload it is not an error.
    let _ = system.run(&["launchctl", "bootout", &format!("gui/{uid}/{LABEL}")]);
    system.run(&["rm", "-f", &env.agent_plist])?;
    Ok(format!("removed {}\n", env.agent_plist))
}

/// Runs a `notify` command. `args` are the arguments after `notify`.
pub fn run(args: &[&str], system: &mut impl System, env: &Environment) -> Result<String, String> {
    match args {
        [] => notify_once(system, &env.status_file, env),
        ["install"] => install(system, None, env),
        ["install", file] => install(system, Some(file), env),
        ["uninstall"] => uninstall(system, env),
        [file] => notify_once(system, file, env),
        _ => Err(USAGE.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[derive(Default)]
    struct Fake {
        files: BTreeMap<String, String>,
        ran: Vec<Vec<String>>,
        failing: Option<&'static str>,
    }

    impl System for Fake {
        fn read(&self, path: &str) -> Option<String> {
            self.files.get(path).cloned()
        }
        fn write(&mut self, path: &str, contents: &str) -> Result<(), String> {
            self.files.insert(path.to_owned(), contents.to_owned());
            Ok(())
        }
        fn run(&mut self, argv: &[&str]) -> Result<String, String> {
            self.ran
                .push(argv.iter().map(|a| (*a).to_owned()).collect());
            if self.failing == Some(argv[0]) {
                return Err(format!("{} failed", argv[0]));
            }
            Ok(if argv == ["id", "-u"] {
                "501\n".into()
            } else {
                String::new()
            })
        }
    }

    fn env() -> Environment {
        Environment {
            status_file: "/status.json".into(),
            notified_file: "/user/notified".into(),
            agent_plist: "/user/agent.plist".into(),
            program: "/opt/bin/linkctl".into(),
        }
    }

    fn with_blocked(fake: &mut Fake, devices: &[&str]) {
        let status = Status {
            blocked_accessories: devices.iter().map(|d| (*d).to_owned()).collect(),
            ..Status::default()
        };
        fake.files.insert("/status.json".into(), status.to_json());
    }

    fn notifications(fake: &Fake) -> Vec<&Vec<String>> {
        fake.ran.iter().filter(|a| a[0] == "osascript").collect()
    }

    #[test]
    fn a_blocked_accessory_is_announced_once_with_the_step_to_take() {
        let mut fake = Fake::default();
        with_blocked(&mut fake, &["Mac"]);
        let out = run(&[], &mut fake, &env()).unwrap();
        assert_eq!(out, "notified: Mac\n");
        let shown = notifications(&fake);
        assert_eq!(shown.len(), 1);
        assert!(
            shown[0]
                .last()
                .unwrap()
                .contains("Mac is waiting for approval")
        );
        assert!(
            shown[0]
                .last()
                .unwrap()
                .contains("Allow accessories to connect")
        );
        // The next run, with the same accessory still waiting, says nothing more.
        run(&[], &mut fake, &env()).unwrap();
        assert_eq!(notifications(&fake).len(), 1);
    }

    #[test]
    fn an_accessory_that_leaves_and_returns_is_announced_again() {
        let mut fake = Fake::default();
        with_blocked(&mut fake, &["Mac"]);
        run(&[], &mut fake, &env()).unwrap();
        with_blocked(&mut fake, &[]);
        run(&[], &mut fake, &env()).unwrap();
        with_blocked(&mut fake, &["Mac"]);
        run(&[], &mut fake, &env()).unwrap();
        assert_eq!(notifications(&fake).len(), 2);
    }

    #[test]
    fn a_second_accessory_is_announced_without_repeating_the_first() {
        let mut fake = Fake::default();
        with_blocked(&mut fake, &["Mac"]);
        run(&[], &mut fake, &env()).unwrap();
        with_blocked(&mut fake, &["Mac", "Dock"]);
        let out = run(&[], &mut fake, &env()).unwrap();
        assert_eq!(out, "notified: Dock\n");
    }

    #[test]
    fn nothing_blocked_shows_nothing() {
        let mut fake = Fake::default();
        with_blocked(&mut fake, &[]);
        assert_eq!(
            run(&[], &mut fake, &env()).unwrap(),
            "nothing new to report\n"
        );
        assert!(notifications(&fake).is_empty());
    }

    #[test]
    fn a_notification_that_cannot_be_shown_is_an_error_and_is_tried_again_next_run() {
        let mut fake = Fake::default();
        with_blocked(&mut fake, &["Mac"]);
        fake.failing = Some("osascript");
        assert!(run(&[], &mut fake, &env()).is_err());
        assert!(!fake.files.contains_key("/user/notified"));
        fake.failing = None;
        assert_eq!(run(&[], &mut fake, &env()).unwrap(), "notified: Mac\n");
    }

    #[test]
    fn a_missing_or_malformed_status_file_is_an_error() {
        let mut fake = Fake::default();
        assert!(
            run(&[], &mut fake, &env())
                .unwrap_err()
                .contains("no status file")
        );
        fake.files.insert("/status.json".into(), "not json".into());
        assert!(run(&[], &mut fake, &env()).is_err());
    }

    #[test]
    fn the_device_name_is_an_argument_to_the_script_never_part_of_it() {
        let hostile = "\" & (do shell script \"x\") & \"";
        let argv = notification_argv("title", &blocked_text(hostile));
        assert!(argv[..8].iter().all(|a| !a.contains("do shell script")));
        assert_eq!(
            argv[7], "--",
            "arguments after `--` are never read as options"
        );
        assert!(argv[9].contains(hostile));
    }

    #[test]
    fn a_status_file_named_on_the_command_line_is_the_one_read() {
        let mut fake = Fake::default();
        let status = Status {
            blocked_accessories: vec!["Mac".into()],
            ..Status::default()
        };
        fake.files
            .insert("/elsewhere.json".into(), status.to_json());
        assert_eq!(
            run(&["/elsewhere.json"], &mut fake, &env()).unwrap(),
            "notified: Mac\n"
        );
    }

    #[test]
    fn install_writes_the_agent_and_loads_it_in_the_users_session() {
        let mut fake = Fake::default();
        run(&["install"], &mut fake, &env()).unwrap();
        let plist = &fake.files["/user/agent.plist"];
        assert!(plist.contains(&format!("<string>{LABEL}</string>")));
        assert!(plist.contains("<string>/opt/bin/linkctl</string>\n    <string>notify</string>"));
        assert!(plist.contains(&format!("<integer>{INTERVAL_SECONDS}</integer>")));
        assert!(plist.contains("<key>RunAtLoad</key>\n  <true/>"));
        assert_eq!(
            fake.ran.last().unwrap(),
            &["launchctl", "bootstrap", "gui/501", "/user/agent.plist"]
        );
    }

    #[test]
    fn install_passes_a_named_status_file_to_the_agent_and_escapes_it() {
        let mut fake = Fake::default();
        run(&["install", "/a&b/<s>.json"], &mut fake, &env()).unwrap();
        assert!(
            fake.files["/user/agent.plist"].contains("<string>/a&amp;b/&lt;s&gt;.json</string>")
        );
    }

    #[test]
    fn uninstall_unloads_the_agent_and_removes_its_file() {
        let mut fake = Fake::default();
        run(&["uninstall"], &mut fake, &env()).unwrap();
        assert!(fake.ran.contains(&vec![
            "launchctl".to_owned(),
            "bootout".to_owned(),
            format!("gui/501/{LABEL}")
        ]));
        assert_eq!(fake.ran.last().unwrap(), &["rm", "-f", "/user/agent.plist"]);
    }

    #[test]
    fn an_unknown_form_is_a_usage_error() {
        let mut fake = Fake::default();
        assert!(run(&["a", "b", "c"], &mut fake, &env()).is_err());
    }
}
