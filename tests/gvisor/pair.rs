// Disposable CI only. Host Docker launches runsc, never mounted in the sandboxes.
use std::{env, process::Command, thread};
fn docker(args: &[&str]) -> String {
    let out = Command::new("docker").args(args).output().unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}
fn exec(id: &str, script: &str) -> String {
    docker(&["exec", id, "bash", "-ec", script])
}
fn launch(id: &str) {
    let p = env::current_dir().unwrap().join(id);
    docker(&[
        "run",
        "-d",
        "--runtime=runsc-lab",
        "--name",
        id,
        "--hostname",
        id,
        "--network=none",
        "--cgroupns=private",
        "--security-opt",
        "writable-cgroups=true",
        "--security-opt",
        "seccomp=unconfined",
        "--cap-add",
        "SYS_ADMIN",
        "--cap-add",
        "NET_ADMIN",
        "--cap-add",
        "SYS_PTRACE",
        "--tmpfs",
        "/run",
        "--tmpfs",
        "/tmp",
        "--tmpfs",
        "/var/lib/docker:rw,exec",
        "--tmpfs",
        "/var/lib/containerd:rw,exec",
        "-v",
        &format!("{}:/workspace", p.display()),
        "lab-systemd",
    ]);
    exec(id, "for i in {1..30}; do if systemctl is-active --quiet dbus.service; then break; fi; sleep 1; done; systemctl start docker; docker info >/dev/null");
}
fn main() {
    let names = ["alpha", "beta"];
    println!("Rust pair controller PID {}", std::process::id());
    let handles=names.map(|id|thread::spawn(move||{
        std::fs::create_dir(id).unwrap();
        launch(id);
        assert!(exec(id,include_str!("nested.sh")).contains("PASS inner pause/unpause and exec"));
        exec(id,r#"docker run --name shared --network=none -d -v /workspace:/out local-probe sleep 300
docker exec shared /busybox sh -c "echo $(hostname) >/out/marker"
echo alive >/tmp/marker"#);
    }));
    for h in handles {
        h.join().unwrap();
    }
    for id in names {
        assert_eq!(exec(id, "docker exec shared /busybox cat /out/marker"), id);
    }
    println!("PASS two independent systemd + Docker sandboxes with the same inner name and path");
    let before = exec("beta", "docker inspect -f '{{.Id}}' shared");
    docker(&["rm", "-f", "alpha"]);
    launch("alpha");
    assert_eq!(
        exec(
            "alpha",
            "test ! -e /tmp/marker; test -z \"$(docker ps -aq)\"; cat /workspace/marker"
        ),
        "alpha"
    );
    assert_eq!(exec("beta", "docker inspect -f '{{.Id}}' shared"), before);
    assert_eq!(
        exec("beta", "docker exec shared /busybox cat /out/marker"),
        "beta"
    );
    println!(
        "PASS recreated alpha with its workspace; beta inner container still serves with same ID"
    );
}
