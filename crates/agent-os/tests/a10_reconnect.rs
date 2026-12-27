//! 连着 Main 的端到端用例：真实的 daemon、bridge 和 bash（进程启动器，不隔离），模型是本机
//! 回环地址上的假服务，按来信内容给出指定的脚本。覆盖 A03、A04、A06、A08、A10、A27、A29、
//! A31、A36 和 A48 里要经过 Main 的部分。只用合成数据。

mod common;

use std::path::Path;
use std::time::Duration;

use common::fake::{Fake, fake_key, fake_model};
use common::*;
use reqwest::StatusCode;
use serde_json::{Value, json};

const LIMIT: Duration = Duration::from_secs(60);

fn opts(base: &str) -> Opts {
    let extra = format!(
        "[[model_connections]]\nname = \"fake\"\nmodels = [\"fake-model\"]\nkind = \"openai\"\n\
         base_url = \"{base}\"\napi_key_file = \"{}\"\n",
        fake_key().display()
    );
    Opts {
        process: true,
        sim_echo: false,
        extra,
        ..Default::default()
    }
}

async fn up() -> (Fake, Harness, Client) {
    let (fake, base) = fake_model().await;
    let h = Harness::with(opts(&base)).await;
    let c = h.admin().await;
    (fake, h, c)
}

async fn start(c: &Client, name: &str, prompt: &str) -> String {
    let v = c
        .create(
            name,
            json!({"start": true, "model_connection": "fake", "model": "fake-model",
                   "prompt": prompt}),
        )
        .await;
    let done = c.wait_op(v["operation"]["id"].as_str().unwrap()).await;
    assert_eq!(done["phase"], "succeeded", "{done}");
    v["id"].as_str().unwrap().to_string()
}

async fn say(c: &Client, id: &str, key: &str, body: &str) -> String {
    let r = c
        .post(
            &format!("/api/instances/{id}/messages"),
            json!({"client_msg_id": key, "body": body}),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    r.body["message_id"].as_str().unwrap().to_string()
}

fn rows(h: &Harness, id: &str, kind: &str) -> Vec<Value> {
    let rows = h.state.store.window_rows(id, 0, i64::MAX).unwrap();
    rows.into_iter()
        .filter(|r| r.kind == kind)
        .map(|r| r.payload)
        .collect()
}

/// 第一行为 `first` 的脚本作业。
fn job(h: &Harness, id: &str, first: &str) -> Option<(String, String)> {
    let conn = h.state.store.conn();
    let st = conn
        .prepare("SELECT job_id, state FROM jobs WHERE instance_id=?1 AND command=?2")
        .unwrap();
    st.query_map(agent_os::db::params![id, first], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })
    .unwrap()
    .next()
    .map(|r| r.unwrap())
}

/// 等第一行为 `first` 的脚本结束，返回作业号和它的观察记录。
async fn finished(h: &Harness, id: &str, first: &str) -> (String, Value) {
    eventually_for(LIMIT, || async {
        let Some((j, state)) = job(h, id, first) else {
            return false;
        };
        state != "running"
            && rows(h, id, "observation")
                .iter()
                .any(|o| o["job_id"] == j.as_str())
    })
    .await;
    let j = job(h, id, first).unwrap().0;
    let mut obs = rows(h, id, "observation");
    obs.retain(|o| o["job_id"] == j.as_str());
    assert_eq!(obs.len(), 1, "每个脚本只有一条观察：{obs:?}");
    (j, obs.remove(0))
}

/// 已入库的全部标准输出。
fn output(h: &Harness, id: &str, job: &str) -> String {
    let conn = h.state.store.conn();
    let st = conn
        .prepare(
            "SELECT data FROM job_output WHERE instance_id=?1 AND job_id=?2 AND stream='stdout'
             ORDER BY block",
        )
        .unwrap();
    let data: Vec<Vec<u8>> = st
        .query_map(agent_os::db::params![id, job], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    String::from_utf8(data.concat()).unwrap()
}

async fn wait_for(p: &Path) {
    eventually_for(LIMIT, || async { p.exists() }).await;
}

/// 实例当前的 bridge 进程。
fn bridges(h: &Harness, id: &str) -> Vec<rustix::process::Pid> {
    let run = h.dir.path().join("instances").join(id).join("run");
    let mark = format!("AGENT_OS_RUN_DIR={}", run.display());
    let has = |p: &Path, name: &str, what: &str| {
        std::fs::read(p.join(name))
            .is_ok_and(|b| b.split(|c| *c == 0).any(|s| s.starts_with(what.as_bytes())))
    };
    std::fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| has(p, "cmdline", "bridge") && has(p, "environ", &mark))
        .filter_map(|p| p.file_name()?.to_str()?.parse().ok())
        .filter_map(rustix::process::Pid::from_raw)
        .collect()
}

