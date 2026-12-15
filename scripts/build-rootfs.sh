#!/usr/bin/env bash
# 构建 Debian 13 基础系统归档（06、09）：Bash、apt、证书、Git、Python 和常用工具，
# /usr/sbin/policy-rc.d 拒绝包维护脚本自动启动服务，/usr/bin/agent 指向工具目录。
# 归档不含 agent 本身。
# 用法：scripts/build-rootfs.sh [名称] [镜像目录] [架构]
# 默认：debian-13 /var/lib/agent-os/images amd64。需要 root、mmdebstrap 和 zstd。
set -euo pipefail
name="${1:-debian-13}"
images="${2:-/var/lib/agent-os/images}"
arch="${3:-amd64}"
packages=bash,ca-certificates,curl,git,python3,procps,iproute2,iputils-ping,less,nano,xz-utils,zstd,unzip,openssh-client,locales
install -d -m 0755 "$images"
out="$images/$name.tar.zst"
mmdebstrap \
    --variant=minbase \
    --architectures="$arch" \
    --include="$packages" \
    --customize-hook='printf "#!/bin/sh\nexit 101\n" > "$1/usr/sbin/policy-rc.d"' \
    --customize-hook='chmod 0755 "$1/usr/sbin/policy-rc.d"' \
    --customize-hook='ln -sf /opt/agent-os/bin/agent "$1/usr/bin/agent"' \
    --customize-hook='mkdir -p "$1/workspace" "$1/opt/agent-os"' \
    --customize-hook='rm -f "$1/etc/machine-id" "$1/var/lib/dbus/machine-id"; : > "$1/etc/machine-id"' \
    --customize-hook='rm -rf "$1/var/cache/apt/archives/"*.deb "$1/var/lib/apt/lists/"*' \
    trixie "$out" http://deb.debian.org/debian
echo "已生成 $out"
