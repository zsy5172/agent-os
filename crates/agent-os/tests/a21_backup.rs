//! A21：备份恢复保留链接文本，清理不触碰目标，恢复不沿链接写入，不跨挂载，
//! 宿主上的 setuid 位无效。合成数据；挂载部分只在 root 下运行。

mod common;

use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::*;
use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_agent-os");

fn is_root() -> bool {
    rustix::process::geteuid().is_root()
}

fn cli(cfg: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .arg("--config")
        .arg(cfg)
        .args(args)
        .output()
        .unwrap()
}

fn ok(o: &Output) -> Value {
    assert!(
        o.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    serde_json::from_slice(&o.stdout).unwrap()
}

fn link_text(p: &Path) -> String {
    std::fs::read_link(p)
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

/// 归档里的条目：路径 → (类型, 权限, 链接文本)。
fn archive_entries(file: &Path) -> Vec<(String, char, u32, Option<String>)> {
    let f = std::fs::File::open(file).unwrap();
    let r: Box<dyn Read> = Box::new(zstd::stream::read::Decoder::new(f).unwrap());
    let mut ar = tar::Archive::new(r);
    ar.entries()
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            let path = String::from_utf8_lossy(&e.path_bytes()).into_owned();
            let ty = match e.header().entry_type() {
                tar::EntryType::Directory => 'd',
                tar::EntryType::Symlink => 'l',
                tar::EntryType::Regular => 'f',
                _ => '?',
            };
            let link = e
                .link_name_bytes()
                .map(|b| String::from_utf8_lossy(&b).into_owned());
            (path, ty, e.header().mode().unwrap(), link)
        })
        .collect()
}

struct Fixture {
    h: Harness,
    cfg: PathBuf,
    id: String,
    ws: PathBuf,
    system: PathBuf,
    outside: PathBuf,
    mounted: Option<PathBuf>,
}

async fn fixture() -> Fixture {
    install_provider();
    let h = Harness::start().await;
    let c = h.admin().await;
    // 样本是解开的系统目录，对应容器。
    let v = c
        .create("backup", json!({"runtime": {"isolation": "container"}}))
        .await;
    let id = v["id"].as_str().unwrap().to_string();
    let cfg = h.dir.path().join("agent-os.toml");
    std::fs::write(&cfg, &h.opts_text).unwrap();
    let ws = h.workspace(&id);
    let system = h.dir.path().join("instances").join(&id).join("system");

    // 外部样本：不在任何实例目录里。
    let outside = h.dir.path().join("outside-sample");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("secret"), b"outside").unwrap();

    std::fs::create_dir_all(ws.join("venv/bin")).unwrap();
    std::fs::write(ws.join("venv/bin/python3"), b"#!python\n").unwrap();
    symlink("python3", ws.join("venv/bin/python")).unwrap();
    symlink("missing/file", ws.join("dangling")).unwrap();
    symlink(outside.join("secret"), ws.join("escape")).unwrap();
    symlink("/etc/hostname", ws.join("abs")).unwrap();
    symlink("./a//b/", ws.join("odd")).unwrap();
    std::fs::write(ws.join("notes.txt"), b"keep me").unwrap();
    std::fs::write(ws.join("suid"), b"#!/bin/sh\n").unwrap();
    std::fs::set_permissions(ws.join("suid"), std::fs::Permissions::from_mode(0o4755)).unwrap();

    std::fs::create_dir_all(system.join("usr/bin")).unwrap();
    std::fs::create_dir_all(system.join("etc")).unwrap();
    std::fs::write(system.join("usr/bin/su"), b"su").unwrap();
    std::fs::set_permissions(
        system.join("usr/bin/su"),
        std::fs::Permissions::from_mode(0o4755),
    )
    .unwrap();
    std::fs::write(system.join("etc/hostname"), b"device\n").unwrap();
    symlink("usr/bin", system.join("bin")).unwrap();

    // 嵌套挂载：只在 root 下建立。
    let mounted = is_root().then(|| {
        let src = h.dir.path().join("mount-sample");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("inside.txt"), b"mounted").unwrap();
        std::fs::create_dir(ws.join("mnt")).unwrap();
        rustix::mount::mount_bind(&src, ws.join("mnt")).unwrap();
        src
    });
    Fixture {
        h,
        cfg,
        id,
        ws,
        system,
        outside,
        mounted,
    }
}