fn signal(h: &Harness, id: &str, sig: rustix::process::Signal) {
    let all = bridges(h, id);
    assert!(!all.is_empty(), "没有找到 bridge 进程");
    for p in all {
        let _ = rustix::process::kill_process(p, sig);
    }
}

/// A03、A04：两个实例同时执行，同名文件、作业号和消息各归各的；改一个的提示词只影响它之后的
/// 请求。
#[tokio::test(flavor = "multi_thread")]
async fn a03_two_instances_side_by_side() {
    let (fake, h, c) = up().await;
    let a = start(&c, "a", "提示词甲一").await;
    let b = start(&c, "b", "提示词乙一").await;
    let meet = tempfile::tempdir().unwrap();
    // 互相等到对方开始才结束：不能同时执行就会超时。
    for (me, other) in [("甲", "乙"), ("乙", "甲")] {
        let d = meet.path().display();
        fake.on(
            &format!("请{me}开始"),
            &format!(
                ": side-by-side\ntouch {d}/{me}\nfor i in $(seq 400); do [ -e {d}/{other} ] && break; \
                 sleep 0.05; done\n[ -e {d}/{other} ] || exit 9\necho {me} | tee same.txt\n"
            ),
        );
    }
    tokio::join!(
        say(&c, &a, "same-key", "请甲开始"),
        say(&c, &b, "same-key", "请乙开始")
    );
    let ((ja, oa), (jb, ob)) = tokio::join!(
        finished(&h, &a, ": side-by-side"),
        finished(&h, &b, ": side-by-side")
    );
    assert_eq!(
        (&oa["exit"], &ob["exit"]),
        (&json!(0), &json!(0)),
        "{oa} {ob}"
    );
    assert_eq!(
        (output(&h, &a, &ja), output(&h, &b, &jb)),
        ("甲\n".into(), "乙\n".into())
    );
    for (id, text) in [(&a, "甲\n"), (&b, "乙\n")] {
        let f = h.workspace(id).join("same.txt");
        assert_eq!(std::fs::read_to_string(f).unwrap(), text);
    }

    let settled = |id: String, n: usize| {
        let h = &h;
        async move {
            eventually_for(LIMIT, || async {
                rows(h, &id, "message.out").len() >= n
                    && h.state.store.get_instance(&id).unwrap().state == "waiting"
            })
            .await;
        }
    };
    settled(a.clone(), 1).await;
    settled(b.clone(), 1).await;
    let before = rows(&h, &a, "script");
    let seen = fake.requests.lock().unwrap().len();
    let rev = c.get(&format!("/api/instances/{a}")).await.body["config_rev"]
        .as_i64()
        .unwrap();
    let r = c.patch(&a, rev, json!({"prompt": "提示词甲二"})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    say(&c, &a, "k-2", "再来一条").await;
    say(&c, &b, "k-2", "再来一条").await;
    settled(a.clone(), 2).await;
    settled(b.clone(), 2).await;
    let reqs = fake.requests.lock().unwrap().clone();
    let system = |r: &Value| r["messages"][0]["content"].as_str().unwrap().to_string();
    let with =
        |part: &[Value], text: &str| part.iter().filter(|r| system(r).contains(text)).count();
    assert_eq!(with(&reqs[..seen], "提示词甲二"), 0);
    assert!(with(&reqs[seen..], "提示词甲二") > 0);
    assert_eq!(with(&reqs[seen..], "提示词甲一"), 0);
    assert!(with(&reqs[seen..], "提示词乙一") > 0);
    // 已有的历史不变。
    assert_eq!(rows(&h, &a, "script")[..before.len()], before[..]);
}

/// A06、A08：语法错误整段不执行；大段输出在观察和下一次请求里都有界，完整内容仍可按作业读取。
#[tokio::test(flavor = "multi_thread")]
async fn a08_results_are_bounded() {
    let (fake, h, c) = up().await;
    let id = start(&c, "bounded", "测试实例").await;
    fake.on("第一件", ": broken\ntouch never\nif then\n");
    say(&c, &id, "k-1", "第一件").await;
    let (_, o) = finished(&h, &id, ": broken").await;
    assert_eq!(o["exit"], 2, "{o}");
    assert!(o.to_string().contains("syntax error"), "{o}");
    assert!(!h.workspace(&id).join("never").exists());

    fake.on(
        "第二件",
        ": flood\necho HEAD-MARK\nseq 1 400000\necho TAIL-MARK\necho ERR-MARK >&2\n",
    );
    say(&c, &id, "k-2", "第二件").await;
    let (j, o) = finished(&h, &id, ": flood").await;
    let text = o.to_string();
    assert!(text.len() < 40 << 10, "{}", text.len());
    for mark in ["HEAD-MARK", "TAIL-MARK", "ERR-MARK"] {
        assert!(text.contains(mark), "{mark}");
    }
    let full = output(&h, &id, &j);
    assert_eq!(full.lines().count(), 400_002);
    // 观察入库后才发下一次请求。
    let hint = format!("agent job read {j}");
    let next = || {
        let reqs = fake.requests.lock().unwrap();
        reqs.iter()
            .map(Value::to_string)
            .find(|r| r.contains(&hint))
    };
    eventually_for(LIMIT, || async { next().is_some() }).await;
    let sent = next().unwrap();
    assert!(sent.len() < 200 << 10, "{}", sent.len());

    // 实例里分几次读完，每次都说明后面还有没有；超过一帧的内容不会断开连接。
    let pages = format!(
        ": pages\nn=0\nk=0\n: > all\nwhile [ -n \"$n\" ]; do\n  \
         agent job read {j} --after $n >> all 2> err || break\n  k=$((k+1))\n  \
         n=$(sed -n 's/.*后面还有输出: .* --after \\([0-9]*\\)]$/\\1/p' err)\ndone\necho \"pages=$k\"\n"
    );
    fake.on("第三件", &pages);
    say(&c, &id, "k-3", "第三件").await;
    let (p, o) = finished(&h, &id, ": pages").await;
    assert_eq!(o["exit"], 0, "{o}");
    let k = output(&h, &id, &p);
    let k: u32 = k.trim().strip_prefix("pages=").unwrap().parse().unwrap();
    assert!(k > 1, "{k}");
    let read = std::fs::read_to_string(h.workspace(&id).join("all")).unwrap();
    assert!(read == full, "{} / {}", read.len(), full.len());
    let err = std::fs::read_to_string(h.workspace(&id).join("err")).unwrap();
    assert!(err.contains("ERR-MARK") && !err.contains("宿主"), "{err}");
}

/// A10、A27：脚本运行中 bridge 反复被杀。脚本只执行一次，输出不缺不重，观察只有一条，代次不变；
/// 重连不产生启动事件（A31）。
#[tokio::test(flavor = "multi_thread")]
async fn a10_bridge_dies_while_running() {
    let (fake, h, c) = up().await;
    let id = start(&c, "bridge", "测试实例").await;
    let ws = h.workspace(&id);
    fake.on(
        "开始数数",
        ": counting\necho run >> runs\nfor i in $(seq 1 60); do seq $((i*100-99)) $((i*100)); \
         echo $i > step; sleep 0.05; done\nexit 4\n",
    );
    say(&c, &id, "k-1", "开始数数").await;
    for step in [5, 25, 45] {
        eventually_for(LIMIT, || async {
            std::fs::read_to_string(ws.join("step"))
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok())
                .is_some_and(|n| n >= step)
        })
        .await;
        // 上一次断开后可能还没有重连。
        eventually_for(LIMIT, || async { !bridges(&h, &id).is_empty() }).await;
        signal(&h, &id, rustix::process::Signal::KILL);
    }
    let (j, o) = finished(&h, &id, ": counting").await;
    assert_eq!(o["exit"], 4, "{o}");
    let want: String = (1..=6000).map(|i| format!("{i}\n")).collect();
    assert_eq!(output(&h, &id, &j), want);
    assert_eq!(std::fs::read_to_string(ws.join("runs")).unwrap(), "run\n");
    assert_eq!(h.epoch(&id), 1);
    assert_eq!(
        rows(&h, &id, "system")
            .iter()
            .filter(|e| e["kind"] == "booted")
            .count(),
        1
    );
}

