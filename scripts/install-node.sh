#!/usr/bin/env bash
# 新机器安装并加入 Main。用法：sudo bash install-node.sh v1.2.3 [本地发行目录]
# 邀请只在安装完成后从终端或标准输入读取。版本和产物来源始终由机器所有者决定。
set -euo pipefail
version="${1:?请指定与 Main 一致的发行版本}"
[[ "$version" =~ ^[a-zA-Z0-9][a-zA-Z0-9._-]*$ ]] || { echo '无效的发行版本' >&2; exit 2; }
arch="$(uname -m)"
case "$arch" in x86_64|aarch64) ;; *) echo "不支持的架构 $arch" >&2; exit 2 ;; esac
pkg="agent-os-$version-$arch"
image="rootfs-debian-13-$arch.tar.zst"
files=("$pkg.tar.gz" "$image")
args=(--rootfs "$image" --rootfs-name debian-13)
# 能用虚拟机的机器一并安装虚拟机文件；ARM64 还要求中断控制器是 GICv3（isolation.md）。
# 与 supervisor::isolation 一致，设备树中只考虑已启用的控制器。
has_gic_v3() {
    local node="$1" child
    if [ -f "$node/status" ] && ! grep -zqxE 'ok|okay' "$node/status"; then
        return 1
    fi
    if [ -f "$node/interrupt-controller" ] && grep -zqxE 'arm,gic-v[34]' "$node/compatible" 2>/dev/null; then
        return 0
    fi
    for child in "$node"/*; do
        [ -d "$child" ] && [ ! -L "$child" ] && has_gic_v3 "$child" && return 0
    done
    return 1
}
if [ -c /dev/kvm ] && { [ "$arch" = x86_64 ] || grep -qE 'GICv[34]' /proc/interrupts ||
    has_gic_v3 /sys/firmware/devicetree/base; }; then
    files+=("vm-$arch.tar.zst")
    args+=(--vm "vm-$arch.tar.zst")
fi
stage="$(mktemp -d)"
trap 'rm -rf -- "$stage"' EXIT
for f in SHA256SUMS "${files[@]}"; do
    if [ -n "${2:-}" ]; then
        cp "$2/$f" "$stage/$f"
    else
        curl --proto '=https' -fsSL "https://github.com/zsy5172/agent-os/releases/download/$version/$f" -o "$stage/$f"
    fi
done
cd "$stage"
for f in "${files[@]}"; do
    awk -v file="$f" '$2 == file { print }' SHA256SUMS | sha256sum --check -
done
tar -xzf "$pkg.tar.gz"
"$pkg/install.sh" "${args[@]}"
if [ -t 0 ]; then
    /usr/local/bin/agent-os node join
else
    /usr/local/bin/agent-os node join --stdin
fi
