//! A108、A109：硬件的识别、启用和授权（24 第 1 批）。模拟驱动用固定的模拟硬件目录。

mod common;

use common::*;
use reqwest::StatusCode;
use serde_json::{Value, json};

fn device(list: &Value, pred: impl Fn(&Value) -> bool) -> &Value {
    list["devices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| pred(d))
        .unwrap_or_else(|| panic!("找不到设备：{list}"))
}

async fn enable(c: &Client, key: &str, name: &str, params: Value) -> Resp {
    c.post(
        "/api/nodes/local/hardware",
        json!({"key": key, "name": name, "params": params}),
    )
    .await
}

async fn grant(c: &Client, hw: &str, inst: &str) -> Resp {
    c.put(
        &format!("/api/hardware/{hw}/grants/{inst}"),
        json!({}),
        ("x-unused", "1"),
    )
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn a108_discover_and_enable() {
    let h = Harness::start().await;
    let c = h.admin().await;
    let list = c.get("/api/nodes/local/hardware").await.body;
    assert_eq!(
        list["allow"],
        json!(["usb", "serial", "i2c", "gpio"]),
        "{list}"
    );
    assert_eq!(list["devices"].as_array().unwrap().len(), 7);
    assert!(!list["gpio"].as_array().unwrap().is_empty());
    let meter = device(&list, |d| d["detail"].as_str().unwrap().contains("1-1"));
    assert_eq!(meter["label"], "USB 串口");
    assert_eq!(meter["serial_tail"], "4F2A");
    assert_eq!(meter["supported"], true);
    let key = meter["id"].as_str().unwrap().to_string();

    // 名称、参数和路径。
    let r = enable(&c, &key, "Meter", json!({})).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    let r = enable(&c, &key, "meter", json!({"path": "/dev/ttyUSB0"})).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(r.code(), "invalid_request");

    let r = enable(&c, &key, "meter", json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["name"], "meter");
    assert_eq!(r.body["params"], json!({}));
    assert!(r.body.get("warning").is_none());
    let r = enable(&c, &key, "meter2", json!({})).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert_eq!(r.code(), "hardware_enabled");

    // 宿主在用、控制台、尚未支持的种类。
    let net = device(&list, |d| d["label"] == "USB 网卡");
    assert_eq!(net["state"], "host");
    let r = enable(&c, net["id"].as_str().unwrap(), "net", json!({})).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(r.code(), "hardware_refused");
    assert!(r.text.contains("默认路由"), "{}", r.text);
    // 系统控制台串口：宿主在用。
    let tty = device(&list, |d| d["kind"] == "serial" && d["state"] == "host");
    assert_eq!(tty["supported"], true);
    let r = enable(&c, tty["id"].as_str().unwrap(), "console", json!({})).await;
    assert_eq!(r.code(), "hardware_refused", "{}", r.text);
    assert!(r.text.contains("系统控制台"), "{}", r.text);

    // 没有序列号：提示授权跟着插口走；重名冲突。
    let port = device(&list, |d| d["by_port"] == true);
    let r = enable(&c, port["id"].as_str().unwrap(), "meter", json!({})).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert_eq!(r.code(), "hardware_name_taken");
    let r = enable(&c, port["id"].as_str().unwrap(), "probe", json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(r.body["warning"].as_str().unwrap().contains("插口"));

    let list = c.get("/api/nodes/local/hardware").await.body;
    let meter = device(&list, |d| d["id"] == key.as_str());
    assert_eq!(meter["enabled"]["name"], "meter");

    // 改名；停用。
    let r = c
        .send(
            c.req(reqwest::Method::PATCH, "/api/hardware/probe")
                .json(&json!({"name": "probe-a", "params": {}})),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["name"], "probe-a");
    let r = c.delete("/api/hardware/probe-a", None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);

    let audit = c.get("/api/audit").await.body;
    let actions: Vec<&str> = audit["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["action"].as_str())
        .collect();
    for a in ["hardware.enable", "hardware.update", "hardware.disable"] {
        assert!(actions.contains(&a), "{actions:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a109_grants_are_exclusive_and_visible_to_the_agent() {
    let h = Harness::start().await;
    let c = h.admin().await;
    let list = c.get("/api/nodes/local/hardware").await.body;
    let keys: Vec<String> = list["devices"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["state"] == "free" && d["supported"] == true)
        .map(|d| d["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(keys.len(), 5);
    for (k, n) in keys
        .iter()
        .zip(["meter", "probe", "spare", "disk", "board"])
    {
        assert_eq!(enable(&c, k, n, json!({})).await.status, StatusCode::OK);
    }
    let a = c.create("日报", json!({})).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let b = c.create("开发", json!({})).await["id"]
        .as_str()
        .unwrap()
        .to_string();

    let r = grant(&c, "meter", &a).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["grant"]["name"], "日报");
    // 重复授权给同一实例不报错，也不再写事件。
    assert_eq!(grant(&c, "meter", &a).await.status, StatusCode::OK);
    let r = grant(&c, "meter", &b).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert_eq!(r.code(), "hardware_in_use");
    assert_eq!(r.body["holder"]["name"], "日报");

    // 并发授权只有一个成功。
    let (r1, r2) = tokio::join!(grant(&c, "probe", &a), grant(&c, "probe", &b));
    let ok = [&r1, &r2]
        .iter()
        .filter(|r| r.status == StatusCode::OK)
        .count();
    assert_eq!(ok, 1, "{} / {}", r1.text, r2.text);

    // 系统事件和提示词。
    let text = c.timeline_text(&a).await;
    assert_eq!(text.matches("hardware meter granted").count(), 1, "{text}");
    let p = c
        .get(&format!("/api/instances/{a}/prompt-preview"))
        .await
        .body;
    assert!(
        p["system_prompt"].as_str().unwrap().contains("/dev/aos/"),
        "{p}"
    );

    // 有授权时不能停用；收回后可以。
    let r = c.delete("/api/hardware/meter", None).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert_eq!(r.code(), "hardware_granted");
    let r = c
        .delete(&format!("/api/hardware/meter/grants/{a}"), None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(c.timeline_text(&a).await.contains("hardware meter revoked"));
    assert_eq!(
        c.delete("/api/hardware/meter", None).await.status,
        StatusCode::OK
    );

    // 归档收回全部授权。
    assert_eq!(grant(&c, "spare", &b).await.status, StatusCode::OK);
    let r = c
        .operate(
            &b,
            "arch-1",
            json!({"kind": "archive", "confirm_name": "开发"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    c.wait_op(r.body["id"].as_str().unwrap()).await;
    let ih = c.get(&format!("/api/instances/{a}/hardware")).await.body;
    let spare = ih["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == "spare")
        .unwrap();
    assert!(spare["grant"].is_null(), "{spare}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a109_admin_agent_scans_enables_and_grants() {
    let h = Harness::start().await;
    let c = h.admin().await;
    let list = c.get("/api/nodes/local/hardware").await.body;
    let id_of = |f: &dyn Fn(&Value) -> bool| device(&list, f)["id"].as_str().unwrap().to_string();
    let key = id_of(&|d| d["serial_tail"] == "4F2A");
    let net = id_of(&|d| d["label"] == "USB 网卡");
    let m = c.running("总管").await;
    // 没有管理权时不能扫描，也不能启用。
    for args in [
        vec!["admin", "hardware", "scan"],
        vec![
            "admin", "hardware", "enable", "local", &key, "--name", "meter",
        ],
    ] {
        assert_eq!(h.cli(&m, &args, "").await.code, 77, "{args:?}");
    }
    assert_eq!(c.set_manager(&m, true).await.status, StatusCode::OK);

    // 扫描列出还没启用的设备和宿主在用的原因；宿主在用的不能启用。
    let r = h.cli(&m, &["admin", "hardware", "scan"], "").await;
    assert_eq!(r.code, 0, "{r:?}");
    assert!(r.out.contains(&key) && r.out.contains("空闲"), "{}", r.out);
    assert!(
        r.out.contains("宿主在用：") && r.out.contains("GPIO 控制器"),
        "{}",
        r.out
    );
    let r = h
        .cli(
            &m,
            &[
                "admin", "hardware", "enable", "local", &net, "--name", "net",
            ],
            "",
        )
        .await;
    assert_ne!(r.code, 0);
    assert!(r.err.contains("默认路由"), "{r:?}");
    let r = h
        .cli(&m, &["admin", "hardware", "enable", "local", &key], "")
        .await;
    assert_eq!(r.code, 2, "{r:?}");
    let r = h
        .cli(
            &m,
            &[
                "admin", "hardware", "enable", "local", &key, "--name", "meter",
            ],
            "",
        )
        .await;
    assert_eq!(r.code, 0, "{r:?}");
    let chip = list["gpio"][0]["id"].as_str().unwrap();
    let r = h
        .cli(
            &m,
            &[
                "admin",
                "hardware",
                "enable",
                "local",
                "--gpio",
                chip,
                "--line",
                "17",
                "--direction",
                "out",
                "--safe",
                "1",
                "--name",
                "pump",
                "--json",
            ],
            "",
        )
        .await;
    assert_eq!(r.code, 0, "{r:?}");
    let v: Value = serde_json::from_str(r.out.trim()).unwrap();
    assert_eq!(v["params"]["safe"], 1);
    assert_eq!(v["params"]["direction"], "out");
    let w = c.create("浇水", json!({})).await["id"]
        .as_str()
        .unwrap()
        .to_string();

    let r = h
        .cli(&m, &["admin", "hardware", "grant", "meter", &w], "")
        .await;
    assert_eq!(r.code, 0, "{r:?}");
    let r = h.cli(&m, &["admin", "hardware", "--json"], "").await;
    let v: Value = serde_json::from_str(r.out.trim()).unwrap();
    let meter = device(&json!({"devices": v["items"]}), |d| d["name"] == "meter").clone();
    assert_eq!(meter["grant"]["instance"], w.as_str());
    let r = h.cli(&m, &["admin", "hardware", "scan", "local"], "").await;
    assert!(r.out.contains("已启用为 meter，授权给 浇水"), "{}", r.out);
    let r = h
        .cli(&m, &["admin", "hardware", "disable", "meter"], "")
        .await;
    assert_eq!(r.code, 3, "已授权的不能停用：{r:?}");
    let r = h
        .cli(&m, &["admin", "hardware", "revoke", "meter", &w], "")
        .await;
    assert_eq!(r.code, 0, "{r:?}");
    let audit = c.get("/api/audit").await.body;
    assert!(
        audit["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["action"] == "hardware.grant"
                && i["actor"].as_str().unwrap().starts_with("agent:")),
        "{audit}"
    );
    assert_eq!(
        h.cli(&m, &["admin", "hardware", "disable", "meter"], "")
            .await
            .code,
        0
    );
    let r = h
        .cli(&m, &["admin", "hardware", "grant", "nothing", &w], "")
        .await;
    assert_ne!(r.code, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a108_owner_limits() {
    let h = Harness::with(Opts {
        extra: "\n[hardware]\nallow = [\"usb\"]\nallow_remote = false\nallow_usbip = false\n"
            .into(),
        ..Default::default()
    })
    .await;
    let c = h.admin().await;
    let list = c.get("/api/nodes/local/hardware").await.body;
    assert_eq!(list["allow"], json!(["usb"]));
    assert_eq!(list["allow_remote"], false);
    assert!(list["gpio"].as_array().unwrap().is_empty());
    assert!(
        list["devices"]
            .as_array()
            .unwrap()
            .iter()
            .all(|d| d["kind"] == "usb")
    );
    let key = device(&list, |d| d["serial_tail"] == "4F2A")["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        enable(&c, &key, "meter", json!({})).await.status,
        StatusCode::OK
    );
    // 节点所有者关掉了 USB/IP 来源。
    let r = c
        .post("/api/nodes/local/usbip/list", json!({"host":"127.0.0.1"}))
        .await;
    assert_eq!(r.code(), "hardware_usbip_closed", "{}", r.text);
    let r = c
        .post(
            "/api/nodes/local/usbip",
            json!({"host": "127.0.0.1", "port": 3240, "busid": "1-1"}),
        )
        .await;
    assert_eq!(r.code(), "hardware_usbip_closed", "{}", r.text);
}

/// A110：同一节点的硬件流。实例运行时接通（放入设备文件），收回后拆除。
#[tokio::test(flavor = "multi_thread")]
async fn a110_same_node_link_follows_grant() {
    use agent_os::hardware::host::fake;
    let h = Harness::start().await;
    let c = h.admin().await;
    let list = c.get("/api/nodes/local/hardware").await.body;
    let key = device(&list, |d| d["serial_tail"] == "4F2A")["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        enable(&c, &key, "linkm", json!({})).await.status,
        StatusCode::OK
    );
    let v = c.create("接线", json!({"start": true})).await;
    let id = v["id"].as_str().unwrap().to_string();
    if let Some(op) = v["operation"]["id"].as_str() {
        c.wait_op(op).await;
    }
    assert_eq!(grant(&c, "linkm", &id).await.status, StatusCode::OK);
    let has = |suffix: &'static str, start: &'static str| {
        fake()
            .events()
            .iter()
            .any(|e| e.starts_with(start) && e.ends_with(suffix))
    };
    common::eventually(|| async { has(" linkm", "inject ") }).await;
    let r = c
        .delete(&format!("/api/hardware/linkm/grants/{id}"), None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(r.body["grant"].is_null(), "{}", r.text);
    common::eventually(|| async { has(" linkm", "remove ") }).await;
}

/// A112：板载串口、GPIO 引脚和 I²C 地址的启用（24 第 3 批）。
#[tokio::test(flavor = "multi_thread")]
async fn a112_add_gpio_pin_and_i2c_address() {
    use agent_os::hardware::host::fake;
    let h = Harness::start().await;
    let c = h.admin().await;
    let list = c.get("/api/nodes/local/hardware").await.body;
    let chip = list["gpio"][0]["id"].as_str().unwrap().to_string();
    let bus = list["i2c"][0]["id"].as_str().unwrap().to_string();
    let board = device(&list, |d| d["detail"] == "ttyS1")["id"]
        .as_str()
        .unwrap()
        .to_string();

    // 板载串口不接受参数。
    let r = enable(&c, &board, "board", json!({"baud": 9600})).await;
    assert_eq!(r.code(), "invalid_request", "{}", r.text);
    let r = enable(&c, &board, "board", json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["kind"], "serial");

    let add = |body: Value| {
        let c = &c;
        async move { c.post("/api/nodes/local/hardware", body).await }
    };
    // GPIO：方向必填，引脚号在范围内，参数规范化。
    let r =
        add(json!({"kind": "gpio", "controller": chip, "line": 73, "name": "pump", "params": {}}))
            .await;
    assert_eq!(r.code(), "invalid_request", "{}", r.text);
    let r = add(
        json!({"kind": "gpio", "controller": chip, "line": 999, "name": "pump",
                       "params": {"direction": "out"}}),
    )
    .await;
    assert_eq!(r.code(), "hardware_refused", "{}", r.text);
    let r = add(
        json!({"kind": "gpio", "controller": chip, "line": 73, "name": "pump",
                       "params": {"direction": "out", "safe": 1, "bias": "pull-down"}}),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["kind"], "gpio");
    assert!(
        r.body["detail"].as_str().unwrap().contains("第 73 脚"),
        "{}",
        r.text
    );
    assert_eq!(
        r.body["params"],
        json!({"direction": "out", "active_low": false, "bias": "pull-down", "safe": 1, "grace_secs": 10})
    );
    assert!(r.body["key"].as_str().unwrap().starts_with("gpio-"));
    // 同一个引脚不能再添加。
    let r = add(
        json!({"kind": "gpio", "controller": chip, "line": 73, "name": "pump2",
                       "params": {"direction": "in"}}),
    )
    .await;
    assert_eq!(r.code(), "hardware_enabled", "{}", r.text);

    // I²C：内核已登记的地址和范围外的地址被拒。
    let r = add(json!({"kind": "i2c", "controller": bus, "address": 0x34, "name": "pmic"})).await;
    assert_eq!(r.code(), "hardware_refused");
    assert!(r.text.contains("电源管理芯片"), "{}", r.text);
    let r = add(json!({"kind": "i2c", "controller": bus, "address": 0x03, "name": "low"})).await;
    assert_eq!(r.code(), "hardware_refused");
    let r = add(json!({"kind": "i2c", "controller": bus, "address": 0x44, "name": "thermo"})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(r.body["detail"].as_str().unwrap().contains("0x44"));

    // 授权给运行中的实例后接通；最近操作可以查看。
    let v = c.create("车间", json!({"start": true})).await;
    let id = v["id"].as_str().unwrap().to_string();
    if let Some(op) = v["operation"]["id"].as_str() {
        c.wait_op(op).await;
    }
    assert_eq!(grant(&c, "pump", &id).await.status, StatusCode::OK);
    common::eventually(|| async {
        fake()
            .events()
            .iter()
            .any(|e| e.starts_with("inject ") && e.ends_with(" pump"))
    })
    .await;
    common::eventually(|| async {
        c.get("/api/hardware/pump/activity").await.body["connected"] == true
    })
    .await;
    let a = c.get("/api/hardware/pump/activity").await.body;
    assert!(a["ops"].as_array().unwrap().is_empty(), "{a}");
    let a = c.get("/api/hardware/thermo/activity").await.body;
    assert_eq!(a["connected"], false);
    // 虚拟机实例不由节点弹出。
    let r = c.post("/api/hardware/pump/eject", json!({})).await;
    assert_eq!(r.code(), "hardware_eject_vm", "{}", r.text);
}

/// A114：U 盘挂进容器、弹出、换代或重新授权后再接通（24 第 4 批）。
#[tokio::test(flavor = "multi_thread")]
async fn a114_usb_disk_mount_and_eject() {
    use agent_os::hardware::host::fake;
    // 弹出只对容器：实例用容器方式。
    let h = Harness::with(Opts {
        runtime_extra: "isolation = [\"container\"]".into(),
        ..Default::default()
    })
    .await;
    let c = h.admin().await;
    let list = c.get("/api/nodes/local/hardware").await.body;
    let disk = device(&list, |d| d["label"] == "USB 存储")["id"]
        .as_str()
        .unwrap()
        .to_string();
    let meter = device(&list, |d| d["serial_tail"] == "4F2A")["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        enable(&c, &disk, "stick", json!({})).await.status,
        StatusCode::OK
    );
    assert_eq!(
        enable(&c, &meter, "gauge", json!({})).await.status,
        StatusCode::OK
    );

    // 没有授权时不能弹出。
    let r = c.post("/api/hardware/stick/eject", json!({})).await;
    assert_eq!(r.code(), "hardware_not_connected", "{}", r.text);

    let v = c.create("采集", json!({"start": true})).await;
    let id = v["id"].as_str().unwrap().to_string();
    if let Some(op) = v["operation"]["id"].as_str() {
        c.wait_op(op).await;
    }
    assert_eq!(grant(&c, "stick", &id).await.status, StatusCode::OK);
    assert_eq!(grant(&c, "gauge", &id).await.status, StatusCode::OK);
    let count = |prefix: &'static str| {
        fake()
            .events()
            .iter()
            .filter(|e| e.starts_with(prefix) && e.ends_with(" stick"))
            .count()
    };
    common::eventually(|| async { count("mount ") == 1 }).await;
    common::eventually(|| async {
        c.get("/api/hardware/gauge/activity").await.body["connected"] == true
    })
    .await;

    // 串口不是 U 盘。
    let r = c.post("/api/hardware/gauge/eject", json!({})).await;
    assert_eq!(r.code(), "hardware_not_storage", "{}", r.text);

    // 弹出：卸载，断开，这一代不再接通。
    let r = c.post("/api/hardware/stick/eject", json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["ejected"], true, "{}", r.text);
    assert_eq!(count("eject "), 1);
    common::eventually(|| async {
        c.get("/api/hardware/stick/activity").await.body["connected"] == false
    })
    .await;
    tokio::time::sleep(std::time::Duration::from_secs(6)).await;
    assert_eq!(count("mount "), 1, "{:?}", fake().events());
    // 弹出过的不再卸载第二次。
    assert_eq!(count("umount "), 0, "{:?}", fake().events());
    let r = c.post("/api/hardware/stick/eject", json!({})).await;
    assert_eq!(r.code(), "hardware_not_connected");

    // 收回后重新授权：再次接通。
    assert_eq!(
        c.delete(&format!("/api/hardware/stick/grants/{id}"), None)
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(grant(&c, "stick", &id).await.status, StatusCode::OK);
    common::eventually(|| async { count("mount ") == 2 }).await;
    // 收回：卸载后断开。
    assert_eq!(
        c.delete(&format!("/api/hardware/stick/grants/{id}"), None)
            .await
            .status,
        StatusCode::OK
    );
    common::eventually(|| async { count("umount ") == 1 }).await;
    // 先写完并卸载，再拆除设备：断流以后才卸载会丢掉没落盘的内容。
    let at = |prefix: &str| {
        fake()
            .events()
            .iter()
            .rposition(|e| e.starts_with(prefix) && e.contains(" stick"))
    };
    common::eventually(|| async { at("remove ") > at("umount ") }).await;

    // 暂停只是不派发，沙箱和作业还在，U 盘也留着。
    assert_eq!(grant(&c, "stick", &id).await.status, StatusCode::OK);
    common::eventually(|| async { count("mount ") == 3 }).await;
    let store = h.state.store.clone();
    store.set_state(&id, "paused", Some("测试")).unwrap();
    tokio::time::sleep(std::time::Duration::from_secs(6)).await;
    assert_eq!(count("umount "), 1, "{:?}", fake().events());
    // 停止途中也留着，沙箱退出后才断开。
    store.set_state(&id, "stopping", None).unwrap();
    tokio::time::sleep(std::time::Duration::from_secs(6)).await;
    assert_eq!(count("umount "), 1, "{:?}", fake().events());
    store.set_state(&id, "stopped", None).unwrap();
    common::eventually(|| async { count("umount ") == 2 }).await;
    assert_eq!(count("mount "), 3);
}

/// A118：USB/IP 来源的登记、启用、接通和移除（24 第 5 批）。
#[tokio::test(flavor = "multi_thread")]
async fn a118_usbip_source() {
    use agent_os::hardware::host::fake;
    let (port, _srv) = agent_os::hardware::source::fake_server("1-1.2", 0x1234, 0x5678).unwrap();
    let h = Harness::start().await;
    let c = h.admin().await;
    let list = "/api/nodes/local/usbip/list";
    let agent = agent_os::manage::Actor::Agent {
        id: "inst-manager".into(),
        epoch: 1,
    };
    let err = h
        .state
        .ctl
        .list_usbip_devices(&agent, "local", &json!({"host":"127.0.0.1","port":port}))
        .await
        .unwrap_err();
    assert_eq!(err.code, "admin_only");
    for body in [
        json!({"host": "invalid host"}),
        json!({"host":"127.0.0.1","port":0}),
        json!({"host":"127.0.0.1","port":65536}),
    ] {
        let r = c.post(list, body).await;
        assert_eq!(r.code(), "invalid_request", "{}", r.text);
    }
    let r = c.post(list, json!({"host":"127.0.0.1", "port":port})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(
        r.body,
        json!({"items":[{"busid":"1-1.2","vendor":0x1234,"product":0x5678}]})
    );
    // 读取列表不登记，下方第一次添加仍会成功。
    let add = |body: Value| {
        let c = &c;
        async move { c.post("/api/nodes/local/usbip", body).await }
    };
    let r = add(json!({"host": "127.0.0.1", "port": port, "busid": "1-1;rm"})).await;
    assert_eq!(r.code(), "invalid_request", "{}", r.text);
    let r = add(json!({"host": "127.0.0.1", "port": port, "busid": "9-9"})).await;
    assert_eq!(r.code(), "hardware_refused", "{}", r.text);
    let r = add(json!({"host": "127.0.0.1", "port": port, "busid": "1-1.2"})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(
        (r.body["vendor"].as_str(), r.body["product"].as_str()),
        (Some("1234"), Some("5678"))
    );
    let id = r.body["id"].as_str().unwrap().to_string();
    assert!(id.starts_with("usb-"));
    let r = add(json!({"host": "127.0.0.1", "port": port, "busid": "1-1.2"})).await;
    assert_eq!(r.code(), "usbip_exists", "{}", r.text);

    let list = c.get("/api/nodes/local/hardware").await.body;
    let d = device(&list, |d| d["id"] == id.as_str());
    assert_eq!(d["label"], "USB/IP 来源");
    assert_eq!(d["source"]["busid"], "1-1.2");
    let r = enable(&c, &id, "remote-cam", json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.body["kind"], "usb");
    let r = c.delete(&format!("/api/usbip/{id}"), None).await;
    assert_eq!(r.code(), "hardware_enabled", "{}", r.text);

    // 授权给运行中的实例：本机导入来源，再挂入。
    let v = c.create("远程", json!({"start": true})).await;
    let inst = v["id"].as_str().unwrap().to_string();
    if let Some(op) = v["operation"]["id"].as_str() {
        c.wait_op(op).await;
    }
    assert_eq!(grant(&c, "remote-cam", &inst).await.status, StatusCode::OK);
    common::eventually(|| async {
        let ev = fake().events();
        ev.iter().any(|e| e == "attach 1234:5678")
            && ev
                .iter()
                .any(|e| e.starts_with("inject ") && e.ends_with(" remote-cam"))
            && ev.iter().any(|e| e.contains("usbip-source-device"))
    })
    .await;

    // 收回、停用后才能移除。
    assert_eq!(
        c.delete(&format!("/api/hardware/remote-cam/grants/{inst}"), None)
            .await
            .status,
        StatusCode::OK
    );
    common::eventually(|| async {
        fake()
            .events()
            .iter()
            .any(|e| e.starts_with("remove ") && e.ends_with(" remote-cam"))
    })
    .await;
    assert_eq!(
        c.delete("/api/hardware/remote-cam", None).await.status,
        StatusCode::OK
    );
    let r = c.delete(&format!("/api/usbip/{id}"), None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let list = c.get("/api/nodes/local/hardware").await.body;
    assert!(
        !list["devices"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["id"] == id.as_str())
    );
}
