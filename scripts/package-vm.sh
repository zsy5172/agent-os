#!/usr/bin/env bash
# 构建本机架构的虚拟机文件归档（25），发布时用。见 docs/implementation/release.md。
# 用法：scripts/package-vm.sh [输出目录]
# build-vm.sh 要在 Debian 13 上取包，这里用 Debian 13 容器，构建机不必是 Debian。需要 docker。
# DEBIAN_IMAGE 可以改用镜像站上的同一镜像。
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
out="$(mkdir -p "${1:-$root/dist}" && cd "${1:-$root/dist}" && pwd)"
arch="$(uname -m)"
image="${DEBIAN_IMAGE:-debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979}"
docker run --rm -v "$root/scripts:/src:ro" -v "$out:/out" -e ARCH="$arch" -e HTTP_PROXY -e HTTPS_PROXY -e NO_PROXY "$image" sh -euc '
    apt-get -qq update
    apt-get -qq install -y --no-install-recommends ca-certificates curl file kmod cpio xz-utils zstd busybox-static >/dev/null
    sh /src/build-vm.sh /vm
    tar --sort=name --owner=0 --group=0 --numeric-owner --zstd -C /vm -cf "/out/vm-$ARCH.tar.zst" .
    cat /vm/versions'
echo "已生成 $out/vm-$arch.tar.zst"
