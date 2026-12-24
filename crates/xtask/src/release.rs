//! Release version and package manifests, kept in Rust so the repository tracks no shell script.
//!
//! The version follows semantic-release's rules over the conventional commits since the last `v*`
//! tag: a breaking change bumps the major version (also from `0.x`), `feat` the minor, `fix` and
//! `perf` the patch, and every other type releases nothing.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;

/// The one-line description both manifests carry.
const DESCRIPTION: &str = "Configures, troubleshoots and maintains direct Thunderbolt, USB and LAN links between machines";

/// The release archives the Homebrew formula points at, by target triple.
const FORMULA_TARGETS: [&str; 4] = [
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "aarch64-unknown-linux-gnu",
    "x86_64-unknown-linux-gnu",
];

/// The release archive the Scoop manifest points at.
const SCOOP_TARGET: &str = "x86_64-pc-windows-msvc";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Bump {
    None,
    Patch,
    Minor,
    Major,
}

/// The release type a conventional-commit subject and body call for.
fn bump_for(subject: &str, body: &str) -> Bump {
    let header = subject.split_once(':').map(|(header, _)| header);
    let (kind, bang) = match header {
        Some(header) => {
            let (kind_and_scope, bang) = match header.strip_suffix('!') {
                Some(rest) => (rest, true),
                None => (header, false),
            };
            let (kind, scoped) = match kind_and_scope.split_once('(') {
                Some((kind, rest)) => (kind, rest.strip_suffix(')').filter(|s| !s.contains(')'))),
                None => (kind_and_scope, Some("")),
            };
            // A malformed scope is not a conventional subject at all.
            if scoped.is_none() || !kind.bytes().all(|b| b.is_ascii_lowercase()) {
                ("", false)
            } else {
                (kind, bang)
            }
        }
        None => ("", false),
    };
    let footer = body
        .lines()
        .any(|l| l.starts_with("BREAKING CHANGE:") || l.starts_with("BREAKING-CHANGE:"));
    if bang || footer {
        Bump::Major
    } else if kind == "feat" {
        Bump::Minor
    } else if kind == "fix" || kind == "perf" {
        Bump::Patch
    } else {
        Bump::None
    }
}

