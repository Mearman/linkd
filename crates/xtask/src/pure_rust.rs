//! Default-reject pure-Rust source guard (`xtask check-pure-rust`).
//!
//! Every tracked file must match an entry of [`ALLOWLIST`]. A file that matches none is rejected, so
//! a new language or tool configuration enters the tree only through a deliberate allowlist edit
//! that a reviewer sees. [`FORBIDDEN_EXTS`] additionally names source languages that are never
//! admissible, so the failure message says why.

use std::path::Path;

/// One admitted class of file. `pattern` is a `/`-separated path relative to the repository root. A
/// segment may contain `*` (any run of characters inside the segment) and a `**` segment matches
/// zero or more whole segments.
pub struct AllowRule {
    pub pattern: &'static str,
    pub reason: &'static str,
}

/// The complete set of admitted files. Matching is case-sensitive.
pub const ALLOWLIST: &[AllowRule] = &[
    AllowRule {
        pattern: "**/*.rs",
        reason: "Rust source",
    },
    AllowRule {
        pattern: "**/Cargo.toml",
        reason: "Cargo manifest",
    },
    AllowRule {
        pattern: "Cargo.lock",
        reason: "Cargo lockfile",
    },
    AllowRule {
        pattern: "rust-toolchain.toml",
        reason: "toolchain pin",
    },
    AllowRule {
        pattern: "LICENSE",
        reason: "licence text",
    },
    AllowRule {
        pattern: ".gitignore",
        reason: "git ignore rules",
    },
    AllowRule {
        pattern: "**/*.md",
        reason: "documentation",
    },
    AllowRule {
        pattern: ".github/workflows/*.yml",
        reason: "GitHub Actions workflows",
    },
    AllowRule {
        pattern: ".github/dependabot.yml",
        reason: "Dependabot configuration",
    },
    AllowRule {
        pattern: "Formula/*.rb",
        reason: "Homebrew formula rendered by `sendforth tap` in the release workflow",
    },
    AllowRule {
        pattern: "bucket/*.json",
        reason: "Scoop manifest rendered by `sendforth tap` in the release workflow",
    },
];

/// Source-language extensions that are never admissible (compared case-insensitively). Default-reject
/// already refuses them; the list exists so the report names the language.
pub const FORBIDDEN_EXTS: &[&str] = &[
    "c", "h", "cc", "cpp", "cxx", "hpp", "m", "mm", "swift", "kt", "kts", "java", "go", "ts",
    "tsx", "js", "mjs", "cjs", "py", "sh", "bash", "ps1", "proto", "udl", "cddl", "cue",
];

fn segment_matches(pattern: &str, text: &str) -> bool {
    match pattern.split_once('*') {
        None => pattern == text,
        Some((head, tail)) => {
            let Some(rest) = text.strip_prefix(head) else {
                return false;
            };
            (0..=rest.len())
                .filter(|&i| rest.is_char_boundary(i))
                .any(|i| segment_matches(tail, &rest[i..]))
        }
    }
}

fn segments_match(pattern: &[&str], path: &[&str]) -> bool {
    match pattern.split_first() {
        None => path.is_empty(),
        Some((&"**", rest)) => (0..=path.len()).any(|i| segments_match(rest, &path[i..])),
        Some((&head, rest)) => match path.split_first() {
            Some((&first, tail)) => segment_matches(head, first) && segments_match(rest, tail),
            None => false,
        },
    }
}

/// Whether the `/`-separated relative path `rel` matches the glob `pattern`.
pub fn path_matches(pattern: &str, rel: &str) -> bool {
    let pattern: Vec<&str> = pattern.split('/').collect();
    let path: Vec<&str> = rel.split('/').collect();
    segments_match(&pattern, &path)
}

/// Why a file is rejected, or `None` when an allowlist entry admits it.
pub fn rejection(rel: &str) -> Option<String> {
    if ALLOWLIST.iter().any(|rule| path_matches(rule.pattern, rel)) {
        return None;
    }
    let ext = Path::new(rel).extension().and_then(|e| e.to_str());
    Some(match ext {
        Some(ext) if FORBIDDEN_EXTS.contains(&ext.to_ascii_lowercase().as_str()) => {
            format!("{rel}: forbidden non-Rust source (.{ext})")
        }
        _ => format!(
            "{rel}: not on the pure-Rust allowlist (add a justified AllowRule in crates/xtask/src/pure_rust.rs)"
        ),
    })
}

