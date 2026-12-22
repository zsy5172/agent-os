//! 节点心跳的 `last_seen_at` 由单独的线程合并写库，会话循环不等数据库。见
//! docs/implementation/storage.md 的“超时与断线探测”和 nodes.md 的日常会话。

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, Weak};

use crate::db::params;
use crate::store::Store;

#[derive(Default)]
struct State {
    /// 节点 ID → 最近一次心跳的时间（RFC 3339，毫秒，UTC，可按字符串比较）。
    pending: HashMap<String, String>,
    closed: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

/// 丢弃时写完已记下的时间后结束线程。
pub(crate) struct SeenWriter {
    shared: Arc<Shared>,
}

impl SeenWriter {
    pub(crate) fn start(store: Weak<Store>) -> Self {
        let shared = Arc::new(Shared::default());
        let s = shared.clone();
        let spawned = std::thread::Builder::new()
            .name("agent-os-node-seen".into())
            .spawn(move || run(&s, &store));
        if let Err(e) = spawned {
            tracing::error!("无法创建节点心跳写入线程：{e}");
        }
        Self { shared }
    }

    /// 记下节点的心跳时间，立即返回。同一节点只保留最新的时间。
    pub(crate) fn record(&self, node: &str, at: String) {
        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        match st.pending.get_mut(node) {
            Some(t) if *t >= at => {}
            Some(t) => *t = at,
            None => {
                st.pending.insert(node.to_string(), at);
            }
        }
        self.shared.wake.notify_one();
    }
}

impl Drop for SeenWriter {
    fn drop(&mut self) {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .closed = true;
        self.shared.wake.notify_one();
    }
}

fn run(shared: &Shared, store: &Weak<Store>) {
    loop {
        let batch = {
            let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            while st.pending.is_empty() && !st.closed {
                st = shared.wake.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            if st.pending.is_empty() {
                return;
            }
            std::mem::take(&mut st.pending)
        };
        let Some(store) = store.upgrade() else {
            return;
        };
        for (node, at) in batch {
            // 只把时间往后推：同步写入的上报可能已经写了更新的时间。
            let res = store.conn().execute(
                "UPDATE nodes SET last_seen_at = ?2
                 WHERE id = ?1 AND (last_seen_at IS NULL OR last_seen_at < ?2)",
                params![node, at],
            );
            if let Err(e) = res {
                tracing::warn!("更新节点 {node} 的心跳时间失败：{e}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn last_seen(store: &Store, id: &str) -> Option<String> {
        store
            .conn()
            .query_row(
                "SELECT last_seen_at FROM nodes WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap()
    }

    fn wait_for(store: &Store, id: &str, want: &str) {
        let until = Instant::now() + Duration::from_secs(10);
        while Instant::now() < until {
            if last_seen(store, id).as_deref() == Some(want) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("last_seen_at 没有更新为 {want}：{:?}", last_seen(store, id));
    }

    /// 数据库连接锁被占住时，记录心跳立即返回；锁释放后写入，且不把时间往回改。
    #[test]
    fn heartbeat_does_not_wait_for_database() {
        let fx = crate::testutil::fixture();
        let store = fx.store.clone();
        // 每个库都有本机节点 `local`，初始没有心跳时间。
        let node = "local".to_string();
        assert_eq!(last_seen(&store, &node), None);
        let w = SeenWriter::start(Arc::downgrade(&store));

        let held = store.conn();
        let t0 = Instant::now();
        w.record(&node, "2026-12-22T00:00:01.000Z".into());
        w.record(&node, "2026-12-22T00:00:03.000Z".into());
        w.record(&node, "2026-12-22T00:00:02.000Z".into());
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "记录心跳等了数据库"
        );
        drop(held);
        wait_for(&store, &node, "2026-12-22T00:00:03.000Z");

        // 上报同步写了更新的时间后，迟到的心跳不能把它改回去。
        store
            .conn()
            .execute(
                "UPDATE nodes SET last_seen_at = ?2 WHERE id = ?1",
                params![node, "2026-12-22T00:00:09.000Z"],
            )
            .unwrap();
        w.record(&node, "2026-12-22T00:00:05.000Z".into());
        drop(w);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            last_seen(&store, &node).as_deref(),
            Some("2026-12-22T00:00:09.000Z")
        );
    }
}
