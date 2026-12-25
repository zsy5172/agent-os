---
doc_status: implementation
doc_owner: agent-os
status_reviewed: 2026-12-25
---

# 硬件实现 · 识别、授权与跨节点传递

本文实现 [24 号提案](../proposals/24-hardware-devices.md)：节点识别本机硬件并上报，管理员在管理页启用，管理员或管理 Agent 授权给实例，硬件经 USB/IP 送到任一节点上的虚拟机或容器。验收项为 [12](../proposals/12-implementation-plan.md) 的 A108–A118。实例的运行方式见 [isolation](isolation.md)，节点会话见 [nodes](nodes.md)。

## 分批

按提案的实现顺序拆成五批，每批单独发布。尚未实现的种类在管理页显示“本版本尚未支持”，接口返回 `hardware_unsupported`。

| 批次 | 内容 | 能否在 CI 验证 |
| --- | --- | --- |
| 1 | 识别与上报、`[hardware]` 配置、数据表、启用与授权的接口、`agent admin hardware`、系统事件与提示词、管理页 | 能，用模拟的硬件目录 |
| 2 | USB 设备整台传递：硬件流、USB/IP 导出与挂入、容器的接口过滤和设备文件、虚拟机里的挂入、断开与恢复 | 只能验证程序逻辑（协议和流的对接用模拟的内核接口）。云端没有 USB 和 USB/IP 模块，真实传递要在开发板和 KVM 机器上 |
| 3 | 节点模拟的 USB 串口、I²C 适配器和 GPIO 适配器 | 同上，模拟设备的应答能用单元测试 |
| 4 | U 盘的挂载与弹出，摄像头和声卡 | 同上 |
| 5 | 没有节点程序的 USB/IP 来源 | 同上 |

第 1 批只能启用 USB 设备；板载串口、GPIO 和 I²C 能识别和列出，启用返回 `hardware_unsupported`，到第 3 批开放。USB 设备在第 2 批之前只能启用和授权，不会出现在实例里，管理页注明“传递随下一批实现”。第 3 至 5 批的细节在动手前补进本文，下面只写已定的方向。

## 识别（第 1 批）

### 读什么

节点只读 sysfs 和 `/proc`，不打开设备，不探测 I²C 地址。

| 种类 | 来源 | 列出的内容 |
| --- | --- | --- |
| `usb` | `/sys/bus/usb/devices/<busid>`（形如 `1-1.2`，跳过根集线器 `usbN` 和接口目录） | 厂商号、产品号、厂商和产品名称、序列号、速度、插口位置；每个接口的类、子类、协议、驱动名和它下面的 `tty`、`net`、`video4linux`、`sound`、`block` 设备名 |
| `serial` | `/sys/class/tty/` 中有 `device` 链接、不在 USB 下的端口 | 名称、所属控制器的 sysfs 位置。`type` 为 0（`unknown`）的不列出 |
| `gpio` | `/sys/bus/gpio/devices/gpiochipN` | 控制器：标签、引脚数和 sysfs 位置。引脚由管理员添加，不逐个列出 |
| `i2c` | `/sys/bus/i2c/devices/i2c-N` | 总线：名称和 sysfs 位置。总线上已登记的地址（`N-00XX`）记为不可启用 |

USB 集线器（设备类 9）不列出。名称、序列号等字符串去掉控制字符，最长 64 字符。

### 硬件 ID

节点为每个硬件生成不透明的 ID：种类前缀加依据的 SHA-256 前 16 个十六进制字符。

| 情况 | 依据 |
| --- | --- |
| USB，序列号在本机唯一 | `usb:<厂商号>:<产品号>:serial:<序列号>` |
| USB，没有序列号或序列号重复 | `usb:<厂商号>:<产品号>:port:<busid>`，记 `by_port = true` |
| 板载串口 | `serial:<控制器的 sysfs 位置>:<端口名>` |
| GPIO 引脚 | `gpio:<控制器的 sysfs 位置>:<引脚号>` |
| I²C 地址 | `i2c:<总线的 sysfs 位置>:<地址>` |

GPIO 引脚和 I²C 地址的 ID 由节点在管理员添加时按同样规则算出，Main 不自己拼。序列号只把末 4 位交给 Main 显示。

### 宿主在用

以下硬件列出但状态为 `host`（宿主在用），附原因，不能启用：

- USB 设备的某个接口有网卡，且这块网卡承载宿主的默认路由（读 `/proc/net/route` 和 `/proc/net/ipv6_route`）：`承载宿主的默认路由`。
- USB 设备的某个块设备或其分区已挂载、用作交换分区：`已挂载`、`用作交换分区`（读 `/proc/self/mountinfo` 和 `/proc/swaps`，按主次设备号比对）。
- 串口是系统控制台（`/sys/class/tty/console/active`）：`系统控制台`。
- 设备文件已被宿主上的其他进程打开（扫描 `/proc/*/fd`，按设备号比对，只在启用和接通时做）：`已被 <进程名> 打开`。
- I²C 地址已在内核登记：`内核已登记，可能是电源管理芯片`。GPIO 引脚被内核占用（`GPIO_V2_GET_LINEINFO_IOCTL` 的 `USED` 标记）：`内核在用`。这两项只在添加和启用时检查，随第 3 批实现。

### 上报与监听

- 节点在会话的 `report` 里增加可选的 `hardware` 字段，见下表。旧版本节点没有这个字段，Main 显示“节点版本较旧，不支持硬件”。
- 节点监听内核的插拔通知（`NETLINK_KOBJECT_UEVENT`，子系统 `usb`、`tty`、`gpio`、`i2c`），500 毫秒内的变化合并成一次重新识别，内容变了就立即发一次 `report`，另随 60 秒的周期上报。
- 本机节点由 Main 调用同一个函数，结果缓存 5 秒。模拟驱动（`driver = "sim"`）用固定的模拟目录，供测试使用：一个 USB 串口、一个没有序列号的同型号 USB 串口两台、一个 USB 网卡（承载默认路由）、一个系统控制台串口、一个空闲的板载串口、一个 GPIO 控制器和一条 I²C 总线。

