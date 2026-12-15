// Standalone smoke test. Run only on a disposable test host with prepared OCI bundles.
use std::{env, process::Command, thread};
fn call(args: &[&str]) -> String {
    let mut cmd = Command::new("runsc");
    cmd.args(["--platform=systrap", "--network=none", "--ignore-cgroups"])
        .arg(format!(
            "--root={}/state",
            env::current_dir().unwrap().display()
        ))
        .args(args);
    if args[0] == "run" {
        assert!(cmd.status().unwrap().success(), "{args:?}");
        return String::new();
    }
    let o = cmd.output().unwrap();
    assert!(
        o.status.success(),
        "{args:?}: {} {}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8(o.stdout).unwrap().trim().to_owned()
}
fn start(id: &str) {
    call(&[
        "run",
        "--detach",
        "--bundle",
        env::current_dir().unwrap().join(id).to_str().unwrap(),
        id,
    ]);
}
fn exec(id: &str, s: &str) -> String {
    call(&["exec", id, "/bin/sh", "-ec", s])
}
fn remove(id: &str) {
    call(&["delete", "--force", id]);
}
fn main() {
    let ids = ["lab-a", "lab-b"];
    println!("controller pid={}", std::process::id());
    for id in ids {
        start(id);
    }
    let handles = ids.map(|id| thread::spawn(move || {
        let out = exec(id, "test \"$(id -u)\" = 0; test ! -e /workspace/key; test ! -e /host-only; hostname > /workspace/key; hostname > /tmp/live; sleep 1; cat /workspace/key");
        assert_eq!(out, id);
    }));
    for h in handles {
        h.join().unwrap();
    }
    for id in ids {
        assert_eq!(
            exec(id, "cat /workspace/key /tmp/live"),
            format!("{id}\n{id}")
        );
    }
    println!("PASS two simultaneous sandboxes, root, distinct /workspace and /tmp");
    remove(ids[0]);
    assert_eq!(exec(ids[1], "cat /tmp/live"), ids[1]);
    start(ids[0]);
    assert_eq!(
        exec(ids[0], "test ! -e /tmp/live; cat /workspace/key"),
        ids[0]
    );
    assert_eq!(exec(ids[1], "cat /tmp/live"), ids[1]);
    println!("PASS B remains live while A is recreated, A workspace survives");
    for id in ids {
        remove(id);
    }
}
