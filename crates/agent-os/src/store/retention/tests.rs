use super::*;
use crate::testutil::{Fixture, fixture};

const MIB: usize = 1 << 20;

fn cfg(output_days: u32, bytes: usize, history_days: u32) -> RetentionConfig {
    RetentionConfig {
        job_output_days: output_days,
        job_output_bytes: bytes,
        history_days,
    }
}

/// 把实例现有的全部时间往前推，像是 `days` 天前写的；会话记录比它们的正文晚一秒。
fn age(fx: &Fixture, days: i64) {
    let at = chrono::Utc::now() - chrono::Duration::days(days);
    let (row, at) = (fmt_time(at + chrono::Duration::seconds(1)), fmt_time(at));
    let conn = fx.store.conn();
    for (table, col) in [
        ("scripts", "at"),
        ("events", "at"),
        ("outbox", "at"),
        ("jobs", "started_at"),
        ("memory_snapshots", "created_at"),
        ("backend_requests", "updated_at"),
    ] {
        conn.execute(
            &format!("UPDATE {table} SET {col}=?2 WHERE instance_id=?1 AND {col}>?2"),
            params![fx.id, at],
        )
        .unwrap();
    }
    conn.execute(
        "UPDATE jobs SET ended_at=?2 WHERE instance_id=?1 AND ended_at>?2",
        params![fx.id, at],
    )
    .unwrap();
    conn.execute(
        "UPDATE timeline SET at=?2 WHERE instance_id=?1 AND at>?2",
        params![fx.id, row],
    )
    .unwrap();
}

fn window(fx: &Fixture) {
    let at = fx.store.latest_seq(&fx.id).unwrap();
    fx.store
        .start_window(&fx.id, at, None, Some("摘要"))
        .unwrap();
}

/// 已结束的后台作业，`blocks` 块、每块 `len` 字节，块号从 1 起。
fn job(fx: &Fixture, id: &str, blocks: i64, len: usize, done: bool) {
    fx.store.start_job(&fx.id, id, "make").unwrap();
    for b in 1..=blocks {
        fx.store
            .append_job_output(&fx.id, id, b, "stdout", &vec![b'x'; len])
            .unwrap();
    }
    if done {
        fx.store.finish_job(&fx.id, id, Some(0), None).unwrap();
    }
}

fn output(fx: &Fixture, id: &str) -> (Vec<i64>, Vec<(i64, i64)>) {
    let (blocks, gaps) = fx.store.job_output(&fx.id, id, 0, 10_000).unwrap();
    (blocks.iter().map(|b| b.block).collect(), gaps)
}

fn purge(fx: &Fixture, c: &RetentionConfig) -> Purged {
    fx.store.purge(c, chrono::Utc::now()).unwrap()
}

/// 到期只看已结束、已不在当前窗口里的作业；作业本身的记录还在。
#[test]
fn old_output_goes_once_its_window_is_over() {
    let fx = fixture();
    job(&fx, "j1", 3, 10, true);
    job(&fx, "j2", 3, 10, false);
    age(&fx, 40);
    job(&fx, "j3", 3, 10, true);
    let c = cfg(30, 256 * MIB, 0);
    // 还没有压缩过：全部在窗口里。
    assert_eq!(purge(&fx, &c), Purged::default());
    window(&fx);
    assert_eq!(purge(&fx, &c).bytes, 30);
    assert_eq!(output(&fx, "j1"), (vec![], vec![(1, 3)]));
    assert_eq!(output(&fx, "j2"), (vec![1, 2, 3], vec![]), "仍在运行");
    assert_eq!(output(&fx, "j3"), (vec![1, 2, 3], vec![]), "没有到期");
    let j = fx.store.get_job(&fx.id, "j1").unwrap();
    assert_eq!((j.state.as_str(), j.exit_code), ("done", Some(0)));

    // 0 表示不按时间清理。
    age(&fx, 400);
    assert_eq!(purge(&fx, &cfg(0, 256 * MIB, 0)), Purged::default());

    // 窗口之后还提到的作业不清理。
    fx.store.start_window(&fx.id, 0, None, None).unwrap();
    let before = fx.count("SELECT MAX(seq) FROM timeline WHERE instance_id=?1 AND type='job'") - 1;
    fx.store.start_window(&fx.id, before, None, None).unwrap();
    assert_eq!(purge(&fx, &c), Purged::default());
}

