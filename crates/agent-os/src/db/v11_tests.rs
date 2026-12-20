//! 第 11 版：旧 IM 来信迁移为入口级凭据，不更改历史来信。
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::{PgSettings, Target, migrate_all, open_at, params};

#[test]
fn v11_backfills_first_im_admission_without_changing_history() {
    let dir = tempfile::tempdir().unwrap();
    let mut targets = vec![Target::Sqlite(dir.path().join("v11.db"))];
    if let Ok(url) = std::env::var("AGENT_OS_TEST_PG_URL")
        && !url.is_empty()
    {
        let _ = rustls::crypto::CryptoProvider::install_default((*crate::tls::provider()).clone());
        let schema = format!(
            "v11_im_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        );
        let ca = std::env::var_os("AGENT_OS_TEST_PG_CA_FILE").map(std::path::PathBuf::from);
        let settings =
            PgSettings::new(&url, &schema, None, ca.as_deref(), Duration::from_secs(10)).unwrap();
        targets.push(Target::Postgres(Box::new(settings)));
    }
    for target in targets {
        let conn = open_at(&target, 10).unwrap();
        conn.execute(
            "INSERT INTO im_entries (name, adapter, public_id, max_attachment_bytes, enabled, updated_at, updated_by)
             VALUES ('work', 'wecom-bot', 'synthetic-bot', 100, 1, '', '')",
            (),
        ).unwrap();
        for (id, ws) in [("inst-a", "ws-a"), ("inst-b", "ws-b")] {
            conn.execute(
                "INSERT INTO instances (id, state, workspace_id, prompt, config_rev, name, backend,
                   model_connection, model, auto_memory, runtime_applied, runtime_pending, created_at, updated_at)
                 VALUES (?1, 'stopped', ?2, '', 1, ?1, 'native', 'demo', 'demo-model', 0, '{}', '{}', '', '')",
                params![id, ws],
            ).unwrap();
            conn.execute(
                "INSERT INTO events (instance_id, source, external_id, body, at)
                 VALUES (?1, 'work', 'old-id', '旧来信', '')",
                [id],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO events (instance_id, source, external_id, body, at)
             VALUES ('inst-a', 'console', 'old-id', '控制台来信', '')",
            (),
        )
        .unwrap();

        migrate_all(&conn).unwrap();
        let receipts = conn
            .prepare(
                "SELECT r.entry, r.adapter, r.public_id, r.platform_msg_id, e.instance_id
             FROM im_inbound_receipts r JOIN events e ON e.seq=r.event_seq",
            )
            .unwrap()
            .query_map((), |r| {
                (0..5)
                    .map(|i| r.get::<String>(i))
                    .collect::<super::Result<Vec<_>>>()
            })
            .unwrap()
            .collect::<super::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            receipts,
            vec![vec![
                "work",
                "wecom-bot",
                "synthetic-bot",
                "old-id",
                "inst-a"
            ]]
        );
        let events: i64 = conn
            .query_row("SELECT COUNT(*) FROM events", (), |r| r.get(0))
            .unwrap();
        assert_eq!(events, 3);
    }
}
