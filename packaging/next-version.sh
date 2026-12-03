#!/bin/sh
# Prints the next release version (without a leading v) from the conventional commits since the
# last v* tag, or nothing when no commit warrants a release. It follows semantic-release's rules:
# a breaking change bumps the major version, feat the minor, fix and perf the patch, and every
# other type (chore, docs, ci, test, refactor, style, build) releases nothing.
# usage: next-version.sh [repo-dir]   (the repository needs its full history and tags)
set -eu
cd "${1:-.}"

last=$(git describe --tags --abbrev=0 --match 'v[0-9]*' 2>/dev/null || true)
if [ -n "$last" ]; then
  range="$last..HEAD"
  version=${last#v}
else
  range="HEAD"
  version=0.0.0
fi

bump=none
# Each commit is its subject, then its body, then a NUL, so a breaking-change footer is seen.
for commit in $(git log --format='%H' "$range"); do
  subject=$(git log -1 --format='%s' "$commit")
  body=$(git log -1 --format='%b' "$commit")
  type=$(printf '%s' "$subject" | sed -n 's/^\([a-z]*\)\(([^)]*)\)\{0,1\}\(!\{0,1\}\):.*/\1/p')
  bang=$(printf '%s' "$subject" | sed -n 's/^[a-z]*\(([^)]*)\)\{0,1\}!:.*/!/p')
  if [ -n "$bang" ] || printf '%s' "$body" | grep -q '^BREAKING[ -]CHANGE:'; then
    bump=major
  elif [ "$type" = feat ] && [ "$bump" != major ]; then
    bump=minor
  elif { [ "$type" = fix ] || [ "$type" = perf ]; } && [ "$bump" = none ]; then
    bump=patch
  fi
done

[ "$bump" = none ] && exit 0

major=${version%%.*}
rest=${version#*.}
minor=${rest%%.*}
patch=${rest#*.}
case $bump in
  major) printf '%s.0.0\n' $((major + 1)) ;;
  minor) printf '%s.%s.0\n' "$major" $((minor + 1)) ;;
  patch) printf '%s.%s.%s\n' "$major" "$minor" $((patch + 1)) ;;
esac
