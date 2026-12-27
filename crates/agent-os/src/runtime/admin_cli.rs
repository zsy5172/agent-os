//! `agent admin`、`agent send`、`agent peers`、`agent port`、`agent help` 与跨实例的 `reply`、`progress`、
//! `ask`（17）。CLI 经 daemon 和 bridge 把参数和 stdin 发到宿主，这里解析参数、调用
//! `Control`，把结果写成给模型读的文本或 `--json`。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use serde_json::{Value, json};

use crate::admin::ApiError;
use crate::admin::validate::RuntimeInput;
use crate::db::{OptionalExtension, params};
use crate::guest::cli::HELP;
use crate::manage::instances::{CreateReq, OpReq, PatchReq};
use crate::manage::memory::{Pre, parse_file};
use crate::manage::peers::{Outgoing, render_out};
use crate::manage::{Actor, Control, stored_result};
use crate::protocol::{fit, json_len};
use crate::render::{escape, render};
use crate::store::{AGENT, StoreError};
use crate::supervisor::CallReply;

/// 退出码（17）：77 没有管理权或不允许的操作，3 冲突。
pub const EXIT_FORBIDDEN: i32 = 77;
pub const EXIT_CONFLICT: i32 = 3;
/// `--wait` 最长等待（自定）。
pub const WAIT_LIMIT: Duration = Duration::from_secs(600);
const HISTORY_LIMIT: i64 = 200;

/// 管理实例在 `agent help` 中多出的一行。
pub const HELP_ADMIN_LINE: &str =
    "  agent admin help              管理其他实例（只有拥有管理权的实例可用）\n";

pub const ADMIN_HELP: &str = "agent admin：管理其他实例（17）

  list                                    实例列表
  show ID                                 实例详情
  models                                  可引用的模型连接和模型名
  nodes                                   执行节点列表：处理器、负载、内存、磁盘、延迟和
                                          运行中的实例占用的配额
  node info NODE_ID                       节点详情和所属实例
  node invite                             发起节点邀请，由网页管理员在 24 小时内领取
  create --name N [--connection C] [--model M] [--description T]
         [--node NODE_ID] [--isolation kvm|container] [--cpu N] [--memory-mb N]
         [--network lan|offline] [--prompt-file PATH] [--start]
                                          新建实例，默认在本机节点、2 个处理器、4096 MB
                                          内存，运行方式默认为节点支持的最强隔离。
                                          PATH 的内容接在默认提示词后面，只写长期有效的
                                          要求；具体任务建好后用 agent send 交代
  config get ID
  config set ID --rev N [--name N] [--description T] [--connection C] [--model M]
         [--auto-memory on|off] [--cpu N] [--memory-mb N] [--pids N]
         [--network lan|offline] [--base-system NAME] [--isolation kvm|container]
  prompt get ID
  prompt set ID --rev N < FILE            整份替换，先用 prompt get 取原文再改
  prompt preview ID                       下一次请求的系统提示词与记忆快照
  start ID | stop ID | restart ID [--force] [--wait]
  reset ID --confirm ID [--force] [--wait]
  archive ID --confirm ID [--force] [--wait]
  operation OP | operation --key KEY      操作进度和结果
  history ID [--after N | --last N]       会话记录，含该实例发出的回复和消息
  jobs ID
  job read ID JOB [--after N]
  job cancel ID JOB
  memory list ID
  memory read ID FILE                     FILE 为 agents、index 或 entries/<名称>
  memory write ID FILE (--etag SHA | --create) < FILE
  memory delete ID FILE --etag SHA
  memory tidy ID
  audit [--before N]
  hardware                                列出已启用的硬件、所在节点和授权
  hardware scan [NODE_ID]                 列出各节点上的全部硬件，含还没启用的；KEY 用于启用
  hardware enable NODE_ID KEY --name N    启用 USB 设备或串口。N 是实例里的设备文件名，用
                                          小写字母、数字和连字符
  hardware enable NODE_ID --gpio CONTROLLER --line N --direction in|out --name N
         [--active-low] [--bias as-is|pull-up|pull-down|disabled] [--safe 0|1]
                                          启用一个 GPIO 引脚；--safe 是断开后输出的电平
  hardware enable NODE_ID --i2c CONTROLLER --address 0x48 --name N
  hardware disable HW                     停用，先收回授权
  hardware grant HW ID                    把硬件 HW 授权给实例 ID（可以是自己）
  hardware revoke HW ID                   收回
  peers resume ID ID                      恢复两个实例之间被暂停的消息

所有命令都支持 --json。修改命令先在 stderr 写出 [key KEY]；以 76 退出时用
agent admin operation --key KEY 查询，或带 --key KEY 重试原命令。
退出码：0 成功，1 失败，2 用法错误，3 冲突，75/76 同其他命令，77 没有管理权或不允许。
自己的配置只能读取；不能停止、重启、重建或归档自己，需要时用 agent reset。
";

/// 不提供的管理命令：以 77 退出。
const FORBIDDEN: &[&str] = &[
    "grant", "revoke", "manage", "console", "secrets", "login", "logout", "exec", "shell",
];

/// 不带值的参数。
const SWITCHES: &[&str] = &[
    "--json",
    "--start",
    "--force",
    "--wait",
    "--create",
    "--prompt-stdin",
    "--active-low",
];

struct Args {
    pos: Vec<String>,
    flags: HashMap<String, Option<String>>,
}

impl Args {
    fn parse(args: &[&str]) -> Result<Self, CallReply> {
        let mut pos = Vec::new();
        let mut flags = HashMap::new();
        let mut it = args.iter();
        while let Some(a) = it.next() {
            if let Some(name) = a.strip_prefix("--") {
                if name.is_empty() {
                    return Err(usage("不支持 --"));
                }
                if SWITCHES.contains(a) {
                    flags.insert(a.to_string(), None);
                } else {
                    let Some(v) = it.next() else {
                        return Err(usage(&format!("{a} 需要一个值")));
                    };
                    flags.insert(a.to_string(), Some(v.to_string()));
                }
            } else {
                pos.push(a.to_string());
            }
        }
        Ok(Self { pos, flags })
    }

    fn get(&self, k: &str) -> Option<&str> {
        self.flags.get(k).and_then(|v| v.as_deref())
    }

    fn has(&self, k: &str) -> bool {
        self.flags.contains_key(k)
    }

    fn json(&self) -> bool {
        self.has("--json")
    }

    fn key(&self) -> Option<&str> {
        self.get("--key")
    }

    /// 只允许这些参数（另加 `--json`、`--key`）。
    fn only(&self, allowed: &[&str]) -> Result<(), CallReply> {
        for k in self.flags.keys() {
            if k != "--json" && k != "--key" && !allowed.contains(&k.as_str()) {
                return Err(usage(&format!("不支持参数 {k}")));
            }
        }
        Ok(())
    }

    fn int(&self, k: &str) -> Result<Option<i64>, CallReply> {
        match self.get(k) {
            None => Ok(None),
            Some(v) => v
                .parse()
                .map(Some)
                .map_err(|_| usage(&format!("{k} 需要整数"))),
        }
    }
}

fn usage(msg: &str) -> CallReply {
    CallReply::err(2, format!("agent: {msg}；见 agent admin help\n"))
}

/// HTTP 状态到退出码（17）。
pub fn exit_code(status: StatusCode) -> i32 {
    match status.as_u16() {
        200..=299 => 0,
        400 | 413 | 428 => 2,
        403 => EXIT_FORBIDDEN,
        409 | 412 => EXIT_CONFLICT,
        _ => 1,
    }
}

