class Linkd < Formula
  desc "Configures, troubleshoots and maintains direct Thunderbolt, USB and LAN links between machines"
  homepage "https://github.com/Mearman/linkd"
  version "0.4.0"

  on_macos do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.4.0/linkd-v0.4.0-aarch64-apple-darwin.tar.gz"
      sha256 "d46b1bfec227099160c4989f8de632704e4446c3548dc1b3a840d9b358137e42"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.4.0/linkd-v0.4.0-x86_64-apple-darwin.tar.gz"
      sha256 "e0b34187886ac6c81fa41882001f04ae98b3ad5248914914dcf6a773ca616852"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.4.0/linkd-v0.4.0-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "532ab94ff05d1a3eaac492277a107e66d42deadc0898d46faed88d0b78153761"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.4.0/linkd-v0.4.0-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "00a996de08eedb2f2a4270833048555b01cbbef5c2ff878e502ed9e82a918422"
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
