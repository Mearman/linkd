# Packaging

The release workflow (`.github/workflows/release.yml`) builds `linkd` and `linkctl` for macOS and Linux on both architectures when a `v*` tag is pushed, and attaches each archive and its SHA-256 to the release.

## Homebrew

A formula in a tap repository (`homebrew-<name>`) points at those archives, one `url` and `sha256` per platform, and installs both binaries. Starting it as a service needs root, because linkd changes network configuration: `sudo brew services start linkd`. A private repository needs `HOMEBREW_GITHUB_API_TOKEN` to tap and download.

## Scoop

A Scoop bucket needs a Windows build, and linkd has macOS and Linux backends only, so there is no Scoop package until a Windows backend exists.

## What the package does not contain

The per-machine configuration and the signing key seed. Create them with the Ansible role, not the package.

## Homebrew without a separate tap

`Formula/linkd.rb` lives in this repository, so it can be tapped by URL: `brew tap Mearman/linkd https://github.com/Mearman/linkd`, then `brew install linkd`. The release job's `formula` step generates it from `packaging/formula.sh` and the attached checksums, and commits it to the default branch. Until the first release there is no `Formula/linkd.rb`, and tapping finds no formula.
