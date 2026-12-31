#!/usr/bin/env bash
# Print the Homebrew formula for a released tilde version.
#
# Usage: scripts/brew_formula.sh <version> <sha256-dir>
#   <sha256-dir> must contain the release checksum files:
#   tilde-<version>-<target>.(tar.gz|zip).sha256
set -euo pipefail

VERSION="${1:?usage: brew_formula.sh <version> <sha256-dir>}"
DIR="${2:?usage: brew_formula.sh <version> <sha256-dir>}"

sha_for() {
  local target="$1" ext="$2"
  local file="$DIR/tilde-${VERSION}-${target}.${ext}.sha256"
  [[ -f "$file" ]] || { echo "brew_formula.sh: missing $file" >&2; exit 1; }
  awk '{print $1}' "$file" | head -n1
}

ARM64_MAC="$(sha_for aarch64-apple-darwin tar.gz)"
X86_MAC="$(sha_for x86_64-apple-darwin tar.gz)"
LINUX_X64="$(sha_for x86_64-unknown-linux-gnu tar.gz)"

cat <<EOF
class Tilde < Formula
  desc "Small, safe Rust coding agent for the terminal"
  homepage "https://github.com/makifdb/tilde"
  version "${VERSION}"
  license any_of: ["MIT", "Apache-2.0"]

  on_macos do
    on_arm do
      url "https://github.com/makifdb/tilde/releases/download/v${VERSION}/tilde-${VERSION}-aarch64-apple-darwin.tar.gz"
      sha256 "${ARM64_MAC}"
    end
    on_intel do
      url "https://github.com/makifdb/tilde/releases/download/v${VERSION}/tilde-${VERSION}-x86_64-apple-darwin.tar.gz"
      sha256 "${X86_MAC}"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/makifdb/tilde/releases/download/v${VERSION}/tilde-${VERSION}-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "${LINUX_X64}"
    end
  end

  def install
    bin.install Dir["*/tilde"].first || "tilde"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/tilde --version")
  end
end
EOF
