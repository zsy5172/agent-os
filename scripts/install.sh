#!/usr/bin/env bash
# 安装或更新 agent-os（09）。在解开的发行包目录里以 root 运行，可重复执行。
# 不启用、不启动、不重启服务，不覆盖已有配置。见 docs/implementation/release.md。
#
# 用法：./install.sh [--codex-exec-server FILE] [--root DIR] [--rootfs FILE [--rootfs-name NAME]] [--images-dir DIR] [--vm FILE] [--data-dir DIR]
set -euo pipefail
src="$(cd "$(dirname "$0")" && pwd)"
version="$(cat "$src/VERSION")"
root=/
codex_exec=
rootfs=
rootfs_name="debian-13-$version"
rootfs_name_given=no
vm=
images_dir=/var/lib/agent-os/images
data_dir=/var/lib/agent-os

while [ $# -gt 0 ]; do
    case "$1" in
        --codex-exec-server) codex_exec="$2"; shift 2 ;;
        --root) root="$2"; shift 2 ;;
        --rootfs) rootfs="$2"; shift 2 ;;
        --rootfs-name) rootfs_name="$2"; rootfs_name_given=yes; shift 2 ;;
        --images-dir) images_dir="$2"; shift 2 ;;
        --vm) vm="$2"; shift 2 ;;
        --data-dir) data_dir="$2"; shift 2 ;;
        -h|--help) sed -n '2,5p' "$0"; exit 0 ;;
        *) echo "未知选项：$1" >&2; exit 2 ;;
    esac
done
# 与 agent-os 的规则一致：字母、数字、-、_、.，不以 . 开头。
case "$rootfs_name" in
    ''|.*|*[!A-Za-z0-9._-]*) echo "基础系统名称无效：$rootfs_name" >&2; exit 2 ;;