#[tokio::test]
async fn a21_backup_restore_keeps_links_and_stays_inside() {
    let f = fixture().await;
    let out = f.h.dir.path().join("inst.tar.zst");
    let secret_mtime = std::fs::metadata(f.outside.join("secret")).unwrap().mtime();

    let sum = ok(&cli(
        &f.cfg,
        &[
            "backup",
            "--instance",
            &f.id,
            "--out",
            out.to_str().unwrap(),
        ],
    ));
    assert_eq!(sum["parts"], json!(["workspace", "system"]));
    assert_eq!(
        std::fs::metadata(&out).unwrap().permissions().mode() & 0o777,
        0o600
    );
    // 已存在时拒绝覆盖。
    let again = cli(
        &f.cfg,
        &[
            "backup",
            "--instance",
            &f.id,
            "--out",
            out.to_str().unwrap(),
        ],
    );
    assert!(!again.status.success());

    let entries = archive_entries(&out);
    assert_eq!(entries[0].0, "agent-os-backup.json");
    let find = |p: &str| entries.iter().find(|e| e.0 == p).cloned();
    for (p, text) in [
        ("workspace/venv/bin/python", "python3".to_string()),
        ("workspace/dangling", "missing/file".into()),
        (
            "workspace/escape",
            f.outside.join("secret").display().to_string(),
        ),
        ("workspace/abs", "/etc/hostname".into()),
        ("workspace/odd", "./a//b/".into()),
        ("system/bin", "usr/bin".into()),
    ] {
        let e = find(p).unwrap_or_else(|| panic!("{p} 不在归档里"));
        assert_eq!(e.1, 'l', "{p}");
        assert_eq!(e.3.as_deref(), Some(text.as_str()), "{p}");
    }
    assert_eq!(find("workspace/suid").unwrap().2, 0o4755);
    assert_eq!(find("system/usr/bin/su").unwrap().2, 0o4755);
    // 外部样本没有被读进归档。
    assert!(!entries.iter().any(|e| e.0.contains("outside-sample")));
    if f.mounted.is_some() {
        assert!(!entries.iter().any(|e| e.0.starts_with("workspace/mnt")));
        let o = cli(
            &f.cfg,
            &[
                "backup",
                "--instance",
                &f.id,
                "--out",
                f.h.dir.path().join("x.tar").to_str().unwrap(),
                "--only",
                "workspace",
            ],
        );
        let s = ok(&o);
        assert_eq!(s["skipped"], 1);
        assert!(String::from_utf8_lossy(&o.stderr).contains("workspace/mnt（mount）"));
    }

    // 改动工作区后恢复。
    std::fs::remove_file(f.ws.join("notes.txt")).unwrap();
    std::fs::write(f.ws.join("new.txt"), b"later").unwrap();
    std::fs::remove_file(f.system.join("usr/bin/su")).unwrap();
    let r = cli(
        &f.cfg,
        &[
            "restore",
            "--instance",
            &f.id,
            "--from",
            out.to_str().unwrap(),
        ],
    );
    if let Some(src) = &f.mounted {
        // 旧工作区里有挂载点：新目录已就位，旧目录留下挂载点，不进入也不删除。
        assert!(!r.status.success());
        let err = String::from_utf8_lossy(&r.stderr);
        assert!(err.contains("旧目录没有删干净"), "{err}");
        assert!(err.contains("挂载点"), "{err}");
        assert_eq!(std::fs::read(src.join("inside.txt")).unwrap(), b"mounted");
        let ws_parent = f.ws.parent().unwrap();
        let old: Vec<PathBuf> = std::fs::read_dir(ws_parent)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".old-")
            })
            .collect();
        assert_eq!(old.len(), 1);
        assert!(old[0].join("mnt/inside.txt").exists());
        rustix::mount::unmount(old[0].join("mnt"), rustix::mount::UnmountFlags::empty()).unwrap();
        agent_os::safefs::remove_tree(&old[0]).unwrap();
        assert_eq!(std::fs::read(src.join("inside.txt")).unwrap(), b"mounted");
    } else {
        ok(&r);
    }

    assert_eq!(std::fs::read(f.ws.join("notes.txt")).unwrap(), b"keep me");
    assert!(!f.ws.join("new.txt").exists());
    assert_eq!(link_text(&f.ws.join("venv/bin/python")), "python3");
    assert_eq!(link_text(&f.ws.join("dangling")), "missing/file");
    assert_eq!(
        link_text(&f.ws.join("escape")),
        f.outside.join("secret").display().to_string()
    );
    assert_eq!(link_text(&f.ws.join("abs")), "/etc/hostname");
    assert_eq!(link_text(&f.ws.join("odd")), "./a//b/");
    assert_eq!(link_text(&f.system.join("bin")), "usr/bin");
    let m = std::fs::metadata(f.ws.join("suid")).unwrap();
    assert_eq!(m.permissions().mode() & 0o7777, 0o4755);
    assert_eq!(
        std::fs::metadata(f.system.join("usr/bin/su"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o4755
    );
    if f.mounted.is_some() {
        // 挂载点本身是空目录，内容没有进入归档。
        assert!(f.ws.join("mnt").is_dir() || !f.ws.join("mnt").exists());
        assert!(!f.ws.join("mnt/inside.txt").exists());
    }
    // 外部样本内容和时间不变。
    assert_eq!(std::fs::read(f.outside.join("secret")).unwrap(), b"outside");
    assert_eq!(
        std::fs::metadata(f.outside.join("secret")).unwrap().mtime(),
        secret_mtime
    );
    // 宿主上的 setuid 位无效：恢复出的目录在 0700 的上级目录之下（数据目录本身由
    // 服务以 0700 新建，测试用的临时目录不算）。
    for p in [
        f.ws.parent().unwrap().to_path_buf(),
        f.system.parent().unwrap().to_path_buf(),
    ] {
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o077,
            0,
            "{}",
            p.display()
        );
    }
    // 没有留下暂存目录。
    for dir in [f.ws.parent().unwrap(), f.system.parent().unwrap()] {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            assert!(
                !n.starts_with(".restore-") && !n.starts_with(".old-"),
                "{n}"
            );
        }
    }

    // 删除工作区：链接只删条目，外部样本不变。
    agent_os::safefs::remove_tree(&f.ws).unwrap();
    assert!(!f.ws.exists());
    assert_eq!(std::fs::read(f.outside.join("secret")).unwrap(), b"outside");
}

