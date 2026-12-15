---
doc_status: proposal
doc_owner: agent-os
status_reviewed: 2026-12-15
---

# 14 · 一个 Runtime 管理多个 gVisor 环境

## 从日报服务旁边开一个实验环境

主环境 `main` 正在跑日报。Agent 想试另一组 Python 依赖，不希望更改正在运行的服务。它仍然只写 Bash。下列命令是拟议接口，实际的独立实验见[验证记录](../implementation/gvisor-systrap.md)。

```bash
agent sandbox create lab
agent sandbox run lab -- bash -s <<'SCRIPT'
set -eu
cd /workspace
printf 'one,two\n' > sample.csv
python3 -c 'import csv; print(next(csv.reader(open("sample.csv"))))' > result.txt
SCRIPT
agent sandbox read lab result.txt > /workspace/lab-result.txt
agent sandbox stop lab
```

`main` 的 Shell 只把标记之间的字节送入目标作业的 stdin。宿主不拼接命令串。运行期间可以查询作业、取消或把长任务转到后台。主 Agent 收到带来源的输出，子环境不会因创建而开始调用模型。需要独立的第三方会话时按 [13](13-agent-backends.md) 的 L2 绑定环境。

## 一个环境的边界

| 概念 | 生命周期 |
| --- | --- |
| Runtime | 宿主唯一前台调度者，重启后接回仍在运行的实例 |
| 环境 | 稳定 `sandbox_id`、名称、所有者、配置和专属工作区 |
| 实例 | 某一环境的一次启动，使用新 `epoch`、独立 runsc ID、Sentry 和临时根 |
| 作业 | 绑定环境、代次、作业 ID 和游标。实例终止后不能假设进程仍在运行 |
| 内层容器 | 由该环境内的 Docker 管理，共用该环境的 Sentry，不计为新的宿主沙箱 |

同一用户态镜像可以只读复用，工作区与临时层不可隐式共享。每个实例都单独创建 runsc 根容器。两个 `exec` 会话或同一沙箱里的两个容器不提供这里要求的实例边界。首版主环境可管理自己的直接子环境，子环境不能递归创建实例或切换主会话。部署配置限制总数、并发启动数、CPU、内存、进程和磁盘用量，达到预算时直接返回可读错误。

## CLI 与数据交接

| 命令 | 行为 |
| --- | --- |
| `agent sandbox list` | 返回可见的环境、当前代次、状态、镜像摘要和阻塞项 |
| `agent sandbox create NAME` | 创建专属工作区并启动。默认使用普通模板，显式请求 `--profile docker` 时检查该平台是否通过验证 |
| `agent sandbox run NAME -- PROGRAM ARG...` | 拆出目标后按 argv 原样派发，默认 cwd 为目标的 `/workspace`。复用现有作业 ID、标准流和超时规则 |
| `agent sandbox read NAME PATH` | 从目标工作区读取一个相对路径的普通文件到 stdout，执行大小限制，拒绝越界路径、符号链接和特殊文件 |
| `agent sandbox stop NAME` | 停止派发并排空，存在阻塞项则报告。释放进程与临时层，保留工作区 |
| `agent sandbox start NAME` | 使用已确认组合启动已停止的环境，分配新代次 |
| `agent sandbox rebuild NAME` | 只重建目标环境，保留工作区。不会替换主机、Runtime 或其他环境 |

对目标的操作由宿主根据已绑定的调用方连接授权。先把名称解析为 ID 和代次，再登记操作。创建请求用请求 ID 去重，同名的另一请求返回冲突。重建、停止和清理都校验预期代次。停止、回退或释放名称都不删除用户数据。

文件读取在目标环境内通过已打开的工作区目录句柄完成，限制在该目录及其文件系统内，宿主仅转交有界字节流。传入文件可用 `agent sandbox run lab -- ...` 的 stdin。将结果视为不可信数据，无自动执行、合并或写入主环境的行为。

## 创建、接管与故障

1. Runtime 记录期望状态与请求 ID。Executor 在宿主按模板生成独立 OCI bundle，核对镜像摘要、工作区所有者与实际可写性。仅接受绝对 bundle 路径。登记启动意图、代次、运行套件路径和工作区租约后才启动。
2. 宿主使用 `runsc --platform=systrap`。校验实际身份、PID 1、本环境的 CLI 桥接、工作区和 Bash 回放。通过后开放任务，再按 [06](06-system-images.md) 执行本环境启动项。只有第一次进入该代次投递 `system.booted`，Runtime 重连不投递。
3. Runtime 重启或 Executor 重连时核对宿主启动 ID、runsc 实例、环境代次和作业状态。相符则接回。只有证实旧实例已终止才允许新实例写同一工作区。身份不明时暂停该环境，不按名称接管陌生进程。
4. 一个环境失联时继续接收消息并服务其他环境。丢失的进程按中断处理，结果不明的外部请求进入 `unknown`，不自动重发。只恢复显式登记的服务。重建和回退均生成新代次，旧代次迟到的结果只能写入旧记录。
5. 更新按 [11](11-activation-and-rollback.md) 逐个切换。宿主用摘要匹配的旧 runsc 管理旧实例，活动实例和回退副本仍引用的套件不得回收。

## 可选 Docker 环境

沙箱内由 systemd 启动自己的 dockerd，不向它提供宿主 Docker socket、物理块设备、管理目录或宿主网络。普通环境不预先获得 Docker 配置。内层的 root 与 Docker 管理员都属于同一信任范围。

按[官方说明](https://gvisor.dev/docs/tutorials/docker-in-gvisor/)逐版本验证 cgroup、runc、存储与网络。验证必须真正构建镜像并执行子容器，单看 `docker info` 不够。试验使用临时存储，环境重建后需重新构建镜像。长期业务数据应显式保存在本环境的工作区并另行备份。联网、端口映射、Compose、BuildKit 和长期卷恢复分别验收，不能从离线样例推断。配置不兼容时保留普通环境并返回诊断，禁止转用宿主 daemon。

---

[上一篇](13-agent-backends.md) · [提案索引](README.md)
