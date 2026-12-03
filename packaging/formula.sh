#!/bin/sh
# Prints Formula/linkd.rb for a release tag from the .sha256 files the release job attached.
# usage: formula.sh <tag> <repo-owner/repo> <dir containing the *.tar.gz.sha256 files>
set -eu
tag=$1
repo=$2
dir=$3
sha() { cut -d' ' -f1 "$dir/linkd-$tag-$1.tar.gz.sha256"; }
url() { printf 'https://github.com/%s/releases/download/%s/linkd-%s-%s.tar.gz' "$repo" "$tag" "$tag" "$1"; }
cat <<RUBY
class Linkd < Formula
  desc "Configures, troubleshoots and maintains direct Thunderbolt, USB and LAN links between machines"
  homepage "https://github.com/$repo"
  version "${tag#v}"

  on_macos do
    on_arm do
      url "$(url aarch64-apple-darwin)"
      sha256 "$(sha aarch64-apple-darwin)"
    end
    on_intel do
      url "$(url x86_64-apple-darwin)"
      sha256 "$(sha x86_64-apple-darwin)"
    end
  end

  on_linux do
    on_arm do
      url "$(url aarch64-unknown-linux-gnu)"
      sha256 "$(sha aarch64-unknown-linux-gnu)"
    end
    on_intel do
      url "$(url x86_64-unknown-linux-gnu)"
      sha256 "$(sha x86_64-unknown-linux-gnu)"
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
    assert_match "usage", shell_output("#{bin}/linkctl 2>&1", 1)
  end
end
RUBY
