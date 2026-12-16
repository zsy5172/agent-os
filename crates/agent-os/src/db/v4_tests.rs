//! 第 4 版迁移（17）：旧数据迁移后保留，`events`、`outbox`、`operations` 的新唯一约束
//! 和“最多一个管理实例”在两种后端上一致。设置 `AGENT_OS_TEST_PG_URL` 时也检查 PostgreSQL。
//! 只用合成数据。

use std::time::Duration;

use super::{Conn, PgSettings, Target, migrate_all, open_at, params};

fn targets(dir: &std::path::Path) -> Vec<Target> {
    let mut v = vec![Target::Sqlite(dir.join("v4.db"))];
    if let Ok(url) = std::env::var("AGENT_OS_TEST_PG_URL")
        && !url.is_empty()
    {
        let _ = rustls::crypto::CryptoProvider::install_default((*crate::tls::provider()).clone());
        let schema = format!(
            "v4_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        );
        let ca = std::env::var_os("AGENT_OS_TEST_PG_CA_FILE").map(std::path::PathBuf::from);
        let s =
            PgSettings::new(&url, &schema, None, ca.as_deref(), Duration::from_secs(10)).unwrap();
        v.push(Target::Postgres(Box::new(s)));
    }
    v
}

fn instance(c: &Conn, id: &str) {
    c.execute(
        "INSERT INTO instances (id, state, workspace_id, prompt, config_rev, name, backend,
           model_connection, model, auto_memory, runtime_applied, runtime_pending, created_at,
           updated_at)
         VALUES (?1, 'stopped', ?2, '', 1, ?1, 'native', 'demo', 'demo-model', 0, '{}', '{}',
           '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        params![id, format!("ws-{id}")],
    )
    .unwrap();
}

fn event(c: &Conn, inst: &str, source: &str, ext: &str) -> super::Result<i64> {
    c.query_row(
        "INSERT INTO events (instance_id, source, external_id, body, at)
         VALUES (?1, ?2, ?3, '正文', '2026-01-01T00:00:00Z') RETURNING seq",
        params![inst, source, ext],
        |r| r.get(0),
    )
}

fn operation(
    c: &Conn,
    id: &str,
    inst: Option<&str>,
    actor: &str,
    key: &str,
) -> super::Result<usize> {
    c.execute(
        "INSERT INTO operations (id, instance_id, actor, kind, idempotency_key, params, phase,
           started_at) VALUES (?1, ?2, ?3, 'create', ?4, '{}', 'succeeded', '2026-01-01T00:00:00Z')",
        params![id, inst, actor, key],
    )
}

fn outbox(c: &Conn, inst: &str, key: Option<&str>) -> super::Result<usize> {
    c.execute(
        "INSERT INTO outbox (instance_id, kind, reply_to, route, body, status, at, idem_key)
         VALUES (?1, 'send', NULL, 'agent:x', '正文', 'delivered', '2026-01-01T00:00:00Z', ?2)",
        params![inst, key],
    )
}

#[test]
fn v4_migrates_old_rows_and_enforces_constraints() {
    let dir = tempfile::tempdir().unwrap();
    for t in targets(dir.path()) {
        let c = open_at(&t, 3).unwrap();
        instance(&c, "inst-a");
        instance(&c, "inst-b");
        let seq = event(&c, "inst-a", "console", "c-1").unwrap();
        c.execute(
            "INSERT INTO outbox (instance_id, kind, reply_to, route, body, status, at)
             VALUES ('inst-a', 'reply', ?1, 'console', '旧回复', 'delivered', '2026-01-01T00:00:00Z')",
            params![seq],
        )
        .unwrap();
        c.execute(
            "INSERT INTO operations (id, instance_id, kind, idempotency_key, params, phase,
               started_at) VALUES ('op-old', 'inst-a', 'start', 'k', '{}', 'succeeded',
               '2026-01-01T00:00:00Z')",
            (),
        )
        .unwrap();
        migrate_all(&c).unwrap();

        // 旧数据保留，旧操作的操作者记为 legacy:<实例 ID>。
        let actor: String = c
            .query_row("SELECT actor FROM operations WHERE id='op-old'", (), |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(actor, "legacy:inst-a");
        let (body, key): (String, Option<String>) = c
            .query_row(
                "SELECT body, idem_key FROM outbox WHERE reply_to=?1",
                params![seq],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((body.as_str(), key), ("旧回复", None));

        // operations：唯一约束为 (actor, idempotency_key)，instance_id 可为空。
        operation(&c, "op-1", None, "admin", "k").unwrap();
        let e = operation(&c, "op-2", Some("inst-b"), "admin", "k").unwrap_err();
        assert!(e.is_unique_violation(), "{e}");
        operation(&c, "op-3", Some("inst-a"), "agent:inst-b", "k").unwrap();

        // events：来源 agent 的 external_id 全局唯一，其他来源仍按接收实例去重。
        event(&c, "inst-a", "agent", "inst-b:k").unwrap();
        let e = event(&c, "inst-b", "agent", "inst-b:k").unwrap_err();
        assert!(e.is_unique_violation(), "{e}");
        event(&c, "inst-b", "console", "c-1").unwrap();
        assert!(
            event(&c, "inst-a", "console", "c-1")
                .unwrap_err()
                .is_unique_violation()
        );

        // outbox：同一发送实例的同一个键只入库一次，没有键的不受限。
        outbox(&c, "inst-a", Some("k")).unwrap();
        assert!(
            outbox(&c, "inst-a", Some("k"))
                .unwrap_err()
                .is_unique_violation()
        );
        outbox(&c, "inst-b", Some("k")).unwrap();
        outbox(&c, "inst-a", None).unwrap();
        outbox(&c, "inst-a", None).unwrap();

        // 任何时刻最多一个管理实例。
        c.execute("UPDATE instances SET can_manage=1 WHERE id='inst-a'", ())
            .unwrap();
        let e = c
            .execute("UPDATE instances SET can_manage=1 WHERE id='inst-b'", ())
            .unwrap_err();
        assert!(e.is_unique_violation(), "{e}");
    }
}