fn raw_header(path: &[u8], ty: tar::EntryType, size: u64) -> tar::Header {
    let mut h = tar::Header::new_gnu();
    h.as_gnu_mut().unwrap().name[..path.len()].copy_from_slice(path);
    h.set_entry_type(ty);
    h.set_mode(0o644);
    h.set_size(size);
    h.set_mtime(0);
    h
}

/// 条目：路径、类型（f 文件、d 目录、l 链接、h 硬链接）、内容或链接文本。
type Raw<'a> = (&'a [u8], char, &'a [u8]);

fn hostile_archive(file: &Path, id: &str, ws_id: &str, entries: &[Raw<'_>]) {
    let f = std::fs::File::create(file).unwrap();
    let mut b = tar::Builder::new(f);
    let manifest = serde_json::to_vec(&json!({
        "format": 1, "agent_os": "0", "created_at": "", "instance": id, "name": "x",
        "workspace_id": ws_id, "parts": ["workspace"]
    }))
    .unwrap();
    let mut h = raw_header(
        b"agent-os-backup.json",
        tar::EntryType::Regular,
        manifest.len() as u64,
    );
    h.set_cksum();
    b.append(&h, &manifest[..]).unwrap();
    for (path, ty, data) in entries {
        let (ty, size) = match ty {
            'f' => (tar::EntryType::Regular, data.len() as u64),
            'd' => (tar::EntryType::Directory, 0),
            'l' => (tar::EntryType::Symlink, 0),
            'h' => (tar::EntryType::Link, 0),
            _ => unreachable!(),
        };
        let mut h = raw_header(path, ty, size);
        if matches!(ty, tar::EntryType::Symlink | tar::EntryType::Link) {
            h.as_gnu_mut().unwrap().linkname[..data.len()].copy_from_slice(data);
        }
        h.set_cksum();
        let body: &[u8] = if size > 0 { data } else { &[] };
        b.append(&h, body).unwrap();
    }
    b.finish().unwrap();
}

#[tokio::test]
async fn a21_restore_rejects_escaping_entries() {
    install_provider();
    let h = Harness::start().await;
    let c = h.admin().await;
    let v = c.create("hostile", json!({})).await;
    let id = v["id"].as_str().unwrap().to_string();
    let inst = h.state.store.get_instance(&id).unwrap();
    let cfg = h.dir.path().join("agent-os.toml");
    std::fs::write(&cfg, &h.opts_text).unwrap();
    let ws = h.workspace(&id);
    std::fs::write(ws.join("original"), b"1").unwrap();
    let outside = h.dir.path().join("outside");
    std::fs::create_dir(&outside).unwrap();

    let cases: Vec<(&str, Vec<Raw<'_>>)> = vec![
        ("no-root", vec![]),
        (
            "duplicate-root",
            vec![(b"workspace", 'd', b""), (b"workspace", 'd', b"")],
        ),
        ("dotdot", vec![(b"workspace/../escape", 'f', b"x")]),
        ("absolute", vec![(b"/workspace/x", 'f', b"x")]),
        ("other-part", vec![(b"elsewhere/x", 'f', b"x")]),
        ("hardlink", vec![(b"workspace/h", 'h', b"/etc/passwd")]),
        (
            // 先放指向外部的链接，再往链接下写文件：链接最后才建，文件不会写到外部。
            "through-link",
            vec![
                (b"workspace/x", 'l', outside.to_str().unwrap().as_bytes()),
                (b"workspace/x/evil", 'f', b"x"),
            ],
        ),
        (
            "duplicate",
            vec![(b"workspace/d", 'f', b"1"), (b"workspace/d", 'f', b"2")],
        ),
    ];
    for (name, entries) in cases {
        let file = h.dir.path().join(format!("{name}.tar"));
        hostile_archive(&file, &id, &inst.workspace_id, &entries);
        let r = cli(
            &cfg,
            &[
                "restore",
                "--instance",
                &id,
                "--from",
                file.to_str().unwrap(),
            ],
        );
        assert!(!r.status.success(), "{name} 应被拒绝");
        assert_eq!(std::fs::read(ws.join("original")).unwrap(), b"1", "{name}");
        assert!(
            std::fs::read_dir(&outside).unwrap().next().is_none(),
            "{name}"
        );
        assert!(!h.dir.path().join("escape").exists(), "{name}");
        for e in std::fs::read_dir(ws.parent().unwrap()).unwrap().flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            assert!(!n.starts_with(".restore-"), "{name} 留下了 {n}");
        }
    }

    // 实例 ID 不同时拒绝。
    let file = h.dir.path().join("other.tar");
    hostile_archive(&file, "inst-other", &inst.workspace_id, &[]);
    let r = cli(
        &cfg,
        &[
            "restore",
            "--instance",
            &id,
            "--from",
            file.to_str().unwrap(),
        ],
    );
    assert!(!r.status.success());
    assert!(String::from_utf8_lossy(&r.stderr).contains("inst-other"));
}

