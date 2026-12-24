class Linkd < Formula
  desc "Configures, troubleshoots and maintains direct Thunderbolt, USB and LAN links between machines"
  homepage "https://github.com/Mearman/linkd"
  version "0.9.0"

  on_macos do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.9.0/linkd-v0.9.0-aarch64-apple-darwin.tar.gz"
      sha256 "1100b56166bc4679611583b2207a147802343314b90f626bbf29763a94da3e4c"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.9.0/linkd-v0.9.0-x86_64-apple-darwin.tar.gz"
      sha256 "3a23ed82f181fa36948197f61559a6d5aa621df341e6ed2ab8a93dbaf59b57d1"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.9.0/linkd-v0.9.0-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "77a18104e1fc5514c10fe6ea3c963e1ab47a5ca7b846c536f72a6d8978e5a0c2"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.9.0/linkd-v0.9.0-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "8e2efde9baabd603df9be75e61a566d5b24e28a9ca84422e3e5f1660ee565e31"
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
