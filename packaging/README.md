# Packaging

The release workflow (`.github/workflows/release.yml`) builds `linkd` and `linkctl` for every target under `workspace.metadata.sendforth.build` in `Cargo.toml`, and attaches each archive and its SHA-256 to the release.

## Homebrew

A formula in a tap repository (`homebrew-<name>`) points at those archives, one `url` and `sha256` per platform, and installs both binaries. Starting it as a service needs root, because linkd changes network configuration: `sudo brew services start linkd`. A private repository needs `HOMEBREW_GITHUB_API_TOKEN` to tap and download.

## Scoop

`bucket/linkd.json` lives in this repository, which Scoop accepts as a bucket: `scoop bucket add linkd https://github.com/Mearman/linkd`. The release job builds `x86_64-pc-windows-msvc`, zips the binaries and writes the manifest with `sendforth tap`. The Windows backend compiles for that target but has only run against synthetic fixtures, not on a Windows host.

## What the package does not contain

The per-machine configuration and the signing key seed. Create them with the Ansible role, not the package.

## Homebrew without a separate tap

`Formula/linkd.rb` lives in this repository, so it can be tapped by URL: `brew tap Mearman/linkd https://github.com/Mearman/linkd`, then `brew install linkd`. The release job writes it with `sendforth tap` from the attached checksums, and commits it to the default branch. Until the first release there is no `Formula/linkd.rb`, and tapping finds no formula.

## Releases are automatic

Every push to `main` runs `.github/workflows/release.yml`. [sendforth](https://github.com/ExaDev/sendforth) reads the conventional commits since the last `v*` tag and works out the next version: a breaking change (`!` after the type, or a `BREAKING CHANGE:` footer) bumps the major version, `feat` the minor, `fix`, `perf` and `revert` the patch, and every other type releases nothing. With nothing to release the workflow stops. Otherwise it builds every platform and, only if all of them build, creates the GitHub release and its tag at that commit, then commits the Homebrew formula and Scoop manifest for it. The manifest commit is a `chore:` commit, so it releases nothing. `sendforth plan` shows the next release without making it, and its settings are under `workspace.metadata.sendforth` in `Cargo.toml`.

## No other language

`xtask check-pure-rust` runs in CI and rejects every tracked file that its allowlist (`crates/xtask/src/pure_rust.rs`) does not name, so scripts in shell or PowerShell cannot enter the tree. Repository tooling lives in `crates/xtask` and hardware captures in `linkctl capture`.