```json
{
  "allow": ["usb", "serial", "i2c", "gpio"],
  "allow_remote": true,
  "allow_usbip": true,
  "devices": [
    {"id": "usb-3f2a…", "kind": "usb", "label": "USB 串口", "detail": "插口 1-1 · FTDI FT232R",
     "vendor": "0403", "product": "6001", "serial_tail": "4F2A", "by_port": false,
     "speed": "full", "interfaces": [{"number": 0, "class": "ff", "driver": "ftdi_sio", "nodes": ["ttyUSB0"], "net": false}],
     "state": "free", "reason": null}
  ],
  "gpio": [{"id": "gpiochip-…", "label": "300b000.pinctrl", "lines": 288}],
  "i2c": [{"id": "i2c-…", "name": "mv64xxx_i2c adapter"}]
}
```

`label` 按接口类给出：串口、摄像头、存储、声卡、网卡、HID、其他（取产品名）。节点所有者关闭的种类不识别也不上报，`allow` 里没有它。

## 节点所有者的配置（第 1 批）

```toml
[hardware]
# 不写时开放全部种类；空数组表示全部不开放
allow = ["usb", "serial", "i2c", "gpio"]
allow_remote = true
allow_usbip = true
```

Main 只读取上报的结果。本机节点读 Main 自己的配置。`allow_remote = false` 时，Main 拒绝把这个节点的硬件授权给其他节点上的实例（`hardware_remote_closed`），已有的跨节点授权在第 2 批不再接通。`agent-os node join` 的输出和升级说明写明“加入即同意管理员使用这台机器上的硬件，可在 `[hardware]` 收紧”。

## 数据（第 1 批）

迁移 14：

| 表 | 列 |
| --- | --- |
| `hardware` | `id`（`hw-` 加 12 位）、`node_id`、`hw_key`（节点生成的硬件 ID）、`kind`、`name`（唯一）、`params`（JSON）、`label`、`detail`、`enabled_at`、`enabled_by`。`(node_id, hw_key)` 唯一 |
| `hardware_grants` | `hardware_id`（主键，每个硬件最多一行）、`instance_id`、`granted_by`、`granted_at`、`revoke_pending`（0/1） |
| `usbip_sources` | `id`、`node_id`、`host`、`port`、`busid`、`vendor`、`product`、`added_at`（第 5 批使用） |

独占由 `hardware_grants` 的主键保证，并发授权只有一个插入成功，另一个返回冲突。

### 参数

| 种类 | `params` |
| --- | --- |
| `usb` | `{"allow_net": false}` |
| `serial` | `{}` |
| `i2c` | `{"bus": "<总线 ID>", "address": 68}`，地址范围 `0x08`–`0x77` |
| `gpio` | `{"chip": "<控制器 ID>", "line": 73, "direction": "in" | "out", "active_low": false, "bias": "none" | "pull-up" | "pull-down", "safe": 0, "grace_secs": 10}`，`safe` 只对输出有效 |

参数里出现其他字段、路径或设备号时返回 422 `invalid_request`。

## 接口（第 1 批）

| 方法与路径 | 说明 |
| --- | --- |
| `GET /api/nodes/{id}/hardware` | 节点开放的种类、识别到的硬件（合并已启用的名称、授权、状态）、GPIO 控制器和 I²C 总线。节点离线时返回最后一次上报，标注离线 |
| `POST /api/nodes/{id}/hardware` | 启用：`{"key": 硬件 ID, "name": 名称, "params": {...}}`。GPIO 和 I²C 提交 `{"kind": "gpio", "name", "params"}`，ID 由节点算出 |
| `PATCH /api/hardware/{hw}` | 改名称和参数 |
| `DELETE /api/hardware/{hw}` | 停用。有授权时返回 409 `hardware_granted`，列出实例 |
| `PUT /api/hardware/{hw}/grants/{instance}` | 授权。已授权给别的实例返回 409 `hardware_in_use` 和占用者；gVisor 实例返回 422 `hardware_gvisor`；已归档 422 `instance_archived`；`allow_remote = false` 且跨节点时 422 `hardware_remote_closed` |
| `DELETE /api/hardware/{hw}/grants/{instance}` | 收回 |
| `GET /api/instances/{id}/hardware` | 全部已启用的硬件和它们的授权，以及实例是否为 gVisor，供设置页使用 |

- **启用前的检查**。Main 让硬件所在节点重新识别并检查：本机直接调用，远端经 Main 打开的流发 `hardware_check {key, kind, params}`，节点答复规范化后的说明或拒绝原因。拒绝原因见“宿主在用”，另有 `硬件已不在`、`节点未开放`、`本版本尚未支持`。节点离线时返回 `node_offline`。
- **按插口识别**。启用 `by_port` 的硬件时答复里带 `warning`：“这台设备没有序列号，授权跟着插口走，同型号的设备互换插口时分辨不出”。
- **序列号重复**。识别结果里两台设备序列号相同时，它们都按插口生成 ID，并在 `replaces` 字段里带上按序列号算出的那个 ID。原来按序列号启用的那一行，因为识别结果里没有它的 ID，接通器不再接通它；节点页按 `replaces` 认出它，状态显示“序列号重复，已停用”（视图里 `conflict: true`），不算“已拔出”。新插入的那台按插口出现、未启用。管理员停用旧行后按插口重新启用。
- **审计**。`hardware.enable`、`hardware.update`、`hardware.disable`、`hardware.grant`、`hardware.revoke` 写入 `admin_audit`，详情含硬件名称、节点和实例，不含序列号。
- **名称**。小写字母、数字和连字符，1–32 个字符，不以连字符开头或结尾，同一 Main 内唯一（`hardware_name_taken`）。

### 授权的副作用

- **系统事件**。授权和收回各写一条系统事件 `{"kind": "hardware", "action": "granted" | "revoked", "name": 名称}`，不唤醒模型，渲染为 `[hardware meter granted: /dev/aos/meter]` 或 `[hardware meter revoked]`。
- **提示词**。实例有授权时，系统提示词末尾附加 24 号的说明，位置在管理说明之前。Codex 后端的开发者说明同样附加。
- **配置修订**。授权不进配置修订，恢复旧修订不改变授权。
- **归档**。归档实例时在同一事务里收回它的全部授权，记在归档那条审计里，不另写。
- **停用的实例**保持授权。

### 管理 Agent

`agent admin hardware [--json]` 列出已启用的硬件、节点和授权。`agent admin hardware grant HW ID` 和 `agent admin hardware revoke HW ID` 与页面效果相同，`HW` 是硬件名称或 ID。启用、停用和修改参数不提供，以 77 退出。审计的操作者为 `agent:<实例 ID>`。

## 管理页（第 1 批）

