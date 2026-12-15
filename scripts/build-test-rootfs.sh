#!/usr/bin/env bash
# 生成一个只含 busybox 的最小基础系统归档，用于本机验证 runsc 驱动。
# 正式使用请换成完整发行版的根文件系统归档（例如 debootstrap 生成的目录打包）。
# 用法：scripts/build-test-rootfs.sh 名称 [镜像目录]
# 依赖：busybox-static。
set -euo pipefail
name="${1:?用法：build-test-rootfs.sh 名称 [镜像目录]}"
images="${2:-/var/lib/agent-os/images}"
busybox="$(command -v busybox || true)"
if [ -z "$busybox" ] || ! file -L "$busybox" | grep -q static; then
    busybox=/bin/busybox
fi
work="$(mktemp -d)"
mkdir -p "$work/root"/{bin,sbin,usr/bin,usr/sbin,etc,root,tmp,proc,sys,dev,run,workspace,opt/agent-os}
install -m 0755 "$busybox" "$work/root/bin/busybox"
for app in $("$busybox" --list); do
    [ -e "$work/root/bin/$app" ] || ln -s busybox "$work/root/bin/$app"
done
printf 'root:x:0:0:root:/root:/bin/sh\n' > "$work/root/etc/passwd"
printf 'root:x:0:\n' > "$work/root/etc/group"
printf 'NAME="agent-os test rootfs"\nID=busybox\n' > "$work/root/etc/os-release"
install -d -m 0755 "$images"
tar --numeric-owner --owner=0 --group=0 -C "$work/root" -cf "$images/$name.tar" .
echo "已生成 $images/$name.tar（临时目录 $work 可以删除）"