/// Applies `bump` to `version`, or `None` when there is nothing to release.
fn bumped(version: &str, bump: Bump) -> Result<Option<String>, String> {
    let mut parts = version.split('.').map(|p| {
        p.parse::<u64>()
            .map_err(|_| format!("not a plain semantic version: {version}"))
    });
    let mut next = || {
        parts
            .next()
            .ok_or_else(|| format!("not a plain semantic version: {version}"))?
    };
    let (major, minor, patch) = (next()?, next()?, next()?);
    if parts.next().is_some() {
        return Err(format!("not a plain semantic version: {version}"));
    }
    Ok(match bump {
        Bump::None => None,
        Bump::Major => Some(format!("{}.0.0", major + 1)),
        Bump::Minor => Some(format!("{major}.{}.0", minor + 1)),
        Bump::Patch => Some(format!("{major}.{minor}.{}", patch + 1)),
    })
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .current_dir(dir)
        // A caller's repository variables (a hook, a worktree) must not redirect the query.
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .args(args)
        .output()
        .map_err(|e| format!("git {}: {e}", args.join(" ")))?;
    if !output.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The next release version (without a leading `v`) from the commits since the last `v*` tag
/// reachable from `HEAD`, or `None` when no commit warrants a release. A repository with no tag
/// starts from `0.0.0`.
pub fn next_version(repo: &Path) -> Result<Option<String>, String> {
    let described = Command::new("git")
        .current_dir(repo)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .args(["describe", "--tags", "--abbrev=0", "--match", "v[0-9]*"])
        .output()
        .map_err(|e| format!("git describe: {e}"))?;
    // `git describe` exits non-zero both when no tag matches and on a real failure; only the first
    // is expected, and it prints the text below.
    let (range, version) = if described.status.success() {
        let tag = String::from_utf8_lossy(&described.stdout).trim().to_owned();
        (
            format!("{tag}..HEAD"),
            tag.trim_start_matches('v').to_owned(),
        )
    } else if String::from_utf8_lossy(&described.stderr).contains("No names found")
        || String::from_utf8_lossy(&described.stderr).contains("No tags can describe")
    {
        ("HEAD".to_owned(), "0.0.0".to_owned())
    } else {
        return Err(format!(
            "git describe failed: {}",
            String::from_utf8_lossy(&described.stderr).trim()
        ));
    };
    let log = git(repo, &["log", "--format=%s%x1f%b%x1e", &range])?;
    let bump = log
        .split('\u{1e}')
        .filter(|record| !record.trim().is_empty())
        .map(|record| {
            let (subject, body) = record.split_once('\u{1f}').unwrap_or((record, ""));
            bump_for(subject.trim(), body)
        })
        .max()
        .unwrap_or(Bump::None);
    bumped(&version, bump)
}

fn checksum(dir: &Path, tag: &str, target: &str, extension: &str) -> Result<String, String> {
    let path = dir.join(format!("linkd-{tag}-{target}.{extension}.sha256"));
    let text = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    text.split_whitespace()
        .next()
        .map(str::to_owned)
        .ok_or_else(|| format!("{}: empty", path.display()))
}

/// The SHA-256 of each Homebrew archive, read from the `.sha256` files the release job attached.
pub fn formula_checksums(dir: &Path, tag: &str) -> Result<BTreeMap<String, String>, String> {
    FORMULA_TARGETS
        .iter()
        .map(|target| Ok(((*target).to_owned(), checksum(dir, tag, target, "tar.gz")?)))
        .collect()
}

/// The SHA-256 of the Scoop archive, read from the `.sha256` file the release job attached.
pub fn scoop_checksum(dir: &Path, tag: &str) -> Result<String, String> {
    checksum(dir, tag, SCOOP_TARGET, "zip")
}

/// `Formula/linkd.rb` for release `tag` of `repo` (`owner/name`). `sums` maps each of
/// [`FORMULA_TARGETS`] to its archive's SHA-256.
pub fn render_formula(
    tag: &str,
    repo: &str,
    sums: &BTreeMap<String, String>,
) -> Result<String, String> {
    let mut hosts = BTreeMap::new();
    for target in FORMULA_TARGETS {
        let sum = sums
            .get(target)
            .ok_or_else(|| format!("no checksum for {target}"))?;
        hosts.insert(
            target,
            format!(
                "url \"https://github.com/{repo}/releases/download/{tag}/linkd-{tag}-{target}.tar.gz\"\n      sha256 \"{sum}\""
            ),
        );
    }
    let version = tag.trim_start_matches('v');
    Ok(format!(
        r##"class Linkd < Formula
  desc "{DESCRIPTION}"
  homepage "https://github.com/{repo}"
  version "{version}"

  on_macos do
    on_arm do
      {arm_mac}
    end
    on_intel do
      {intel_mac}
    end
  end

  on_linux do
    on_arm do
      {arm_linux}
    end
    on_intel do
      {intel_linux}
    end
  end

  def install
    bin.install "linkd", "linkctl"
  end

  # linkd changes network configuration, so it runs as root: sudo brew services start linkd
  service do
    run [opt_bin/"linkd", etc/"linkd/config.json"]
    keep_alive true
    require_root true
  end

  test do
    assert_match "usage", shell_output("#{{bin}}/linkctl 2>&1", 1)
  end
end
"##,
        arm_mac = hosts["aarch64-apple-darwin"],
        intel_mac = hosts["x86_64-apple-darwin"],
        arm_linux = hosts["aarch64-unknown-linux-gnu"],
        intel_linux = hosts["x86_64-unknown-linux-gnu"],
    ))
}

/// `bucket/linkd.json` for release `tag` of `repo` (`owner/name`) whose Windows archive hashes to
/// `hash`.
pub fn render_scoop(tag: &str, repo: &str, hash: &str) -> String {
    let version = tag.trim_start_matches('v');
    format!(
        r#"{{
    "version": "{version}",
    "description": "{DESCRIPTION}",
    "homepage": "https://github.com/{repo}",
    "license": "MIT",
    "architecture": {{
        "64bit": {{
            "url": "https://github.com/{repo}/releases/download/{tag}/linkd-{tag}-{SCOOP_TARGET}.zip",
            "hash": "{hash}",
            "extract_dir": "linkd-{tag}-{SCOOP_TARGET}"
        }}
    }},
    "bin": ["linkd.exe", "linkctl.exe"]
}}
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A throwaway repository with a commit helper.
    struct Repo {
        dir: std::path::PathBuf,
    }

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    impl Repo {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "xtask-release-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir).unwrap();
            let repo = Self { dir };
            repo.git(&["init", "-q", "."]);
            repo.git(&["config", "user.email", "t@example.com"]);
            repo.git(&["config", "user.name", "t"]);
            repo.git(&["config", "tag.gpgsign", "false"]);
            repo.git(&["config", "commit.gpgsign", "false"]);
            repo
        }

        fn git(&self, args: &[&str]) {
            git(&self.dir, args).unwrap();
        }

        fn commit(&self, subject: &str) {
            self.git(&["commit", "-q", "--allow-empty", "-m", subject]);
        }

        fn commit_with_body(&self, subject: &str, body: &str) {
            self.git(&["commit", "-q", "--allow-empty", "-m", subject, "-m", body]);
        }

        fn tag(&self, name: &str) {
            self.git(&["tag", "-a", name, "-m", name]);
        }

        fn next(&self) -> Option<String> {
            next_version(&self.dir).unwrap()
        }
    }

    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn with_no_tag_a_feature_starts_at_0_1_0_a_fix_at_0_0_1_and_a_chore_releases_nothing() {
        let r = Repo::new();
        r.commit("feat: first");
        assert_eq!(r.next().as_deref(), Some("0.1.0"));
        let r = Repo::new();
        r.commit("chore: setup");
        assert_eq!(r.next(), None);
        let r = Repo::new();
        r.commit("fix: a bug");
        assert_eq!(r.next().as_deref(), Some("0.0.1"));
    }

    #[test]
    fn the_bump_follows_the_strongest_commit_since_the_tag() {
        let r = Repo::new();
        r.commit("feat: a");
        r.tag("v1.2.3");
        for subject in ["docs: words", "ci: pipeline", "chore: tidy", "test: more"] {
            r.commit(subject);
        }
        assert_eq!(r.next(), None, "types that do not release");
        r.commit("fix: bug");
        assert_eq!(r.next().as_deref(), Some("1.2.4"));
        r.commit("perf: faster");
        assert_eq!(
            r.next().as_deref(),
            Some("1.2.4"),
            "a fix and a perf are one patch"
        );
        r.commit("feat(core): new");
        assert_eq!(
            r.next().as_deref(),
            Some("1.3.0"),
            "a feature beats a fix, and a scope is allowed"
        );
        r.commit("feat!: break");
        assert_eq!(r.next().as_deref(), Some("2.0.0"), "a bang is a major");
    }

    #[test]
    fn a_breaking_footer_is_a_major_even_on_a_non_releasing_type_and_from_zero_x() {
        let r = Repo::new();
        r.commit("feat: a");
        r.tag("v1.2.3");
        r.commit_with_body("refactor: x", "BREAKING CHANGE: the config format changed");
        assert_eq!(r.next().as_deref(), Some("2.0.0"));
        let r = Repo::new();
        r.commit("feat: a");
        r.tag("v0.4.0");
        r.commit("fix!: x");
        assert_eq!(
            r.next().as_deref(),
            Some("1.0.0"),
            "a breaking change leaves 0.x"
        );
    }

    #[test]
    fn versions_compare_as_numbers_and_the_newest_reachable_tag_is_used() {
        let r = Repo::new();
        r.commit("feat: a");
        r.tag("v0.9.9");
        r.commit("fix: x");
        r.tag("v0.9.10");
        r.commit("fix: y");
        assert_eq!(r.next().as_deref(), Some("0.9.11"));
    }

    #[test]
    fn unconventional_subjects_release_nothing() {
        let r = Repo::new();
        r.commit("feat: a");
        r.tag("v1.0.0");
        r.commit("Merge pull request 12 from x");
        r.commit("random message");
        r.commit("Feat: capitalised is not conventional");
        assert_eq!(r.next(), None);
    }

    #[test]
    fn a_repository_that_is_not_one_is_an_error_not_no_release() {
        let dir = std::env::temp_dir().join(format!("xtask-not-a-repo-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let result = next_version(&dir);
        fs::remove_dir_all(&dir).unwrap();
        assert!(result.is_err(), "{result:?}");
    }

    #[test]
    fn bump_for_reads_scopes_bangs_and_footers() {
        assert_eq!(bump_for("feat(a-b): x", ""), Bump::Minor);
        assert_eq!(bump_for("fix(a)!: x", ""), Bump::Major);
        assert_eq!(bump_for("fix(a: x", ""), Bump::None, "an unclosed scope");
        assert_eq!(bump_for("feat x", ""), Bump::None, "no colon");
        assert_eq!(bump_for("docs: x", "BREAKING-CHANGE: y"), Bump::Major);
        assert_eq!(
            bump_for("docs: x", "mentions BREAKING CHANGE: y"),
            Bump::None
        );
    }

    fn read_tracked(rel: &str) -> String {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        // A Windows checkout may convert the line endings of a tracked file.
        fs::read_to_string(root.join(rel))
            .unwrap()
            .replace("\r\n", "\n")
    }

    /// The value between the first `prefix` and the next `"` in `text`.
    fn quoted_after<'a>(text: &'a str, prefix: &str) -> &'a str {
        let start = text.find(prefix).unwrap() + prefix.len();
        &text[start..start + text[start..].find('"').unwrap()]
    }

    #[test]
    fn rendering_the_tracked_formula_inputs_reproduces_the_tracked_formula() {
        let tracked = read_tracked("Formula/linkd.rb");
        let version = quoted_after(&tracked, "version \"");
        let tag = format!("v{version}");
        let sums: BTreeMap<String, String> = FORMULA_TARGETS
            .iter()
            .map(|target| {
                let url = format!("linkd-{tag}-{target}.tar.gz\"");
                let at = tracked.find(&url).unwrap() + url.len();
                (
                    (*target).to_owned(),
                    quoted_after(&tracked[at..], "sha256 \"").to_owned(),
                )
            })
            .collect();
        let repo = quoted_after(&tracked, "homepage \"https://github.com/");
        assert_eq!(render_formula(&tag, repo, &sums).unwrap(), tracked);
    }

    #[test]
    fn rendering_the_tracked_scoop_inputs_reproduces_the_tracked_manifest() {
        let tracked = read_tracked("bucket/linkd.json");
        let version = quoted_after(&tracked, "\"version\": \"");
        let hash = quoted_after(&tracked, "\"hash\": \"");
        let repo = quoted_after(&tracked, "\"homepage\": \"https://github.com/");
        assert_eq!(render_scoop(&format!("v{version}"), repo, hash), tracked);
    }

    #[test]
    fn a_missing_checksum_is_an_error() {
        assert!(render_formula("v1.0.0", "o/r", &BTreeMap::new()).is_err());
        let dir = std::env::temp_dir().join(format!("xtask-no-sums-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let result = formula_checksums(&dir, "v1.0.0");
        fs::remove_dir_all(&dir).unwrap();
        assert!(result.is_err());
    }

    #[test]
    fn checksums_are_read_from_the_first_field_of_each_sha256_file() {
        let dir = std::env::temp_dir().join(format!("xtask-sums-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        for target in FORMULA_TARGETS {
            fs::write(
                dir.join(format!("linkd-v1.0.0-{target}.tar.gz.sha256")),
                format!("hash-{target}  linkd-v1.0.0-{target}.tar.gz\n"),
            )
            .unwrap();
        }
        fs::write(
            dir.join(format!("linkd-v1.0.0-{SCOOP_TARGET}.zip.sha256")),
            "winhash  x.zip\n",
        )
        .unwrap();
        let sums = formula_checksums(&dir, "v1.0.0").unwrap();
        let scoop = scoop_checksum(&dir, "v1.0.0").unwrap();
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(sums["x86_64-apple-darwin"], "hash-x86_64-apple-darwin");
        assert_eq!(scoop, "winhash");
    }
}