/// Every file in `tracked` that the allowlist does not admit, sorted.
pub fn violations<'a>(tracked: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut found: Vec<String> = tracked.into_iter().filter_map(rejection).collect();
    found.sort();
    found
}

/// One line per allowlist entry, for the failure report.
pub fn describe_allowlist() -> Vec<String> {
    ALLOWLIST
        .iter()
        .map(|r| format!("{} ({})", r.pattern, r.reason))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every admitted class once, shaped like the real repository.
    const CORRECT: &[&str] = &[
        "Cargo.toml",
        "Cargo.lock",
        "LICENSE",
        "README.md",
        ".gitignore",
        ".github/workflows/ci.yml",
        ".github/dependabot.yml",
        "Formula/linkd.rb",
        "Formula/README.md",
        "bucket/linkd.json",
        "docs/transport.md",
        "crates/a/Cargo.toml",
        "crates/a/src/lib.rs",
        "crates/a/src/deep/mod.rs",
    ];

    fn with(extra: &str) -> Vec<&str> {
        CORRECT.iter().copied().chain([extra]).collect()
    }

    #[test]
    fn a_correct_tree_passes() {
        assert_eq!(violations(CORRECT.iter().copied()), Vec::<String>::new());
    }

    #[test]
    fn each_forbidden_language_is_rejected_by_name() {
        for ext in FORBIDDEN_EXTS {
            let rel = format!("crates/a/src/seeded.{ext}");
            assert_eq!(
                violations(with(&rel)),
                vec![format!("{rel}: forbidden non-Rust source (.{ext})")]
            );
        }
    }

    #[test]
    fn shell_powershell_and_objective_c_are_rejected_in_any_case() {
        for rel in [
            "scripts/capture.sh",
            "scripts/Install.PS1",
            "a/View.m",
            "a/View.MM",
            "packaging/formula.sh",
        ] {
            let found = violations(with(rel));
            assert_eq!(found.len(), 1, "{found:?}");
            assert!(found[0].contains("forbidden non-Rust source"), "{found:?}");
        }
    }

    #[test]
    fn unknown_files_are_rejected_by_default() {
        for rel in [
            "Makefile",
            "build.gradle",
            "data.yaml",
            "crates/a/notes.txt",
            ".gitattributes",
            "Dockerfile",
            "justfile",
        ] {
            let found = violations(with(rel));
            assert_eq!(found.len(), 1, "{found:?}");
            assert!(
                found[0].starts_with(&format!("{rel}: not on the pure-Rust allowlist")),
                "{found:?}"
            );
        }
    }

    #[test]
    fn admitted_kinds_are_admitted_only_at_their_named_location() {
        for rel in [
            "crates/a/Formula/linkd.rb",
            "scripts/tool.rb",
            "Formula/nested/linkd.rb",
            "crates/a/bucket/linkd.json",
            "package.json",
            "crates/a/dependabot.yml",
            ".github/workflows/nested/ci.yml",
            ".github/workflows/ci.yaml",
            "crates/a/Cargo.lock",
        ] {
            assert_eq!(violations(with(rel)).len(), 1, "{rel}");
        }
    }

    #[test]
    fn the_allowlist_never_admits_a_forbidden_language_anywhere() {
        for ext in FORBIDDEN_EXTS {
            for dir in [
                "",
                "docs/",
                ".github/workflows/",
                "Formula/",
                "bucket/",
                "crates/a/src/",
            ] {
                let rel = format!("{dir}sample.{ext}");
                assert!(rejection(&rel).is_some(), "{rel} must never be admitted");
            }
        }
    }

    #[test]
    fn glob_semantics() {
        assert!(path_matches("**/*.rs", "lib.rs"));
        assert!(path_matches("**/*.rs", "a/b/c.rs"));
        assert!(!path_matches("**/*.rs", "a/b/c.rs.bk"));
        assert!(path_matches("bucket/*.json", "bucket/a.json"));
        assert!(!path_matches("bucket/*.json", "bucket/x/a.json"));
        assert!(path_matches("a/**/b", "a/b"));
        assert!(path_matches("a/**/b", "a/x/y/b"));
    }
}
