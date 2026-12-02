#!/usr/bin/env bash
set -euo pipefail

# wxkit installer (macOS & Linux)
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/liusheng22/wxkit/main/scripts/install-wxkit.sh | bash
#
# Options:
#   INSTALL_DIR=~/.local/bin
#   WXKIT_VERSION=v0.1.0               # default: latest
#   WXKIT_REPO=liusheng22/wxkit
#   WXKIT_DOWNLOAD_BASE=https://github.com

REPO="${WXKIT_REPO:-liusheng22/wxkit}"
DOWNLOAD_BASE="${WXKIT_DOWNLOAD_BASE:-https://github.com}"
INSTALL_DIR="${INSTALL_DIR:-$HOME/.local/bin}"
VERSION="${WXKIT_VERSION:-latest}"

OS="$(uname -s)"
ARCH="$(uname -m)"

case "$OS" in
  Darwin)
    case "$ARCH" in
      arm64) TARGET="aarch64-apple-darwin" ;;
      x86_64) TARGET="x86_64-apple-darwin" ;;
      *)
        echo "不支持的 macOS 架构：$ARCH" >&2
        exit 1
        ;;
    esac
    ;;
  Linux)
    case "$ARCH" in
      x86_64|amd64) TARGET="x86_64-unknown-linux-gnu" ;;
      *)
        echo "暂不支持的 Linux 架构：$ARCH（当前仅提供 x86_64 预编译包）" >&2
        exit 1
        ;;
    esac
    ;;
  *)
    echo "不支持的操作系统：$OS（仅支持 macOS 与 Linux）" >&2
    exit 1
    ;;
esac

ASSET="wxkit-${TARGET}.tar.gz"

if [[ "$VERSION" == "latest" ]]; then
  URL="${DOWNLOAD_BASE}/${REPO}/releases/latest/download/${ASSET}"
else
  URL="${DOWNLOAD_BASE}/${REPO}/releases/download/${VERSION}/${ASSET}"
fi

TMP_DIR="$(mktemp -d)"
cleanup() { rm -rf "$TMP_DIR" >/dev/null 2>&1 || true; }
trap cleanup EXIT

echo "下载：$URL" >&2
curl -fsSL --retry 3 --retry-delay 1 -o "$TMP_DIR/$ASSET" "$URL"

mkdir -p "$INSTALL_DIR"
tar -xzf "$TMP_DIR/$ASSET" -C "$TMP_DIR"

if [[ ! -f "$TMP_DIR/wxkit" ]]; then
  echo "安装包结构不正确：缺少 wxkit" >&2
  exit 1
fi

install -m 0755 "$TMP_DIR/wxkit" "$INSTALL_DIR/wxkit"

echo "安装完成：$INSTALL_DIR/wxkit" >&2
echo "验证：wxkit --help" >&2

if ! command -v wxkit >/dev/null 2>&1; then
  echo "" >&2
  echo "提示：你的 PATH 里可能还没有 $INSTALL_DIR" >&2
  echo "可把下面这行加到 ~/.zshrc 或 ~/.bashrc 后重新打开终端：" >&2
  echo "  export PATH=\"$INSTALL_DIR:\$PATH\"" >&2
fi
