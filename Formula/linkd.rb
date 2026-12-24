class Linkd < Formula
  desc "Configures, troubleshoots and maintains direct Thunderbolt, USB and LAN links between machines"
  homepage "https://github.com/Mearman/linkd"
  version "0.10.0"

  on_macos do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.10.0/linkd-v0.10.0-aarch64-apple-darwin.tar.gz"
      sha256 "74307a21699b89427e40ff1362ea456d93d02d480441b65f440529c1fb2c4e39"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.10.0/linkd-v0.10.0-x86_64-apple-darwin.tar.gz"
      sha256 "45fa97d9fbf4454d9f300d433020b8edef606fac4750ab3cfb515f6a531bba00"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.10.0/linkd-v0.10.0-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "a1e606c9604cd65a62fa43d140c439d58bc1580919229f76fe9490883d432b85"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.10.0/linkd-v0.10.0-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "6699229b6b8cb8141f66c790ddaf5b8b9cc4991228cfc42012788fc9b593c251"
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
