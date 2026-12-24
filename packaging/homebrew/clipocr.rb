# Homebrew Cask template for ClipOCR (macOS universal: Apple Silicon + Intel)
#
# How to publish / update on release:
#   1. Download SHA256SUMS.txt from the GitHub release:
#        https://github.com/cortexuvula/clip-ocr/releases/download/v<VERSION>/SHA256SUMS.txt
#   2. Replace `version` with `<VERSION>` (without leading `v`) and `sha256` with
#      the SHA-256 digest of `ClipOCR_<VERSION>_universal.dmg`.
#   3. Copy to your tap repository (`Casks/clipocr.rb`) or open a PR to `homebrew/homebrew-cask`.
#   4. Audit locally: `brew audit --cask --strict clipocr` and `brew style clipocr.rb`.

cask "clipocr" do
  version "0.9.0"
  sha256 "REPLACE_WITH_SHA256_OF_CLIPOCR_UNIVERSAL_DMG"

  url "https://github.com/cortexuvula/clip-ocr/releases/download/v#{version}/ClipOCR_#{version}_universal.dmg",
      verified: "github.com/cortexuvula/clip-ocr/"
  name "ClipOCR"
  desc "Private, on-device menu-bar screen OCR utility"
  homepage "https://clipocr.ca/"

  livecheck do
    url :url
    strategy :github_latest
  end

  auto_updates true
  depends_on macos: ">= :monterey"

  app "ClipOCR.app"

  zap trash: [
    "~/Library/Application Support/ca.clipocr.desktop",
    "~/Library/Caches/ca.clipocr.desktop",
    "~/Library/LaunchAgents/ClipOCR.plist",
    "~/Library/Preferences/ca.clipocr.desktop.plist",
  ]
end
