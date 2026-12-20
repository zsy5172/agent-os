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

    pub fn latest_memory_snapshot(
        &self,
        instance: &str,
    ) -> Result<Option<(String, String, String)>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT digest, content, created_at FROM memory_snapshots WHERE instance_id=?1
                 ORDER BY id DESC LIMIT 1",
                [instance],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?)
    }
}
