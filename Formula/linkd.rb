class Linkd < Formula
  desc "Configures, troubleshoots and maintains direct Thunderbolt, USB and LAN links between machines"
  homepage "https://github.com/Mearman/linkd"
  version "0.1.0"

  on_macos do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.1.0/linkd-v0.1.0-aarch64-apple-darwin.tar.gz"
      sha256 "82e6f1981de4d2045d7a42cad40c0b38036aeb08334f83e3376b8c1540f4ce1e"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.1.0/linkd-v0.1.0-x86_64-apple-darwin.tar.gz"
      sha256 "c9f842b5db456ddf0797d8d0a2899629ff0f6d83311efd5f413bd00209a6d43a"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.1.0/linkd-v0.1.0-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "30a3200656a4bca09cf21bb4b228b162e1d4b8b164d7c90dd69a50c4d9cd61a5"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.1.0/linkd-v0.1.0-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "18cd53205ff3d919439adb4a68a11f061d51d57226b8e3381ee571b2a5b3e6a1"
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
