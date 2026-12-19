//! 第 9 版迁移（20）：已有实例的安装把本机网段记为旧的默认网段，新安装不记。
//! 设置 `AGENT_OS_TEST_PG_URL` 时也检查 PostgreSQL。只用合成数据。

use std::time::Duration;

use super::{Conn, PgSettings, Target, migrate_all, open_at, params};

fn targets(dir: &std::path::Path, name: &str) -> Vec<Target> {
    let mut v = vec![Target::Sqlite(dir.join(format!("{name}.db")))];
    if let Ok(url) = std::env::var("AGENT_OS_TEST_PG_URL")
        && !url.is_empty()
    {
        let _ = rustls::crypto::CryptoProvider::install_default((*crate::tls::provider()).clone());
        let schema = format!(
            "v9_{name}_{}_{}",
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

fn local_subnet(c: &Conn) -> Option<String> {
    c.query_row("SELECT subnet FROM nodes WHERE id='local'", (), |r| {
        r.get(0)
    })
    .unwrap()
}

#[test]
fn v9_keeps_the_old_default_subnet_on_upgrade() {
    let dir = tempfile::tempdir().unwrap();
    for t in targets(dir.path(), "upgrade") {
        let c = open_at(&t, 8).unwrap();
        c.execute(
            "INSERT INTO instances (id, state, workspace_id, prompt, config_rev, name, backend,
               model_connection, model, auto_memory, runtime_applied, runtime_pending, created_at,
               updated_at)
             VALUES (?1, 'stopped', ?2, '', 1, ?1, 'native', 'demo', 'demo-model', 0, '{}', '{}',
               '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            params!["inst-a", "ws-a"],
        )
        .unwrap();
        migrate_all(&c).unwrap();
        assert_eq!(
            local_subnet(&c).as_deref(),
            Some(crate::config::LEGACY_SUBNET)
        );
    }
    for t in targets(dir.path(), "fresh") {
        let c = open_at(&t, 8).unwrap();
        migrate_all(&c).unwrap();
        assert_eq!(local_subnet(&c), None);
    }
}
