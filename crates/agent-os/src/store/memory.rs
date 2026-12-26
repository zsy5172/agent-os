//! 记忆快照的宿主存储读写；事务边界由 Store 保持。

use super::*;

impl Store {
    pub fn save_memory_snapshot(&self, instance: &str, digest: &str, content: &str) -> Result<()> {
        self.conn().execute(
            "INSERT INTO memory_snapshots (instance_id, digest, content, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![instance, digest, content, now()],
        )?;
        Ok(())
    }

    /// 当前上下文窗口装入的快照。窗口还没有装入时为空。
    pub fn window_memory_snapshot(
        &self,
        instance: &str,
    ) -> Result<Option<(String, String, String)>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT s.digest, s.content, s.created_at FROM instances i
                 JOIN memory_snapshots s ON s.id = i.window_snapshot WHERE i.id=?1",
                [instance],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?)
    }
}
