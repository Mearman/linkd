class Linkd < Formula
  desc "Configures, troubleshoots and maintains direct Thunderbolt, USB and LAN links between machines"
  homepage "https://github.com/Mearman/linkd"
  version "0.2.0"

  on_macos do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.2.0/linkd-v0.2.0-aarch64-apple-darwin.tar.gz"
      sha256 "5499580bb23e29ff66ce02d2b5ab6a562792bfbaf0334eacc9e850ca1686d48b"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.2.0/linkd-v0.2.0-x86_64-apple-darwin.tar.gz"
      sha256 "675234f14fa5d9e8db7b6a618a9d62b9db30bcd61556598a79968de16cd7fd08"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.2.0/linkd-v0.2.0-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "e26508696bfe5ed7244b3f4262556bd2b24e18e8dbc1f457a1ae160e8ffba887"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.2.0/linkd-v0.2.0-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "4e93eff414dca92d0cad7c4c9cae1d161ef157300dff82da8c796ba351635f3f"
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
