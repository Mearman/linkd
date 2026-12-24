class Linkd < Formula
  desc "Configures, troubleshoots and maintains direct Thunderbolt, USB and LAN links between machines"
  homepage "https://github.com/Mearman/linkd"
  version "0.7.0"

  on_macos do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.7.0/linkd-v0.7.0-aarch64-apple-darwin.tar.gz"
      sha256 "7c187b5517c586f23fe4cb4e9289bc44c050e3208f04b98ea1a8287ea79c5fe5"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.7.0/linkd-v0.7.0-x86_64-apple-darwin.tar.gz"
      sha256 "5522ef387bb2ac0dda3b0f6133a4127d69b460347fe30788796a98e6f9fd9cd5"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.7.0/linkd-v0.7.0-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "cd0c81540f19947f184de0be1972e0eb8f1f36f4ae0fa33c03db17e9f4d5b0ce"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.7.0/linkd-v0.7.0-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "a7c889e1c4ad1841fa9b94919c8d6b19e739deacc55836e805d8012c00e2984b"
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
