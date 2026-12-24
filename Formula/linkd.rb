class Linkd < Formula
  desc "Configures, troubleshoots and maintains direct Thunderbolt, USB and LAN links between machines"
  homepage "https://github.com/Mearman/linkd"
  version "0.11.1"

  on_macos do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.11.1/linkd-v0.11.1-aarch64-apple-darwin.tar.gz"
      sha256 "429708ef19e7e5957ffbfc2f005c7ebfa45346c33b838280b65d8c7413768c13"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.11.1/linkd-v0.11.1-x86_64-apple-darwin.tar.gz"
      sha256 "7dc47b9c01a344ab1fec88165062a16f4c7ca2b4970ef890614d74f8356b4ab1"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.11.1/linkd-v0.11.1-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "0a3112abf302f633f07c51da258f659a1d8ecbc7dcb795f2910fa8d7a2b59182"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.11.1/linkd-v0.11.1-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "b2cf8cf475a8b4967984e5e1e986c9305c7a4e3c2dd9dd77920326caf6dada8c"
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
