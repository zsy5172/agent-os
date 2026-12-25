#!/usr/bin/env bash
# Debian 13 + systemd。需要 root、mmdebstrap、debian-archive-keyring 和 zstd。
# 用法：scripts/build-rootfs.sh [名称] [镜像目录] [架构]
set -euo pipefail
name="${1:-debian-13}"
images="${2:-/var/lib/agent-os/images}"
arch="${3:-$(dpkg --print-architecture)}"
# udev、kmod 供虚拟机使用：networkd 等 udev 初始化网卡，硬件驱动要能加载模块。容器里 /sys 只读，udevd 不启动。
packages=systemd,systemd-sysv,udev,kmod,dbus,bash,ca-certificates,curl,git,python3,procps,iproute2,iputils-ping,dhcpcd-base,less,nano,xz-utils,zstd,unzip,openssh-client,locales
install -d -m 0755 "$images"
out="$images/$name.tar.zst"
unit=$(realpath "$(dirname "$0")/agent.service")
mmdebstrap \
    --variant=minbase \
    --architectures="$arch" \
    --keyring=/usr/share/keyrings/debian-archive-keyring.gpg \
    --include="$packages" \
    --customize-hook="upload $unit /usr/lib/systemd/system/agent.service" \
    --customize-hook='mkdir -p "$1/etc/systemd/system/multi-user.target.wants"; ln -sf /usr/lib/systemd/system/agent.service "$1/etc/systemd/system/multi-user.target.wants/agent.service"' \
    --customize-hook='ln -sf /dev/null "$1/etc/systemd/system/systemd-sysctl.service"' \
    --customize-hook='rm -f "$1/usr/sbin/policy-rc.d"; ln -sf /opt/agent-os/bin/agent "$1/usr/bin/agent"' \
    --customize-hook='mkdir -p "$1/workspace" "$1/opt/agent-os"' \
    --customize-hook='rm -f "$1/etc/machine-id" "$1/var/lib/dbus/machine-id"; : > "$1/etc/machine-id"' \
    --customize-hook='rm -rf "$1/var/cache/apt/archives/"*.deb "$1/var/lib/apt/lists/"*' \
    trixie "$out" https://deb.debian.org/debian
echo "已生成 $out"
