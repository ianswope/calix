class Calix < Formula
  desc "Native GTK4 calendar for Linux with Google, iCloud, and CalDAV sync"
  homepage "https://github.com/ianswope/calix"
  url "https://github.com/ianswope/calix/archive/refs/tags/v0.12.0.tar.gz"
  sha256 "0694f7db38723742a0d0d10dad586c4f97fdc9f6e7359df9fd2919e30194ba79"
  license "MIT"
  head "https://github.com/ianswope/calix.git", branch: "master"

  depends_on "pkgconf" => :build
  depends_on "rust" => :build
  depends_on "gtk4"
  depends_on "libadwaita"

  def install
    system "cargo", "install", *std_cargo_args(path: ".")

    (share/"applications").install "dist/com.smallswope.Calix.desktop"
    (share/"icons/hicolor/scalable/apps").install "dist/com.smallswope.Calix.svg"
    (share/"metainfo").install "dist/com.smallswope.Calix.metainfo.xml"
    (share/"doc/calix").install "README.md", "CHANGELOG.md", "LICENSE"
  end

  test do
    assert_match(/^calix /, shell_output("#{bin}/calix --version"))
    assert_predicate share/"applications/com.smallswope.Calix.desktop", :exist?
    assert_predicate share/"metainfo/com.smallswope.Calix.metainfo.xml", :exist?
  end
end