- **节点页**。每个节点的操作里增加“硬件”，打开对话框列出识别结果：名称、硬件说明、状态（未启用、已启用、已授权、已拔出、节点离线、宿主在用、本版本尚未支持）、授权给哪个实例，以及“启用”“停用”。点硬件说明列出 USB 设备的接口。已启用但这次没有识别到的硬件另列在后面。改名和改参数先只在接口里提供。启用对话框填名称；带网卡接口的 USB 设备另有“允许网卡（只对虚拟机有效，实例会多出不受网络规则约束的出口）”。
- **实例设置页**。增加“硬件”一节，按节点列出已启用的硬件，勾选即授权，取消即收回。已被其他实例占用的显示占用者，不能勾选。gVisor 实例显示“改为虚拟机或容器后才能使用硬件”。

## USB 整台传递（第 2 批）

### 两端的内核接口

USB/IP 的导入阶段（`OP_REQ_IMPORT`）不经过网络：A 和 B 各自直接操作本机内核，只需要 A 把设备的总线号、设备号和速度交给 B。之后两个内核之间的数据阶段（`USBIP_CMD_SUBMIT`、`USBIP_RET_SUBMIT`、`UNLINK`）经各自的一对 Unix 套接字进出，由节点和 Main 搬运。

- **A 导出**。从本次识别结果找到硬件（按硬件 ID 找到当前的 `busid`），核对厂商号、产品号与启用时一致、设备文件没有被宿主打开。写原驱动的 `unbind`，`usbip-host` 的 `match_busid`（`add <busid>`）和 `bind`；`usbip_status` 为 1 后建一对 Unix 流套接字，把一端的描述符号写入 `/sys/bus/usb/devices/<busid>/usbip_sockfd`，另一端接到硬件流上。结束时写 `-1`，从 `usbip-host` 解绑、`match_busid` 写 `del <busid>`，再写 `/sys/bus/usb/drivers_probe` 让原驱动接回。`usbip-host` 模块由节点在第一次导出时 `modprobe`。导出和收回在同一把锁内进行，每次导出有自己的序号：同一硬件断开后马上重新导出时，旧流可能后结束，它只收回自己那一次。
- **B 挂入分两步**。先把套接字交给内核（写 `attach`），随即开始搬运数据；同时等设备出现、核对和授权。设备要靠这条流上的数据才能枚举，等它出现之后再开始搬运会一直等到超时。所以 B 在第一步完成后就答复成功，第二步失败时关闭这条流，原因记在 B 的日志里，由接通器稍后重试。
- **B 是容器**。在宿主上 `modprobe vhci-hcd`，把虚拟控制器各根集线器的 `authorized_default` 和 `interface_authorized_default` 设为 0。从 `/sys/devices/platform/vhci_hcd.*/status*` 找一个空闲端口（高速及以下用 `hs` 集线器，超速用 `ss`），建一对套接字，写 `attach`（`<端口> <描述符> <总线号 << 16 | 设备号> <速度>`）。之后从 `status` 里这个端口的行读出设备在本机的总线号，最多等 10 秒：厂商号或产品号与启用时不符就写 `detach` 断开；相符时写设备的 `authorized`，再写允许接口的 `authorized`，全部写完后逐个写 `/sys/bus/usb/drivers_probe`，内核在授权接口后不会自己匹配驱动。不允许的接口：HID（类 3）、网卡类接口（见“识别”），以及无线控制器类（`e0`）。
- **设备文件进容器**。等接口下出现设备文件（最多 10 秒，数量 500 毫秒不变才算完）。节点按这些设备文件的设备号，在 `/run/agent-os/dev`（只有 root 能进、允许设备文件的 tmpfs）另建归实例编号段起点（容器里看到的 root）的节点，用 `open_tree` 克隆成游离的挂载，进入容器 init 的挂载命名空间（`setns`），以实例的编号（`setfsuid`）在 `/dev/aos/` 下建空文件并 `move_mount` 过去，再删去临时节点的名字。不改宿主上原来的设备文件。一个设备只有一个设备文件时为 `/dev/aos/<名称>`，有多个时为 `/dev/aos/<名称>-<设备文件名>`。断开时在同一命名空间里卸载并删除这些文件。容器创建时设备规则放行 USB 串口（188）、ACM（166）、video4linux（81）、声卡（116）、USB 原始设备（189）和 USB 杂项（180）的主设备号；容器里的 root 在用户命名空间里不能自建设备节点，只能用节点挂进去的设备文件。
- **B 是虚拟机**。经 vsock 端口 1026 交给实例内的 daemon：第一行为 JSON `{"name", "busnum", "devnum", "speed", "vendor", "product"}`，之后是数据阶段的字节。daemon 在虚拟机里 `modprobe vhci-hcd` 并做与容器相同的 `attach`，核对厂商号和产品号，设备文件出现后建符号链接 `/dev/aos/<名称>`（规则同上）。宿主内核不接触设备。daemon 只接受 CID 2 的连接。
- **同一节点**。硬件和容器在同一节点时不经过 USB/IP：直接把原来的设备文件按上面的办法放进容器（同样另建节点、同样的路径）。硬件和虚拟机在同一节点时，节点在本机把导出的套接字接到 vsock，不经过 Main。

### 网卡接口的过滤

虚拟机默认不传网卡接口，由 A 在导出的套接字和硬件流之间解析 USB/IP 报文：

- 对 `GET_DESCRIPTOR(CONFIGURATION)` 的应答，删去网卡类接口（含其备用设置、端点和功能描述符，以及只包含它们的接口关联描述符），改写 `wTotalLength` 和 `bNumInterfaces`。
- 发往被删接口端点的 `CMD_SUBMIT`、以这些接口号为接收方的控制请求（含 `SET_INTERFACE`），由 A 直接答复 `RET_SUBMIT`，状态 `-EPIPE`，不交给内核。
- 一台设备可以有几套配置，每套分别记录要挡的接口和端点。对端没有用 `SET_CONFIGURATION` 选定配置之前只放行端点 0，只能选它读过描述符的配置；换配置的请求还没有答复时，新旧两套都要挡。实例里的内核可以被 root 替换，不能假定它按正常顺序枚举。
- 类别不是网卡、但宿主的驱动已经为它建了网卡的接口（例如厂商自定义类别的 USB 网卡）同样删去。宿主没有对应驱动时认不出来。
- 设备重新枚举时按新的描述符重新计算。启用参数 `allow_net` 为真时不过滤。
- 容器一侧不需要这一步，宿主按接口授权，网卡接口始终不授权。

