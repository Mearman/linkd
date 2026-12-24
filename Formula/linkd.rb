class Linkd < Formula
  desc "Configures, troubleshoots and maintains direct Thunderbolt, USB and LAN links between machines"
  homepage "https://github.com/Mearman/linkd"
  version "0.14.0"

  on_macos do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.14.0/linkd-v0.14.0-aarch64-apple-darwin.tar.gz"
      sha256 "72e219fd631f1409a59fc5d7b4c88d59de8c5a4eddf31d109bdc2ac03f627edc"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.14.0/linkd-v0.14.0-x86_64-apple-darwin.tar.gz"
      sha256 "1b0d2f490478d90dbed62e591d4348810e7988318db969402d19186b416cf1a6"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.14.0/linkd-v0.14.0-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "74ea3eb91208cc2fefae0709e7385aa7b9a4555c198c04ef2a738f2d5e8d938e"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.14.0/linkd-v0.14.0-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "dcd54b52c0d2904cca858ad0e1ddd9e7fd1ef5e0c1d33e5215cc8dec3b4451b6"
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
