#!/usr/bin/env bash
# 构建管理端前端到 web/dist，供 `cargo build --features embed-web` 嵌入（见 docs/implementation/admin-frontend.md）。
# 需要 Node 22.12 以上；pnpm 按 web/package.json 的 packageManager 由 corepack 启用。
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root/web"

if ! command -v pnpm >/dev/null 2>&1; then
  corepack enable pnpm
fi

pnpm install --frozen-lockfile
pnpm run build
pnpm run test

test -f dist/index.html
echo "web/dist 已构建"