/// 错误写到 stderr。冲突时写出当前修订号或版本。
pub fn error_reply(e: &ApiError) -> CallReply {
    let mut msg = format!("agent: {}\n", e.message);
    let extra = e.extra.as_ref();
    match e.code {
        "config_conflict" => {
            if let Some(rev) = extra.and_then(|x| x["current"]["config_rev"].as_i64()) {
                msg.push_str(&format!("当前修订号 {rev}\n"));
            }
        }
        "version_conflict" => {
            match extra.and_then(|x| {
                x["current"]["sha256"]
                    .as_str()
                    .or(x["current_sha256"].as_str())
            }) {
                Some(sha) => msg.push_str(&format!("当前版本 {sha}\n")),
                None => msg.push_str("当前文件不存在\n"),
            }
        }
        _ => {}
    }
    CallReply::err(exit_code(e.status), msg)
}

fn out(json_mode: bool, v: &Value, text: impl FnOnce() -> String) -> CallReply {
    if json_mode {
        CallReply::ok(format!(
            "{}\n",
            serde_json::to_string_pretty(v).unwrap_or_default()
        ))
    } else {
        CallReply::ok(text())
    }
}

/// 显示宽度：中日韩字符按 2 列。
fn width(s: &str) -> usize {
    s.chars()
        .map(|c| if (c as u32) >= 0x1100 { 2 } else { 1 })
        .sum()
}

/// 对齐的表格，最后一列不补空格。
fn table(head: &[&str], rows: &[Vec<String>]) -> String {
    let n = head.len();
    let mut w: Vec<usize> = head.iter().map(|h| width(h)).collect();
    for r in rows {
        for (i, c) in r.iter().enumerate().take(n) {
            w[i] = w[i].max(width(c));
        }
    }
    let line = |cells: Vec<&str>| {
        let mut s = String::new();
        for (i, c) in cells.iter().enumerate() {
            s.push_str(c);
            if i + 1 < cells.len() {
                s.push_str(&" ".repeat(w[i] - width(c) + 2));
            }
        }
        s.trim_end().to_string() + "\n"
    };
    let mut out = line(head.to_vec());
    for r in rows {
        out.push_str(&line(r.iter().map(String::as_str).collect()));
    }
    out
}

fn s(v: &Value, k: &str) -> String {
    match &v[k] {
        Value::Null => "-".into(),
        Value::String(x) if x.is_empty() => "-".into(),
        Value::String(x) => escape(x),
        other => other.to_string(),
    }
}

/// 简介只显示第一行。
fn first_line(v: &Value, k: &str) -> String {
    let t = v[k].as_str().unwrap_or("");
    let line = t.lines().next().unwrap_or("");
    if line.is_empty() {
        "-".into()
    } else {
        escape(line)
    }
}

fn kv(v: &Value, keys: &[&str]) -> String {
    let mut out = String::new();
    for k in keys {
        out.push_str(&format!("{k}: {}\n", s(v, k)));
    }
    out
}

fn op_text(op: &Value) -> String {
    let mut t = format!(
        "operation {} {} {} {}\n",
        s(op, "id"),
        s(op, "kind"),
        s(op, "instance_id"),
        s(op, "phase")
    );
    if let Some(e) = op["error"].as_str() {
        t.push_str(&format!("error: {}\n", escape(e)));
    }
    t
}

fn body_text(stdin: &[u8]) -> String {
    String::from_utf8_lossy(stdin).into_owned()
}

/// `agent help`：管理实例另加 `agent admin` 一行。
pub fn help(ctl: &Control, instance: &str) -> CallReply {
    let manager = ctl
        .store
        .get_instance(instance)
        .map(|i| i.can_manage && !i.archived)
        .unwrap_or(false);
    if !manager {
        return CallReply::ok(HELP);
    }
    let mut text = String::new();
    for line in HELP.lines() {
        text.push_str(line);
        text.push('\n');
        if line.starts_with("  agent version") {
            text.push_str(HELP_ADMIN_LINE);
        }
    }
    CallReply::ok(text)
}

/// `agent peers`：所有实例都能用。
pub fn peers(ctl: &Control, instance: &str, args: &[&str]) -> CallReply {
    let a = match Args::parse(args) {
        Ok(a) => a,
        Err(e) => return e,
    };
    if let Err(e) = a.only(&[]) {
        return e;
    }
    if !a.pos.is_empty() {
        return CallReply::err(2, "agent: 用法 agent peers [--json]\n");
    }
    match ctl.peers(instance) {
        Ok(items) => {
            let v = Value::Array(items.clone());
            out(a.json(), &v, || {
                if items.is_empty() {
                    return "没有其他实例\n".into();
                }
                let rows: Vec<Vec<String>> = items
                    .iter()
                    .map(|p| {
                        let addr = match s(p, "address").as_str() {
                            "" => s(p, "lan_address"),
                            a => a.to_string(),
                        };
                        vec![
                            s(p, "id"),
                            s(p, "name"),
                            s(p, "state"),
                            addr,
                            s(p, "node_id"),
                            first_line(p, "description"),
                        ]
                    })
                    .collect();
                let mut t = table(&["ID", "名称", "状态", "地址", "节点", "简介"], &rows);
                t.push_str("不同节点上的实例之间只通 TCP。\n");
                t
            })
        }
        Err(e) => error_reply(&e),
    }
}

/// `agent port`：为本机的网页申请用户浏览器能打开的网址（pages.md）。
pub async fn port(ctl: &Control, instance: &str, epoch: i64, args: &[&str]) -> CallReply {
    const USAGE: &str = "agent: 用法 agent port open PORT [--as PORT2] [--name N] | agent port list | agent port close PORT\n";
    let a = match Args::parse(args) {
        Ok(a) => a,
        Err(_) => return CallReply::err(2, USAGE),
    };
    let actor = Actor::Agent {
        id: instance.into(),
        epoch,
    };
    let pos: Vec<&str> = a.pos.iter().map(String::as_str).collect();
    let allowed: &[&str] = if pos.first() == Some(&"open") {
        &["--as", "--name"]
    } else {
        &[]
    };
    if a.only(allowed).is_err() {
        return CallReply::err(2, USAGE);
    }
    let number = |p: &str| p.parse::<u16>().ok().filter(|n| *n > 0);
    let res = match pos.as_slice() {
        ["list"] => ctl.port_views(instance).map(|items| {
            let v = json!(items);
            out(a.json(), &v, || {
                if items.is_empty() {
                    return "本机没有申请过网址。这里只列本机的，不含其他实例。\n".into();
                }
                let rows: Vec<Vec<String>> = items.iter().map(|p| port_row(p).to_vec()).collect();
                table(&["网址", "本机端口", "名称"], &rows)
            })
        }),
        ["open", p] => match (number(p), a.get("--as").map(number)) {
            (Some(n), None | Some(Some(_))) => {
                let port = a.get("--as").and_then(number);
                ctl.open_port(&actor, instance, n, port, a.get("--name"))
                    .await
                    .map(|v| opened(&v, a.json()))
            }
            _ => return CallReply::err(2, USAGE),
        },
        ["close", p] => match number(p) {
            Some(n) => ctl
                .close_port(&actor, instance, n)
                .await
                .map(|v| out(a.json(), &v, || format!("已收回 {n}\n"))),
            None => return CallReply::err(2, USAGE),
        },
        _ => return CallReply::err(2, USAGE),
    };
    res.unwrap_or_else(|e| error_reply(&e))
}

fn port_row(p: &Value) -> [String; 3] {
    let url = match p["listening"] == true {
        true => s(p, "url"),
        false => format!("{} 没有生效，重新 open 看原因", s(p, "url")),
    };
    [url, p["target"].to_string(), s(p, "name")]
}

