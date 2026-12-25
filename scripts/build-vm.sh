#!/bin/sh
# 准备虚拟机运行方式需要的文件（25，docs/implementation/isolation.md 的“虚拟机”）：
#
#   scripts/build-vm.sh /usr/lib/agent-os/vm
#
# 在 Debian 13 上以 root 运行，用 apt-get download 取包后只解包，不安装：
# - cloud-hypervisor：Debian 的 cloud-hypervisor 包
# - virtiofsd：Debian 的 virtiofsd 包
# - 内核和模块：Debian 官方内核包。x86_64 另解出未压缩的 vmlinux（PVH 启动），ARM64 用 Image
# - initrd.img：只含 busybox 和所需模块（virtio 磁盘、virtiofs、vsock、virtio 网卡、ext4）的
#   初始内存盘，加载模块后挂 /dev/vda 并切换根目录
#
# 需要 apt、dpkg-deb、kmod（depmod、modprobe）、cpio、xz、zstd、gzip 和 busybox-static 包。
set -eu

out=${1:?用法：build-vm.sh <输出目录>}
arch=$(dpkg --print-architecture)
case "$arch" in
    amd64) kernel_name=vmlinux ;;
    arm64) kernel_name=Image ;;
    *) echo "不支持的架构 $arch" >&2; exit 1 ;;
esac
command -v busybox >/dev/null || { echo "需要 busybox-static 包" >&2; exit 1; }
busybox_bin=$(command -v busybox)
file "$busybox_bin" | grep -q 'statically linked' || { echo "$busybox_bin 不是静态链接的 busybox，请安装 busybox-static" >&2; exit 1; }

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$work"

# 内核元包指向带版本号的内核包。
meta="linux-image-$arch"
pkg=$(apt-cache depends "$meta" | awk '/Depends: linux-image-[0-9]/ {print $2; exit}')
[ -n "$pkg" ] || { echo "找不到 $meta 依赖的内核包" >&2; exit 1; }
apt-get download "$pkg" cloud-hypervisor virtiofsd >/dev/null
mkdir root
for deb in ./*.deb; do dpkg-deb -x "$deb" root; done

ver=$(ls root/lib/modules | head -n1)
[ -n "$ver" ] || { echo "内核包里没有模块目录" >&2; exit 1; }
depmod -b root "$ver"

mkdir -p "$out.new"
# Cloud Hypervisor 和 virtiofsd。
install -m 0755 root/usr/bin/cloud-hypervisor "$out.new/cloud-hypervisor"
vfs=$(find root -type f -name virtiofsd | head -n1)
[ -n "$vfs" ] || { echo "virtiofsd 包里找不到程序" >&2; exit 1; }
install -m 0755 "$vfs" "$out.new/virtiofsd"

# 内核。
vmlinuz="root/boot/vmlinuz-$ver"
if [ "$kernel_name" = vmlinux ]; then
    # 与内核源码的 scripts/extract-vmlinux 相同：找压缩数据的起点，解压出 ELF。
    extract() {
        for off in $(LC_ALL=C grep -abo "$1" "$vmlinuz" 2>/dev/null | cut -d: -f1); do
            tail -c +"$((off + 1))" "$vmlinuz" | $2 > vmlinux 2>/dev/null || true
            if [ "$(head -c4 vmlinux | od -An -tx1 | tr -d ' ')" = 7f454c46 ]; then
                return 0
            fi
        done
        return 1
    }
    extract "$(printf '\050\265\057\375')" "zstd -dc" ||
        extract "$(printf '\375\067\172\130\132\000')" "xz -dc" ||
        extract "$(printf '\037\213\010')" "gzip -dc" ||
        { echo "无法从 $vmlinuz 解出 vmlinux" >&2; exit 1; }
    install -m 0644 vmlinux "$out.new/vmlinux"
else
    # ARM64 的 vmlinuz 是 gzip 压缩的 Image。
    if gzip -t "$vmlinuz" 2>/dev/null; then
        gzip -dc "$vmlinuz" > Image
    else
        cp "$vmlinuz" Image
    fi
    install -m 0644 Image "$out.new/Image"
fi

# 模块目录，按 /lib/modules/<版本> 的布局只读共享给虚拟机。
mkdir -p "$out.new/modules"
cp -a "root/lib/modules/$ver" "$out.new/modules/"

# 初始内存盘。
mods="virtio_pci virtio_blk ext4 virtiofs vmw_vsock_virtio_transport virtio_net"
mkdir -p initrd/bin initrd/dev initrd/proc initrd/sys initrd/root initrd/lib/modules
cp "$busybox_bin" initrd/bin/busybox
for app in sh mount umount switch_root insmod sleep mkdir; do
    ln -s busybox "initrd/bin/$app"
done
: > initrd/load
for m in $mods; do
    # 内建的模块没有 insmod 行，跳过即可。
    modprobe -d root -S "$ver" --show-depends "$m" | awk '$1 == "insmod" {print $2}'
done | awk '!seen[$0]++' | while read -r ko; do
    name=$(basename "$ko")
    case "$name" in
        *.ko.xz) xz -dc "$ko" > "initrd/lib/modules/${name%.xz}"; name=${name%.xz} ;;
        *.ko.zst) zstd -dc "$ko" > "initrd/lib/modules/${name%.zst}"; name=${name%.zst} ;;
        *.ko.gz) gzip -dc "$ko" > "initrd/lib/modules/${name%.gz}"; name=${name%.gz} ;;
        *) cp "$ko" "initrd/lib/modules/$name" ;;
    esac
    echo "$name" >> initrd/load
done
cat > initrd/init <<'EOF'
#!/bin/sh
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
while read -r m; do
    insmod "/lib/modules/$m" 2>/dev/null || true
done < /load
i=0
while [ ! -b /dev/vda ] && [ $i -lt 50 ]; do sleep 0.1; i=$((i + 1)); done
mount -t ext4 -o rw /dev/vda /root || { echo "无法挂载 /dev/vda"; exec sh; }
umount /proc /sys
mount --move /dev /root/dev 2>/dev/null || umount /dev
exec switch_root /root /sbin/init
EOF
chmod 0755 initrd/init
(cd initrd && find . | cpio -o -H newc --quiet | gzip -9) > initrd.img
install -m 0644 initrd.img "$out.new/initrd.img"

rm -rf "$out.old"
[ -e "$out" ] && mv "$out" "$out.old"
mv "$out.new" "$out"
rm -rf "$out.old"
echo "已生成 $out（内核 $ver）"
