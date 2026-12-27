//! 离线轮换只对临时数据目录执行，不联系推送服务。
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

#[test]
fn rotates_vapid_without_printing_or_removing_other_data() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    fs::create_dir(&data).unwrap();
    let config = dir.path().join("agent-os.toml");
    fs::write(
        &config,
        format!(
            "[runtime]\ndata_dir = {:?}\ndriver = \"sim\"\nbase_systems = [\"debian-13\"]\n\n[[model_connections]]\nname = \"test\"\nmodels = [\"dummy\"]\n",
            data
        ),
    ).unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(data.join("untouched"), b"sentinel").unwrap();
    let invoke = || {
        Command::new(env!("CARGO_BIN_EXE_agent-os"))
            .arg("--config")
            .arg(&config)
            .args(["admin", "push", "rotate-keys"])
            .output()
            .unwrap()
    };
    let first = invoke();
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let path = data.join("admin-push/vapid.key");
    let before = fs::read_to_string(&path).unwrap();
    let key: webpush::VapidKey = before.parse().unwrap();
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(!String::from_utf8_lossy(&first.stdout).contains(&before));
    assert!(!String::from_utf8_lossy(&first.stderr).contains(&before));

    let lock = fs::OpenOptions::new()
        .write(true)
        .open(data.join("agent-os.lock"))
        .unwrap();
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive).unwrap();
    assert!(!invoke().status.success(), "持锁的 Main 不应被并发轮换");
    assert_eq!(fs::read_to_string(&path).unwrap(), before);
    drop(lock);

    let second = invoke();
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    let after = fs::read_to_string(&path).unwrap();
    let replacement: webpush::VapidKey = after.parse().unwrap();
    assert_ne!(key.public_key(), replacement.public_key());
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(!String::from_utf8_lossy(&second.stdout).contains(&after));
    assert!(!String::from_utf8_lossy(&second.stderr).contains(&after));
    assert_eq!(fs::read(data.join("untouched")).unwrap(), b"sentinel");
    assert_eq!(fs::read_dir(data.join("admin-push")).unwrap().count(), 1);

    // 每次成功的轮换各一条审计，不含密钥。
    let db = agent_os::db::open_sqlite(&data.join("agent-os.db")).unwrap();
    let rows: Vec<(String, String)> = db
        .prepare("SELECT actor, detail FROM admin_audit WHERE action='push.rotate_keys'")
        .unwrap()
        .query_map((), |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(rows, vec![("cli".into(), "{}".into()); 2]);
}
