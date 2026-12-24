class Linkd < Formula
  desc "Configures, troubleshoots and maintains direct Thunderbolt, USB and LAN links between machines"
  homepage "https://github.com/Mearman/linkd"
  version "0.5.0"

  on_macos do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.5.0/linkd-v0.5.0-aarch64-apple-darwin.tar.gz"
      sha256 "b5278665d8b15b89783ef0a5fa7d30b747ae45f5add7249c63740e8c6428f6c9"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.5.0/linkd-v0.5.0-x86_64-apple-darwin.tar.gz"
      sha256 "5bbff70a5e340e8add27fc0f5802bbd175d1c58e6e189c24fb3b2992483feeb5"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.5.0/linkd-v0.5.0-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "0a233a718a572ed917ec83fc3cbda930262daadee68debd8e8f17510cef58574"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.5.0/linkd-v0.5.0-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "517271e1ee40e3f3f3a703986aaecc2a269a6fe66c4851445b5068800153e68d"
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
