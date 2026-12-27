#!/usr/bin/env bash
# 发行包冒烟检查（09，A17 的可自动部分）：解包、安装到临时根目录、启动、
# 用同一个包再安装一次（更新）、再启动，确认配置和数据保留。不需要 root。
# 用法：scripts/check-package.sh dist/agent-os-<版本>-<架构>.tar.gz
set -euo pipefail
tarball="$(realpath "${1:?用法：scripts/check-package.sh 发行包}")"
work="$(mktemp -d)"
pid=
cleanup() {
    if [ -n "$pid" ]; then kill "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true; fi
    rm -rf -- "$work"
}
trap cleanup EXIT

fail() { echo "检查失败：$*" >&2; [ -f "$work/serve.log" ] && tail -n 20 "$work/serve.log" >&2; exit 1; }

(cd "$(dirname "$tarball")" && sha256sum -c "$(basename "$tarball").sha256" >/dev/null) \
    || fail "摘要不符"
tar -C "$work" -xzf "$tarball"
pkg="$(find "$work" -mindepth 1 -maxdepth 1 -type d -name 'agent-os-*')"
r="$work/root"
"$pkg/install.sh" --root "$r" >/dev/null

for f in usr/local/bin/agent-os opt/agent-os/bin/agent opt/agent-os/bin/bash \
    etc/agent-os/agent-os.toml usr/lib/systemd/system/agent-os.service \
    usr/lib/systemd/system/agent-os-node.service; do
    [ -e "$r/$f" ] || fail "缺少 $f"
done
[ "$(stat -c %a "$r/etc/agent-os/agent-os.toml")" = 640 ] || fail "配置权限不是 0640"
[ "$("$r/usr/local/bin/agent-os" --version)" = "agent-os $(cat "$pkg/VERSION")" ] || fail "服务版本和发行包不匹配"
"$r/opt/agent-os/bin/bash" -c 'exit 0' || fail "静态 Bash 不能运行"
[ "$(head -c 4 "$r/opt/agent-os/bin/agent" | od -An -c | tr -d ' ')" = '177ELF' ] \
    || fail "agent 不是可执行文件"

port=$(( 20000 + RANDOM % 20000 ))
cat > "$r/etc/agent-os/agent-os.toml" <<CONF
# 检查用配置
[runtime]
data_dir = "$r/var/lib/agent-os"
driver = "sim"
base_systems = ["debian-13"]

[[model_connections]]
name = "example"
models = ["example-model"]

[admin]
listen = ["127.0.0.1:$port"]
tls = "off"
username = "admin"
password_hash = "\$argon2id\$v=19\$m=19456,t=2,p=1\$ZXhhbXBsZXNhbHQwMDAw\$REPLACE+ME+WITH+YOUR+OWN+HASH+0000000000"
CONF
cp "$r/etc/agent-os/agent-os.toml" "$work/config.copy"
chmod 0700 "$r/etc/agent-os"

serve() {
    "$r/usr/local/bin/agent-os" --config "$r/etc/agent-os/agent-os.toml" serve >>"$work/serve.log" 2>&1 &
    pid=$!
    for _ in $(seq 1 100); do
        if curl -fsS -o /dev/null "http://127.0.0.1:$port/" 2>/dev/null; then return 0; fi
        kill -0 "$pid" 2>/dev/null || fail "服务退出"
        sleep 0.1
    done
    fail "服务没有在 10 秒内响应"
}
stop() { kill "$pid"; wait "$pid" 2>/dev/null || true; pid=; }

serve
stop
[ -s "$r/var/lib/agent-os/agent-os.db" ] || fail "没有生成数据库"
before="$(sha256sum < "$r/var/lib/agent-os/agent-os.db")"

# 可选独立执行端只安装到只读工具目录，重复安装保留它。
[ ! -e "$r/opt/agent-os/bin/codex" ] || fail "不应包含完整 Codex CLI"
if "$pkg/install.sh" --root "$r" --codex-exec-server "$work/missing" >/dev/null 2>&1; then
    fail "指定的执行端不存在时应拒绝安装"
fi
printf '#!/bin/sh\nexit 0\n' > "$work/exec"
chmod +x "$work/exec"
"$pkg/install.sh" --root "$r" --codex-exec-server "$work/exec" >/dev/null
# 更新：同一个包再装一次。
"$pkg/install.sh" --root "$r" >/dev/null
cmp -s "$work/exec" "$r/opt/agent-os/bin/codex-exec-server" || fail "升级丢失独立执行端"
[ -x "$r/opt/agent-os/bin/codex-exec-server" ] || fail "执行端不可执行"
cmp -s "$work/config.copy" "$r/etc/agent-os/agent-os.toml" || fail "更新改动了已有配置"
[ "$(stat -c %a "$r/etc/agent-os")" = 700 ] || fail "更新改动了已有配置目录权限"
[ -x "$r/opt/agent-os.prev/bin/agent" ] || fail "没有保留上一份工具目录"
[ -e "$r/opt/agent-os.new" ] && fail "残留 agent-os.new"
[ "$before" = "$(sha256sum < "$r/var/lib/agent-os/agent-os.db")" ] || fail "安装改动了数据库"

