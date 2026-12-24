//! The write-ahead journal of applied changes, and reverting them.
//!
//! Each applied action records the commands that undo it. The entry is written before the change
//! is made, so a crash between the write and the change leaves a harmless entry and a crash after
//! the change leaves a way back. [`revert`] undoes the newest entry first.

use crate::reconcile::{Revert, Undo};
use crate::system::System;

const FIELD: char = '\t';
const STEP: char = '\u{1e}';
const ARG: char = '\u{1f}';

/// Builds one command's argument vector.
pub fn command(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|p| (*p).to_owned()).collect()
}

fn encode(undo: &Undo) -> Result<String, String> {
    let description = format!("{:?}", undo.action);
    let steps: Vec<String> = undo
        .steps
        .iter()
        .map(|s| s.join(&ARG.to_string()))
        .collect();
    let line = format!("{description}{FIELD}{}", steps.join(&STEP.to_string()));
    let separators = line.matches(FIELD).count();
    if line.contains('\n')
        || separators != 1
        || undo
            .steps
            .iter()
            .flatten()
            .any(|a| a.contains([STEP, ARG, '\n']))
    {
        return Err(format!(
            "journal entry cannot be encoded safely: {description}"
        ));
    }
    Ok(line)
}

fn decode(line: &str) -> Vec<Vec<String>> {
    let (_, steps) = line.split_once(FIELD).unwrap_or_default();
    steps
        .split(STEP)
        .filter(|s| !s.is_empty())
        .map(|s| s.split(ARG).map(str::to_owned).collect())
        .collect()
}

/// Appends an entry to the journal at `path`. Fails loudly, since a change that cannot be
/// journalled must not be made. An entry equal to the newest one is not repeated: the change it
/// belongs to was refused and is being tried again, and one entry undoes it whichever try succeeds.
pub fn append(system: &mut impl System, path: &str, undo: &Undo) -> Result<(), String> {
    let mut text = system.read(path).unwrap_or_default();
    let entry = encode(undo)?;
    if text.lines().last() == Some(entry.as_str()) {
        return Ok(());
    }
    text.push_str(&entry);
    text.push('\n');
    system.write(path, &text)
}

/// Undoes every journalled entry through the backend that made it, newest entry first, removing each
/// entry once all its steps are done. Stops at the first step that fails and leaves that entry and
/// every older one in place, so a revert can be retried. Returns how many entries were reverted.
pub fn revert(
    system: &mut impl System,
    backend: &mut impl Revert,
    path: &str,
) -> Result<usize, String> {
    let text = system.read(path).unwrap_or_default();
    let mut lines: Vec<&str> = text.lines().collect();
    let mut reverted = 0;
    while let Some(line) = lines.last() {
        for step in decode(line) {
            if let Err(e) = backend.undo(&step) {
                system.write(path, &join(&lines))?;
                return Err(format!("{}: {}", step.join(" "), e.0));
            }
        }
        lines.pop();
        reverted += 1;
    }
    system.write(path, &join(&lines))?;
    Ok(reverted)
}

fn join(lines: &[&str]) -> String {
    lines.iter().map(|l| format!("{l}\n")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Action;
    use crate::reconcile::BackendError;
    use std::collections::BTreeMap;

    #[derive(Default)]
    struct Fake {
        files: BTreeMap<String, String>,
    }

    #[derive(Default)]
    struct Undoing {
        ran: Vec<String>,
        fail_on: Option<String>,
    }

    impl Revert for Undoing {
        fn undo(&mut self, step: &[String]) -> Result<(), BackendError> {
            let line = step.join(" ");
            if self.fail_on.as_deref() == Some(line.as_str()) {
                return Err(BackendError("refused".into()));
            }
            self.ran.push(line);
            Ok(())
        }
    }

    impl System for Fake {
        fn read(&self, path: &str) -> Option<String> {
            self.files.get(path).cloned()
        }
        fn write(&mut self, path: &str, contents: &str) -> Result<(), String> {
            self.files.insert(path.into(), contents.into());
            Ok(())
        }
        fn run(&mut self, argv: &[&str]) -> Result<String, String> {
            Err(format!("the journal runs nothing itself: {argv:?}"))
        }
    }

    fn entry(interface: &str, steps: Vec<Vec<String>>) -> Undo {
        Undo {
            action: Action::AssignLinkLocal {
                interface: interface.into(),
            },
            steps,
        }
    }

    #[test]
    fn a_change_that_is_tried_again_is_journalled_once() {
        let mut fake = Fake::default();
        let mut undoing = Undoing::default();
        let first = entry("a", vec![command(&["undo", "a"])]);
        let second = entry("b", vec![command(&["undo", "b"])]);
        for undo in [&first, &second, &second, &second] {
            append(&mut fake, "/journal", undo).unwrap();
        }
        assert_eq!(revert(&mut fake, &mut undoing, "/journal").unwrap(), 2);
        assert_eq!(undoing.ran, ["undo b", "undo a"]);
    }

    #[test]
    fn revert_runs_newest_first_and_empties_the_journal() {
        let mut fake = Fake::default();
        let mut undoing = Undoing::default();
        append(
            &mut fake,
            "/j",
            &entry(
                "a",
                vec![command(&["undo", "a1"]), command(&["undo", "a2"])],
            ),
        )
        .unwrap();
        append(&mut fake, "/j", &entry("b", vec![command(&["undo", "b"])])).unwrap();
        assert_eq!(revert(&mut fake, &mut undoing, "/j"), Ok(2));
        assert_eq!(undoing.ran, ["undo b", "undo a1", "undo a2"]);
        assert_eq!(fake.files["/j"], "");
        assert_eq!(
            revert(&mut fake, &mut undoing, "/j"),
            Ok(0),
            "a second revert has nothing to do"
        );
    }

    #[test]
    fn a_failing_undo_keeps_that_entry_and_older_ones_for_a_retry() {
        let mut fake = Fake::default();
        let mut undoing = Undoing::default();
        append(&mut fake, "/j", &entry("a", vec![command(&["undo", "a"])])).unwrap();
        append(&mut fake, "/j", &entry("b", vec![command(&["undo", "b"])])).unwrap();
        append(&mut fake, "/j", &entry("c", vec![command(&["undo", "c"])])).unwrap();
        undoing.fail_on = Some("undo b".into());
        assert!(
            revert(&mut fake, &mut undoing, "/j")
                .unwrap_err()
                .contains("undo b")
        );
        assert_eq!(undoing.ran, ["undo c"]);
        assert_eq!(fake.files["/j"].lines().count(), 2);
        undoing.fail_on = None;
        assert_eq!(revert(&mut fake, &mut undoing, "/j"), Ok(2));
        assert_eq!(undoing.ran, ["undo c", "undo b", "undo a"]);
    }

    #[test]
    fn an_argument_that_would_break_the_format_is_refused_before_any_change() {
        let mut fake = Fake::default();
        let bad = entry("a", vec![command(&["undo", "line\nbreak"])]);
        assert!(append(&mut fake, "/j", &bad).is_err());
        assert!(fake.files.is_empty());
    }
}
