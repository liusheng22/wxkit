#!/usr/bin/env bash
set -euo pipefail

VERSION="${1:?usage: generate-homebrew-formula.sh <vX.Y.Z> <arm64_sha256> <x64_sha256> [repo]}"
ARM64_SHA="${2:?usage: generate-homebrew-formula.sh <vX.Y.Z> <arm64_sha256> <x64_sha256> [repo]}"
X64_SHA="${3:?usage: generate-homebrew-formula.sh <vX.Y.Z> <arm64_sha256> <x64_sha256> [repo]}"
REPO="${4:-liusheng22/wxkit}"
VERSION_NO_V="${VERSION#v}"

cat <<RUBY
class Wxkit < Formula
  desc "Cross-platform local read-only WeChat 4.x CLI (contacts, sessions, messages, emojis)"
  homepage "https://github.com/${REPO}"
  version "${VERSION_NO_V}"
  license "MIT"

  on_arm do
    url "https://github.com/${REPO}/releases/download/${VERSION}/wxkit-aarch64-apple-darwin.tar.gz"
    sha256 "${ARM64_SHA}"
  end

  on_intel do
    url "https://github.com/${REPO}/releases/download/${VERSION}/wxkit-x86_64-apple-darwin.tar.gz"
    sha256 "${X64_SHA}"
  end

  def install
    bin.install "wxkit"
  end

  test do
    assert_match "wxkit", shell_output("#{bin}/wxkit --help")
  end
end
RUBY