esac
[ -n "$root" ] || { echo "--root 不能为空" >&2; exit 2; }
for dir in "$images_dir" "$data_dir"; do
    if [[ "$dir" != /* || "/$dir/" == */../* ]]; then
        echo "镜像目录和数据目录必须是根目录内的绝对路径：$dir" >&2
        exit 2
    fi
done
if [ "$(id -u)" -ne 0 ] && [ "$root" = / ]; then
    echo "需要 root 权限" >&2
    exit 1
fi
root="${root%/}"

# 先检查基础系统归档，避免装了一半才失败。
# 没写 --rootfs-name 时，内容相同的已有归档沿用原名字，不另存（默认名带版本号）。
reuse=
if [ -n "$rootfs" ]; then
    [ -f "$rootfs" ] || { echo "找不到 $rootfs" >&2; exit 1; }
    dest="$root$images_dir/$rootfs_name.tar.zst"
    if [ "$rootfs_name_given" = no ] && [ ! -e "$dest" ] && [ -d "$root$images_dir" ]; then
        size="$(stat -Lc %s "$rootfs")"
        for f in "$root$images_dir"/*.tar.zst; do
            [ -f "$f" ] || continue
            name="$(basename "$f" .tar.zst)"
            case "$name" in ''|.*|*[!A-Za-z0-9._-]*) continue ;; esac
            [ "$(stat -Lc %s "$f")" = "$size" ] || continue
            if cmp -s "$rootfs" "$f"; then
                reuse="$name"
                break
            fi
        done
    fi
    # runtime 先选 .tar.zst 再选 .tar，安装同名压缩包会改变已有实例的重置来源。
    if [ -z "$reuse" ] && [ ! -f "$dest" ] && { [ -L "$dest" ] || [ -e "$dest" ] || [ -f "${dest%.zst}" ]; }; then
        echo "基础系统 $rootfs_name 已有同名路径或未压缩归档，请换一个 --rootfs-name" >&2
        exit 1
    fi
    if [ -z "$reuse" ] && [ -e "$dest" ] && ! cmp -s "$rootfs" "$dest"; then
        echo "基础系统 $dest 已存在且内容不同，不覆盖。请换一个 --rootfs-name" >&2
        exit 1
    fi
fi

bin="$root/usr/local/bin"
vm_dir="$root/usr/lib/agent-os/vm"
tools="$root/opt/agent-os"
etc="$root/etc/agent-os"
unit_dir="$root/usr/lib/systemd/system"

# 早于工具版本目录的沙箱直接挂载 /opt/agent-os，替换后它们用的是 .prev。
# 这样的沙箱还在时不能删除 .prev，在改动任何文件之前拒绝（runtime.md 的“工具版本”）。
if [ -d "$tools.prev" ]; then
    for config in "$root$data_dir"/instances/*/bundles/*/config.json; do
        [ -e "$config" ] || [ -L "$config" ] || continue
        if grep -zE '"source"[[:space:]]*:[[:space:]]*"/opt/agent-os"' "$config" >/dev/null; then
            echo "$config 仍直接挂载 /opt/agent-os，更新会删除它正在使用的 $tools.prev" >&2
            echo "请先在管理页停止再启动这个实例，然后重新安装" >&2
            exit 1
        elif [ "$?" -ne 1 ]; then
            echo "无法检查 $config 的工具目录挂载，停止安装" >&2
            exit 1
        fi
    done
fi

if [ -L "$etc/agent-os.toml" ] && [ ! -e "$etc/agent-os.toml" ]; then
    echo "配置链接 $etc/agent-os.toml 的目标不可用，停止安装" >&2
    exit 1
fi

# 可选执行端来自管理员指定的宿主文件。升级默认沿用现有的独立执行端。
if [ -n "$codex_exec" ]; then
    if [ ! -f "$codex_exec" ] || [ ! -x "$codex_exec" ]; then
        echo "找不到可执行的 codex-exec-server：$codex_exec" >&2
        exit 2
    fi
elif [ -f "$tools/bin/codex-exec-server" ] && [ -x "$tools/bin/codex-exec-server" ]; then
    codex_exec="$tools/bin/codex-exec-server"
fi

# 先在同一文件系统解包并核对本机架构，避免不完整的归档覆盖现有安装。
if [ -n "$vm" ]; then
    [ -f "$vm" ] || { echo "找不到 $vm" >&2; exit 1; }
    case "$(uname -m)" in
        x86_64) kernel=vmlinux ;;
        aarch64) kernel=Image ;;
        *) echo "不支持的虚拟机架构" >&2; exit 1 ;;
    esac
    (umask 022; mkdir -p "${vm_dir%/*}")
    vm_new="$(mktemp -d "$vm_dir.new.XXXXXXXX")"
    trap 'rm -rf -- "$vm_new"' EXIT
    tar --zstd --no-same-owner --same-permissions -xf "$vm" -C "$vm_new"
    for f in cloud-hypervisor virtiofsd initrd.img versions "$kernel"; do
        if [ ! -f "$vm_new/$f" ] || [ ! -s "$vm_new/$f" ]; then
            echo "$vm 不是本机虚拟机文件归档：缺少 $f 或文件为空" >&2
            exit 1
        fi
    done
    if [ ! -x "$vm_new/cloud-hypervisor" ] || [ ! -x "$vm_new/virtiofsd" ] || [ ! -d "$vm_new/modules" ]; then
        echo "$vm 虚拟机程序不可执行或缺少模块目录" >&2
        exit 1
    fi
    chmod 0755 "$vm_new"
fi

# 1. 宿主服务：先写新文件再改名，运行中的服务继续用旧文件。
[ -d "$bin" ] || install -d -m 0755 "$bin"
install -m 0755 "$src/bin/agent-os" "$bin/agent-os.new"
mv -f "$bin/agent-os.new" "$bin/agent-os"

# 2. 工具目录：实例挂载的是服务启动沙箱时复制的版本目录，替换不影响它们。
#    .prev 只为回退保留。
rm -rf -- "$tools.new"
install -d -m 0755 "$tools.new/bin"
install -m 0755 "$src/tools/bin/agent" "$src/tools/bin/bash" "$tools.new/bin/"
if [ -n "$codex_exec" ]; then
    install -m 0755 "$codex_exec" "$tools.new/bin/codex-exec-server"
fi
if [ -d "$tools" ]; then
    rm -rf -- "$tools.prev"
    mv "$tools" "$tools.prev"
fi
mv "$tools.new" "$tools"

# 3. 配置：已有的不动。
[ -d "$etc" ] || install -d -m 0755 "$etc"
# 有些安装将实际配置链接到示例路径，更新示例也会改掉正在用的配置。
if ! [ "$etc/agent-os.toml" -ef "$etc/agent-os.example.toml" ]; then
    install -m 0644 "$src/share/agent-os.example.toml" "$etc/agent-os.example.toml"
fi
config_created=no
if [ ! -e "$etc/agent-os.toml" ]; then
    install -m 0640 "$src/share/agent-os.example.toml" "$etc/agent-os.toml"
    config_created=yes
fi

# 4. systemd unit。
[ -d "$unit_dir" ] || install -d -m 0755 "$unit_dir"
install -m 0644 "$src/share/agent-os.service" "$unit_dir/agent-os.service"
install -m 0644 "$src/share/agent-os-node.service" "$unit_dir/agent-os-node.service"
if [ "$root" = "" ] && command -v systemctl >/dev/null 2>&1; then
    systemctl daemon-reload || true
fi

# 5. 基础系统：不覆盖内容不同的已有归档。
if [ -n "$rootfs" ]; then
    [ -d "$root$images_dir" ] || install -d -m 0755 "$root$images_dir"
    if [ -n "$reuse" ]; then
        echo "基础系统与已安装的 $reuse 内容相同，沿用它，不另存一份；配置的 [runtime] base_systems 继续用 \"$reuse\""
    elif [ -e "$dest" ]; then
        echo "基础系统 $rootfs_name 已安装，内容相同，跳过"
    else
        install -m 0644 "$rootfs" "$dest.new"
        mv "$dest.new" "$dest"
        echo "基础系统已安装：$dest"
        echo "把 \"$rootfs_name\" 加入配置的 [runtime] base_systems 后新建或重建实例时可选用"
    fi
fi

# 6. 虚拟机文件：运行中的虚拟机仍挂着旧的模块目录，上一份留作 .prev。
if [ -n "$vm" ]; then
    if [ -f "$vm_dir/versions" ] && diff -r --no-dereference "$vm_dir" "$vm_new" >/dev/null 2>&1; then
        echo "虚拟机文件已安装，内容相同，跳过"
    else
        if [ -e "$vm_dir" ]; then
            rm -rf -- "$vm_dir.prev"
            mv "$vm_dir" "$vm_dir.prev"
        fi
        mv "$vm_new" "$vm_dir"
        trap - EXIT
        echo "虚拟机文件已安装：$vm_dir（$(paste -sd ';' "$vm_dir/versions")）"
    fi
fi

echo "agent-os $version 已安装到 ${root:-/}"
echo "  服务：$bin/agent-os"
echo "  工具目录：$tools"
if [ "$config_created" = yes ]; then
    echo "  配置：$etc/agent-os.toml（从示例新建，请修改后再启动）"
    echo "下一步：编辑配置，然后 systemctl enable --now agent-os"
else
    echo "  配置：$etc/agent-os.toml（保留原文件）"
    echo "下一步：Main 执行 systemctl restart agent-os；执行节点使用 systemctl restart agent-os-node"
fi
