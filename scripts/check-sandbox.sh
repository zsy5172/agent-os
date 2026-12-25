#!/usr/bin/env bash
# 仅在一次性 Linux runner 上运行。用真实的容器和虚拟机跑沙箱测试（25）。
# 用法：scripts/check-sandbox.sh 目录
# 目录里要有 tools/（build-tools.sh）、images/debian-13.tar.zst（build-rootfs.sh）和
# vm/（build-vm.sh）。没有 /dev/kvm 的 runner（托管的 ARM64）只测容器。
set -euo pipefail
dir="$(cd "${1:?用法：scripts/check-sandbox.sh 目录}" && pwd)"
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
run() {
    local test="$1" bin
    shift
    bin=$(CARGO_PROFILE_DEV_DEBUG=0 cargo test --locked -p agent-os --test "$test" --no-run --message-format=json |
        jq -r --arg t "$test" 'select(.target.name == $t and .executable != null) | .executable')
    test -x "$bin"
    sudo env "$@" timeout 480 "$bin" --test-threads=1 --nocapture
}
run a122_container AGENT_OS_TEST_RUNC="$dir" AGENT_OS_TEST_RUNC_CNI=/usr/lib/cni
if test -c /dev/kvm; then
    # 虚拟机程序以低权限的编号运行，进不了 runner 的主目录，放到正式的安装位置。
    sudo rm -rf /usr/lib/agent-os/vm
    sudo mkdir -p /usr/lib/agent-os
    sudo cp -r --no-preserve=ownership "$dir/vm" /usr/lib/agent-os/vm
    run a121_vm AGENT_OS_TEST_VM="$dir" AGENT_OS_TEST_VM_CNI=/usr/lib/cni \
        AGENT_OS_TEST_VM_FILES=/usr/lib/agent-os/vm
elif [ "$(uname -m)" = x86_64 ]; then
    echo "x86_64 runner 上没有 /dev/kvm，虚拟机没有测到" >&2
    exit 1
else
    echo "没有 /dev/kvm，跳过虚拟机测试"
fi
