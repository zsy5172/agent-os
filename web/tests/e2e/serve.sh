#!/usr/bin/env bash
# 端到端测试用的 agent-os：模拟驱动、回声 Agent、临时数据目录。
# 管理员 admin / secret123，哈希只用于测试。
set -euo pipefail
port="${1:-7712}"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
bin="${AGENT_OS_BIN:-$here/../../../target/debug/agent-os}"
dir="$(mktemp -d)"
trap 'rm -rf "$dir"' EXIT
cat > "$dir/agent-os.toml" <<TOML
[runtime]
data_dir = "$dir/data"
driver = "sim"
sim_echo = true
base_systems = ["debian-13"]
stop_timeout_secs = 5

[[model_connections]]
name = "example"
models = ["example-model"]

[live]
api_key_env = "AGENT_OS_E2E_FAKE_KEY"
url = "ws://127.0.0.1:1/live"

[admin]
listen = "127.0.0.1:$port"
tls = "off"
username = "admin"
password_hash = "\$argon2id\$v=19\$m=19456,t=2,p=1\$jEwj82OHUvgaKbFmj1hfTg\$3a4X+UzDRC7aOvYdFqnh7VBX9dY+ndv3omD7H+BlRL0"
TOML
chmod 600 "$dir/agent-os.toml"
"$bin" --config "$dir/agent-os.toml"
