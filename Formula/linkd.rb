class Linkd < Formula
  desc "Configures, troubleshoots and maintains direct Thunderbolt, USB and LAN links between machines"
  homepage "https://github.com/Mearman/linkd"
  version "0.13.1"

  on_macos do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.13.1/linkd-v0.13.1-aarch64-apple-darwin.tar.gz"
      sha256 "edd9e59fef1c8fa47a095e80a118aa84ede5436208c09b4589f9ab7d7a10d807"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.13.1/linkd-v0.13.1-x86_64-apple-darwin.tar.gz"
      sha256 "9d54683f150ac656935c3503cd1905b041fb7221c75823d060a05daeac7604b4"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Mearman/linkd/releases/download/v0.13.1/linkd-v0.13.1-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "c6b7eb47dfacc05e7a04829785532fb3044f708767327a027c6aaf313e872c8d"
    end
    on_intel do
      url "https://github.com/Mearman/linkd/releases/download/v0.13.1/linkd-v0.13.1-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "ed57bdae035bc8772cfb85a4a8025117e17de058382fae1deb9f7f3724b5b5cf"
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
