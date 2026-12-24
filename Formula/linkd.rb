class Linkd < Formula
  desc "Configures, troubleshoots and maintains direct Thunderbolt, USB and LAN links between machines"
  homepage "https://github.com/Mearman/linkd"
  version "0.13.0"

  on_macos do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.13.0/linkd-v0.13.0-aarch64-apple-darwin.tar.gz"
      sha256 "9d606ba909be426aa6de11db4364e2028f3e45d32db9fac7930621d32c32e845"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.13.0/linkd-v0.13.0-x86_64-apple-darwin.tar.gz"
      sha256 "12b3c3187adb1ae31c8f25806c0eaf2495226ad59bbcc65d75fd879634a43c51"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.13.0/linkd-v0.13.0-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "6968a242b19af82d2849556015e45aa00abb9471c9f0b251c98828ea74f586d1"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.13.0/linkd-v0.13.0-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "45484f98a0f9edc75bf8e0cef30e9861238c871fcbb343095f1cebc9898aa21a"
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