### 硬件流

沿用 [nodes](nodes.md) 的“Main 打开的流”：

| 方向 | `op` | 字段 | 答复 |
| --- | --- | --- | --- |
| M→A | `hw_export` | `hardware`（Main 的硬件 ID）、`key`、`instance`、`epoch`、`target`（`vm`、`container`）、`name`、`params`（启用参数，含 `allow_net`）、`remote`（实例在其他节点） | `device`：`busnum`、`devnum`、`speed`、`vendor`、`product` |
| M→B | `hw_attach` | `instance`、`epoch`、`runsc_id`（沙箱 ID，沿用旧字段名）、`name`、`device` | 空 |
| M→节点 | `hw_local` | 同一节点：`key`、`instance`、`epoch`、`runsc_id`、`name`、`params` | 空，流保持打开，关闭即断开 |
| M→节点 | `hw_stop` | `key` | 空，断开本机这个硬件的 `hw_local`；GPIO 输出立即置为安全值（第 3 批） |
| M→节点 | `hw_activity` | `key` | `connected`、`ops`（第 3 批） |

网卡过滤只在 A 做，`hw_attach` 不需要 `allow_net`。

- 两边都答复成功后 Main 用 `copy_bidirectional` 搬运两条流；任一端出错或关闭时关闭另一端，两端节点各自断开并清理。节点会话断开时，上面的流立即结束（[nodes](nodes.md)），硬件随之归还。
- 节点在答复前核对：`hw_export` 的硬件在本次识别里、开放了这一类、跨节点时 `allow_remote` 为真；`hw_attach` 和 `hw_local` 的实例已绑定、代次和沙箱与本机记录一致、沙箱在运行、运行方式不是 gVisor。不符时答复 `invalid_request`。
- 本机节点（Main 所在机器）一端由 Main 进程直接调用同样的函数。

### 接通与断开

Main 的接通器（`manage/hwlink.rs`）每 5 秒核对一次，授权和收回时立即核对；实例换代、节点会话建立和上报到达等到下一次核对（最多 5 秒）：

- 应该接通的：有授权、没有 `revoke_pending`；硬件在所在节点本次的识别结果里；两个节点都在线（同一节点只要求该节点在线）；实例在运行且有当前沙箱。
- 已接通但不再满足条件的，关闭它的流。流断开后 10 秒内不重试同一硬件，避免设备反复失败时打满日志。
- 节点离线时收回授权：硬件和实例在同一个离线节点上时，授权行记 `revoke_pending = 1`，页面显示“节点恢复连接后生效”；节点重连后 Main 先发 `hw_stop {key}` 让节点断开本机的连接，确认后删除授权行，再接通其他硬件。其他情况数据都经过 Main，收回时直接断开并删除授权行。
- 重新接通后程序需要重新打开设备，断开期间的数据不补发。

## 节点模拟的串口、I²C 和 GPIO（第 3 批）

板载串口、I²C 地址和 GPIO 引脚不整台交出，由 A 的节点程序自己扮演一台 USB 设备，应答 USB/IP 的数据阶段。B 一侧和整台传递完全相同（vhci 挂入、按接口授权、放入设备文件或交给虚拟机里的 daemon），实例里用内核自带的驱动。

### 模拟设备的框架

- `hardware/emul.rs` 在导出的那一端代替 `usbip-host`：读 `CMD_SUBMIT` 和 `CMD_UNLINK`，写 `RET_SUBMIT` 和 `RET_UNLINK`。设备信息为总线号 0、设备号 1、全速，厂商号和产品号取模拟的型号。
- 端点 0 的标准请求由框架应答：`GET_DESCRIPTOR`（设备、配置、字符串；`DEVICE_QUALIFIER` 等其他种类回 `-EPIPE`）、`SET_CONFIGURATION`、`GET_CONFIGURATION`、`SET_INTERFACE`（只有备用设置 0）、`GET_STATUS`、`CLEAR_FEATURE`。类请求和厂商请求交给具体型号。字符串：厂商“agent-os”、产品为硬件名称、序列号为硬件 ID 的末 8 位。
- 批量和中断的 IN 请求先排队，型号有数据时按顺序完成；OUT 请求的数据交给型号后立即完成。`CMD_UNLINK` 找到排队中的请求时答复 `-ECONNRESET` 并不再答复它，找不到时答复 0。
- 实例一侧的内核把收到的一切交给 A，A 把它们当不可信输入：长度不符、未知的请求一律 `-EPIPE`，单次数据最多 4096 字节。
- 模拟的设备没有网卡接口，不经过网卡过滤。
- 同一节点也走模拟：A 在本机导出模拟的设备，再在本机挂入（容器）或接到 vsock（虚拟机），不经过 Main。
- 硬件 ID 的前缀决定型号：`serial-`、`i2c-`、`gpio-`。节点收到导出请求时重新枚举控制器，按 ID 规则找回对应的端口、总线地址或引脚，找不到时答复“硬件已不在”。

### 串口：CDC ACM

- 型号为 Linux 串口 gadget 的 ACM 模式（`0525:a4a7`）：通信接口（类 02、子类 02、协议 01，一个中断 IN 端点）和数据接口（类 0a，批量 IN 和 OUT），以 IAD 关联。实例里由 `cdc_acm` 驱动出现 `ttyACM*`，`/dev/aos/<名称>` 指向它。
- A 以 `O_RDWR | O_NOCTTY | O_NONBLOCK` 打开真实端口并设为原始模式。`SET_LINE_CODING` 的波特率、停止位、校验和数据位用 `TCSETS2`（`BOTHER`，任意波特率）作用到真实端口；`GET_LINE_CODING` 回当前值；`SET_CONTROL_LINE_STATE` 用 `TIOCMBIS`/`TIOCMBIC` 设 DTR 和 RTS；`SEND_BREAK` 用 `TIOCSBRK`、等待、`TIOCCBRK`（最长 10 秒）。
- 批量 OUT 写到端口，批量 IN 从端口读。中断 IN 端点不发通知（请求一直排队）。
- 连接断开时关闭端口。

### I²C：i2c-tiny-usb

