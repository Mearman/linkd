class Linkd < Formula
  desc "Configures, troubleshoots and maintains direct Thunderbolt, USB and LAN links between machines"
  homepage "https://github.com/Mearman/linkd"
  version "0.11.0"

  on_macos do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.11.0/linkd-v0.11.0-aarch64-apple-darwin.tar.gz"
      sha256 "21fae5515852decfd5272aa5687fe67c54d4b8ad3a76e2b2206b0572b27c2200"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.11.0/linkd-v0.11.0-x86_64-apple-darwin.tar.gz"
      sha256 "9457b31da10ebf0893d35ebc2154faebb7ce80c5dfecadcae761eb06e98ad9b7"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.11.0/linkd-v0.11.0-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "d45ef22b6ec9dd6be92aa6929a16c7a47af83ba8187fe1af49969e7e5b398920"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.11.0/linkd-v0.11.0-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "4ce0d205e78ecad50a2afa8433435438acb9b926e3f855fbdb6f2637a93832bf"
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