/// 虚拟机的系统盘按清单恢复：目标机器上还没有系统盘时也写到 `disk`，不要求先启动一次；
/// 实例的运行方式与备份不符时拒绝，现场不变。
#[tokio::test]
async fn a21_vm_disk_restores_by_the_manifest() {
    install_provider();
    let h = Harness::start().await;
    let c = h.admin().await;
    let v = c
        .create("vm", json!({"runtime": {"isolation": "kvm"}}))
        .await;
    let id = v["id"].as_str().unwrap().to_string();
    let cfg = h.dir.path().join("agent-os.toml");
    std::fs::write(&cfg, &h.opts_text).unwrap();
    let dir = h.dir.path().join("instances").join(&id);
    let img = dir.join("disk/system.img");
    std::fs::create_dir_all(img.parent().unwrap()).unwrap();
    std::fs::write(&img, b"synthetic disk").unwrap();
    std::fs::write(h.workspace(&id).join("notes.txt"), b"keep me").unwrap();
    let out = h.dir.path().join("vm.tar");
    let (id, out) = (id.as_str(), out.to_str().unwrap());
    ok(&cli(&cfg, &["backup", "--instance", id, "--out", out]));

    // 换了机器：实例目录是空的。
    std::fs::remove_dir_all(&dir).unwrap();
    ok(&cli(&cfg, &["restore", "--instance", id, "--from", out]));
    assert_eq!(std::fs::read(&img).unwrap(), b"synthetic disk");
    assert!(!dir.join("system").exists());

    // 实例改成了容器：不恢复系统部分，工作区仍可单独恢复。
    let inst = c.get(&format!("/api/instances/{id}")).await.body;
    let r = c
        .patch(
            id,
            inst["config_rev"].as_i64().unwrap(),
            json!({"runtime": {"isolation": "container"}}),
        )
        .await;
    assert_eq!(r.status, reqwest::StatusCode::OK, "{}", r.text);
    h.state.store.apply_pending_runtime(id).unwrap();
    let r = cli(&cfg, &["restore", "--instance", id, "--from", out]);
    assert!(!r.status.success());
    let e = String::from_utf8_lossy(&r.stderr);
    assert!(
        e.contains("虚拟机的系统盘") && e.contains("--only workspace"),
        "{e}"
    );
    assert_eq!(std::fs::read(&img).unwrap(), b"synthetic disk");
    std::fs::write(h.workspace(id).join("notes.txt"), b"changed").unwrap();
    ok(&cli(
        &cfg,
        &[
            "restore",
            "--instance",
            id,
            "--from",
            out,
            "--only",
            "workspace",
        ],
    ));
    assert_eq!(
        std::fs::read(h.workspace(id).join("notes.txt")).unwrap(),
        b"keep me"
    );
}

#[tokio::test]
async fn a21_refuses_running_instance_and_locks() {
    install_provider();
    let h = Harness::start().await;
    let c = h.admin().await;
    let id = c.running("busy").await;
    let cfg = h.dir.path().join("agent-os.toml");
    std::fs::write(&cfg, &h.opts_text).unwrap();
    let out = h.dir.path().join("busy.tar");
    let r = cli(
        &cfg,
        &["backup", "--instance", &id, "--out", out.to_str().unwrap()],
    );
    assert!(!r.status.success());
    assert!(
        String::from_utf8_lossy(&r.stderr).contains("先在管理页停止实例"),
        "{}",
        String::from_utf8_lossy(&r.stderr)
    );
    assert!(!out.exists());

    // 操作锁互斥：持锁时再取失败，释放后可取。
    let inst_dir = h.dir.path().join("instances").join(&id);
    let lock = agent_os::backup::lock_instance(&inst_dir).unwrap();
    let e = agent_os::backup::lock_instance(&inst_dir).unwrap_err();
    assert!(e.to_string().contains("正在备份或恢复"));
    drop(lock);
    agent_os::backup::lock_instance(&inst_dir).unwrap();
}
