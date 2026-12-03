#!/bin/sh
# Checks next-version.sh against throwaway repositories. Touches nothing else.
set -eu
script="$(cd "$(dirname "$0")" && pwd)/next-version.sh"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

fail() { echo "FAIL: $1" >&2; exit 1; }

repo() {
  rm -rf "$work/r" && mkdir "$work/r" && cd "$work/r"
  git init -q . && git config user.email t@example.com && git config user.name t \
    && git config tag.gpgsign false && git config commit.gpgsign false
}
tag() { git tag -a "$1" -m "$1"; }
commit() { git commit -q --allow-empty -m "$1"; }
expect() {
  got=$(sh "$script" "$work/r")
  [ "$got" = "$1" ] || fail "$2: expected '$1', got '$got'"
}

repo; commit "feat: first"; expect 0.1.0 "no tag, a feature starts at 0.1.0"
repo; commit "chore: setup"; expect "" "no tag, only a chore releases nothing"
repo; commit "fix: a bug"; expect 0.0.1 "no tag, a fix is a patch"

repo; commit "feat: a"; tag v1.2.3
commit "docs: words"; commit "ci: pipeline"; commit "chore: tidy"; commit "test: more"
expect "" "types that do not release"
commit "fix: bug"; expect 1.2.4 "a fix"
commit "perf: faster"; expect 1.2.4 "a fix and a perf are still one patch"
commit "feat(core): new"; expect 1.3.0 "a feature beats a fix, and a scope is allowed"
commit "feat!: break"; expect 2.0.0 "a bang is a major"
repo; commit "feat: a"; tag v1.2.3; git commit -q --allow-empty -m "refactor: x" -m "BREAKING CHANGE: the config format changed"
expect 2.0.0 "a footer is a major"
repo; commit "feat: a"; tag v0.9.9; commit "fix: x"; tag v0.9.10; commit "fix: y"
expect 0.9.11 "versions compare as numbers and the newest tag is used"
repo; commit "feat: a"; tag v1.0.0; commit "Merge pull request 12 from x"; commit "random message"
expect "" "unconventional subjects release nothing"
echo ok