/// stdout 只有网址，说明写到 stderr。
fn opened(v: &Value, json_mode: bool) -> CallReply {
    let mut r = out(json_mode, v, || format!("{}\n", s(v, "url")));
    let target = &v["target"];
    r.stderr = if v["reachable"] == true {
        format!(
            "用户登录管理页后就能打开，内容来自本机 {target} 端口。实例里打不开这个网址，要检查就访问本机端口。\n"
        )
    } else {
        format!(
            "网址已经可用，但现在连不上本机 {target} 端口。程序要监听 0.0.0.0，只监听 127.0.0.1 不行；启动后不用重新申请。\n"
        )
    };
    r
}

/// `agent send ID`：从 stdin 读正文。
pub fn send(ctl: &Control, instance: &str, args: &[&str], stdin: &[u8]) -> CallReply {
    if args.iter().any(|a| matches!(*a, "--from" | "--as")) {
        return CallReply::err(EXIT_FORBIDDEN, "agent: 不能以其他身份发消息\n");
    }
    let a = match Args::parse(args) {
        Ok(a) => a,
        Err(e) => return e,
    };
    if let Err(e) = a.only(&[]) {
        return e;
    }
    let [target] = a.pos.as_slice() else {
        return CallReply::err(2, "agent: 用法 agent send ID [--key KEY] < FILE\n");
    };
    let Some(key) = a.key() else {
        return CallReply::err(2, "agent: 需要 --key（CLI 会自动生成）\n");
    };
    let body = body_text(stdin);
    match ctl.send(instance, target, &body, key) {
        Ok(d) => out(a.json(), &d.json(), || {
            format!("{} {}\n", d.status, d.out_id)
        }),
        Err(e) => error_reply(&e),
    }
}

