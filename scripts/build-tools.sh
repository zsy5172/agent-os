#!/usr/bin/env bash
# 生成实例内只读挂载的工具目录（默认 /opt/agent-os）：静态链接的 agent 与 bash。
# 用法：scripts/build-tools.sh [目标目录]
# 依赖：rustup 的本机架构（x86_64 或 aarch64）-unknown-linux-musl 目标、musl-tools、bash-static（Debian/Ubuntu 包名）。
set -euo pipefail
dest="${1:-/opt/agent-os}"
root="$(cd "$(dirname "$0")/.." && pwd)"
target="$(uname -m)-unknown-linux-musl"
cargo build --manifest-path "$root/Cargo.toml" --release --locked --target "$target" --bin agent
bash_static="$(command -v bash-static || true)"
if [ -z "$bash_static" ] && [ -x /bin/bash-static ]; then
    bash_static=/bin/bash-static
fi
if [ -z "$bash_static" ]; then
    echo "找不到 bash-static，请先安装（例如 apt-get install bash-static）" >&2
    exit 1
fi
install -d -m 0755 "$dest/bin"
install -m 0755 "$root/target/$target/release/agent" "$dest/bin/agent"
install -m 0755 "$bash_static" "$dest/bin/bash"
echo "工具目录已更新：$dest"