/// 重发的块再写进来，下一轮照样清理，缺失区间合并成一段。
#[test]
fn resent_blocks_and_gaps_merge() {
    let fx = fixture();
    job(&fx, "j1", 2, 10, true);
    fx.store.add_job_output_gap(&fx.id, "j1", 3, 4).unwrap();
    fx.store
        .append_job_output(&fx.id, "j1", 5, "stderr", b"end")
        .unwrap();
    window(&fx);
    age(&fx, 31);
    let c = cfg(30, 256 * MIB, 0);
    assert_eq!(purge(&fx, &c).bytes, 23);
    assert_eq!(output(&fx, "j1"), (vec![], vec![(1, 5)]));
    fx.store
        .append_job_output(&fx.id, "j1", 2, "stdout", b"again")
        .unwrap();
    assert_eq!(purge(&fx, &c).bytes, 5);
    assert_eq!(output(&fx, "j1"), (vec![], vec![(1, 5)]));
}

/// 超过上限：先整个删除最早结束的，再删除其余作业靠前的块。前台脚本不动。
#[test]
fn the_cap_drops_whole_jobs_then_heads() {
    let fx = fixture();
    job(&fx, "j1", 6, MIB, true);
    job(&fx, "j2", 6, MIB, true);
    window(&fx);
    // 仍在运行，超过一批的小块。
    job(&fx, "j3", 1200, 8 << 10, false);
    assert_eq!(purge(&fx, &cfg(30, 32 * MIB, 0)), Purged::default());

    // 21.4 MiB，上限 16 MiB：删掉 j1 就够了。
    assert_eq!(purge(&fx, &cfg(30, 16 * MIB, 0)).bytes, 6 * MIB as i64);
    assert_eq!(output(&fx, "j1").0, Vec::<i64>::new());
    assert_eq!(output(&fx, "j2").0.len(), 6);

    // 只剩 j3 能减：留下最后 4 MiB。
    let c = cfg(30, 5 * MIB, 0);
    purge(&fx, &c);
    let (blocks, gaps) = output(&fx, "j3");
    assert_eq!(output(&fx, "j2").0, Vec::<i64>::new());
    assert_eq!(blocks.last(), Some(&1200));
    assert_eq!(gaps, vec![(1, blocks[0] - 1)]);
    let left = blocks.len() * (8 << 10);
    assert!((4 * MIB..=5 * MIB).contains(&left), "{left}");

    // 还不够时只留 64 KiB。
    purge(&fx, &cfg(30, MIB, 0));
    assert!(output(&fx, "j3").0.len() * (8 << 10) <= MIB);
    purge(&fx, &cfg(30, 1, 0));
    assert_eq!(output(&fx, "j3").0.len(), 8);

    // 前台脚本要用全部输出写观察。
    fx.store
        .conn()
        .execute(
            "UPDATE jobs SET foreground=?2 WHERE instance_id=?1 AND job_id='j3'",
            params![fx.id, true],
        )
        .unwrap();
    assert_eq!(purge(&fx, &cfg(30, 1, 0)), Purged::default());
}

fn kinds(fx: &Fixture) -> Vec<(String, String)> {
    let rows = fx.store.timeline_page(&fx.id, None, Some(0), 1000).unwrap();
    rows.into_iter()
        .map(|r| {
            let p = &r.payload;
            let text = p["body"].as_str().or(p["kind"].as_str());
            (r.kind, text.unwrap_or("").to_string())
        })
        .collect()
}

