---
doc_status: implemented
doc_owner: agent-os
status_reviewed: 2026-12-17
---

# 发行包、安装与更新

本篇记录 [09](../proposals/09-build-and-release.md) 的实现：发行包的内容、安装脚本、宿主上的 systemd unit、更新流程和发布工作流。提交、测试环境、结果和限制记在文末。

## 范围

| 09 的内容 | 实现 |
| --- | --- |
| 宿主发行包 | `scripts/package.sh` 生成 `agent-os-<版本>-<架构>.tar.gz`：静态 `agent-os`、工具目录、示例配置、systemd unit、安装脚本 |
| 基础系统归档 | `scripts/build-rootfs.sh` 不变，发布时每种架构生成一份，资产名 `rootfs-debian-13-<架构>.tar.zst` |
| 安装与更新 | 包内的 `install.sh`，可重复执行。更新即用新包再执行一次，然后重启服务 |
| 服务管理 | 包内的 `agent-os.service`，由管理员启用 |
| 发布 | `.github/workflows/release.yml`：版本标签触发，测试、按架构构建、检查后发布 |

管理页前端见[管理端前端](admin-frontend.md)。发布工作流先用 `scripts/build-web.sh` 构建 `web/dist`，发行包因此带 `embed-web`；本地打包时没有 `web/dist` 则不嵌入，访问页面显示“前端未构建”的说明页，见[管理端后端](admin-backend.md#静态资源)。Codex 的二进制不进发行包，见[第三方后端](agent-backends.md)。

## 代码结构

```text
scripts/package.sh              构建并打包一种架构（本机架构）
scripts/install.sh              随包分发的安装脚本
scripts/agent-os.service        宿主上的 systemd unit
scripts/check-package.sh        解包、安装、启动、再安装、再启动的冒烟检查
.github/workflows/release.yml   发布工作流
```

## 发行包

`scripts/package.sh <版本> [输出目录]` 在本机架构（`x86_64` 或 `aarch64`）上构建，输出目录默认为 `dist/`。

```text
agent-os-<版本>-<架构>/
  bin/agent-os                 musl 静态链接的宿主服务
  tools/bin/agent              scripts/build-tools.sh 的输出（musl 静态）
  tools/bin/bash               静态 Bash
  share/agent-os.example.toml
  share/agent-os.service
  install.sh
  VERSION                      版本号一行
  LICENSE  README.md
```

- 两个二进制都用 `<架构>-unknown-linux-musl` 目标、`--locked` 和 release 配置构建，不依赖宿主的 glibc。`agent-os` 在 `web/dist/index.html` 存在时加 `--features embed-web`。
- 打包时文件属主记为 root，归档内不含构建目录的路径、凭据或缓存。同时写出 `<包名>.tar.gz.sha256`。

## 安装脚本

`install.sh` 以 root 运行，可重复执行。所有路径都可以用 `--root DIR` 放到另一个根目录下，供检查脚本使用。

| 选项 | 默认 | 说明 |
| --- | --- | --- |
| `--root DIR` | `/` | 安装到这个根目录下 |
| `--rootfs FILE` | 无 | 同时安装一份基础系统归档 |
| `--rootfs-name NAME` | `debian-13-<版本>` | 归档安装为 `<images_dir>/<NAME>.tar.zst` |
| `--data-dir DIR` | `/var/lib/agent-os` | 服务的数据目录，用来检查仍直接挂载旧工具目录的沙箱 |

步骤：

1. **宿主服务**。新文件先写到 `/usr/local/bin/agent-os.new`，再改名替换。正在运行的服务继续使用旧文件，重启后才用新版本。
2. **工具目录**。写到 `/opt/agent-os.new`，然后把现有的 `/opt/agent-os` 改名为 `/opt/agent-os.prev`（只保留上一份，供回退），再把新目录改名为 `/opt/agent-os`。实例挂载的是服务启动沙箱时复制的版本目录（[Runtime](runtime.md#工具版本)），不受替换影响，停启或重建后才用新工具（09）。
   早于版本目录的沙箱直接挂载 `/opt/agent-os`，改名后它们用的是 `/opt/agent-os.prev`。所以脚本在改动任何文件之前检查数据目录里的 bundle：有 `config.json` 仍以 `/opt/agent-os` 为来源、且 `/opt/agent-os.prev` 已存在时拒绝安装，提示先停启这些实例。
3. **配置**。`/etc/agent-os/agent-os.toml` 不存在时从示例复制，属主 root，权限 0640；已存在时不改动。示例另存为 `/etc/agent-os/agent-os.example.toml` 供对照，每次覆盖。
4. **systemd unit**。写到 `/usr/lib/systemd/system/agent-os.service`。目标根目录是 `/` 且有 `systemctl` 时执行 `systemctl daemon-reload`。脚本不启用、不启动、不重启服务。
5. **基础系统**（给了 `--rootfs` 时）。目标文件已存在且内容不同就拒绝，不覆盖已绑定实例可能还在用的归档（09）。内容相同时跳过。安装后提示把名字加入 `base_systems`。
6. 打印版本、安装的路径和下一步要执行的命令。

安装脚本不检查远端版本，不下载任何东西（09）。

## 宿主 unit

```ini
[Service]
ExecStart=/usr/local/bin/agent-os --config /etc/agent-os/agent-os.toml serve
KillMode=process
Restart=on-failure
RestartSec=5
```

- `KillMode=process`：停止或重启服务时只结束 `agent-os` 本身。实例的沙箱和其中的作业继续运行，服务启动后按 [03](../proposals/03-rust-runtime.md) 接回（[Runtime](runtime.md) 的“重连与恢复”）。沙箱的 cgroup 在 `/agent-os/<runsc ID>`，不在服务的 cgroup 里。
- 服务以 root 运行，因为 runsc、CNI 和实例目录都需要 root（[06](../proposals/06-system-images.md)）。
- `After=network-online.target`，`WantedBy=multi-user.target`。

## 更新

管理员的步骤（与 09 一致）：

1. 备份数据目录；用 PostgreSQL 时同时备份数据库。
2. 解开新包，执行 `./install.sh`。
3. `systemctl restart agent-os`。

服务启动时：

- 数据库按迁移版本升级。数据库比程序新时拒绝启动，说明双方版本（[存储](storage.md)）。
- 仍启用的实例逐个接回。宿主与 daemon 的协议有交集时按最高共同版本继续；没有交集时实例进入 `paused`，原因里有双方支持的范围，作业保留，不强制重建（[Runtime](runtime.md#暂停)）。管理员停启该实例后，新一代换用新的工具版本，系统目录里已安装的软件保留。
- 新的基础系统归档只给新建实例或管理员改选后重建的实例使用。

## 发布工作流

`release.yml` 在推送 `v*` 标签时运行：

| 任务 | 权限 | 内容 |
| --- | --- | --- |
| `test` | 只读 | 格式、静态检查、SQLite 与 PostgreSQL 两套测试 |
| `build`（x86_64、aarch64 两个原生 runner） | 只读 | `package.sh`、`check-package.sh`、`build-rootfs.sh`，上传为工作流产物 |
| `publish` | `contents: write` | 下载产物，生成 `SHA256SUMS`，用 `gh release create --verify-tag` 发布 |

- 只有 `publish` 取得写权限，且不检出代码、不运行构建产物。
- Action 都固定到提交号。没有使用第三方发布 Action，发布用 runner 自带的 `gh`。
- 打包前用 `actions/setup-node` 装 Node 22，运行 `scripts/build-web.sh`（pnpm 冻结锁文件安装、类型检查、构建、单元测试），失败则不打包。

## 提交、测试与结果

环境：Ubuntu 24.04 x86_64，Rust 1.97.0，`x86_64-unknown-linux-musl`。

- `scripts/package.sh v0.0.0-test /tmp/dist` 生成的包约 11 MB（未去符号的 `agent-os` 约 24 MB），归档里的属主都是 0。
- `scripts/check-package.sh` 通过：摘要正确；安装后文件齐全，配置权限 0640；`sim` 驱动启动并在回环地址响应；再次安装后配置未变、保留了 `/opt/agent-os.prev`、数据库未被改动，服务再次启动正常。
- 手工检查 `--rootfs`：同名同内容跳过；同名不同内容在安装任何文件之前拒绝，退出码 1；名称含空格等字符时退出码 2。
- `release.yml` 只做了 YAML 解析检查，还没有在 GitHub 上运行过。

## 限制

- 发布工作流没有实际跑过，第一次推送版本标签时需要看一遍结果，特别是 ARM64 runner 上的 musl 构建和 `build-rootfs.sh`（本环境无法访问 Debian 镜像源）。
- 没有在真实宿主上用 root 安装、启用 systemd unit，也没有验证 `KillMode=process` 下重启服务时 runsc 沙箱确实保留并被接回。这对应 A17，需要在装有 runsc 的机器上验证。
- 发行包不含 Codex 二进制。
- 安装脚本只处理 systemd；没有 deb、rpm 包。

---

[Runtime 实现](runtime.md) · [提案索引](../proposals/README.md)
