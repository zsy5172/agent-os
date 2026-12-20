//! 启动与恢复相关的 Runtime 存储。

use super::*;

impl Store {
    pub fn set_boot_id(&self, id: &str, boot_id: Option<&str>) -> Result<()> {
        self.conn().execute(
            "UPDATE instances SET boot_id=?2 WHERE id=?1",
            params![id, boot_id],
        )?;
        Ok(())
    }

    pub fn boot_id(&self, id: &str) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row("SELECT boot_id FROM instances WHERE id=?1", [id], |r| {
                r.get(0)
            })?)
    }

    /// 记录一次 init 退出，返回窗口内（`window_secs` 秒）的次数。
    pub fn record_crash(&self, id: &str, window_secs: i64) -> Result<usize> {
        let conn = self.conn();
        let raw: String =
            conn.query_row("SELECT crashes FROM instances WHERE id=?1", [id], |r| {
                r.get(0)
            })?;
        let mut v: Vec<String> = serde_json::from_str(&raw).unwrap_or_default();
        let cutoff = chrono::Utc::now() - chrono::Duration::seconds(window_secs);
        v.retain(|t| crate::util::parse_time(t).is_some_and(|t| t > cutoff));
        v.push(now());
        conn.execute(
            "UPDATE instances SET crashes=?2 WHERE id=?1",
            params![id, serde_json::to_string(&v)?],
        )?;
        Ok(v.len())
    }
}