# 配置文件指向示例时，刷新示例也不能修改配置。
mv "$r/etc/agent-os/agent-os.toml" "$r/etc/agent-os/agent-os.example.toml"
ln -s agent-os.example.toml "$r/etc/agent-os/agent-os.toml"
"$pkg/install.sh" --root "$r" >/dev/null
cmp -s "$work/config.copy" "$r/etc/agent-os/agent-os.toml" || fail "升级覆盖了链接的配置"

# 早于工具版本目录的沙箱仍直接挂载 /opt/agent-os 时拒绝更新，不动任何文件。
legacy="$r/var/lib/agent-os/instances/inst-legacy/bundles/inst-legacy-e1"
mkdir -p "$legacy"
printf '{"mounts": [{"destination": "/opt/agent-os", "source": "/opt/agent-os"}]}' > "$legacy/config.json"
tools_before="$(ls -i -d "$r/opt/agent-os.prev")"
if "$pkg/install.sh" --root "$r" >/dev/null 2>&1; then
    fail "仍有直接挂载工具目录的沙箱时应拒绝更新"
fi
[ "$tools_before" = "$(ls -i -d "$r/opt/agent-os.prev")" ] || fail "拒绝更新时改动了上一份工具目录"
printf '{"mounts":[{"source":"/opt/agent-os"}]}' > "$legacy/config.json"
if "$pkg/install.sh" --root "$r" >/dev/null 2>&1; then
    fail "紧凑格式的 config.json 也应识别直接挂载"
fi
rm -rf "$r/var/lib/agent-os/instances/inst-legacy"

# 基础系统归档：模拟升级（改 VERSION），内容相同时沿用旧名字，不另存；内容不同时按
# 新默认名安装；写了 --rootfs-name 时按这个名字安装。
images="$r/var/lib/agent-os/images"
version="$(cat "$pkg/VERSION")"
printf 'rootfs-a' > "$work/rootfs-a.tar.zst"
printf 'rootfs-b' > "$work/rootfs-b.tar.zst"
"$pkg/install.sh" --root "$r" --rootfs "$work/rootfs-a.tar.zst" >/dev/null
[ -f "$images/debian-13-$version.tar.zst" ] || fail "没有按默认名安装基础系统"
cp -a "$pkg" "$work/pkg-next"
echo "$version-next" > "$work/pkg-next/VERSION"
out="$("$work/pkg-next/install.sh" --root "$r" --rootfs "$work/rootfs-a.tar.zst")"
[ -e "$images/debian-13-$version-next.tar.zst" ] && fail "内容相同的基础系统又存了一份"
case "$out" in *"沿用"*"debian-13-$version"*) ;; *) fail "没有提示沿用已有的基础系统" ;; esac
"$work/pkg-next/install.sh" --root "$r" --rootfs "$work/rootfs-a.tar.zst" --rootfs-name custom >/dev/null
cmp -s "$work/rootfs-a.tar.zst" "$images/custom.tar.zst" || fail "没有按 --rootfs-name 安装"
"$work/pkg-next/install.sh" --root "$r" --rootfs "$work/rootfs-b.tar.zst" >/dev/null
cmp -s "$work/rootfs-b.tar.zst" "$images/debian-13-$version-next.tar.zst" \
    || fail "内容不同的基础系统没有按新默认名安装"
printf 'existing' > "$images/bound.tar"
if "$pkg/install.sh" --root "$r" --rootfs "$work/rootfs-b.tar.zst" --rootfs-name bound >/dev/null 2>&1; then
    fail "新归档不能取代已绑定的同名 .tar"
fi
[ ! -e "$images/bound.tar.zst" ] || fail "新归档改变了基础系统的解析结果"
rm -rf "$work/pkg-next"

# 虚拟机归档预检必须在换掉宿主服务之前完成。
vm="$work/vm"
mkdir -p "$vm/modules/test"
for f in cloud-hypervisor virtiofsd initrd.img versions; do echo test > "$vm/$f"; done
chmod 0755 "$vm/cloud-hypervisor" "$vm/virtiofsd"
tar --zstd -C "$vm" -cf "$work/vm.tar.zst" .
old_bin="$(stat -c %i "$r/usr/local/bin/agent-os")"
if "$pkg/install.sh" --root "$r" --vm "$work/vm.tar.zst" >/dev/null 2>&1; then
    fail "虚拟机归档缺少本机内核时应拒绝更新"
fi
[ "$old_bin" = "$(stat -c %i "$r/usr/local/bin/agent-os")" ] || fail "预检失败却替换了宿主服务"
case "$(uname -m)" in x86_64) kernel=vmlinux ;; aarch64) kernel=Image ;; esac
echo test > "$vm/$kernel"
tar --zstd -C "$vm" -cf "$work/vm.tar.zst" .
"$pkg/install.sh" --root "$r" --vm "$work/vm.tar.zst" >/dev/null
"$pkg/install.sh" --root "$r" --vm "$work/vm.tar.zst" >/dev/null
[ -s "$r/usr/lib/agent-os/vm/$kernel" ] || fail "未安装内核"
[ ! -e "$r/usr/lib/agent-os/vm.prev" ] || fail "重复安装了相同的虚拟机归档"

serve
stop
echo "发行包检查通过：$(basename "$tarball")"
