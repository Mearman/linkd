class Linkd < Formula
  desc "Configures, troubleshoots and maintains direct Thunderbolt, USB and LAN links between machines"
  homepage "https://github.com/Mearman/linkd"
  version "0.1.1"

  on_macos do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.1.1/linkd-v0.1.1-aarch64-apple-darwin.tar.gz"
      sha256 "f91e0b3a69a99c029a07c8471098880eec10c69b17458aa1cf970c86f69e6cbb"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.1.1/linkd-v0.1.1-x86_64-apple-darwin.tar.gz"
      sha256 "634960774473fecca812e6e1f143e6669495aa72d9ccc71706dbe2ee7d219c53"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.1.1/linkd-v0.1.1-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "dc7595accf03d88fcef51e5e091f297726ec896c11cc091e1ef7d8e7e2ff0ab7"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.1.1/linkd-v0.1.1-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "cd976ea5a6e3939e42c4659b05fe99ca7ff3148ceb7c4d6f03aa020968d6fb57"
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
