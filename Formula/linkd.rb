class Linkd < Formula
  desc "Configures, troubleshoots and maintains direct Thunderbolt, USB and LAN links between machines"
  homepage "https://github.com/Mearman/linkd"
  version "0.13.2"

  on_macos do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.13.2/linkd-v0.13.2-aarch64-apple-darwin.tar.gz"
      sha256 "7d09ffedfae8ffddc77a5ea85cdf498b8a246a214d96a65d2dd05d53425ca7e8"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.13.2/linkd-v0.13.2-x86_64-apple-darwin.tar.gz"
      sha256 "c4d0b58ffa8e65ef28da621173f03ed1b6555899684d39b6a1c8be3b939076c9"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.13.2/linkd-v0.13.2-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "33e01d4a20ab087bce6f8c1f74a99ea4938bf450049170ed335931a1bbd5f164"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.13.2/linkd-v0.13.2-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "b90bb5218661c819838b9280a12938cde0be0d953e2a8df376428ed92ab05d86"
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
