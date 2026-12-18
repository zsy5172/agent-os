//! 第 6 版迁移（18）：新增 `nodes` 表，保留的本机节点 `local`，存量与归档实例的
//! `node_id` 回填为 `local`，原有数据不变。设置 `AGENT_OS_TEST_PG_URL` 时也检查 PostgreSQL。
//! 只用合成数据。

use std::time::Duration;

use super::{Conn, PgSettings, Target, migrate_all, open_at, params};

fn targets(dir: &std::path::Path) -> Vec<Target> {
    let mut v = vec![Target::Sqlite(dir.join("v6.db"))];
    if let Ok(url) = std::env::var("AGENT_OS_TEST_PG_URL")
        && !url.is_empty()
    {
        let _ = rustls::crypto::CryptoProvider::install_default((*crate::tls::provider()).clone());
        let schema = format!(
            "v6_{}_{}",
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

#[test]
fn v6_backfills_local_node() {
    let dir = tempfile::tempdir().unwrap();
    for t in targets(dir.path()) {
        let c = open_at(&t, 5).unwrap();
        instance(&c, "inst-a");
        instance(&c, "inst-b");
        c.execute(
            "UPDATE instances SET archived=1, archived_at='2026-01-02T00:00:00Z', epoch=7
             WHERE id='inst-b'",
            (),
        )
        .unwrap();
        c.execute(
            "INSERT INTO events (instance_id, source, external_id, body, at)
             VALUES ('inst-a', 'console', 'c-1', '正文', '2026-01-01T00:00:00Z')",
            (),
        )
        .unwrap();
        migrate_all(&c).unwrap();

        let nodes: Vec<(String, String, String)> = c
            .prepare("SELECT id, kind, status FROM nodes ORDER BY id")
            .unwrap()
            .query_map((), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<super::Result<_>>()
            .unwrap();
        assert_eq!(
            nodes,
            vec![("local".into(), "local".into(), "active".into())]
        );
        let rows: Vec<(String, String, String, i64)> = c
            .prepare("SELECT id, node_id, workspace_id, epoch FROM instances ORDER BY id")
            .unwrap()
            .query_map((), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<super::Result<_>>()
            .unwrap();
        assert_eq!(
            rows[0],
            ("inst-a".into(), "local".into(), "ws-inst-a".into(), 0)
        );
        assert_eq!(
            rows[1],
            ("inst-b".into(), "local".into(), "ws-inst-b".into(), 7)
        );
        let n: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM events WHERE instance_id='inst-a'",
                (),
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1);

        // 外键：实例只能属于已有节点。
        let e = c
            .execute("UPDATE instances SET node_id='nope' WHERE id='inst-a'", ())
            .unwrap_err();
        assert!(e.to_string().to_lowercase().contains("foreign"), "{e}");
    }
}