/// `reply`、`progress`、`ask`：回复对象来自其他实例时转发给它，否则按原入口送出。
pub fn outbound(
    ctl: &Control,
    instance: &str,
    kind: &str,
    args: &[&str],
    stdin: &[u8],
) -> CallReply {
    let a = match Args::parse(args) {
        Ok(a) => a,
        Err(_) => return CallReply::err(2, "agent: 用法见 agent help\n"),
    };
    if a.only(&["--to"]).is_err() || !a.pos.is_empty() {
        return CallReply::err(2, "agent: 用法见 agent help\n");
    }
    let Some(to) = a.get("--to") else {
        return CallReply::err(2, "agent: 需要 --to ID\n");
    };
    let key = a.key();
    if let Some(k) = key
        && crate::manage::valid_key(k).is_err()
    {
        return CallReply::err(2, "agent: --key 须为 1 到 128 个可见 ASCII 字符\n");
    }
    let body = body_text(stdin);
    if body.trim().is_empty() {
        return CallReply::err(2, "agent: 正文为空（从 stdin 读取）\n");
    }
    let no_msg = || CallReply::err(1, format!("agent: 没有来信 {to}\n"));
    let Some(seq) = to.strip_prefix('m').and_then(|s| s.parse::<i64>().ok()) else {
        return no_msg();
    };
    let row: Result<Option<(String, Option<String>)>, _> = ctl
        .store
        .conn()
        .query_row(
            "SELECT source, sender FROM events WHERE seq=?1 AND instance_id=?2",
            params![seq, instance],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional();
    let (source, sender) = match row {
        Ok(Some(r)) => r,
        Ok(None) => return no_msg(),
        Err(e) => return CallReply::err(1, format!("agent: {e}\n")),
    };
    if source == AGENT {
        let Some(target) = sender else {
            return no_msg();
        };
        let key = key
            .map(str::to_string)
            .unwrap_or_else(|| crate::util::random_id("k"));
        return match ctl.deliver(&Outgoing {
            from: instance,
            target: &target,
            kind,
            reply_to: Some(seq),
            body: &body,
            key: &key,
        }) {
            Ok(d) => CallReply::ok(format!("{} {}\n", d.status, d.out_id)),
            Err(e) => error_reply(&e),
        };
    }
    if source.starts_with("system.") {
        return no_msg();
    }
    match ctl
        .store
        .record_outbound_keyed(instance, kind, to, &body, key)
    {
        Ok((out_id, _, _)) => {
            let status = ctl
                .store
                .outbound_status(instance, &out_id)
                .unwrap_or_else(|_| "unknown".into());
            CallReply::ok(format!("{status} {out_id}\n"))
        }
        Err(StoreError::Conflict(_)) => CallReply::err(
            EXIT_CONFLICT,
            "agent: 同一个 --key 已用于另一条消息，请换一个键\n",
        ),
        Err(StoreError::NotFound) | Err(StoreError::Invalid(_)) => no_msg(),
        Err(e) => CallReply::err(1, format!("agent: {e}\n")),
    }
}

/// `agent admin ...`。
pub async fn admin(
    ctl: &Control,
    instance: &str,
    epoch: i64,
    args: &[&str],
    stdin: &[u8],
) -> CallReply {
    let actor = Actor::Agent {
        id: instance.to_string(),
        epoch,
    };
    if let Err(e) = ctl.authorize(&actor) {
        return error_reply(&e);
    }
    if let Some(first) = args.first()
        && FORBIDDEN.contains(first)
    {
        return CallReply::err(EXIT_FORBIDDEN, format!("agent: 管理命令不提供 {first}\n"));
    }
    let a = match Args::parse(args) {
        Ok(a) => a,
        Err(e) => return e,
    };
    let p: Vec<&str> = a.pos.iter().map(String::as_str).collect();
    let res = match p.as_slice() {
        [] | ["help"] => return CallReply::ok(ADMIN_HELP),
        ["list"] => list(ctl, &actor, &a),
        ["show", id] => show(ctl, &actor, &a, id),
        ["models"] => models(ctl, &a),
        ["nodes"] => nodes(ctl, &actor, &a).await,
        ["node", "info", id] => node_info(ctl, &actor, &a, id).await,
        ["node", "invite"] => node_invite(ctl, &actor, &a).await,
        ["create"] => create(ctl, &actor, &a, stdin),
        ["config", "get", id] => config_get(ctl, &actor, &a, id),
        ["config", "set", id] => config_set(ctl, &actor, &a, id),
        ["prompt", "get", id] => prompt_get(ctl, &actor, &a, id),
        ["prompt", "set", id] => prompt_set(ctl, &actor, &a, id, stdin),
        ["prompt", "preview", id] => prompt_preview(ctl, &actor, &a, id).await,
        [
            kind @ ("start" | "stop" | "restart" | "reset" | "archive"),
            id,
        ] => operate(ctl, &actor, &a, kind, id).await,
        ["operation", op] => operation(ctl, &actor, &a, Some(op)),
        ["operation"] => operation(ctl, &actor, &a, None),
        ["history", id] => history(ctl, &actor, &a, id),
        ["jobs", id] => jobs(ctl, &actor, &a, id),
        ["job", "read", id, job] => job_read(ctl, &actor, &a, id, job),
        ["job", "cancel", id, job] => job_cancel(ctl, &actor, &a, id, job).await,
        ["memory", "list", id] => memory_list(ctl, &actor, &a, id).await,
        ["memory", "read", id, file] => memory_read(ctl, &actor, &a, id, file).await,
        ["memory", "write", id, file] => memory_write(ctl, &actor, &a, id, file, stdin).await,
        ["memory", "delete", id, file] => memory_delete(ctl, &actor, &a, id, file).await,
        ["memory", "tidy", id] => memory_tidy(ctl, &actor, &a, id).await,
        ["audit"] => audit(ctl, &actor, &a),
        ["hardware"] => hardware(ctl, &actor, &a),
        ["hardware", "grant", hw, id] => hardware_grant(ctl, &actor, &a, hw, id, true),
        ["hardware", "revoke", hw, id] => hardware_grant(ctl, &actor, &a, hw, id, false),
        ["hardware", "scan"] => hardware_scan(ctl, &actor, &a, None),
        ["hardware", "scan", node] => hardware_scan(ctl, &actor, &a, Some(node)),
        ["hardware", "enable", node] => hardware_enable(ctl, &actor, &a, node, None).await,
        ["hardware", "enable", node, key] => {
            hardware_enable(ctl, &actor, &a, node, Some(key)).await
        }
        ["hardware", "disable", hw] => hardware_disable(ctl, &actor, &a, hw),
        ["hardware", verb @ ("update" | "set"), ..] => {
            return CallReply::err(
                EXIT_FORBIDDEN,
                format!("agent: 管理命令不能 {verb} 硬件，改名称或参数请先停用再启用\n"),
            );
        }
        ["peers", "resume", x, y] => resume(ctl, &actor, &a, x, y).await,
        _ => Err(usage(&format!("未知命令 agent admin {}", args.join(" ")))),
    };
    res.unwrap_or_else(|e| e)
}

type R = Result<CallReply, CallReply>;

fn api<T>(r: Result<T, ApiError>) -> Result<T, CallReply> {
    r.map_err(|e| error_reply(&e))
}

fn list(ctl: &Control, actor: &Actor, a: &Args) -> R {
    a.only(&[])?;
    let v = api(ctl.list(actor, false))?;
    let items = v["items"].clone();
    Ok(out(a.json(), &items, || {
        let rows: Vec<Vec<String>> = items
            .as_array()
            .into_iter()
            .flatten()
            .map(|i| {
                vec![
                    s(i, "id"),
                    s(i, "name"),
                    s(i, "state"),
                    if i["can_manage"] == true { "是" } else { "-" }.into(),
                    first_line(i, "description"),
                ]
            })
            .collect();
        let mut t = table(&["ID", "名称", "状态", "管理权", "简介"], &rows);
        for p in v["peer_pauses"].as_array().into_iter().flatten() {
            t.push_str(&format!(
                "[messages between {} and {} paused since {}]\n",
                s(p, "a"),
                s(p, "b"),
                s(p, "paused_at")
            ));
        }
        t
    }))
}

const DETAIL_KEYS: &[&str] = &[
    "id",
    "name",
    "description",
    "state",
    "enabled",
    "can_manage",
    "node_id",
    "isolation",
    "config_rev",
    "backend",
    "codex_account",
    "model_connection",
    "model",
    "auto_memory",
    "routes",
    "runtime",
    "runtime_pending",
    "last_error",
    "created_at",
    "started_at",
    "last_activity_at",
    "jobs_running",
];

fn show(ctl: &Control, actor: &Actor, a: &Args, id: &str) -> R {
    a.only(&[])?;
    let v = api(ctl.show(actor, id))?;
    Ok(out(a.json(), &v, || {
        let mut t = kv(&v, DETAIL_KEYS);
        for p in v["ports"].as_array().into_iter().flatten() {
            let [url, port, name] = port_row(p);
            let addr = s(&v, "address");
            t.push_str(&format!(
                "网页: {url} {name}\n  用户登录管理页后能打开，实例里打不开；你核对内容用 http://{addr}:{port}/\n"
            ));
        }
        if v["operation"].is_object() {
            t.push_str(&op_text(&v["operation"]));
        }
        t
    }))
}

/// `已用/总量` 一类的两个数，按 GB 显示；没有数据时为 `-`。
fn gb_pair(m: &Value, free: &str, total: &str) -> String {
    match (m[free].as_f64(), m[total].as_f64()) {
        (Some(f), Some(t)) => format!("{:.1}/{:.1} GB", f / 1024.0, t / 1024.0),
        _ => "-".into(),
    }
}

fn latency(n: &Value) -> String {
    match n["latency_ms"].as_f64() {
        Some(_) if n["kind"] == "local" => "本机".into(),
        Some(ms) => format!("{ms} ms"),
        None => "-".into(),
    }
}

fn allocated(n: &Value) -> String {
    let a = &n["allocated"];
    match (a["cpu"].as_f64(), a["memory_mb"].as_f64()) {
        (Some(c), Some(m)) if c > 0.0 => format!("{c} 核 {:.1} GB", m / 1024.0),
        _ => "-".into(),
    }
}

fn isolations(n: &Value) -> String {
    let v: Vec<&str> = n["isolation"]["available"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if v.is_empty() {
        "-".into()
    } else {
        v.join(",")
    }
}

fn node_row(n: &Value) -> Vec<String> {
    let avail = if n["available"] == true {
        "是".to_string()
    } else {
        format!("否：{}", s(n, "problem"))
    };
    let m = &n["machine"];
    vec![
        s(n, "id"),
        s(n, "name"),
        s(n, "arch"),
        isolations(n),
        s(m, "cpus"),
        s(m, "load"),
        gb_pair(m, "memory_free_mb", "memory_mb"),
        gb_pair(m, "disk_free_mb", "disk_mb"),
        latency(n),
        n["instances"].to_string(),
        allocated(n),
        avail,
    ]
}

const NODE_HEAD: &[&str] = &[
    "ID",
    "名称",
    "架构",
    "运行方式",
    "处理器",
    "负载",
    "内存 空闲/共",
    "磁盘 空闲/共",
    "延迟",
    "实例数",
    "运行中占用",
    "可用",
];

async fn nodes(ctl: &Control, actor: &Actor, a: &Args) -> R {
    a.only(&[])?;
    let mut v = api(ctl.nodes(actor))?;
    let items = match v["items"].take() {
        Value::Array(l) => l,
        _ => Vec::new(),
    };
    let items = api(ctl.with_machines(items).await)?;
    let v = Value::Array(items.clone());
    Ok(out(a.json(), &v, || {
        let rows: Vec<Vec<String>> = items.iter().map(node_row).collect();
        table(NODE_HEAD, &rows)
    }))
}

async fn node_invite(ctl: &Control, actor: &Actor, a: &Args) -> R {
    a.only(&[])?;
    let v = api(ctl.create_node_invite(actor, a.key()).await)?;
    Ok(out(a.json(), &v, || {
        format!(
            "{} {}，请网页管理员在 {} 之前到“节点”页领取\n",
            s(&v, "id"),
            s(&v, "status"),
            s(&v, "claim_deadline")
        )
    }))
}

async fn node_info(ctl: &Control, actor: &Actor, a: &Args, id: &str) -> R {
    a.only(&[])?;
    let v = api(ctl.node(actor, id))?;
    let v = api(ctl.with_machines(vec![v]).await)?
        .pop()
        .unwrap_or(Value::Null);
    Ok(out(a.json(), &v, || {
        let mut t = kv(
            &v,
            &[
                "id",
                "name",
                "kind",
                "status",
                "available",
                "problem",
                "arch",
                "version",
                "base_systems",
                "last_seen_at",
                "created_at",
                "revoked_at",
            ],
        );
        let m = &v["machine"];
        t.push_str(&format!(
            "运行方式: {}\n处理器: {}\n负载: {}\n内存 空闲/共: {}\n磁盘 空闲/共: {}\n延迟: {}\n运行中占用: {}\n",
            isolations(&v),
            s(m, "cpus"),
            s(m, "load"),
            gb_pair(m, "memory_free_mb", "memory_mb"),
            gb_pair(m, "disk_free_mb", "disk_mb"),
            latency(&v),
            allocated(&v)
        ));
        let rows: Vec<Vec<String>> = v["instance_list"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|i| {
                vec![
                    s(i, "id"),
                    s(i, "name"),
                    if i["archived"] == true { "是" } else { "-" }.into(),
                ]
            })
            .collect();
        t.push_str(&table(&["实例", "名称", "已归档"], &rows));
        t
    }))
}

fn models(ctl: &Control, a: &Args) -> R {
    a.only(&[])?;
    let cfg = ctl.config();
    let items: Vec<Value> = cfg
        .model_connections
        .iter()
        .map(|c| json!({"name": c.name, "kind": c.kind, "models": c.models}))
        .collect();
    let v = Value::Array(items.clone());
    Ok(out(a.json(), &v, || {
        let rows: Vec<Vec<String>> = items
            .iter()
            .map(|c| {
                let models: Vec<&str> = c["models"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                vec![s(c, "name"), s(c, "kind"), models.join(", ")]
            })
            .collect();
        table(&["名称", "类型", "模型"], &rows)
    }))
}

fn create(ctl: &Control, actor: &Actor, a: &Args, stdin: &[u8]) -> R {
    a.only(&[
        "--name",
        "--connection",
        "--model",
        "--description",
        "--prompt-stdin",
        "--start",
        "--backend",
        "--account",
        "--node",
        "--cpu",
        "--memory-mb",
        "--pids",
        "--network",
        "--base-system",
        "--isolation",
    ])?;
    if a.pos.len() != 1 {
        return Err(usage("create 不接受位置参数"));
    }
    let backend = match a.get("--backend") {
        None | Some("native") => {
            if a.has("--account") {
                return Err(usage("--account 只用于 Codex 主后端"));
            }
            None
        }
        Some("codex") => {
            if a.get("--account").is_none() {
                return Err(usage("Codex 主后端需要 --account"));
            }
            Some("codex".to_string())
        }
        Some(b) => return Err(usage(&format!("未知的主后端 {b}"))),
    };
    let Some(name) = a.get("--name") else {
        return Err(usage("需要 --name"));
    };
    let text = a.has("--prompt-stdin").then(|| body_text(stdin));
    // Codex 主后端的提示词只是 13 的补充要求（17）。
    // 原生主后端接在默认提示词后面：默认提示词说明了回答怎样执行、怎样收发消息，
    // 整份换掉后新实例不知道自己该输出脚本。
    let (prompt, codex_prompt) = if backend.is_some() {
        (None, text)
    } else {
        (
            text.map(|t| format!("{}\n{t}", crate::prompt::default_prompt())),
            None,
        )
    };
    let req = CreateReq {
        name: name.to_string(),
        description: a.get("--description").map(str::to_string),
        backend,
        model_connection: a.get("--connection").map(str::to_string),
        model: a.get("--model").map(str::to_string),
        prompt,
        auto_memory: None,
        routes: None,
        runtime: runtime_arg(a)?,
        codex_account: a.get("--account").map(str::to_string),
        codex_prompt,
        start: a.has("--start").then_some(true),
        node_id: a.get("--node").map(str::to_string),
    };
    let (v, _) = api(ctl.create(actor, req, a.key()))?;
    Ok(out(a.json(), &v, || {
        let mut t = format!("created {}\n", s(&v, "id"));
        if v["operation"].is_object() {
            t.push_str(&op_text(&v["operation"]));
        }
        t
    }))
}

/// `--isolation kvm|container`（25）。
fn isolation_arg(a: &Args) -> Result<Option<crate::store::Isolation>, CallReply> {
    match a.get("--isolation") {
        None => Ok(None),
        Some("kvm") => Ok(Some(crate::store::Isolation::Kvm)),
        Some("container") => Ok(Some(crate::store::Isolation::Container)),
        Some(_) => Err(usage("--isolation 只能是 kvm 或 container")),
    }
}

/// `create` 和 `config set` 共用的运行设置参数。
fn runtime_arg(a: &Args) -> Result<Option<RuntimeInput>, CallReply> {
    let mut rt = serde_json::Map::new();
    for (flag, field) in [
        ("--cpu", "cpu"),
        ("--memory-mb", "memory_mb"),
        ("--pids", "pids"),
    ] {
        if let Some(v) = a.get(flag) {
            let n: f64 = v.parse().map_err(|_| usage(&format!("{flag} 需要数字")))?;
            let val = if field == "cpu" {
                json!(n)
            } else {
                json!(n as u64)
            };
            if field != "cpu" && (n < 0.0 || n.fract() != 0.0) {
                return Err(usage(&format!("{flag} 需要整数")));
            }
            rt.insert(field.into(), val);
        }
    }
    if let Some(v) = a.get("--network") {
        if !matches!(v, "lan" | "offline") {
            return Err(usage("--network 只能是 lan 或 offline"));
        }
        rt.insert("network".into(), json!(v));
    }
    if let Some(v) = a.get("--base-system") {
        rt.insert("base_system".into(), json!(v));
    }
    if let Some(i) = isolation_arg(a)? {
        rt.insert("isolation".into(), json!(i));
    }
    if rt.is_empty() {
        return Ok(None);
    }
    serde_json::from_value(Value::Object(rt))
        .map(Some)
        .map_err(|e| usage(&e.to_string()))
}

fn config_get(ctl: &Control, actor: &Actor, a: &Args, id: &str) -> R {
    a.only(&[])?;
    let v = api(ctl.show(actor, id))?;
    Ok(out(a.json(), &v, || {
        kv(
            &v,
            &[
                "id",
                "config_rev",
                "name",
                "description",
                "backend",
                "model_connection",
                "model",
                "auto_memory",
                "routes",
                "runtime",
                "runtime_pending",
                "can_manage",
            ],
        )
    }))
}

fn config_set(ctl: &Control, actor: &Actor, a: &Args, id: &str) -> R {
    a.only(&[
        "--rev",
        "--name",
        "--description",
        "--connection",
        "--model",
        "--auto-memory",
        "--cpu",
        "--memory-mb",
        "--pids",
        "--network",
        "--base-system",
        "--isolation",
    ])?;
    let Some(rev) = a.int("--rev")? else {
        return Err(usage(
            "需要 --rev N（agent admin config get 中的 config_rev）",
        ));
    };
    let auto_memory = match a.get("--auto-memory") {
        None => None,
        Some("on") => Some(true),
        Some("off") => Some(false),
        Some(_) => return Err(usage("--auto-memory 只能是 on 或 off")),
    };
    let runtime = runtime_arg(a)?;
    let req = PatchReq {
        name: a.get("--name").map(str::to_string),
        description: a.get("--description").map(str::to_string),
        model_connection: a.get("--connection").map(str::to_string),
        model: a.get("--model").map(str::to_string),
        auto_memory,
        runtime,
        ..Default::default()
    };
    let v = api(ctl.update(actor, id, rev, req, a.key()))?;
    Ok(out(a.json(), &v, || {
        let mut t = format!("config_rev {}\n", s(&v, "config_rev"));
        if v["runtime_diff"].as_array().is_some_and(|d| !d.is_empty()) {
            t.push_str("运行设置已保存为待应用，下次启动或重建时生效\n");
        }
        t
    }))
}

fn prompt_get(ctl: &Control, actor: &Actor, a: &Args, id: &str) -> R {
    a.only(&[])?;
    let v = api(ctl.show(actor, id))?;
    let j = json!({"config_rev": v["config_rev"], "prompt": v["prompt"]});
    Ok(out(a.json(), &j, || {
        let mut t = format!("[config_rev {}]\n", s(&v, "config_rev"));
        let p = v["prompt"].as_str().unwrap_or("");
        t.push_str(&escape(p));
        if !p.ends_with('\n') {
            t.push('\n');
        }
        t
    }))
}

fn prompt_set(ctl: &Control, actor: &Actor, a: &Args, id: &str, stdin: &[u8]) -> R {
    a.only(&["--rev"])?;
    let Some(rev) = a.int("--rev")? else {
        return Err(usage(
            "需要 --rev N（agent admin prompt get 中的 config_rev）",
        ));
    };
    let prompt = body_text(stdin);
    if prompt.trim().is_empty() {
        return Err(CallReply::err(2, "agent: 提示词为空（从 stdin 读取）\n"));
    }
    let req = PatchReq {
        prompt: Some(prompt),
        ..Default::default()
    };
    let v = api(ctl.update(actor, id, rev, req, a.key()))?;
    Ok(out(a.json(), &v, || {
        format!("config_rev {}\n", s(&v, "config_rev"))
    }))
}

async fn prompt_preview(ctl: &Control, actor: &Actor, a: &Args, id: &str) -> R {
    a.only(&[])?;
    let v = api(ctl.prompt_preview(actor, id).await)?;
    Ok(out(a.json(), &v, || {
        let mut t = format!(
            "[config_rev {} model {}/{}]\n",
            s(&v, "config_rev"),
            s(&v, "model_connection"),
            s(&v, "model")
        );
        t.push_str(&escape(v["system_prompt"].as_str().unwrap_or("")));
        t.push_str("\n[memory snapshot]\n");
        let snap = &v["memory_snapshot"];
        match snap["text"].as_str() {
            Some(x) => t.push_str(&escape(x)),
            None => t.push_str(&format!("（无法生成：{}）", s(snap, "error"))),
        }
        if !t.ends_with('\n') {
            t.push('\n');
        }
        t
    }))
}

async fn wait_op(ctl: &Control, id: &str) -> Value {
    let start = Instant::now();
    loop {
        match ctl.store.get_operation(id) {
            Ok(op) if !op.in_flight() => return serde_json::to_value(op).unwrap_or_default(),
            Ok(op) if start.elapsed() >= WAIT_LIMIT => {
                let mut v = serde_json::to_value(op).unwrap_or_default();
                v["wait_timeout"] = json!(true);
                return v;
            }
            Err(e) => return json!({"id": id, "error": e.to_string()}),
            _ => tokio::time::sleep(Duration::from_millis(200)).await,
        }
    }
}

async fn operate(ctl: &Control, actor: &Actor, a: &Args, kind: &str, id: &str) -> R {
    match kind {
        "reset" => a.only(&["--confirm", "--force", "--wait"])?,
        "archive" => a.only(&["--confirm", "--force", "--wait"])?,
        "start" => a.only(&["--wait"])?,
        _ => a.only(&["--force", "--wait"])?,
    }
    if matches!(kind, "reset" | "archive") && a.get("--confirm") != Some(id) {
        return Err(usage(&format!("{kind} 需要 --confirm 再写一遍目标 ID")));
    }
    let Some(key) = a.key() else {
        return Err(usage("需要 --key（CLI 会自动生成）"));
    };
    let req = OpReq {
        kind: kind.to_string(),
        force: a.has("--force").then_some(true),
    };
    let (op, _) = api(ctl.operate(actor, id, req, key))?;
    let mut v = serde_json::to_value(&op).unwrap_or_default();
    if a.has("--wait") {
        v = wait_op(ctl, &op.id).await;
    }
    let failed = v["phase"] == "failed";
    let mut r = out(a.json(), &v, || {
        let mut t = op_text(&v);
        if v["wait_timeout"] == true {
            t.push_str("等待超过 600 秒，操作仍在进行\n");
        }
        t
    });
    if failed {
        r.code = 1;
    }
    Ok(r)
}

fn operation(ctl: &Control, actor: &Actor, a: &Args, op: Option<&str>) -> R {
    a.only(&[])?;
    let op = match (op, a.key()) {
        (Some(id), None) => api(ctl.operation(actor, id))?,
        (None, Some(k)) => api(ctl.operation_by_key(actor, k))?,
        _ => return Err(usage("用法 agent admin operation OP 或 --key KEY")),
    };
    let mut v = serde_json::to_value(&op).unwrap_or_default();
    let result = stored_result(&op);
    if !result.is_null() {
        v["result"] = result;
    }
    Ok(out(a.json(), &v, || {
        let mut t = op_text(&v);
        if !v["result"].is_null() {
            t.push_str(&format!("result: {}\n", v["result"]));
        }
        t
    }))
}

fn history(ctl: &Control, actor: &Actor, a: &Args, id: &str) -> R {
    a.only(&["--after", "--last"])?;
    let after = a.int("--after")?;
    let last = a.int("--last")?;
    let (mut rows, more) = match (after, last) {
        (Some(_), Some(_)) => return Err(usage("--after 与 --last 只能给一个")),
        (None, Some(n)) => {
            let n = n.clamp(1, HISTORY_LIMIT);
            api(ctl.timeline(actor, id, None, None, n))?
        }
        (after, None) => {
            api(ctl.timeline(actor, id, None, Some(after.unwrap_or(0)), HISTORY_LIMIT))?
        }
    };
    // `--last` 保留最新的，否则保留最早的，其余的留给下一次查询。
    if last.is_some() {
        rows.reverse();
    }
    let (mut rows, cut) = fit(rows, |r| {
        json_len(&crate::admin::timeline::item_json(r)) + 32
    });
    if last.is_some() {
        rows.reverse();
    }
    let more = more || cut;
    if a.json() {
        let items: Vec<Value> = rows.iter().map(crate::admin::timeline::item_json).collect();
        return Ok(out(
            true,
            &json!({"items": items, "has_more": more}),
            String::new,
        ));
    }
    let mut t = String::new();
    let mut last_seq = after.unwrap_or(0);
    for r in &rows {
        last_seq = r.seq;
        let text = if r.kind == "message.out" {
            render_out(&r.payload, &r.at)
        } else {
            render(r)
        };
        if text.is_empty() {
            continue;
        }
        t.push_str(&format!("[seq {}]\n", r.seq));
        t.push_str(&text);
    }
    if more && last.is_none() {
        t.push_str(&format!(
            "[已显示 {} 条，继续: agent admin history {id} --after {last_seq}]\n",
            rows.len()
        ));
    }
    if t.is_empty() {
        t.push_str("没有记录\n");
    }
    Ok(CallReply::ok(t))
}

fn jobs(ctl: &Control, actor: &Actor, a: &Args, id: &str) -> R {
    a.only(&[])?;
    let (jobs, cut) = fit(api(ctl.jobs(actor, id))?, |j| json_len(j) + 64);
    let v = serde_json::to_value(&jobs).unwrap_or_default();
    let mut reply = out(a.json(), &v, || {
        if jobs.is_empty() {
            return "没有作业\n".into();
        }
        let rows: Vec<Vec<String>> = jobs
            .iter()
            .map(|j| {
                let exit = match (j.exit_code, &j.signal) {
                    (Some(c), _) => c.to_string(),
                    (None, Some(s)) => s.clone(),
                    _ => "-".into(),
                };
                vec![
                    j.job_id.clone(),
                    j.state.clone(),
                    exit,
                    j.started_at.clone(),
                    escape(&j.command),
                ]
            })
            .collect();
        table(&["ID", "状态", "退出", "开始", "命令"], &rows)
    });
    if cut {
        reply.stderr = format!("[只列出最近的 {} 个作业]\n", jobs.len());
    }
    Ok(reply)
}

fn job_read(ctl: &Control, actor: &Actor, a: &Args, id: &str, job: &str) -> R {
    a.only(&["--after"])?;
    let after = a.int("--after")?.unwrap_or(-1);
    const BLOCKS: i64 = 1000;
    let (j, blocks, mut gaps) = api(ctl.job_output(actor, id, job, after, BLOCKS))?;
    let full = blocks.len() as i64 >= BLOCKS;
    let (blocks, cut) = fit(blocks, |b| json_len(&b.data) + 96);
    let more = full || cut;
    let next = blocks.last().map(|b| b.block);
    if let Some(n) = next.filter(|_| more) {
        gaps.retain(|g| g.0 <= n);
    }
    let v = json!({
        "job": j,
        "blocks": blocks.iter().map(|b| json!({"block": b.block, "stream": b.stream, "data": b.data})).collect::<Vec<_>>(),
        "gaps": gaps.iter().map(|(f, t)| json!({"from": f, "to": t})).collect::<Vec<_>>(),
        "next_after": next,
        "has_more": more,
    });
    Ok(out(a.json(), &v, || {
        let mut t = String::new();
        for (f, to) in &gaps {
            t.push_str(&format!("[output blocks {f}-{to} missing]\n"));
        }
        for b in &blocks {
            t.push_str(&escape(&b.data));
        }
        if !t.is_empty() && !t.ends_with('\n') {
            t.push('\n');
        }
        let state = match (j.state.as_str(), j.exit_code, &j.signal) {
            ("running", ..) => "running".to_string(),
            (_, Some(c), _) => format!("done, exit {c}"),
            (_, None, Some(s)) => format!("done, killed by {s}"),
            (s, ..) => s.to_string(),
        };
        t.push_str(&format!("[job {} {state}", j.job_id));
        if let Some(n) = next {
            let hint = if more { "还有更多" } else { "next" };
            t.push_str(&format!(", {hint} --after {n}"));
        }
        t.push_str("]\n");
        t
    }))
}

async fn job_cancel(ctl: &Control, actor: &Actor, a: &Args, id: &str, job: &str) -> R {
    a.only(&[])?;
    let v = api(ctl.cancel_job(actor, id, job, a.key()).await)?;
    Ok(out(a.json(), &v, || format!("cancelled {job}\n")))
}

async fn memory_list(ctl: &Control, actor: &Actor, a: &Args, id: &str) -> R {
    a.only(&[])?;
    let v = api(ctl.memory_list(actor, id).await)?;
    Ok(out(a.json(), &v, || {
        let mut rows = Vec::new();
        for k in ["agents", "index"] {
            let f = &v[k];
            rows.push(vec![
                s(f, "file"),
                if f["exists"] == true {
                    s(f, "size")
                } else {
                    "-".into()
                },
                s(f, "modified_at"),
                match f["problem"].as_str() {
                    Some(p) => escape(p),
                    None if f["snapshot_truncated"] == true => "快照只显示前一部分".into(),
                    None => "-".into(),
                },
            ]);
        }
        for e in v["entries"].as_array().into_iter().flatten() {
            rows.push(vec![
                match e["file"].as_str() {
                    Some(f) => escape(f),
                    None => escape(e["filename"].as_str().unwrap_or("")),
                },
                s(e, "size"),
                s(e, "modified_at"),
                match e["problem"].as_str() {
                    Some(p) => escape(p),
                    None => first_line(e, "description"),
                },
            ]);
        }
        let mut t = format!("auto_memory: {}\n", v["auto_memory"]);
        t.push_str(&table(&["文件", "大小", "修改时间", "说明"], &rows));
        t
    }))
}

async fn memory_read(ctl: &Control, actor: &Actor, a: &Args, id: &str, file: &str) -> R {
    a.only(&[])?;
    let f = api(parse_file(file))?;
    let v = api(ctl.memory_read(actor, id, f).await)?;
    Ok(out(a.json(), &v, || {
        let mut t = format!("[sha256 {}]\n", s(&v, "sha256"));
        let c = v["content"].as_str().unwrap_or("");
        t.push_str(&escape(c));
        if !c.is_empty() && !c.ends_with('\n') {
            t.push('\n');
        }
        t
    }))
}

async fn memory_write(
    ctl: &Control,
    actor: &Actor,
    a: &Args,
    id: &str,
    file: &str,
    stdin: &[u8],
) -> R {
    a.only(&["--etag", "--create"])?;
    let pre = match (a.get("--etag"), a.has("--create")) {
        (Some(e), false) => Pre::Match(e.to_ascii_lowercase()),
        (None, true) => Pre::Create,
        _ => return Err(usage("需要 --etag SHA 或 --create 其中之一")),
    };
    let f = api(parse_file(file))?;
    let content = match String::from_utf8(stdin.to_vec()) {
        Ok(c) => c,
        Err(_) => return Err(CallReply::err(2, "agent: 内容不是 UTF-8\n")),
    };
    let v = api(ctl.memory_write(actor, id, f, content, pre, a.key()).await)?;
    let mut r = out(a.json(), &v, || {
        let mut t = format!("written {} sha256 {}\n", s(&v, "file"), s(&v, "sha256"));
        if v["index_updated"] == true {
            t.push_str("索引已追加一行\n");
        }
        t
    });
    if let Some(w) = v["snapshot_warning"].as_str() {
        r.stderr = format!("agent: {w}\n");
    }
    Ok(r)
}

async fn memory_delete(ctl: &Control, actor: &Actor, a: &Args, id: &str, file: &str) -> R {
    a.only(&["--etag"])?;
    let Some(etag) = a.get("--etag") else {
        return Err(usage("删除需要 --etag SHA"));
    };
    let f = api(parse_file(file))?;
    let v = api(ctl
        .memory_delete(actor, id, f, etag.to_ascii_lowercase(), a.key())
        .await)?;
    Ok(out(a.json(), &v, || {
        let mut t = format!("deleted {}\n", s(&v, "deleted"));
        if v["index_line_removed"] != true {
            t.push_str("索引中没有找到链接到该条目的行，只删除了文件\n");
        }
        t
    }))
}

async fn memory_tidy(ctl: &Control, actor: &Actor, a: &Args, id: &str) -> R {
    a.only(&[])?;
    let v = api(ctl.memory_tidy(actor, id, a.key()).await)?;
    Ok(out(a.json(), &v, || {
        format!("{} {}\n", s(&v, "status"), s(&v, "out_id"))
    }))
}

fn audit(ctl: &Control, actor: &Actor, a: &Args) -> R {
    a.only(&["--before", "--actor"])?;
    let v = api(ctl.audit_list(actor, a.int("--before")?, 50, a.get("--actor")))?;
    Ok(out(a.json(), &v, || {
        let rows: Vec<Vec<String>> = v["items"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|i| {
                vec![
                    s(i, "id"),
                    s(i, "at"),
                    s(i, "actor"),
                    s(i, "action"),
                    s(i, "instance_id"),
                    s(i, "result"),
                ]
            })
            .collect();
        if rows.is_empty() {
            return "没有审计记录\n".into();
        }
        table(&["ID", "时间", "操作者", "操作", "实例", "结果"], &rows)
    }))
}

fn hardware(ctl: &Control, actor: &Actor, a: &Args) -> R {
    a.only(&[])?;
    let v = api(ctl.hardware_list(actor))?;
    Ok(out(a.json(), &v, || {
        let rows: Vec<Vec<String>> = v["items"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|i| {
                vec![
                    s(i, "name"),
                    s(i, "label"),
                    s(i, "node_id"),
                    i["grant"]["name"].as_str().unwrap_or("—").to_string(),
                ]
            })
            .collect();
        if rows.is_empty() {
            return "没有已启用的硬件\n".into();
        }
        table(&["名称", "硬件", "节点", "授权给"], &rows)
    }))
}

/// 一个设备此刻能不能用：空闲、宿主在用，或已启用为某个名称。
fn device_state(d: &Value) -> String {
    let e = &d["enabled"];
    if let Some(name) = e["name"].as_str() {
        return match e["grant"]["name"].as_str() {
            Some(i) => format!("已启用为 {name}，授权给 {i}"),
            None => format!("已启用为 {name}，未授权"),
        };
    }
    if d["supported"] == false {
        return "不支持".into();
    }
    match d["reason"].as_str() {
        Some(r) => format!("宿主在用：{r}"),
        None if d["state"] == "host" => "宿主在用".into(),
        None => "空闲".into(),
    }
}

/// `agent admin hardware scan`：各节点识别到的全部硬件，含还没启用的。
fn hardware_scan(ctl: &Control, actor: &Actor, a: &Args, node: Option<&str>) -> R {
    a.only(&[])?;
    let ids: Vec<(String, String)> = match node {
        Some(n) => {
            let v = api(ctl.node(actor, n))?;
            vec![(n.to_string(), s(&v, "name"))]
        }
        None => api(ctl.nodes(actor))?["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|n| n["status"] == "active")
            .map(|n| (s(n, "id"), s(n, "name")))
            .collect(),
    };
    let mut all = Vec::new();
    for (id, name) in ids {
        let mut v = api(ctl.node_hardware(actor, &id))?;
        v["node_name"] = json!(name);
        all.push(v);
    }
    let v = Value::Array(all.clone());
    Ok(out(a.json(), &v, || {
        let mut t = String::new();
        for n in &all {
            t.push_str(&format!("节点 {} {}", s(n, "node_id"), s(n, "node_name")));
            if n["online"] == false {
                t.push_str("（离线，以下是最后一次上报的内容）");
            }
            t.push('\n');
            let mut rows: Vec<Vec<String>> = Vec::new();
            for d in n["devices"].as_array().into_iter().flatten() {
                rows.push(vec![
                    s(d, "id"),
                    s(d, "kind"),
                    s(d, "label"),
                    s(d, "detail"),
                    device_state(d),
                ]);
            }
            for (list, note) in [("missing", "已拔出或识别不到"), ("added", "")] {
                for h in n[list].as_array().into_iter().flatten() {
                    let mut state = device_state(&json!({"enabled": h}));
                    if !note.is_empty() {
                        state = format!("{note}，{state}");
                    }
                    rows.push(vec![
                        s(h, "key"),
                        s(h, "kind"),
                        s(h, "label"),
                        s(h, "detail"),
                        state,
                    ]);
                }
            }
            if rows.is_empty() {
                t.push_str("没有识别到设备\n");
            } else {
                t.push_str(&table(&["KEY", "种类", "硬件", "说明", "状态"], &rows));
            }
            for (list, what) in [("gpio", "GPIO 控制器"), ("i2c", "I²C 总线")] {
                let rows: Vec<Vec<String>> = n[list]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|c| vec![s(c, "id"), s(c, "label"), s(c, "lines")])
                    .collect();
                if !rows.is_empty() {
                    t.push_str(&table(&[what, "名称", "引脚数"], &rows));
                }
            }
            t.push('\n');
        }
        t
    }))
}

/// 数字，可以写成 `0x48`。
fn number(a: &Args, k: &str) -> Result<u64, CallReply> {
    let v = a.get(k).ok_or_else(|| usage(&format!("需要 {k}")))?;
    match v.strip_prefix("0x") {
        Some(h) => u64::from_str_radix(h, 16).ok(),
        None => v.parse().ok(),
    }
    .ok_or_else(|| usage(&format!("{k} 需要数字")))
}

async fn hardware_enable(
    ctl: &Control,
    actor: &Actor,
    a: &Args,
    node: &str,
    key: Option<&str>,
) -> R {
    let Some(name) = a.get("--name") else {
        return Err(usage("需要 --name"));
    };
    let body = match (key, a.get("--gpio"), a.get("--i2c")) {
        (Some(key), None, None) => {
            a.only(&["--name"])?;
            json!({"key": key, "name": name})
        }
        (None, Some(c), None) => {
            a.only(&[
                "--name",
                "--gpio",
                "--line",
                "--direction",
                "--active-low",
                "--bias",
                "--safe",
            ])?;
            let Some(dir) = a.get("--direction") else {
                return Err(usage("需要 --direction in 或 out"));
            };
            let mut p = json!({"direction": dir, "active_low": a.has("--active-low")});
            if let Some(b) = a.get("--bias") {
                p["bias"] = json!(b);
            }
            if a.has("--safe") {
                p["safe"] = json!(number(a, "--safe")?);
            }
            json!({"kind": "gpio", "controller": c, "line": number(a, "--line")?,
                   "name": name, "params": p})
        }
        (None, None, Some(c)) => {
            a.only(&["--name", "--i2c", "--address"])?;
            json!({"kind": "i2c", "controller": c, "address": number(a, "--address")?,
                   "name": name})
        }
        _ => {
            return Err(usage(
                "需要 KEY、--gpio 或 --i2c 之一，见 agent admin hardware scan",
            ));
        }
    };
    let v = api(ctl.enable_hardware(actor, node, &body).await)?;
    Ok(out(a.json(), &v, || {
        let mut t = format!(
            "已启用 {}（{}），用 agent admin hardware grant {} ID 授权给实例\n",
            s(&v, "name"),
            s(&v, "label"),
            s(&v, "name")
        );
        if let Some(w) = v["warning"].as_str() {
            t.push_str(&format!("注意：{}\n", escape(w)));
        }
        t
    }))
}

fn hardware_disable(ctl: &Control, actor: &Actor, a: &Args, hw: &str) -> R {
    a.only(&[])?;
    let v = api(ctl.disable_hardware(actor, hw))?;
    Ok(out(a.json(), &v, || format!("已停用 {hw}\n")))
}

fn hardware_grant(ctl: &Control, actor: &Actor, a: &Args, hw: &str, id: &str, grant: bool) -> R {
    a.only(&[])?;
    let v = if grant {
        api(ctl.grant_hardware(actor, hw, id))?
    } else {
        api(ctl.revoke_hardware(actor, hw, id))?
    };
    Ok(out(a.json(), &v, || {
        if grant {
            format!("已把 {} 授权给 {id}\n", s(&v, "name"))
        } else {
            format!("已收回 {}\n", s(&v, "name"))
        }
    }))
}

async fn resume(ctl: &Control, actor: &Actor, a: &Args, x: &str, y: &str) -> R {
    a.only(&[])?;
    let v = api(ctl.resume(actor, x, y, a.key()).await)?;
    Ok(out(a.json(), &v, || {
        format!(
            "resumed {} {}, delivered {} held messages\n",
            s(&v, "a"),
            s(&v, "b"),
            v["flushed"]
        )
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes_follow_proposal() {
        assert_eq!(exit_code(StatusCode::OK), 0);
        assert_eq!(exit_code(StatusCode::BAD_REQUEST), 2);
        assert_eq!(exit_code(StatusCode::PAYLOAD_TOO_LARGE), 2);
        assert_eq!(exit_code(StatusCode::PRECONDITION_REQUIRED), 2);
        assert_eq!(exit_code(StatusCode::FORBIDDEN), 77);
        assert_eq!(exit_code(StatusCode::CONFLICT), 3);
        assert_eq!(exit_code(StatusCode::PRECONDITION_FAILED), 3);
        assert_eq!(exit_code(StatusCode::NOT_FOUND), 1);
        assert_eq!(exit_code(StatusCode::UNPROCESSABLE_ENTITY), 1);
        assert_eq!(exit_code(StatusCode::INTERNAL_SERVER_ERROR), 1);
    }

    #[test]
    fn table_aligns_wide_characters() {
        let t = table(
            &["ID", "名称", "状态"],
            &[vec!["inst-a".into(), "新闻".into(), "waiting".into()]],
        );
        assert_eq!(t, "ID      名称  状态\ninst-a  新闻  waiting\n");
    }
}
