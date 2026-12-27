---
doc_status: implemented
doc_owner: agent-os
status_reviewed: 2026-12-28
---

# 验收用例与测试的对应

[12](../proposals/12-implementation-plan.md) 列出的验收用例各由哪些测试检查，以及哪些只能在真机或真实账号上看。测试文件的路径相对 `crates/agent-os/`，以 `web/` 和 `scripts/` 开头的相对仓库根目录。`scripts/check-docs.py` 核对每个用例都在表里、写到的文件都存在。

“自动测试”一栏的内容在 CI 里每次推送都跑，Rust 测试在 SQLite 和 PostgreSQL 上各一次。`tests/a122_container.rs` 和 `tests/a121_vm.rs` 用真实的容器和虚拟机：x86_64 两种都测，ARM64 只测容器（托管的 runner 没有 `/dev/kvm`）。“人工”一栏写已有的真机记录在哪里，或还缺什么。

2026-12-27 对照全表后补上了缺的自动测试（`a02_daemon`、`a10_reconnect`、模拟推送服务等），当时在 Ubuntu 24.04 x86_64 上，SQLite 和 PostgreSQL 16 各 558 个测试通过，新增的几个文件在三组并行的负载下各重复 15 次，没有失败。

## 对应表

| 用例 | 自动测试 | 人工 |
| --- | --- | --- |
| A01 | `src/supervisor/isolation.rs`、`tests/a119_isolation.rs` | |
| A02 | `tests/a02_daemon.rs`、`tests/a122_container.rs`、`tests/a121_vm.rs` | |
| A03、A04 | `tests/a10_reconnect.rs` | |
| A05 | `tests/a38_auth.rs`、`tests/a39_instances.rs`、`src/admin/guard.rs`、`src/supervisor/network.rs` | |
| A06 | `tests/a02_daemon.rs`、`tests/a10_reconnect.rs`、`src/runtime/provider.rs` | |
| A07 | `src/runtime/provider.rs`、`src/runtime/agent_loop/tests.rs`、`tests/a44_model_loop.rs` | |
| A08 | `tests/a44_model_loop.rs`、`tests/a10_reconnect.rs`、`tests/a40_timeline.rs` | |
| A09 | `src/runtime/agent_loop/tests.rs`、`src/runtime/schedule.rs`、`tests/a20_replay.rs`、`tests/a96_wecom.rs` | |
| A10 | `tests/a10_reconnect.rs`、`src/supervisor/conn.rs`、`src/lifecycle.rs` | |
| A11 | `tests/a14_reset_recovery.rs`、`tests/a39_instances.rs`、`tests/a44_model_loop.rs` | |
| A12 | `tests/a02_daemon.rs`、`tests/a14_reset_recovery.rs` | |
| A13 | `tests/a14_reset_recovery.rs`、`src/supervisor/rootfs.rs`、`src/lifecycle.rs` | |
| A14 | `tests/a14_reset_recovery.rs`、`src/lifecycle.rs` | |
| A15 | `tests/a122_container.rs`、`tests/a121_vm.rs`、`src/supervisor/network.rs`、`src/supervisor/oci.rs` | |
| A16 | `tests/a10_reconnect.rs`、`tests/a122_container.rs`、`tests/a74_remote_execution.rs` | |
| A17 | `scripts/check-package.sh` | [记录](release.md#a17-验证记录)、[宿主重启](release.md#宿主重启2026-12-28)。缺：PostgreSQL、ARM64 上的 Main |
| A18 | `tests/a18_backends.rs` | |
| A19 | `tests/a122_container.rs`、`tests/a121_vm.rs` | |
| A20 | `tests/a20_replay.rs` | |
| A21 | `tests/a21_backup.rs`、`src/safefs.rs` | |
| A22 | `tests/a02_daemon.rs`、`src/supervisor/conn.rs`、`src/runtime/agent_loop/tests.rs` | |
| A23 | `tests/a122_container.rs`、`src/lifecycle.rs`、`src/protocol.rs` | |
| A24 | `tests/a122_container.rs`、`tests/a44_model_loop.rs`、`src/guest/jobs.rs` | |
| A25 | `src/backend/codex/relay.rs`、`src/backend/codex/proto.rs` | [记录](agent-backends.md#真实-codex-验证记录) |
| A27 | `tests/a02_daemon.rs`、`tests/a10_reconnect.rs`、`src/supervisor/conn.rs` | |
| A28 | `tests/a122_container.rs`（固定地址与联网） | 同一节点上互相访问见 [Runtime 的放行规则记录](runtime.md#实例出网的放行规则) |
| A29 | `tests/a02_daemon.rs`、`tests/a10_reconnect.rs` | |
| A30 | `tests/a02_daemon.rs`、`src/supervisor/conn.rs` | |
| A31 | `tests/a39_instances.rs`、`tests/a122_container.rs`、`tests/a10_reconnect.rs`、`src/supervisor/poweroff.rs` | [Main 所在宿主的重启](release.md#宿主重启2026-12-28)、[节点重启](nodes.md#不同版本一起工作2026-12-27) |
| A32 | `tests/a02_daemon.rs`、`src/guest/vsock.rs` | |
| A33 | `tests/a122_container.rs`、`tests/a121_vm.rs`、`src/supervisor/network.rs`、`src/relay/rules.rs` | |
| A34 | `tests/a122_container.rs`、`tests/a121_vm.rs` | |
| A35 | `src/memory.rs`、`tests/a42_memory.rs` | |
| A36 | `tests/a10_reconnect.rs`、`src/runtime/agent_loop/tests.rs`、`tests/a20_replay.rs` | |
| A37 | `tests/a42_memory.rs`、`web/tests/e2e/admin.spec.ts` | |
| A38 | `tests/a38_auth.rs`、`tests/cli.rs` | |
| A39 | `tests/a39_instances.rs`、`src/lifecycle.rs`（停止超时后自己退出） | |
| A40 | `tests/a40_timeline.rs`、`web/tests/e2e/admin.spec.ts` | |
| A41 | `tests/a41_messages.rs` | |
| A42 | `tests/a42_memory.rs`、`web/tests/e2e/admin.spec.ts` | |
| A43 | `tests/a43_hardening.rs`、`tests/a38_auth.rs` | |
| A46、A47 | `tests/a46_main_agent.rs` | |
| A48 | `tests/a02_daemon.rs`、`tests/a10_reconnect.rs`、`tests/a46_main_agent.rs` | |
| A49、A50、A54 | `tests/a49_peer_messages.rs` | |
| A51、A52 | `tests/a51_admin_recovery.rs` | |
| A53、A60 | `tests/a53_codex_peers.rs` | [记录](agent-backends.md#真实-codex-验证记录) |
| A55–A59 | `tests/a46_main_agent.rs` | |
| A61、A62 | `tests/a61_rebind.rs` | 缺：真实限流 |
| A63–A65 | `tests/a63_auto_reply.rs` | |
| A66 | `tests/a66_handoff.rs` | |
| A67 | `src/backend/codex/relay.rs` | 没有对照 `stdio-mux`，见 [Codex 后端的限制](agent-backends.md#限制) |
| A68 | `tests/a68_accounts.rs`、`src/backend/codex/account.rs` | 缺：官方地址的 `api_key` 账号 |
| A69 | `tests/a69_nodes.rs` | |
| A70–A73、A80 | `tests/a70_node_connection.rs` | |
| A74–A79 | `tests/a74_remote_execution.rs`、`src/supervisor/nodes.rs` | [节点记录](nodes.md)。缺：跨公网 |
| A81 | `src/addresses.rs`、`src/node/hub.rs`、`src/node/netcheck.rs` | |
| A82–A85 | `tests/a82_relay.rs`、`src/relay/rules.rs`、`src/relay/mod.rs` | [节点记录](nodes.md) |
| A86–A90 | `tests/a86_live.rs`、`src/admin/live.rs`、`web/tests/e2e/admin.spec.ts` | 缺：真实的 GPT-Live |
| A91、A92 | `tests/a91_im_entry.rs`、`tests/a92_im_bindings.rs`、`web/tests/e2e/im.spec.ts` | |
| A93 | `tests/a93_im_outbound.rs` | |
| A94 | `tests/a94_im_attach.rs`、`tests/a74_remote_execution.rs` | |
| A95 | `tests/a95_feishu.rs` | 缺：真实的飞书应用 |
| A96 | `tests/a96_wecom.rs` | 缺：真实的企业微信机器人 |
| A97、A98、A100 | `tests/a97_media.rs`、`src/media.rs`、`src/runtime/provider.rs` | [真实模型和浏览器的记录](native-media.md#验证)。缺：接受音频的型号 |
| A99 | `src/backend/codex/relay.rs`、`tests/a53_codex_peers.rs` | [记录](agent-backends.md#真实-codex-验证记录) |
| A101、A102 | `web/tests/e2e/pwa.spec.ts` | 缺：各浏览器的安装入口，随 A107 |
| A103 | `web/tests/e2e/screens.spec.ts`、`web/tests/e2e/pwa.spec.ts` | 缺：真机的安全区和软键盘 |
| A104 | `web/tests/e2e/pwa.spec.ts`、`tests/a105_push_sources.rs`、`tests/a105_push_cli.rs`、`src/admin/push.rs` | |
| A105 | `src/admin/push/mock.rs`、`src/admin/push.rs` | |
| A106 | `tests/a105_push_sources.rs`、`src/admin/push.rs`、`web/tests/e2e/pwa.spec.ts` | |
| A107 | 不在 CI | 缺：全部 |
| A108–A110、A112、A114、A118 | `tests/a108_hardware.rs`、`tests/a74_remote_execution.rs`、`src/hardware/emul/tests.rs`、`src/hardware/usbip.rs`、`src/hardware/storage.rs` | [硬件记录](hardware.md#真机验证记录)。缺：真实的 U 盘 |
| A111 | `src/hardware/emul/tests.rs` | [硬件记录](hardware.md#真机验证记录)。缺：板载串口、RS232 的接收 |
| A113 | 不在 CI | 声卡见[硬件记录](hardware.md#真机验证记录)。缺：摄像头 |
| A115 | 不在 CI | [硬件记录](hardware.md#真机验证记录)。缺：摄像头和真实的 U 盘 |
| A116 | `src/hardware/usbip.rs`、`src/hardware/host.rs`、`src/hardware/nic.rs` | [硬件记录](hardware.md#真机验证记录) |
| A117 | `tests/a74_remote_execution.rs`、`src/hardware/gpio.rs` | [硬件记录](hardware.md#真机验证记录) |
| A119、A123 | `tests/a119_isolation.rs`、`src/supervisor/isolation.rs`、`src/supervisor/rootfs.rs` | |
| A120 | `scripts/check-sandbox.sh` | 缺：ARM64 上的虚拟机 |
| A121 | `tests/a121_vm.rs`、`src/supervisor/vm.rs`、`src/guest/vsock.rs` | [运行方式记录](isolation.md#真机验证记录)。缺：ARM64 |
| A122 | `tests/a122_container.rs`、`src/supervisor/runc.rs`、`src/supervisor/oci.rs` | [运行方式记录](isolation.md#真机验证记录) |
| A124 | 不在 CI | [运行方式记录](isolation.md#真机验证记录) |
| A125 | `tests/a125_pages.rs`、`tests/a82_relay.rs`、`web/tests/e2e/admin.spec.ts` | |
| A126 | `tests/a126_device_call.rs`、`src/guest/call.rs`、`src/admin/live/tasks.rs` | [通话记录](live.md)。缺：真人在不同距离和噪声下说话 |
| A127 | `src/runtime/provider.rs`、`tests/a44_model_loop.rs` | 缺：真实的 Claude 和带 `reasoning_content` 的型号 |
| A128 | `tests/a20_replay.rs`、`src/runtime/provider.rs` | [真实模型的记录](runtime.md#脚本写错地方与换连接2026-12-27)。缺：真实的 Claude |
| A129 | `tests/a44_model_loop.rs`、`src/runtime/provider.rs` | |
| A130 | `src/runtime/agent_loop/tests.rs`、`src/runtime/provider.rs` | [真实模型的记录](runtime.md#脚本写错地方与换连接2026-12-27) |

## 还缺的人工核对

这些要真实的设备、账号或第二台机器，代码都已写好：

- **手机和电脑上的通知**（A101、A103、A107）：安装、授权、送达、点开，以及独立窗口的安全区和软键盘。
- **飞书和企业微信**（A95、A96）：真实的应用和机器人各收发一次文字、图片和文件。
- **真实模型**（A97、A98、A127、A128）：接受音频的型号、Claude 官方接口、带 `reasoning_content` 的型号。
- **GPT-Live**（A86–A90、A126）：语音质量、插话、委派时机和计费。
- **Codex 账号**（A61、A68）：官方地址的 `api_key` 账号、真实限流、两个账号之间切换。
- **硬件**（A111、A113–A115）：真实的 U 盘和摄像头、板载串口、RS232 的接收。
- **宿主**（A17、A120、A121）：运行虚拟机的宿主真实重启、ARM64 上的虚拟机、长时间运行。
- **节点**（A74–A79）：跨公网的节点。