/// A48：回复发出后 bridge 中断，CLI 报告结果未知；脚本用同一个键重试，只有一条回复。
#[tokio::test(flavor = "multi_thread")]
async fn a48_reply_retried_after_lost_result() {
    let (fake, h, c) = up().await;
    let id = start(&c, "retry", "测试实例").await;
    let ws = h.workspace(&id);
    fake.on(
        "请答复",
        ": reply-retry\ntouch ready\nwhile [ ! -e go ]; do sleep 0.05; done\n\
         agent reply --to {M} <<< '合成答复' > out 2> err\necho \"first=$?\"\n\
         key=$(sed -n 's/^\\[key \\(.*\\)\\]$/\\1/p' err)\n\
         for i in $(seq 100); do agent reply --to {M} --key \"$key\" <<< '合成答复' && break; sleep 0.1; done\n\
         agent reply --to {M} --key \"$key\" <<< '合成答复'\necho \"last=$?\"\n",
    );
    say(&c, &id, "k-1", "请答复").await;
    wait_for(&ws.join("ready")).await;
    // 停住 bridge：请求发得出去，结果回不来。
    signal(&h, &id, rustix::process::Signal::STOP);
    std::fs::write(ws.join("go"), "").unwrap();
    eventually_for(LIMIT, || async {
        std::fs::read_to_string(ws.join("err")).is_ok_and(|s| s.contains("[key "))
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    signal(&h, &id, rustix::process::Signal::KILL);
    let (j, _) = finished(&h, &id, ": reply-retry").await;
    let out = output(&h, &id, &j);
    assert!(out.contains("first=76\n"), "{out}");
    assert!(out.contains("last=0\n"), "{out}");
    let sent = rows(&h, &id, "message.out");
    assert_eq!(sent.len(), 1, "{sent:?}");
}

/// A10、A31：脚本运行中管理服务单独重启。新的 Main 接回同一代实例，脚本不重跑，输出不缺不重，
/// 没有新的启动事件。A29：接回后结束的脚本仍有后台进程拿着输出时，观察里注明。
#[test]
fn a10_main_restarts_while_running() {
    let rt = || {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
    };
    let model = rt();
    let (fake, base) = model.block_on(fake_model());
    let first = rt();
    let (id, left) = first.block_on(async {
        let h = Harness::with(opts(&base)).await;
        let c = h.admin().await;
        let id = start(&c, "restart", "测试实例").await;
        fake.on(
            "跨重启",
            ": across-restart\necho run >> runs\nseq 1 3000\ntouch half\n\
             while [ ! -e go ]; do sleep 0.05; done\nseq 3001 6000\nsleep 30 &\nexit 6\n",
        );
        say(&c, &id, "k-1", "跨重启").await;
        wait_for(&h.workspace(&id).join("half")).await;
        (id, h.survivors())
    });
    // 前一个 Main 的任务和 bridge 全部结束，daemon 由测试的启动器留着。
    first.shutdown_timeout(Duration::from_secs(5));
    let second = rt();
    second.block_on(async {
        let h = Harness::take_over(left).await;
        let ws = h.workspace(&id);
        // 重启期间来的一条消息照常入库，不打断接回。
        std::fs::write(ws.join("go"), "").unwrap();
        let (j, o) = finished(&h, &id, ": across-restart").await;
        assert_eq!(o["exit"], 6, "{o}");
        assert!(o.to_string().contains("仍有后台进程持有输出"), "{o}");
        let want: String = (1..=6000).map(|i| format!("{i}\n")).collect();
        assert_eq!(output(&h, &id, &j), want);
        assert_eq!(std::fs::read_to_string(ws.join("runs")).unwrap(), "run\n");
        assert_eq!(h.epoch(&id), 1);
        let boots = rows(&h, &id, "system");
        assert_eq!(
            boots.iter().filter(|e| e["kind"] == "booted").count(),
            1,
            "{boots:?}"
        );
        // 接回后照常派发新的脚本。
        let c = h.admin().await;
        fake.on("还在吗", ": after-restart\necho alive\n");
        say(&c, &id, "k-2", "还在吗").await;
        let (j, _) = finished(&h, &id, ": after-restart").await;
        assert_eq!(output(&h, &id, &j), "alive\n");
    });
}

/// A36：上下文快满时在观察里提醒把要留的事实写进记忆，每个窗口只提醒一次；压缩后重新计。
#[tokio::test(flavor = "multi_thread")]
async fn a36_one_warning_per_window() {
    let (fake, base) = fake_model().await;
    let mut o = opts(&base);
    o.extra += "context_tokens = 24000\n";
    let h = Harness::with(o).await;
    let c = h.admin().await;
    let id = start(&c, "window", "测试实例").await;
    let windows = |h: &Harness| {
        let mut out = vec![0];
        for r in h.state.store.window_rows(&id, 0, i64::MAX).unwrap() {
            match r.kind.as_str() {
                "system" if r.payload["kind"] == "compacted" => out.push(0),
                "observation" if r.payload.to_string().contains("上下文即将压缩") => {
                    *out.last_mut().unwrap() += 1;
                }
                _ => {}
            }
        }
        out
    };
    for i in 0..40 {
        let first = format!(": batch-{i}");
        fake.on(
            &format!("第 {i} 批"),
            &format!("{first}\nhead -c 3000 /dev/zero | tr '\\0' x; echo\n"),
        );
        say(&c, &id, &format!("k-{i}"), &format!("第 {i} 批")).await;
        finished(&h, &id, &first).await;
        if windows(&h).len() > 2 {
            break;
        }
    }
    let seen = windows(&h);
    assert!(seen.len() >= 3, "应压缩两次：{seen:?}");
    assert_eq!(seen[..2], [1, 1], "{seen:?}");
    assert!(fake.scripts.lock().unwrap().is_empty());
    assert!(
        rows(&h, &id, "message.out")
            .iter()
            .all(|m| m["auto"] != true),
        "摘要请求的正文不能被投递为回复"
    );
}
