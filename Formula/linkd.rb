class Linkd < Formula
  desc "Configures, troubleshoots and maintains direct Thunderbolt, USB and LAN links between machines"
  homepage "https://github.com/Mearman/linkd"
  version "0.3.1"

  on_macos do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.3.1/linkd-v0.3.1-aarch64-apple-darwin.tar.gz"
      sha256 "226944d61d8b792aee6ada693fde5a58b5c37c2d8d2000ece02db10a69c2f856"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.3.1/linkd-v0.3.1-x86_64-apple-darwin.tar.gz"
      sha256 "3dad7f809342a214ad1093983449f98506753af5b7c4713129f0783c78dd0739"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.3.1/linkd-v0.3.1-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "4e13dd240e0ac1a498c16fa40c96ebd119c7652d97cc26e1bed19cecd4e0ccef"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.3.1/linkd-v0.3.1-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "cabf643e25e3069cbab78462dcd05e25ce3ada2de06982086f50f3fa2c8cafdc"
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