/// 会话记录默认一直保留。开启后清理窗口之外到期的部分，最近 10 条来信和回复、未决的
/// 出站消息和它回复的来信、仍在运行的作业都留下。
#[test]
fn history_goes_only_when_asked() {
    let fx = fixture();
    let open = fx
        .store
        .insert_inbound(&fx.id, "im", "a", "e0", "未决")
        .unwrap();
    fx.store
        .record_outbound(&fx.id, "reply", &open.message_id, "排队中")
        .unwrap();
    job(&fx, "j1", 2, 10, true);
    job(&fx, "j2", 2, 10, false);
    let old = fx.message("x0", "旧信 0");
    fx.store
        .record_outbound(&fx.id, "reply", &old.message_id, "旧回复")
        .unwrap();
    for i in 1..=600 {
        fx.message(&format!("x{i}"), &format!("旧信 {i}"));
    }
    window(&fx);
    let recent = fx.message("new", "新信");
    age(&fx, 100);
    let inst = fx.store.get_instance(&fx.id).unwrap();
    let conn = crate::testutil::connection("http://127.0.0.1:9");
    let request = || {
        let st = fx.store.loop_state(&fx.id).unwrap();
        crate::runtime::context::build(&fx.store, &inst, &st, &conn)
            .unwrap()
            .request
    };
    let before = format!("{:?}", request());
    let n = kinds(&fx).len();

    assert_eq!(purge(&fx, &cfg(0, 256 * MIB, 0)).rows, 0);
    assert_eq!(purge(&fx, &cfg(0, 256 * MIB, 365)).rows, 0, "没有到期");
    assert_eq!(kinds(&fx).len(), n);

    let got = purge(&fx, &cfg(0, 256 * MIB, 90));
    let left = kinds(&fx);
    // 留下：启动记录、未决的一来一回、j2 的开始、说明、9 条旧信和 1 条新信。
    let text: Vec<&str> = left.iter().map(|(_, t)| t.as_str()).collect();
    assert_eq!(
        text[..5],
        ["booted", "未决", "排队中", "", "purged"],
        "{left:?}"
    );
    assert_eq!(text[5], "旧信 592");
    assert_eq!(*text.last().unwrap(), "新信");
    assert_eq!(left.len(), 5 + 10);
    assert_eq!(got.rows, n - left.len() + 1);
    let page = fx.store.timeline_page(&fx.id, None, Some(0), 1000).unwrap();
    assert_eq!(
        crate::render::render(&page[4]),
        "[更早的记录已超过 90 天的保留期，已清理]\n"
    );
    assert_eq!(format!("{:?}", request()), before, "当前窗口不变");
    assert!(matches!(
        fx.store.get_job(&fx.id, "j1"),
        Err(StoreError::NotFound)
    ));
    assert!(fx.store.get_job(&fx.id, "j2").is_ok());
    assert_eq!(
        fx.count("SELECT COUNT(*) FROM events WHERE instance_id=?1 AND body LIKE '旧信%'"),
        9
    );
    assert_eq!(
        fx.count("SELECT COUNT(*) FROM outbox WHERE instance_id=?1 AND body=''"),
        1
    );

    // 再跑一次没有变化；以后再清理时说明仍只有一条。
    assert_eq!(purge(&fx, &cfg(0, 256 * MIB, 90)).rows, 0);
    assert_eq!(kinds(&fx), left);
    for i in 0..12 {
        fx.message(&format!("y{i}"), "更新的信");
    }
    window(&fx);
    age(&fx, 100);
    purge(&fx, &cfg(0, 256 * MIB, 90));
    let marks = kinds(&fx).iter().filter(|(_, t)| t == "purged").count();
    assert_eq!(marks, 1);

    // 同一条来信再来一次仍是重复。
    let again = fx.message("x0", "旧信 0");
    assert!(again.duplicate);
    assert_eq!(again.timeline_seq, 0);
    assert!(!fx.message("fresh", "再来").duplicate);
    assert!(recent.timeline_seq > 0);
}

/// 观察还要保留时，它的脚本也保留。
#[test]
fn a_script_stays_with_its_observation() {
    let fx = fixture();
    let row = |kind: &str, id: &str| {
        let mut conn = fx.store.conn();
        let tx = conn.transaction().unwrap();
        let p = json!({"script_id": id, "body": "ls"});
        let seq = insert_timeline(&tx, &fx.id, kind, &now(), &p).unwrap();
        tx.commit().unwrap();
        seq
    };
    row("script", "s1");
    row("observation", "s1");
    let s2 = row("script", "s2");
    fx.store.start_window(&fx.id, s2, None, None).unwrap();
    age(&fx, 100);
    row("observation", "s2");
    purge(&fx, &cfg(0, 256 * MIB, 90));
    let left: Vec<String> = kinds(&fx).into_iter().map(|k| k.0).collect();
    assert_eq!(left, ["system", "system", "script", "observation"]);
}

