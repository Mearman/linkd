class Linkd < Formula
  desc "Configures, troubleshoots and maintains direct Thunderbolt, USB and LAN links between machines"
  homepage "https://github.com/Mearman/linkd"
  version "0.15.0"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.15.0/linkd-v0.15.0-aarch64-apple-darwin.tar.gz"
      sha256 "144eaf10a3a3ac59eb59e1be469532e2da3816ee16e0f2b9ff907f4aa766460c"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.15.0/linkd-v0.15.0-x86_64-apple-darwin.tar.gz"
      sha256 "ad6ac0d0d58945e5f551a3f39b6e64e6430633662382bdb839eacde3dc6a7c80"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.15.0/linkd-v0.15.0-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "3716e4163f2840276afec263ea05e5b5f9e71596b5961efb27e2896e75a1fe34"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.15.0/linkd-v0.15.0-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "832f0956d57319203f0d5d2f5c728bc63d4fa5aa6ba979bc499982099cd1bc62"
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
