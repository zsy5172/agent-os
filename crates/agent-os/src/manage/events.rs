//! 写给管理 Agent 的系统事件（17）。事件只写给当前的管理实例，不写给事件涉及的实例
//! 本身，格式为一行 `[...]`（系统事件类型 `notice`）。

use serde_json::json;

use crate::store::{Instance, Store};

/// 事件里的实例写法：`<名称> <ID>`。
pub fn label(i: &Instance) -> String {
    format!("{} {}", i.name, i.id)
}

impl Store {
    /// 给当前管理实例写一条系统事件。`about` 是事件涉及的实例，它本身就是管理实例时不写。
    /// 写入失败只记日志，不影响触发它的操作。
    pub fn manager_notice(&self, about: Option<&str>, text: &str, wake: bool) {
        let mgr = match self.manager_instance() {
            Ok(Some(m)) => m,
            Ok(None) => return,
            Err(e) => {
                tracing::warn!("查找管理实例失败：{e}");
                return;
            }
        };
        if about == Some(mgr.as_str()) {
            return;
        }
        self.notice_to(&mgr, about, text, wake);
    }

    /// 给指定实例写一条 `notice` 系统事件。
    pub fn notice_to(&self, instance: &str, about: Option<&str>, text: &str, wake: bool) {
        let payload = json!({"kind": "notice", "text": text, "about": about});
        if let Err(e) = self.record_system(instance, payload, true, wake) {
            tracing::warn!("写入系统事件失败：{e}");
        }
    }

    /// 网页管理员的操作：随下一批事件交付，不唤醒。
    pub fn notice_admin_op(&self, verb: &str, inst: &Instance) {
        self.manager_notice(
            Some(&inst.id),
            &format!("admin {verb} instance {}", label(inst)),
            false,
        );
    }
}