/// Codex 实例按交付位置清理，还没有结算的回合引用的来信留下；切回原生后端时窗口从
/// 清理到的地方开始。
#[test]
fn codex_history_follows_the_delivered_position() {
    let fx = fixture();
    let first = fx.message("a", "已处理");
    let turn = fx.message("b", "正在处理");
    for i in 0..12 {
        fx.message(&format!("c{i}"), "后来");
    }
    let last = fx.store.latest_seq(&fx.id).unwrap();
    {
        let conn = fx.store.conn();
        conn.execute(
            "UPDATE instances SET backend='codex', delivered_seq=?2 WHERE id=?1",
            params![fx.id, last],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO backend_sessions (id, instance_id, role, backend, backend_version, cwd,
               status, epoch, created_at, updated_at)
             VALUES (1, ?1, 'main', 'codex', '0', '/root', 'running', 1, ?2, ?2)",
            params![fx.id, now()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO backend_requests (session_id, instance_id, epoch, decision, kind, batch,
               input, client_id, phase, created_at, updated_at)
             VALUES (1, ?1, 1, 1, 'turn', ?2, '正文', 'c1', 'running', ?3, ?3)",
            params![fx.id, format!("[{}]", turn.timeline_seq), now()],
        )
        .unwrap();
    }
    age(&fx, 100);
    let c = cfg(0, 256 * MIB, 90);
    purge(&fx, &c);
    let texts = |fx: &Fixture| -> Vec<String> { kinds(fx).into_iter().map(|k| k.1).collect() };
    assert_eq!(texts(&fx)[..3], ["booted", "purged", "正在处理"]);
    assert_eq!(
        fx.count("SELECT window_start FROM instances WHERE id=?1"),
        first.timeline_seq
    );
    fx.store
        .conn()
        .execute(
            "UPDATE backend_requests SET phase='completed' WHERE instance_id=?1",
            [&fx.id],
        )
        .unwrap();
    purge(&fx, &c);
    assert_eq!(texts(&fx)[..3], ["booted", "purged", "后来"]);
    assert_eq!(
        fx.count("SELECT COUNT(*) FROM backend_requests WHERE instance_id=?1 AND input IS NULL"),
        1
    );
}

/// 附件文件在最后一条引用清理后删除，别的实例或即时消息还在用时留下。
#[test]
fn attachment_files_go_with_the_last_reference() {
    let fx = fixture();
    let add = |bytes: &[u8]| {
        let digest = crate::util::sha256_hex(bytes);
        let p = json!({"digest": digest, "mime": "image/png"});
        fx.store
            .record_media(&fx.id, fx.epoch, &digest, Some(bytes), p)
            .unwrap();
        digest
    };
    let (lone, shared, im) = (add(b"lone"), add(b"shared"), add(b"im"));
    window(&fx);
    age(&fx, 100);
    add(b"shared");
    fx.store
        .conn()
        .execute(
            "INSERT INTO attachments (digest, mime, size, created_at) VALUES (?1, 'image/png', 2, ?2)",
            params![im, now()],
        )
        .unwrap();
    assert_eq!(purge(&fx, &cfg(0, 256 * MIB, 90)).files, 1);
    assert!(fx.store.native_media(&lone).unwrap().is_none());
    assert!(fx.store.native_media(&shared).unwrap().is_some());
    assert!(fx.store.native_media(&im).unwrap().is_some());
    // 文件没了：只给引用、不给内容时拒绝。
    let p = json!({"digest": lone, "mime": "image/png"});
    assert!(
        fx.store
            .record_media(&fx.id, fx.epoch, &lone, None, p)
            .is_err()
    );
}

#[test]
fn history_preserves_referenced_jobs_and_handles_clock_changes() {
    let fx = fixture();
    job(&fx, "j1", 2, 12, true);
    job(&fx, "j2", 1, 10, true);
    window(&fx);
    // 观察稍后写入，结束时间在边界之前，观察仍在当前窗口中。
    {
        let mut conn = fx.store.conn();
        let tx = conn.transaction().unwrap();
        insert_timeline(&tx, &fx.id, "observation", &now(), &json!({"job_id":"j1"})).unwrap();
        tx.commit().unwrap();
    }
    age(&fx, 100);
    assert_eq!(
        purge(&fx, &cfg(u32::MAX, 256 * MIB, u32::MAX)),
        Purged::default()
    );
    purge(&fx, &cfg(0, 256 * MIB, 90));
    assert_eq!(output(&fx, "j1").0, [1, 2]);
    assert!(fx.store.get_job(&fx.id, "j1").is_ok());
    assert!(matches!(
        fx.store.get_job(&fx.id, "j2"),
        Err(StoreError::NotFound)
    ));

    job(&fx, "j3", 1, 10, true);
    job(&fx, "j4", 1, 10, true);
    window(&fx);
    age(&fx, 100);
    fx.store.conn().execute(
        "UPDATE timeline SET at=?2 WHERE instance_id=?1 AND json_extract(payload,'$.job_id')='j3'",
        params![fx.id, now()],
    ).unwrap();
    purge(&fx, &cfg(0, 256 * MIB, 90));
    assert!(fx.store.get_job(&fx.id, "j3").is_ok());
    assert!(fx.store.get_job(&fx.id, "j4").is_ok());
    assert!(matches!(
        fx.store.get_job(&fx.id, "j1"),
        Err(StoreError::NotFound)
    ));
}
