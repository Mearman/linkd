class Linkd < Formula
  desc "Configures, troubleshoots and maintains direct Thunderbolt, USB and LAN links between machines"
  homepage "https://github.com/Mearman/linkd"
  version "0.6.0"

  on_macos do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.6.0/linkd-v0.6.0-aarch64-apple-darwin.tar.gz"
      sha256 "e1c67784a82a5d7f49a280012fd38da92d35efcfa738b4e6c1ec7704115314fe"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.6.0/linkd-v0.6.0-x86_64-apple-darwin.tar.gz"
      sha256 "03b9613766111dda9c3842847b8016b572ea080501e75f82089f2681251e2cde"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.6.0/linkd-v0.6.0-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "6d73b24f1cbad5362696c69392d182fd4ecf1418fd8952f6f6ace2dffd385b4b"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.6.0/linkd-v0.6.0-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "4ca20fa71603fbd6c30fb3cb2d76af57c3f794bbcb4e207247886b0077a3bfa5"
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
