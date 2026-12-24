#!/usr/bin/env bash
# 仅在一次性 Linux runner 上运行。用发行包里的工具和待发布镜像执行真实沙箱测试。
set -euo pipefail
tarball=$(realpath "${1:?需要发行包}")
dir="${RUNNER_TEMP:?}/sandbox-test"
mkdir -p "$dir"
arch=$(uname -m)
case "$arch" in
    x86_64) codex=3da0545a06abce845d6d4fa13d1ef39e305abf243d0906f046b37771980c70e8 ;;
    aarch64) codex=a805aa9d7e7310a6051f6277c71459cffecc2f17aa677ed883c59c40bb6a06a1 ;;
    *) exit 2 ;;
esac
(
    cd "$dir"
    curl -fsSL --retry 3 "https://github.com/openai/codex/releases/download/rust-v0.178.0/codex-package-$arch-unknown-linux-musl.tar.zst" -o codex.tar.zst
    echo "$codex  codex.tar.zst" | sha256sum -c -
    tar --zstd -xf codex.tar.zst bin/codex-exec-server
    tar -xzf "$tarball"
    pkg="$dir/$(basename "$tarball" .tar.gz)"
    "$pkg/install.sh" --root "$dir/stage" --codex-exec-server "$dir/bin/codex-exec-server"
    "$pkg/install.sh" --root "$dir/stage"
    mv stage/opt/agent-os tools
    test ! -e tools/bin/codex
    tools/bin/codex-exec-server --version | grep -Fx 'codex-exec-server 0.178.0'
    timeout 10 tools/bin/codex-exec-server --listen stdio </dev/null
    case "$arch" in
      x86_64) sum=f28c69c5312596b0fcb828158cb95476b58178b0062372f0c0ac3081bb2597316d2341ff2659fcc2c01f89c4d9dfde2e667ca8624af903c25f79fcb8bd2c4bf8 ;;
      aarch64) sum=f614efefc88fae5f1cf120dc1889df470b2b703a33adc2a5846d29a41d9b6ead39fe56791250b133fb5a9bcda1749d3f22dfd82d91c11b0cd3d10bb7fd26b984 ;;
    esac
    curl -fsSL --retry 3 "https://storage.googleapis.com/gvisor/releases/release/20261207.4/$arch/gvisor.tar.zstd" -o gvisor.tar.zstd
    echo "$sum  gvisor.tar.zstd" | sha512sum -c -
    tar --zstd -xf gvisor.tar.zstd
    ./runsc --version
)
for name in bridge static; do
    if ! test -x "/usr/lib/cni/$name"; then
        # Ubuntu 同时列出真实文件和 /opt 下的链接，只选一个可执行文件。
        for plugin in "/usr/bin/containernetworking-plugins/$name" "/opt/cni/bin/$name"; do
            if test -x "$plugin"; then
                sudo install -Dm755 "$plugin" "/usr/lib/cni/$name"
                break
            fi
        done
        test -x "/usr/lib/cni/$name"
    fi
done
mkdir -p "$dir/images"
ln "$RUNNER_TEMP/images/debian-13.tar.zst" "$dir/images/debian-13.tar.zst"
test_bin=$(CARGO_PROFILE_DEV_DEBUG=0 cargo test --locked --test a45_runsc --no-run --message-format=json |
    jq -r 'select(.target.name == "a45_runsc" and .executable != null) | .executable')
test -x "$test_bin"
sudo env AGENT_OS_TEST_RUNSC="$dir" AGENT_OS_TEST_RUNSC_BIN="$dir/runsc" \
    timeout 480 "$test_bin" --test-threads=1 --nocapture
