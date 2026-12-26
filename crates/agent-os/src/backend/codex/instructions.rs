//! 开发者说明（13）：环境说明、管理说明（17）和管理员为 Codex 写的补充要求。
//! 不沿用原生后端的提示词。

use sha2::{Digest, Sha256};

use crate::prompt::{HARDWARE_NOTE, for_codex, manager_note};
use crate::store::Instance;

/// 主会话的环境说明（13 的“实例说明”）。
pub const MAIN_NOTE: &str = "这是一台 Linux 电脑，你是 root。工作目录是 /workspace，重建系统会还原 /workspace 以外的系统目录，对话保留。
来信标明发送方、来源和消息 ID。回合中标有自动回复目标时，最终回答会发给该目标。
没有自动回复目标时，最终回答仅留在记录里。需要单独回复或提问时，使用 agent reply 或 agent ask。
要等别的事情时就结束这一回合，不要循环等：来信、其他实例的回复和 agent schedule 的提醒都会开始新的回合。
后台程序用 setsid nohup 启动，要一直运行的做成 systemd 服务：命令会话在断线或宿主服务重启时会被结束。后台程序要叫醒你时，让它执行 agent notify。
要让用户在浏览器里打开你做的网页，用 agent port open 申请网址，再把网址发给用户。
执行环境断开导致命令失败或结果不明时，先查看命令是否已经生效，不要直接重跑。
运行 agent help 查看本机命令。
";

/// 子会话的环境说明（自定）。
pub const SUB_NOTE: &str = "这是一台 Linux 电脑，你是 root。工作目录是 /workspace。
你是这台电脑上的主 Agent 分派的子会话。完成交给你的任务，最终回答会交回主 Agent，不会发给其他人。
执行环境断开导致命令失败或结果不明时，先查看命令是否已经生效，不要直接重跑。
运行 agent help 查看本机命令。
";

/// 会话使用的开发者说明。`role` 为 `main` 或 `sub`。
pub fn developer_instructions(inst: &Instance, role: &str) -> String {
    let mut s = String::from(if role == "main" { MAIN_NOTE } else { SUB_NOTE });
    if inst.has_hardware {
        s.push('\n');
        s.push_str(&for_codex(HARDWARE_NOTE));
    }
    if role == "main" && inst.can_manage {
        s.push('\n');
        s.push_str(&for_codex(manager_note()));
    }
    let extra = inst.codex_prompt.trim();
    if !extra.is_empty() {
        s.push('\n');
        s.push_str(extra);
        s.push('\n');
    }
    s
}

/// 说明文本的 SHA-256（十六进制）。
pub fn digest(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}
