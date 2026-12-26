---
doc_status: implemented
doc_owner: agent-os
status_reviewed: 2026-12-26
---

# 网页端口实现 · 在浏览器里打开 Agent 做的网页

实例的地址只在实例之间能访问（[20](../proposals/20-instance-network.md)），用户的电脑打不开。Agent 要给用户看网页时，自己用命令申请一个网址。用户登录管理页后，在浏览器里直接打开。

## 用法

```bash
# 程序监听 0.0.0.0，只监听 127.0.0.1 的话 Main 连不上
setsid nohup python3 -m http.server 3000 --bind 0.0.0.0 -d /workspace/site >/tmp/site.log 2>&1 &
agent port open 3000 --name 每日报表
# https://192.0.2.10:7800/
```

| 命令 | 说明 |
| --- | --- |
| `agent port open PORT [--name N]` | 为本机的 `PORT` 申请网址。stdout 只有网址，说明写到 stderr。重复申请返回原来的网址，可以改名称 |
| `agent port list` | 申请过的网址、本机端口和名称 |
| `agent port close PORT` | 收回，正在打开的页面立即断开 |

- 申请后 Main 试连一次，最多 3 秒。连不上时照样给出网址，并提醒程序要监听 `0.0.0.0`。程序晚些启动也行，不用重新申请。
- 停启、重置实例和重启服务后网址不变。实例没有运行时，打开网页看到的是“没有运行，启动后再打开”。归档时收回全部网址。
- 名称最多 40 个字，每个实例最多 10 个网址（自定）。没有联网的实例不能申请，以退出码 3 结束。
- 实例在哪个节点上都一样，浏览器只连 Main。
- 所有实例都能申请，不需要管理权。总管在 `agent admin show ID` 里能看到实例的网址。系统提示词告诉 Agent 有这个命令，并告诉总管让做网页的实例去申请。
- 这个网址要登录，实例里打不开，Agent 核对内容时用实例的地址和端口。真实运行里总管用 `curl` 试过网址，连不上就以为坏了，所以提示词、`agent admin show` 和 `agent port open` 的说明都写明这一点（2026-12-26）。

管理页的实例概览里有“网页”一节，列出网址、名称和实例端口，管理员可以打开或收回。

## 配置

```toml
[admin]
page_ports = "7800-7899"   # 默认值；"off" 关闭
```

Main 从这个范围里分配端口，跳过被别的程序占用的。宿主有防火墙时要放行这一段。用 `SIGHUP` 重新加载就生效：缩小或换掉范围不影响已有的网址；写成 `"off"` 时已有的网址停用、新申请被拒绝，改回来后原来的网址恢复。

端口记在数据库里。重启时如果被别的程序占用，日志里有警告，`agent port list` 和管理页会注明没有生效；Agent 重新申请时换一个端口。

## 怎样转发

每个网址占 Main 上的一个端口，监听地址和证书与管理页相同。网页因此有自己的根路径，不用为路径前缀改写，程序里写死的 `/static/app.js` 也能用。

1. 检查 `Host`：主机要与管理页相同，规则见[监听与 TLS](admin-backend.md#监听与-tls)，端口就是这个端口。
2. 检查管理页的登录 Cookie。浏览器的 Cookie 不分端口，在管理页登录过就能打开网页。
3. 用[跨节点转发](nodes.md)的同一条路连到实例的固定地址，转发 HTTP。普通响应、边生成边发送的响应和 WebSocket 都可以，上传和下载不在 Main 上缓存。

没有登录时，浏览器打开网页会转到管理页的 `/open?port=…&path=…`，登录后回到原来的网址。从别的网站点链接进来也走这一步：登录 Cookie 是 `SameSite=Strict`，那次请求不带它，经管理页转一次就带上了。图片、接口等其他请求返回 401。`/open` 只会跳到同一主机的端口，5 秒内又回到同一网址时停下并显示原因。

网址里的主机取管理员最近一次打开管理页用的地址，存在 `main_settings` 的 `admin_origin`，经回环地址访问时不记。没有记录时依次用 `public_origin` 的第一项、监听的固定地址、默认路由所在网卡的地址。管理页里的链接总是用当前打开管理页的主机。

代码在 `crates/agent-os` 里：`src/admin/pages.rs`（监听、登录、转发）、`src/manage/ports.rs`（申请与收回）、`src/store/ports.rs`（表 `instance_ports`，第 16 版）、`src/node/relay.rs` 的 `open`、前端 `web/src/lib/pages.ts`。

## 安全

网页和管理页在同一主机、不同端口。浏览器按端口区分网页的来源，所以网页里的脚本读不到管理页的内容，也不能替你操作：管理接口核对 `Origin` 和 CSRF 令牌。Cookie 不分端口，因此 Main 另外处理：

- 交给实例的请求里去掉登录 Cookie，`X-Forwarded-*` 由 Main 重写。
- 实例返回的同名 `Set-Cookie`、`Strict-Transport-Security` 和 `Clear-Site-Data` 去掉，它们会影响整个主机。
- WebSocket 每 60 秒核对一次登录，退出后断开。普通响应只在开始时核对。
- 申请和收回写审计：`port_open`、`port_close`。

仍要知道的两点：

- 几个网页之间共用 Cookie，互相也能发请求。不要把它当成网页之间的隔离。
- 网页的内容由 Agent 决定，可以做成登录页的样子。管理密码只在管理页自己的端口上输入。

## 限制

- 只转发 HTTP 和 WebSocket。数据库、SSH 等其他协议不行。
- 必须登录管理页，没有公开访问的选项。
- 自签名证书没有导入系统时，浏览器对每个新端口会再确认一次。
- 管理页放在反向代理后面时，代理要用同样的端口号转发这一段端口。经 SSH 转发访问时，这些端口也要一起转发，本地用同样的端口号。
- 前端和接口分在两个网址上时，浏览器的跨源预检请求不带 Cookie，会得到 401。让程序在同一个端口上提供两者，开发服务器用它自带的代理。

## 接口

| 接口 | 说明 |
| --- | --- |
| `GET /api/instances/{id}` | 增加 `ports`，每项有 `port`（Main 上）、`target`（实例里）、`name`、`created_at`、`url`、`listening` |
| `DELETE /api/instances/{id}/ports/{target}` | 收回 |

