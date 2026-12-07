class Calix < Formula
  desc "Native GTK4 calendar for Linux with Google, iCloud, and CalDAV sync"
  homepage "https://github.com/ianswope/calix"
  url "https://github.com/ianswope/calix/archive/refs/tags/v0.11.0.tar.gz"
  sha256 "9568adfb8da9e1ae2a613883b213a767969cf49d25cdc5499e32cf0768689b9b"
  license "MIT"
  head "https://github.com/ianswope/calix.git", branch: "master"

  depends_on "pkgconf" => :build
  depends_on "rust" => :build
  depends_on "gtk4"
  depends_on "libadwaita"

  def install
    system "cargo", "install", *std_cargo_args(path: ".")

    (share/"applications").install "dist/com.ianswope.Calix.desktop"
    (share/"icons/hicolor/scalable/apps").install "dist/com.ianswope.Calix.svg"
    (share/"metainfo").install "dist/com.ianswope.Calix.metainfo.xml"
    (share/"doc/calix").install "README.md", "CHANGELOG.md", "LICENSE"
  end

  test do
    assert_match(/^calix /, shell_output("#{bin}/calix --version"))
    assert_predicate share/"applications/com.ianswope.Calix.desktop", :exist?
    assert_predicate share/"metainfo/com.ianswope.Calix.metainfo.xml", :exist?
  end
end
