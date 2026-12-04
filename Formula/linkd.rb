class Linkd < Formula
  desc "Configures, troubleshoots and maintains direct Thunderbolt, USB and LAN links between machines"
  homepage "https://github.com/Mearman/linkd"
  version "0.0.1"

  on_macos do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.0.1/linkd-v0.0.1-aarch64-apple-darwin.tar.gz"
      sha256 "37e7a26fc1506cd594eb7f0b0e7cea8942e8995a60876eb57835db11ccaaf5c1"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.0.1/linkd-v0.0.1-x86_64-apple-darwin.tar.gz"
      sha256 "865156628bf71b3f4981cabc7c107d097ad3e7875e4c9f2243920b1b6d8b6e2e"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.0.1/linkd-v0.0.1-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "eb1bf60bc78e41d0d485e97eab9de304bc57417a33a6fc1074579741d84d1024"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.0.1/linkd-v0.0.1-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "cacc720d404b17efc73cce3cecd313622de2ce18ac25b85a8b8b7ef179416e68"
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
