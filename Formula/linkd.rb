class Linkd < Formula
  desc "Configures, troubleshoots and maintains direct Thunderbolt, USB and LAN links between machines"
  homepage "https://github.com/Mearman/linkd"
  version "0.16.0"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.16.0/linkd-v0.16.0-aarch64-apple-darwin.tar.gz"
      sha256 "6e09e4ba385aec8dd8ed85ecf70db7a9bd98ca4ed83a235a9114e7d31d5ddce2"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.16.0/linkd-v0.16.0-x86_64-apple-darwin.tar.gz"
      sha256 "dc5f8612c0be5bcc7568b18ca4ef43516d989b8572414e027bdd9b18438b42cc"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.16.0/linkd-v0.16.0-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "566351cfc54efe57df6ba30faaa79ba35aa9129accd87767e6ba8d82044d3020"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.16.0/linkd-v0.16.0-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "74c26cb615328d3c59cb5109c3f1bd0d302439d0a1bd88d6bd1179b7008efaa2"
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
