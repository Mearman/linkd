class Linkd < Formula
  desc "Configures, troubleshoots and maintains direct Thunderbolt, USB and LAN links between machines"
  homepage "https://github.com/Mearman/linkd"
  version "0.6.1"

  on_macos do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.6.1/linkd-v0.6.1-aarch64-apple-darwin.tar.gz"
      sha256 "fd76a41366a3bd9caf010284ded60b6d94cbde314a4afec9cfb8c3f6d0406d43"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.6.1/linkd-v0.6.1-x86_64-apple-darwin.tar.gz"
      sha256 "2e90b0413eb3816dfc3d78baf35cb87a68df5e0c2ca04f52d0506da4d033e971"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.6.1/linkd-v0.6.1-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "8127b2b9dcd9487bc72f06fb57948a699c6ecdf2dd2800da69bf01c7cacb0997"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.6.1/linkd-v0.6.1-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "ecd32e0b5042f00505893a94b2f92145846f1245978af2f29d745cb3039b4aa0"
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