- 型号为 `0403:c631`，一个厂商类接口，没有端点，`bcdDevice` 为 0x0104。实例里由 `i2c-tiny-usb` 驱动出现一条 I²C 总线，`/dev/aos/<名称>` 指向它的 `i2c-dev` 设备文件（`/dev/i2c-*`）。挂入的一侧在挂入前 `modprobe i2c-dev`。
- 厂商请求：`CMD_ECHO`（回送 `wValue`）、`CMD_GET_FUNC`（`I2C_FUNC_I2C | I2C_FUNC_SMBUS_EMUL`）、`CMD_SET_DELAY`（接受，不作用）、`CMD_GET_STATUS`（上一条消息的地址应答）、`CMD_I2C_IO` 加 `BEGIN`/`END` 标志（`wValue` 为消息标志，`wIndex` 为地址）。
- 地址不是启用的那个、标志里有 `I2C_M_RD` 以外的位、长度超过 512 字节时，状态为 `ADDRESS_NAK`，实例收到“没有这个设备”（`ENXIO`）。
- 驱动每条消息一次控制传输。为了保留重复起始条件，A 把写消息先存下，等到读消息或带 `END` 的消息时，把存下的写消息和这一条合成一次 `I2C_RDWR` 交给真实总线（`/dev/i2c-N`）。存下的写消息先回“地址应答”，真实总线失败时合并后的那条消息失败，实例收到 `EIO`。

### GPIO：DLN-2

