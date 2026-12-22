//! 两种数据库后端的一致性。设置 `AGENT_OS_TEST_PG_URL` 时才连接 PostgreSQL，
//! 否则只检查 SQLite 部分。
mod common;

use agent_os::db::{self, Backend, OptionalExtension, PgSettings, Target, params};
use std::time::Duration;

fn pg_target(schema: &str) -> Option<Target> {
    let url = common::pg_url()?;
    let ca = common::pg_ca_file();
    let s = PgSettings::new(&url, schema, None, ca.as_deref(), Duration::from_secs(10)).unwrap();
    Some(Target::Postgres(Box::new(s)))
}

#[test]
fn schemas_match_across_backends() {
    let dir = tempfile::tempdir().unwrap();
    let lite = db::open(&Target::Sqlite(dir.path().join("a.db"))).unwrap();
    let lite_cols = db::columns(&lite).unwrap();
    assert!(
        lite_cols
            .iter()
            .any(|(t, c)| t == "timeline" && c == "wake")
    );
    let Some(t) = pg_target(&common::fresh_schema()) else {
        return;
    };
    let pg = db::open(&t).unwrap();
    assert_eq!(pg.backend(), Backend::Postgres);
    assert_eq!(db::columns(&pg).unwrap(), lite_cols);
    // 再次打开不会重复迁移。
    drop(pg);
    db::open(&t).unwrap();
}

