class Linkd < Formula
  desc "Configures, troubleshoots and maintains direct Thunderbolt, USB and LAN links between machines"
  homepage "https://github.com/Mearman/linkd"
  version "0.8.0"

  on_macos do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.8.0/linkd-v0.8.0-aarch64-apple-darwin.tar.gz"
      sha256 "d9e3ab41de52302ba134fc74393e4515eda8d9bc3d6332dcfcc647150cc697e2"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.8.0/linkd-v0.8.0-x86_64-apple-darwin.tar.gz"
      sha256 "29b559157f8fa8594147781449e46a9f351a2f95b8b38d35b5f1e659ff91bb7a"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.8.0/linkd-v0.8.0-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "10e76275ef8913b9a7b872a6c8af8695fb3aa648838eb36fe9fdb2538c4ce3a5"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.8.0/linkd-v0.8.0-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "4f869ffcd82360c20214ecf91d1c3177ed754091362625850ef4798bb0006acf"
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
