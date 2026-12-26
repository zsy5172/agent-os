#!/usr/bin/env bash
# 仅在一次性 Linux runner 上运行。用发行包里的工具、待发布的镜像和虚拟机文件执行真实沙箱测试。
set -euo pipefail
tarball=$(realpath "${1:?需要发行包}")
dir="${RUNNER_TEMP:?}/sandbox-test"
mkdir -p "$dir"
arch=$(uname -m)
case "$arch" in
    x86_64) codex=3da0545a06abce845d6d4fa13d1ef39e305abf243d0906f046b37771980c70e8 ;;
    aarch64) codex=a805aa9d7e7310a6051f6277c71459cffecc2f17aa677ed883c59c40bb6a06a1 ;;
    *) exit 2 ;;
esac
(
    cd "$dir"
    curl -fsSL --retry 3 "https://github.com/openai/codex/releases/download/rust-v0.178.0/codex-package-$arch-unknown-linux-musl.tar.zst" -o codex.tar.zst
    echo "$codex  codex.tar.zst" | sha256sum -c -
    tar --zstd -xf codex.tar.zst bin/codex-exec-server
    tar -xzf "$tarball"
    pkg="$dir/$(basename "$tarball" .tar.gz)"
    "$pkg/install.sh" --root "$dir/stage" --codex-exec-server "$dir/bin/codex-exec-server"
    "$pkg/install.sh" --root "$dir/stage"
    mv stage/opt/agent-os tools
    test ! -e tools/bin/codex
    tools/bin/codex-exec-server --version | grep -Fx 'codex-exec-server 0.178.0'
    timeout 10 tools/bin/codex-exec-server --listen stdio </dev/null
)
mkdir -p "$dir/images"
ln "$RUNNER_TEMP/images/debian-13.tar.zst" "$dir/images/debian-13.tar.zst"
mkdir -p "$dir/vm"
tar --zstd -xf "$(dirname "$tarball")/vm-$arch.tar.zst" -C "$dir/vm"
"$(dirname "$0")/check-sandbox.sh" "$dir"
