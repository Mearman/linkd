class Linkd < Formula
  desc "Configures, troubleshoots and maintains direct Thunderbolt, USB and LAN links between machines"
  homepage "https://github.com/Mearman/linkd"
  version "0.12.0"

  on_macos do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.12.0/linkd-v0.12.0-aarch64-apple-darwin.tar.gz"
      sha256 "0540808a1c5b85e618d63c723a6bd3190a91ad6861e28e40d8bdafa53be1ef5d"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.12.0/linkd-v0.12.0-x86_64-apple-darwin.tar.gz"
      sha256 "aabaff26ce7b55ff2e53b182ac9cd288522fc60d538a1088b8365f1be49a2fe2"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.12.0/linkd-v0.12.0-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "025aae5fbe09aa5f9c225da06a92c21728501e2313ddf72f974a05b46b46153f"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.12.0/linkd-v0.12.0-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "5cb692ef24b47708dff9001c3fac162aac629a28d3e0ed6337d690431e9ebd61"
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