> 现在用不了：Debian 13 的官方内核（虚拟机用的就是它，amd64 和 arm64 都是）和试过的开发板厂商内核都没有编译 `dln2` 和 `gpio-dln2`，实例里不会出现 GPIO 控制器。换型号的办法待定，见[限制](#限制)。

- 型号为 `a257:2013`，一个厂商类接口，批量 OUT `0x01` 和批量 IN `0x81`（64 字节）。实例里由 `dln2` 和 `gpio-dln2` 驱动出现一个只有 1 个引脚的 GPIO 控制器，`/dev/aos/<名称>` 指向它的 `/dev/gpiochip*`，引脚号为 0。
- 报文头为 `size`、`id`、`echo`、`handle`（各 2 字节，小端），答复另加 2 字节 `result`。A 原样带回 `echo` 和 `handle`，按 `id` 应答：
  - 控制：`GET_DEVICE_VER` 回 0x200，`GET_DEVICE_SN` 回硬件 ID 散列出的 32 位数。
  - GPIO：`GET_PIN_COUNT` 回 1；`PIN_ENABLE`、`PIN_DISABLE`、`SET_DEBOUNCE` 接受；`PIN_GET_DIRECTION` 回启用时的方向；`PIN_SET_DIRECTION` 与启用时相同才接受；`PIN_GET_VAL` 读真实引脚；`PIN_GET_OUT_VAL` 回上次写的值；`PIN_SET_OUT_VAL` 写真实引脚（输入引脚拒绝）；`PIN_SET_EVENT_CFG` 设置是否送出边沿事件。
  - 其他（引脚号不是 0、I²C、SPI、ADC 等）回结果 0x81，内核把对应的子驱动当作不可用。
- 输入引脚的边沿由 A 检测（申请引脚时带双边沿），事件类型不是“无”时送出事件报文：`handle` 0、`id` 为 `CONDITION_MET_EV`，内容为计数、类型、引脚 0 和电平。
- 内核的驱动每次等待答复 200 毫秒，跨节点的往返超过这个时间时操作失败。
- `gpio-dln2` 不给引脚起名，实例里不能按名称找到引脚（libgpiod 的 `gpioset pump=1` 不可用），要用设备文件和引脚号：`gpioset -c /dev/aos/pump 0=1`。提示词里写明这一点。24 号提案已按这个用法修订。
- A 用 GPIO 字符设备的 v2 接口申请真实引脚（`GPIO_V2_GET_LINE_IOCTL`，使用者为 `agent-os`），按启用参数设方向、`ACTIVE_LOW` 和上下拉；输出的初始值为安全值。
- **安全值**。Main 收回授权或实例停止而断开时，先给 A 发 `hw_stop {key}`，A 立即把输出置为安全值。流异常断开（网络、节点会话断开）时，A 等宽限时间（默认 10 秒）后置为安全值；宽限时间内重新接通则保持原值。置为安全值后保持安全值，直到实例重新设置。A 在本次运行期间一直占着引脚，使输出保持；节点程序正常退出（`SIGTERM`、`SIGINT`，本机节点为 Main 停止），以及节点被撤销或退出（会话以 `revoked`、`left` 结束，或重连时被拒绝）时，先把全部输出置为安全值，再释放。
- **最近操作**。A 在内存中为每个引脚保留最近 1000 条写操作（写值、改方向、置安全值），每条有时间、操作和值。`hw_activity {key}` 返回这些记录。

### 添加 GPIO 引脚和 I²C 地址

- `POST /api/nodes/{id}/hardware` 另接受 `{"kind": "gpio", "controller": <控制器 ID>, "line": <引脚号>, "name", "params"}` 和 `{"kind": "i2c", "controller": <总线 ID>, "address": <地址>, "name", "params"}`。Main 把它们交给节点的 `hardware_check`（新增可选字段 `controller`、`line`、`address`），由节点算出硬件 ID 并检查：引脚号小于引脚数且内核没有占用（`GPIO_V2_GET_LINEINFO_IOCTL` 的 `USED`）；地址在 `0x08`–`0x77` 且内核没有登记。答复里带上算出的 `key`。
- 启用参数：
  - GPIO：`direction`（`in`、`out`，必填）、`active_low`（默认假）、`bias`（`as-is`、`pull-up`、`pull-down`、`disabled`，默认 `as-is`）、`safe`（0 或 1，只对输出，默认 0）、`grace_secs`（0–3600，默认 10）。
  - I²C：没有参数。
  - 板载串口：没有参数（与 USB 串口相同，从识别结果里启用）。
- 显示：GPIO 为“GPIO · <控制器标签> 第 N 脚”，I²C 为“I²C · <总线名称> 地址 0x44”。
- `GET /api/hardware/{hw}/activity` 返回 `{"connected": 是否接通, "ops": [...]}`。`ops` 只对 GPIO 有内容，节点离线时为空并带 `node_offline`。
- `GET /api/nodes/{id}/hardware` 另返回 `added`：已添加的 GPIO 引脚和 I²C 地址，不算作“已拔出”。
- 管理页的节点硬件对话框增加“添加 GPIO 引脚”和“添加 I²C 地址”：先选控制器或总线，再填引脚号或地址和参数。GPIO 的行可以打开“最近操作”（显示最新 50 条）。
- 接通器对这三类不核对识别结果里有没有，由 A 在导出时核对，失败后按 10 秒的间隔重试。

### 容器的设备规则

在第 2 批的主设备号之外，再放行 I²C（89），以及节点上 `/proc/devices` 里 `gpiochip` 的主设备号（动态分配，容器创建时读取）。挂入一侧的节点识别设备文件时，另找 `i2c-dev` 下的 `i2c-*` 和名为 `gpiochip*` 的目录。

## U 盘、摄像头和声卡（第 4 批）

### U 盘

- **识别**。挂入的一侧（B，或同一节点）在设备文件里看到块设备（`sdX`）时按 U 盘处理：读 `/sys/class/block/sdX/` 下的分区，用 `blkid -p` 找第一个有文件系统的分区，没有分区时用整盘。
- **单次传输**。挂入后先记下 `/sys/block/sdX/device/max_sectors` 原来的值，再写成 2048（1 MB），写入失败时保持默认（120 KB）。之后每 2 秒读一次 `/sys/block/sdX/device/ioerr_cnt`，比提高时多了就把 `max_sectors` 写回原来的值，只退一次，盘断开（目录不在）时停止。容器在宿主上做，虚拟机由实例内的 daemon 在挂入后做。
- **容器**。节点把分区挂到宿主的 `/run/agent-os/media/<沙箱 ID>/<名称>`，选项 `nosuid,nodev,noexec`。`vfat`、`exfat`、`ntfs3` 另加 `uid` 和 `gid` 为实例编号段的起点（容器里的 root），并指定文件名按 UTF-8 转换；其他文件系统（`ext4`、`btrfs`、`xfs` 等）克隆成映射到实例用户命名空间的挂载。再进入容器的挂载命名空间，在 `/media/<名称>` 建目录并 `move_mount` 过去。块设备的主设备号不放行，容器里只能用挂好的目录。只启用来源可信的盘：文件系统由宿主内核解析。
- **虚拟机**。由实例自己挂载，节点不碰文件系统，`/dev/aos/<名称>` 指向块设备。
- **拔出和断开**。连接断开时（拔出、收回、实例停止），节点先在容器里卸载 `/media/<名称>`，再卸载宿主上的挂载；设备已经不在时用延迟卸载（`MNT_DETACH`）。
- **弹出**。`POST /api/hardware/{hw}/eject`：Main 把 `hw_eject {instance, epoch, runsc_id, name}` 发给实例所在的节点，节点在容器里卸载（不用延迟卸载）。仍有程序占用时内核返回 `EBUSY`，节点答复占用，Main 返回 409 `hardware_busy`，什么也不断开。卸载成功后节点卸载宿主上的挂载，Main 记下“已弹出”并断开这条流。
  - 已弹出的硬件在实例换代（重启、重置）、收回后重新授权之前不再接通。页面显示“已弹出”。
  - 只有已接通的容器实例能弹出：没有接通返回 409 `hardware_not_connected`，虚拟机返回 422 `hardware_eject_vm`（在实例里卸载后收回授权即可），不是 U 盘返回 422 `hardware_not_storage`。
- 模拟驱动的模拟目录增加一个 U 盘；模拟的内核挂入它时给出块设备 `sda`，挂载和卸载只记下事件。
- 硬件的接口返回里另有 `connected`（流已接通）和 `ejected`（已弹出）。实例设置的“硬件”对已接通的 U 盘显示“弹出”，路径显示为 `/media/<名称>`。提示词写明 U 盘的位置。

### 摄像头和声卡

- 整台传递，不另做适配。容器的设备规则已放行 video4linux（81）和声卡（116）。
- 声卡有多个设备文件（`/dev/snd/` 下的 `pcmC0D0p`、`controlC0` 等），`/dev/aos/<名称>/` 是一个目录，里面按原来的文件名放这些设备文件；虚拟机里同样建目录和符号链接。ALSA 只在 `/dev/snd/` 下按文件名找声卡，容器里另在 `/dev/snd/` 建指向它们的符号链接，断开时删去。卡号沿用挂入一侧的编号，不一定是 0。sysfs 里 `sound/cardN` 不是设备文件，能打开的在它下面一层。
- 它们用等时传输。声卡已在真机上验证，摄像头没有，见[真机验证记录](#真机验证记录)。

## USB/IP 来源（第 5 批）

没有节点程序的机器（另一台装了 `usbipd` 的电脑、USB/IP 服务器盒子）上的 USB 设备，由管理员登记为某个节点的来源。这个节点代替来源充当 A：自己完成 USB/IP 的导入，只转发数据阶段，设备不进入节点内核。

- **添加**。`POST /api/nodes/{id}/usbip`，`{"host", "port"（默认 3240）, "busid"}`，只接受管理员。节点的 `allow_usbip` 为假时返回 422 `hardware_usbip_closed`。Main 先让节点探测：`usbip_probe {host, port, busid}`，节点用 TCP 连接来源（5 秒超时），发 `OP_REQ_DEVLIST`，在列表里找这个总线号，答复厂商号、产品号和各接口的类。找不到或连不上时返回 422 `hardware_refused`。成功后写 `usbip_sources`，`id` 就是硬件 ID：`hw_id("usb", "usbip:<host>:<port>:<busid>")`。同一来源再添加返回 409 `usbip_exists`。
- **显示和启用**。节点的硬件列表把来源并进 `devices`：种类 `usb`，标签按接口类给出（与识别相同），说明为“USB/IP <host>:<port> 总线 <busid>”，带 `source` 字段。启用、授权、网卡选项与本机的 USB 设备相同；启用时 Main 再探测一次，不再走节点的识别检查。
- **移除**。`DELETE /api/usbip/{source}`：已启用的来源返回 409 `hardware_enabled`，先停用再移除。
- **导出**。`hw_export` 增加可选的 `source {host, port, busid}`。节点连接来源，发 `OP_REQ_IMPORT`，状态为 0 时读出总线号、设备号、速度、厂商号和产品号，核对厂商号和产品号与登记时一致，之后这条 TCP 连接就是数据阶段，接到硬件流上；虚拟机且不允许网卡时同样经过网卡过滤。节点的 `allow_usbip` 为假时拒绝。连接断开即断开，不重试同一条连接，由接通器按 10 秒的间隔重新导入。
- **安全**。节点按管理员填写的地址发起连接，等于让管理员借节点访问它所在网络里的这个地址和端口；节点所有者可以用 `allow_usbip = false` 关掉。来源和节点之间的 USB/IP 不加密，只应在可信的网络里使用。
- 接通器判断“硬件在识别结果里”时，来源以 `usbip_sources` 里有这一行为准。
- 管理页的节点硬件对话框增加“添加 USB/IP 来源”（地址、端口、总线号），来源的行可以“移除”。

## 测试计划

- 批 1：模拟目录的识别结果和 ID 规则；宿主在用的原因；`allow` 收紧后只上报开放的种类；启用、重名、按插口的提示、带路径的参数被拒、离线时 `node_offline`；授权的冲突和并发只有一个成功、gVisor 和归档被拒、跨节点在 `allow_remote = false` 时被拒；系统事件不唤醒、提示词附加说明；恢复旧修订不改变授权、归档收回；`agent admin hardware` 的列表、授权、收回和启用被拒；审计的操作者。
- 批 2 起：USB/IP 导入阶段的报文编解码、流的对接和关闭、接口过滤规则、描述符改写，用模拟的 sysfs 和套接字测试。真实传递按 A110、A111、A116、A117 在开发板和 KVM 机器上验证。
- 批 3：三种模拟型号各用一段按内核驱动的请求顺序写成的 USB/IP 报文测试（枚举、驱动探测、读写、错误），背后接模拟的端口、总线和引脚；I²C 的地址限制和写读合并；GPIO 的方向限制、边沿事件、安全值和宽限时间、最近操作；添加 GPIO 引脚和 I²C 地址的接口和检查。真实驱动能否识别要在有 vhci 的机器上验证。
- 批 4：U 盘的识别、挂载选项、弹出（成功、占用、虚拟机、未接通）、换代后重新接通；声卡的目录。模拟的内核只记下挂载和卸载，真实挂载要在有 U 盘的机器上验证。
- 批 5：USB/IP 导入阶段的报文（设备列表、导入），用一个在测试里监听的模拟来源；添加、重复、移除、`allow_usbip` 关闭时被拒；来源的导出接到硬件流。真实的 `usbipd` 要在另一台机器上验证。

## 实现记录

| 批次 | 提交 | 结果 |
| --- | --- | --- |
| 1 | 75ae8a3 | 识别（`hardware.rs`：sysfs 读 USB、板载串口、GPIO 控制器和 I²C 总线，硬件 ID，宿主在用的原因，模拟目录）、插拔监听和上报、`[hardware]` 配置、迁移 14、启用与授权的接口和节点上的检查（`hardware_check`）、系统事件和提示词、`agent admin hardware`、节点页的硬件对话框和实例设置的“硬件”、`node join` 的提示。`cargo test -p agent-os` 在 SQLite 和 PostgreSQL 16 上各 412 项通过（新增 A108/A109 四项和远端节点一项），clippy 无警告；前端类型检查、64 个单元测试和构建通过。真机的 sysfs 识别只在单元测试里用模拟的目录树验证过，没有在开发板上跑过 |
| 2 | 0ca04c9 | USB 整台传递：`hardware/usbip.rs`（USB/IP 报文、配置描述符改写、网卡接口过滤代理）、`hardware/host.rs`（sysfs 的导出和 vhci 挂入、接口授权、模拟的内核）、`hardware/link.rs`（导出、挂入、同一节点直连和清理守卫）、节点的 `hw_export`/`hw_attach`/`hw_local`/`hw_stop`、runc 容器放入和拆除设备文件、容器设备规则放行的主设备号、虚拟机的 vsock 1026 硬件通道和实例内的挂入、Main 的接通器 `manage/hwlink.rs`（含离线收回）。`cargo test -p agent-os` 在 SQLite 和 PostgreSQL 16 上各 421 项通过（新增同节点、跨节点、离线收回三项，全部用模拟的内核），clippy 无警告；前端没有改动。真实的 USB/IP 导出和挂入、容器里打开设备、虚拟机里的挂入都没有在真机上跑过 |
| 3 | 8a10cb2 | 节点模拟的设备：`hardware/emul.rs`（USB/IP 设备一侧的框架，CDC ACM 串口、i2c-tiny-usb、DLN-2 三种型号，真实端口、`I2C_RDWR` 总线）、`hardware/gpio.rs`（GPIO v2 接口、占着的引脚、安全值和宽限时间、最近操作）、按硬件 ID 找回来源、添加 GPIO 引脚和 I²C 地址的接口和节点检查、`hw_stop` 置安全值、`hw_activity` 和 `GET /api/hardware/{hw}/activity`、容器放行 I²C 和 gpiochip 的主设备号、提示词说明 GPIO 用法、管理页的添加表单和最近操作。`cargo test -p agent-os` 在 SQLite 和 PostgreSQL 16 上各 429 项通过（新增三种型号的报文测试、GPIO 的安全值和记录、添加引脚和地址的接口测试），clippy 无警告；前端类型检查、66 个单元测试和构建通过。三种型号只按内核驱动的源码（v6.12）写了报文测试，没有让真实的 `cdc_acm`、`i2c-tiny-usb`、`dln2` 驱动识别过；真实端口、总线和引脚的系统调用没有在开发板上跑过 |
| 4 | 282661e | U 盘：`hardware/storage.rs`（找分区、`blkid` 判断文件系统、提高单次传输、挂载选项、节点上的挂载表）、容器里放入和卸载 `/media/<名称>`（`fat` 类用 `uid`/`gid`，其他克隆成映射到实例用户命名空间的挂载）、断开时先卸载再断开、`hw_eject` 和 `POST /api/hardware/{hw}/eject`（占用、虚拟机、未接通、不是 U 盘）、弹出后同一代不再接通；声卡放在 `/dev/aos/<名称>/` 目录；模拟目录增加一个 U 盘；实例设置的“弹出”；提示词写明 U 盘位置。`cargo test -p agent-os` 在 SQLite 和 PostgreSQL 16 上各 431 项通过（新增 U 盘挂载和弹出的接口测试、声卡目录的单元测试），clippy 无警告；前端类型检查、66 个单元测试和构建通过。真实的挂载、映射挂载、`EBUSY` 和摄像头、声卡的等时传输都没有在真机上跑过 |
| 5 | 5b2810c | USB/IP 来源：`hardware/source.rs`（`OP_REQ_DEVLIST`、`OP_REQ_IMPORT`、导入后把 TCP 连接接到硬件流、测试用的模拟 `usbipd`）、`usbip_sources` 的增删、`usbip_probe`、`hw_export` 和 `hw_local` 的 `source`、`POST /api/nodes/{id}/usbip` 和 `DELETE /api/usbip/{source}`、节点硬件列表并入来源、启用来源时再探测、接通器按 `usbip_sources` 判断来源在不在、管理页的添加和移除。`cargo test -p agent-os` 在 SQLite 和 PostgreSQL 16 上各 434 项通过（新增导入阶段的单元测试、本机和远端节点的来源接口测试），clippy 无警告；前端类型检查、66 个单元测试和构建通过。没有连过真实的 `usbipd` |
| 补 | 7e518df | 补三条验收项：序列号重复时识别结果带 `replaces`，原来按序列号启用的行显示“序列号重复，已停用”；节点被撤销、退出或重连被拒时 GPIO 输出置为安全值；U 盘出错（`ioerr_cnt` 增加）后单次传输退回原值，容器在宿主上、虚拟机在实例内做。24 号提案的 GPIO 改为按设备文件和 0 号引脚（18e7e38）。`cargo test -p agent-os` 在 SQLite 和 PostgreSQL 16 上各 437 项通过，clippy 无警告；前端检查通过 |
| 真机修正 | 8d7ff62 | 在香橙派和一台 x86_64 KVM 机器之间首次传递真实的 USB 设备，修正挂入的顺序、接口授权、声卡识别、容器里建设备文件、会话断开后不归还硬件、网卡过滤，见下节 |

## 真机验证记录

2026-12-25。A 为 Orange Pi Zero 2W（ARM64，Ubuntu 24.04，厂商内核 6.1.31，没有 KVM），作为执行节点经 WiFi 接入。Main 和虚拟机在一台 x86_64 机器上（Debian 13，内核 6.12.96，虚拟机内核 6.12.122）。两者之间往返延迟平均 4 至 6 毫秒，尖峰 30 至 60 毫秒。全部经过真正的 Main、节点会话和 TLS。

### 发现并修正的问题

| 现象 | 原因与处理 |
| --- | --- |
| 任何真实设备都接不进来，报“挂入后没有出现设备” | 先等设备出现再搬运数据，互相等待。挂入分成两步 |
| 接口已授权但没有驱动 | 内核授权接口后不自动匹配驱动。另写 `drivers_probe` |
| 声卡在实例里没有设备文件；正在使用的声卡没有被认出 | 只识别到 `cardN`，占用检查也没有到 `/dev/snd/` 下比对。改为取下一层的设备文件 |
| 放进容器时报 `EOVERFLOW` | 宿主的 root 不在容器的编号映射里。改为以实例的编号建文件 |
| 授权后宿主上设备文件的属主被改掉，收回时不还原 | 改为另建节点，不动原来的文件 |
| 容器里 `aplay` 找不到声卡 | ALSA 只看 `/dev/snd/`。补上符号链接 |
| 网络无声中断后，A 迟迟不归还硬件 | 本端主动关闭会话时，要等数据发完，而且 yamux 不唤醒正在等数据的流。关闭最多等 2 秒，并在连接结束时唤醒所有流。GPIO 输出的宽限时间也靠它开始计算 |
| 两套配置的网卡可以绕过过滤 | 只记住最后读到的一套。改为每套配置分别记录 |
| 厂商内核上 FAT 盘的文件名字符集不是 UTF-8 | 挂载时指定 |

### 核对结果

| 项目 | 结果 |
| --- | --- |
| USB 声卡，跨节点进虚拟机 | 约 1.5 至 2.2 秒出现，`snd-usb-audio` 识别，放音和录音正常。用它的麦克风录它放出的 1 kHz 短音：两次各约 5.7 秒，断音分别为 20 毫秒和 0 |
| 同一声卡，跨节点进容器 | 两次各约 3.8 秒，断音分别为 0 和 10 毫秒。宿主上只授权了 3 个音频接口，HID 接口没有授权、没有驱动。容器里自建设备节点打不开 |
| 同一声卡，同一节点的容器 | 只出现这一张声卡，看不到板载声卡，宿主上设备文件的属主不变。放音 7 次中 5 次没有断音，另有一次 30 毫秒、一次 480 毫秒；在板子的宿主上直接放也会偶尔停顿（3 次中最长 120 毫秒），是小板读写 SD 卡时的卡顿 |
| 通信模块（8 个接口），进虚拟机 | 网卡的 2 个接口被删去，3 个串口都出现，其中 2 个是 AT 口，各发 200 次 AT 指令全部成功，中位数 5.2 和 5.5 毫秒，99 分位 18 和 12 毫秒 |
| 有两套配置的 USB 网卡，进虚拟机 | 默认不出现网卡；勾选“允许网卡”后由 `cdc_ether` 识别 |
| 三台设备同时传递 | 互不影响 |
| I²C，进虚拟机 | `i2c-tiny-usb` 识别。启用的地址读数与板子上直接读一致，其他地址读取失败，每次读取中位数 14 毫秒。电源管理芯片的地址拒绝启用 |
| 拔出和插回 | 录音中的程序立即收到“没有这个设备”，页面显示已拔出。插回后 8 至 11 秒在同一路径恢复 |
| 断线 | 重启节点服务后 14 秒恢复，重启 Main 后 6 秒恢复。无声丢包时两端都在 45 至 48 秒判定断线，硬件随即归还，网络恢复后 18 秒内重新接通 |
| 占用 | 宿主上有程序在录音时拒绝接通，日志写明程序名，结束后自动接通 |
| U 盘（用内核的 `dummy_hcd` 模拟） | 同一节点的容器：ext4 挂载、读写、占用时拒绝弹出、释放后弹出。跨节点的容器：FAT 挂载，写 4.1 MB/s，读 5.0 MB/s；写入中断开时程序收到 I/O 错误，不留挂载 |

没有验证：真实 U 盘和摄像头、板载串口、高速或多声道的声卡、长时间运行。GPIO 见下节。

## 限制

- **GPIO 用不了**。模拟的型号 DLN-2 在 Debian 13 和试过的厂商内核里都没有驱动。这些内核都带驱动的 USB GPIO 型号只有 HID 类的（CP2112 等），容器一侧现在不放行 HID 接口，要用它得单独为这个型号开例外。
- 挂入的第二步失败时，管理页仍会短暂显示“已接通”，原因只在实例所在节点的日志里。
- 拔出或断线后至少等 10 秒才重新接通。
- 跨节点的音频受网络抖动影响，延迟尖峰超过驱动的缓冲（约 20 毫秒）时会有短暂断音。
