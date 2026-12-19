#!/usr/bin/env bash
# 构建本机架构的宿主发行包（09）。见 docs/implementation/release.md。
# 用法：scripts/package.sh 版本 [输出目录]
# 依赖：rustup 的 <架构>-unknown-linux-musl 目标、musl-tools、bash-static。
set -euo pipefail
version="${1:?用法：scripts/package.sh 版本 [输出目录]}"
root="$(cd "$(dirname "$0")/.." && pwd)"
out="$(mkdir -p "${2:-$root/dist}" && cd "${2:-$root/dist}" && pwd)"
arch="$(uname -m)"
target="$arch-unknown-linux-musl"
name="agent-os-$version-$arch"

features=()
if [ -f "$root/web/dist/index.html" ]; then
    features=(--features embed-web)
else
    echo "没有 web/dist，管理页不嵌入发行包" >&2
fi
AGENT_OS_RELEASE_VERSION="$version" cargo build --manifest-path "$root/Cargo.toml" --release --locked --target "$target" \
    --bin agent-os "${features[@]}"

stage="$(mktemp -d)"
trap 'rm -rf -- "$stage"' EXIT
pkg="$stage/$name"
install -d -m 0755 "$pkg/bin" "$pkg/share"
install -m 0755 "$root/target/$target/release/agent-os" "$pkg/bin/agent-os"
"$root/scripts/build-tools.sh" "$pkg/tools" >/dev/null
install -m 0644 "$root/configs/agent-os.example.toml" "$pkg/share/agent-os.example.toml"
install -m 0644 "$root/scripts/agent-os.service" "$pkg/share/agent-os.service"
install -m 0644 "$root/scripts/agent-os-node.service" "$pkg/share/agent-os-node.service"
install -m 0755 "$root/scripts/install.sh" "$pkg/install.sh"
install -m 0644 "$root/LICENSE" "$root/README.md" "$pkg/"
printf '%s\n' "$version" > "$pkg/VERSION"

tarball="$out/$name.tar.gz"
tar --sort=name --owner=0 --group=0 --numeric-owner -C "$stage" -czf "$tarball" "$name"
(cd "$out" && sha256sum "$name.tar.gz" > "$name.tar.gz.sha256")
echo "已生成 $tarball"
