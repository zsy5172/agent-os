//! 提醒（02）。一次性提醒按时刻触发；周期提醒按 cron 表达式和时区。只为运行中的
//! 实例触发：停机期间错过的时刻，开机后只补发最近一次，注明跳过的次数。
//! 事件的外部 ID 为 `<计划 ID>@<原定时刻>`，重启后不会重复触发（A09）。

use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use croner::Cron;

use crate::runtime::store_ext::ScheduleRow;
use crate::store::Store;
use crate::util::{fmt_time, parse_time};

/// 解析 `--at` 的时刻（RFC 3339，带时区）。
pub fn parse_at(s: &str) -> Result<DateTime<Utc>, String> {
    DateTime::parse_from_rfc3339(s)
        .map(|t| t.with_timezone(&Utc))
        .map_err(|_| format!("时刻格式应为 RFC 3339，例如 2026-12-16T09:00:00+08:00：{s}"))
}

pub fn parse_tz(s: &str) -> Result<chrono_tz::Tz, String> {
    s.parse::<chrono_tz::Tz>()
        .map_err(|_| format!("未知时区 {s}"))
}

pub fn parse_cron(s: &str) -> Result<Cron, String> {
    Cron::from_str(s).map_err(|e| format!("cron 表达式无效：{e}"))
}

/// 周期提醒在 `after` 之后的下一次时刻。
pub fn next_cron(spec: &str, tz: &str, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let cron = parse_cron(spec).ok()?;
    let tz = parse_tz(tz).ok()?;
    let local = after.with_timezone(&tz);
    cron.find_next_occurrence(&local, false)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

/// 到期处理：返回 `(原定时刻, 跳过次数, 下一次)`。
fn due(s: &ScheduleRow, now: DateTime<Utc>) -> Option<(DateTime<Utc>, u64, Option<DateTime<Utc>>)> {
    let first = parse_time(&s.next_at)?;
    if first > now {
        return None;
    }
    if s.kind == "at" {
        return Some((first, 0, None));
    }
    // 停机时间可能超过十万次周期。只解析一次，并按原时区逐次计数，不能
    // 提前截断，否则下一轮检查又会投递停机期间的另一条提醒。
    let cron = parse_cron(&s.spec).ok()?;
    let tz = parse_tz(s.tz.as_deref().unwrap_or("UTC")).ok()?;
    let mut latest = first;
    let mut skipped = 0u64;
    for occurrence in cron.iter_after(first.with_timezone(&tz)) {
        let n = occurrence.with_timezone(&Utc);
        if n > now {
            return Some((latest, skipped, Some(n)));
        }
        if n <= latest {
            return None;
        }
        latest = n;
        skipped += 1;
    }
    Some((latest, skipped, None))
}

/// 一轮检查：为运行中的实例触发到期的提醒。
pub fn tick(store: &Store, now: DateTime<Utc>) {
    if let Ok(rows) = store.list_schedules(None) {
        fire(store, rows, now);
    }
}

/// 触发 `rows` 里到期的提醒。同一批计划投递几次，每个实例的每个时刻都只收到一次。
pub fn fire(store: &Store, rows: Vec<ScheduleRow>, now: DateTime<Utc>) {
    for s in rows {
        if parse_time(&s.next_at).is_none_or(|at| at > now) {
            continue;
        }
        let running = store
            .get_instance(&s.instance_id)
            .is_ok_and(|i| i.enabled && i.is_running());
        if !running {
            continue;
        }
        if let Some((at, skipped, next)) = due(&s, now) {
            let next = next.map(fmt_time);
            if let Err(e) = store.fire_schedule(&s, &fmt_time(at), skipped, next.as_deref()) {
                tracing::warn!(schedule = %s.id, "提醒触发失败：{e}");
            }
        }
    }
}

/// 每秒检查一次到期的提醒。
pub fn spawn(store: Arc<Store>) {
    tokio::spawn(async move {
        loop {
            crate::db::blocking(|| tick(&store, Utc::now()));
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cron_in_zone() {
        let after = parse_at("2026-12-15T02:00:00Z").unwrap();
        let n = next_cron("0 9 * * *", "Asia/Shanghai", after).unwrap();
        assert_eq!(
            fmt_time(n),
            fmt_time(parse_at("2026-12-16T01:00:00Z").unwrap())
        );
        assert!(parse_cron("not a cron").is_err());
        assert!(parse_tz("Mars/Base").is_err());
    }

    #[test]
    fn missed_cron_fires_latest_only() {
        let s = ScheduleRow {
            id: "t1".into(),
            instance_id: "i".into(),
            kind: "cron".into(),
            spec: "0 * * * *".into(),
            tz: Some("UTC".into()),
            message: "m".into(),
            next_at: fmt_time(parse_at("2026-12-15T01:00:00Z").unwrap()),
        };
        let (at, skipped, next) = due(&s, parse_at("2026-12-15T04:30:00Z").unwrap()).unwrap();
        assert_eq!(
            fmt_time(at),
            fmt_time(parse_at("2026-12-15T04:00:00Z").unwrap())
        );
        assert_eq!(skipped, 3);
        assert_eq!(
            fmt_time(next.unwrap()),
            fmt_time(parse_at("2026-12-15T05:00:00Z").unwrap())
        );
    }

    #[test]
    fn long_downtime_still_fires_once() {
        let fx = crate::testutil::fixture();
        let first = parse_at("2026-01-01T00:00:00Z").unwrap();
        fx.store
            .add_schedule(
                &fx.id,
                "cron",
                "* * * * *",
                Some("UTC"),
                "m",
                &fmt_time(first),
            )
            .unwrap();
        let rows = fx.store.list_schedules(Some(&fx.id)).unwrap();
        let at = first + chrono::Duration::minutes(100_005);
        let (due_at, skipped, next) = due(&rows[0], at).unwrap();
        assert_eq!((due_at, skipped), (at, 100_005));
        assert_eq!(next, Some(at + chrono::Duration::minutes(1)));
    }

    #[test]
    fn stale_delivery_cannot_resurrect_or_rewind_a_schedule() {
        let fx = crate::testutil::fixture();
        let store = &fx.store;
        let first = parse_at("2026-01-01T00:00:00Z").unwrap();
        let sid = store
            .add_schedule(&fx.id, "cron", "* * * * *", None, "m", &fmt_time(first))
            .unwrap();
        let list = || store.list_schedules(Some(&fx.id)).unwrap();
        let stale = list();
        let before = store.latest_timeline_seq(&fx.id).unwrap();
        store.set_state(&fx.id, "stopped", None).unwrap();
        store
            .fire_schedule(&stale[0], &fmt_time(first), 0, None)
            .unwrap();
        assert_eq!(store.latest_timeline_seq(&fx.id).unwrap(), before);
        store.set_state(&fx.id, "waiting", None).unwrap();
        let at = first + chrono::Duration::minutes(10);
        fire(store, stale.clone(), at);
        let sent = store.latest_timeline_seq(&fx.id).unwrap();
        assert!(sent > before);
        fire(store, stale, first);
        let rows = list();
        assert_eq!(rows[0].next_at, fmt_time(at + chrono::Duration::minutes(1)));
        assert!(store.remove_schedule(&fx.id, &sid).unwrap());
        fire(store, rows, at + chrono::Duration::minutes(2));
        assert_eq!(store.latest_timeline_seq(&fx.id).unwrap(), sent);
        assert!(list().is_empty());
    }
}
