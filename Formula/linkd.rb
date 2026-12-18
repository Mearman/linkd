class Linkd < Formula
  desc "Configures, troubleshoots and maintains direct Thunderbolt, USB and LAN links between machines"
  homepage "https://github.com/Mearman/linkd"
  version "0.3.0"

  on_macos do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.3.0/linkd-v0.3.0-aarch64-apple-darwin.tar.gz"
      sha256 "e62ff85983018db4bd9e037c39bb734b7ea1c1412fabd08cba9b14eeae5cf2ed"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.3.0/linkd-v0.3.0-x86_64-apple-darwin.tar.gz"
      sha256 "6f380844f932698aff5e10a10cd8afe9426089bd9251735c0728b265c8a065b3"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.3.0/linkd-v0.3.0-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "d7b694036b8fadeb5526bb72a83d9fa8769c53ee9c6b26a59fa6c9f131809509"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.3.0/linkd-v0.3.0-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "055f8f80678a031c73261e8b3799d24dc301454818b6872874e6cc127f80f8e4"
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
