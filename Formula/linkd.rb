class Linkd < Formula
  desc "Configures, troubleshoots and maintains direct Thunderbolt, USB and LAN links between machines"
  homepage "https://github.com/Mearman/linkd"
  version "0.14.1"

  on_macos do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.14.1/linkd-v0.14.1-aarch64-apple-darwin.tar.gz"
      sha256 "a44f7d964f64375fa4b55ae12c3e177b67bb29d9f023d588a34b6f08b17d058d"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.14.1/linkd-v0.14.1-x86_64-apple-darwin.tar.gz"
      sha256 "98f9ded083e1bc1caf2018128853538adf12b278fd2043507de4bee9b2958b38"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.14.1/linkd-v0.14.1-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "a4175b5619e162d2292769c68503681bfac2276b0f799b5ea94b9e71bdb50e7f"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.14.1/linkd-v0.14.1-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "087de7994541f73374d76b521f0b69589fc6452ef2c08cc8f6837b925d85518a"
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