fn round_trip(c: &mut db::Conn) {
    c.execute_batch(match c.backend() {
        Backend::Sqlite => {
            "CREATE TABLE rt (id INTEGER PRIMARY KEY, n INTEGER, f REAL, t TEXT, b BLOB, flag INTEGER)"
        }
        Backend::Postgres => {
            "CREATE TABLE rt (id BIGINT PRIMARY KEY, n BIGINT, f DOUBLE PRECISION, t TEXT, b BYTEA,
               flag BIGINT)"
        }
    })
    .unwrap();
    c.execute(
        "INSERT INTO rt (id, n, f, t, b, flag) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            1i64,
            i64::MAX,
            1.5f64,
            "中文 'quoted' ?1",
            vec![0u8, 255, 7],
            true
        ],
    )
    .unwrap();
    c.execute(
        "INSERT INTO rt (id, n, f, t, b, flag) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            2i64,
            None::<i64>,
            None::<f64>,
            None::<String>,
            None::<Vec<u8>>,
            false
        ],
    )
    .unwrap();
    let r: (i64, f64, String, Vec<u8>, bool) = c
        .query_row(
            "SELECT n, f, t, b, flag FROM rt WHERE id=?1",
            params![1i64],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .unwrap();
    assert_eq!(
        r,
        (
            i64::MAX,
            1.5,
            "中文 'quoted' ?1".into(),
            vec![0, 255, 7],
            true
        )
    );
    let r: (Option<i64>, Option<String>, bool) = c
        .query_row(
            "SELECT n, t, flag FROM rt WHERE id=?1",
            params![2i64],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(r, (None, None, false));
    let missing: Option<i64> = c
        .query_row("SELECT n FROM rt WHERE id=?1", params![9i64], |r| r.get(0))
        .optional()
        .unwrap();
    assert_eq!(missing, None);

    // 事务中有语句失败时，提交报错，之前的写入不保留。
    let pg = c.backend() == Backend::Postgres;
    let tx = c.transaction().unwrap();
    tx.execute("UPDATE rt SET n=5 WHERE id=1", ()).unwrap();
    let dup = tx.execute(
        "INSERT INTO rt (id, n) VALUES (?1, ?2)",
        params![1i64, 1i64],
    );
    assert!(dup.unwrap_err().is_unique_violation());
    if pg {
        assert!(tx.commit().is_err());
        let n: i64 = c
            .query_row("SELECT n FROM rt WHERE id=1", (), |r| r.get(0))
            .unwrap();
        assert_eq!(n, i64::MAX);
    } else {
        // SQLite 只撤销失败的那条语句，与改动前相同。
        tx.commit().unwrap();
    }
    // 丢弃未提交的事务即回滚。
    {
        let tx = c.transaction().unwrap();
        tx.execute("DELETE FROM rt", ()).unwrap();
    }
    let n: i64 = c
        .query_row("SELECT COUNT(*) FROM rt", (), |r| r.get(0))
        .unwrap();
    assert_eq!(n, 2);
}

#[test]
fn values_round_trip_on_both_backends() {
    let dir = tempfile::tempdir().unwrap();
    let mut lite = db::open(&Target::Sqlite(dir.path().join("a.db"))).unwrap();
    round_trip(&mut lite);
    if let Some(t) = pg_target(&common::fresh_schema()) {
        let mut pg = db::open(&t).unwrap();
        round_trip(&mut pg);
    }
}

#[test]
fn one_service_per_schema() {
    let schema = common::fresh_schema();
    let Some(t) = pg_target(&schema) else {
        return;
    };
    let first = db::lock(&t).unwrap();
    assert!(first.is_some());
    let err = db::lock(&t).err().expect("second lock must fail");
    assert!(err.to_string().contains(&schema), "{err}");
    // 另一个 schema 不受影响。
    let other = pg_target(&common::fresh_schema()).unwrap();
    assert!(db::lock(&other).unwrap().is_some());
    drop(first);
    // 释放后可以再次取得。锁在连接线程里释放，稍等片刻。
    for _ in 0..50 {
        if db::lock(&t).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("lock not released");
}

/// 服务打开存储后，咨询锁由业务连接持有：锁和读写在同一个会话里。
#[test]
fn business_connection_takes_over_the_lock() {
    let schema = common::fresh_schema();
    let Some(t) = pg_target(&schema) else {
        return;
    };
    let guard = db::lock(&t).unwrap();
    let conn = db::open(&t).unwrap();
    // 锁连接已释放，但业务连接持有锁：第二个服务仍然取不到。
    std::thread::sleep(Duration::from_millis(200));
    assert!(db::lock(&t).is_err());
    conn.execute("CREATE TABLE IF NOT EXISTS t_lock (x BIGINT)", ())
        .unwrap();
    drop(guard);
    assert!(db::lock(&t).is_err(), "业务连接还在，锁不能释放");
    drop(conn);
    for _ in 0..50 {
        if db::lock(&t).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("lock not released after the business connection closed");
}

#[test]
fn tls_verifies_server_certificate() {
    // 只在服务器使用自签名 CA 时有意义：不给 ca_file 就只信任公共根证书，连接必须失败。
    let (Some(url), Some(_)) = (common::pg_url(), common::pg_ca_file()) else {
        return;
    };
    if url.contains("sslmode=disable") {
        return;
    }
    let s = PgSettings::new(&url, "public", None, None, Duration::from_secs(10)).unwrap();
    let err = db::open(&Target::Postgres(Box::new(s)))
        .err()
        .expect("must not connect");
    assert!(format!("{err:#}").contains("无法连接"), "{err:#}");
}

// ---- 超时与断线探测（storage.md） ----

fn backend_pid(c: &db::Conn) -> i32 {
    c.query_row("SELECT pg_backend_pid()", (), |r| r.get::<i64>(0))
        .unwrap() as i32
}

/// 服务器端语句超时：慢语句被取消，连接保留，不重连。
#[test]
fn statement_timeout_cancels_slow_query_on_live_connection() {
    let schema = common::fresh_schema();
    let Some(Target::Postgres(s)) = pg_target(&schema) else {
        return;
    };
    let t = Target::Postgres(Box::new(s.with_statement_timeout(Duration::from_secs(1))));
    let conn = db::open(&t).unwrap();
    let st: String = conn
        .query_row("SELECT current_setting('statement_timeout')", (), |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(st, "1s");
    let pid = backend_pid(&conn);
    let t0 = std::time::Instant::now();
    let err = conn
        .execute_batch("SELECT pg_sleep(3)")
        .expect_err("超过语句超时必须报错");
    assert!(
        t0.elapsed() < Duration::from_millis(2900),
        "{:?}",
        t0.elapsed()
    );
    assert!(format!("{err}").contains("statement timeout"), "{err}");
    assert_eq!(
        backend_pid(&conn),
        pid,
        "服务器取消语句后应继续用同一条连接"
    );
}

/// 测试用的 TCP 中转：`freeze` 之后，已有的连接不再转发任何数据，也不转发关闭，
/// 像静默断开的链路；之后的新连接照常转发。
struct Proxy {
    port: u16,
    next: std::sync::Arc<std::sync::atomic::AtomicU64>,
    frozen_below: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl Proxy {
    fn start(upstream: String) -> Proxy {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let next = Arc::new(AtomicU64::new(0));
        let frozen_below = Arc::new(AtomicU64::new(0));
        let (n, f) = (next.clone(), frozen_below.clone());
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(c) = c else { continue };
                let id = n.fetch_add(1, Ordering::SeqCst);
                let Ok(u) = std::net::TcpStream::connect(&upstream) else {
                    continue;
                };
                for (mut from, mut to) in [(c.try_clone().unwrap(), u.try_clone().unwrap()), (u, c)]
                {
                    let f = f.clone();
                    std::thread::spawn(move || {
                        use std::io::{Read, Write};
                        let mut buf = [0u8; 16384];
                        loop {
                            let n = from.read(&mut buf).unwrap_or(0);
                            if id < f.load(Ordering::SeqCst) {
                                // 冻结：留着两端的套接字，什么都不转发。
                                loop {
                                    std::thread::sleep(Duration::from_secs(3600));
                                }
                            }
                            if n == 0 || to.write_all(&buf[..n]).is_err() {
                                let _ = to.shutdown(std::net::Shutdown::Both);
                                return;
                            }
                        }
                    });
                }
            }
        });
        Proxy {
            port,
            next,
            frozen_below,
        }
    }

    fn freeze(&self) {
        use std::sync::atomic::Ordering;
        self.frozen_below
            .store(self.next.load(Ordering::SeqCst), Ordering::SeqCst);
    }
}

/// 链路静默断开：客户端等待期限到后丢弃连接；重连时锁仍被自己的旧会话占着，
/// 结束旧会话后重新取得锁。事务中断开时语句和提交都报错，写入不保留。
#[test]
fn silent_link_is_dropped_and_lock_taken_back() {
    let Some(url) = common::pg_url() else {
        return;
    };
    if !url.contains("sslmode=disable") {
        // 中转改了主机名，证书校验会失败。
        return;
    }
    let (head, rest) = url.split_once('@').unwrap();
    let (authority, tail) = rest.split_once('/').unwrap();
    let proxy = Proxy::start(authority.to_string());
    let via = format!("{head}@127.0.0.1:{}/{tail}", proxy.port);
    let schema = common::fresh_schema();
    let s = PgSettings::new(&via, &schema, None, None, Duration::from_secs(5))
        .unwrap()
        .with_statement_timeout(Duration::from_secs(1));
    let t = Target::Postgres(Box::new(s));
    let guard = db::lock(&t).unwrap();
    let mut conn = db::open(&t).unwrap();
    drop(guard);
    conn.execute_batch("CREATE TABLE t_silent (x BIGINT)")
        .unwrap();
    let old = backend_pid(&conn);

    proxy.freeze();
    let t0 = std::time::Instant::now();
    let err = conn
        .execute("INSERT INTO t_silent (x) VALUES (1)", ())
        .expect_err("链路冻结后语句必须报错");
    let waited = t0.elapsed();
    assert!(format!("{err}").contains("连接已丢弃"), "{err}");
    assert!(
        waited >= Duration::from_secs(5) && waited < Duration::from_secs(15),
        "{waited:?}"
    );

    // 重连：旧会话还活着并持有咨询锁（中转留着它的套接字），被结束后重新加锁。
    let new = backend_pid(&conn);
    assert_ne!(new, old);
    assert!(db::lock(&t).is_err(), "重连后锁应在本服务的新连接上");
    let alive: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pg_stat_activity WHERE pid = ?1",
            params![old as i64],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(alive, 0, "旧会话应已结束");

    // 事务中断开。
    {
        let tx = conn.transaction().unwrap();
        tx.execute("INSERT INTO t_silent (x) VALUES (2)", ())
            .unwrap();
        proxy.freeze();
        assert!(
            tx.execute("INSERT INTO t_silent (x) VALUES (3)", ())
                .is_err()
        );
        assert!(
            tx.execute("INSERT INTO t_silent (x) VALUES (4)", ())
                .is_err()
        );
        assert!(tx.commit().is_err());
    }
    let n: i64 = conn
        .query_row("SELECT COUNT(*) FROM t_silent", (), |r| r.get(0))
        .unwrap();
    assert_eq!(n, 0, "断开的事务不能留下写入");
    assert!(db::lock(&t).is_err());
}
