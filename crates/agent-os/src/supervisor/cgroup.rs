//! gVisor 的 `runsc-fd-parking` 进程留在服务 cgroup 里，systemd 每次停止或重启服务都报
//! 残留进程。把它移到 `/agent-os/fd-parking`（Runtime 实现记录“runsc 调用”）。

use std::io;
use std::path::Path;

/// 进程名（`comm`，最多 15 个字符）以此开头的进程会被移走。
const PREFIX: &str = "runsc-fd-park";
/// 移入的 cgroup，相对 cgroup v2 根目录。
const PARKING: &str = "agent-os/fd-parking";

/// 把 `own` 所在 cgroup 里的 fd-parking 进程移到 [`PARKING`]，返回移动的个数。
/// `proc_root`、`cgroup_root` 平时是 `/proc` 和 `/sys/fs/cgroup`，测试时换成临时目录。
/// 不是 cgroup v2 时什么也不做。
pub fn park_fd_helpers(proc_root: &Path, cgroup_root: &Path, own: u32) -> io::Result<usize> {
    if !cgroup_root.join("cgroup.controllers").exists() {
        return Ok(0);
    }
    let text = std::fs::read_to_string(proc_root.join(own.to_string()).join("cgroup"))?;
    let Some(rel) = text.lines().find_map(|l| l.strip_prefix("0::")) else {
        return Ok(0);
    };
    let rel = rel.trim().trim_start_matches('/');
    let parking = cgroup_root.join(PARKING);
    if rel.is_empty() || cgroup_root.join(rel) == parking {
        return Ok(0);
    }
    let procs = std::fs::read_to_string(cgroup_root.join(rel).join("cgroup.procs"))?;
    let targets: Vec<u32> = procs
        .lines()
        .filter_map(|l| l.trim().parse::<u32>().ok())
        .filter(|&pid| pid != own)
        .filter(|pid| {
            std::fs::read_to_string(proc_root.join(pid.to_string()).join("comm"))
                .is_ok_and(|c| c.trim_end().starts_with(PREFIX))
        })
        .collect();
    if targets.is_empty() {
        return Ok(0);
    }
    std::fs::create_dir_all(&parking)?;
    let dest = parking.join("cgroup.procs");
    let mut moved = 0;
    for pid in targets {
        // cgroup.procs 每次写入只接受一个进程号。
        match std::fs::write(&dest, pid.to_string()) {
            Ok(()) => moved += 1,
            Err(e) => tracing::warn!(pid, "无法移动 runsc-fd-parking 进程：{e}"),
        }
    }
    Ok(moved)
}

/// 在本机上移动，失败只记日志。
pub fn park_fd_helpers_here() {
    match park_fd_helpers(
        Path::new("/proc"),
        Path::new("/sys/fs/cgroup"),
        std::process::id(),
    ) {
        Ok(0) => {}
        Ok(n) => tracing::debug!("已把 {n} 个 runsc-fd-parking 进程移出服务的 cgroup"),
        Err(e) => tracing::warn!("无法检查服务 cgroup 里的 runsc-fd-parking 进程：{e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(p: &Path, s: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    }

    #[test]
    fn moves_only_fd_parking_out_of_the_service_cgroup() {
        let d = tempfile::tempdir().unwrap();
        let (proc_root, cg) = (d.path().join("proc"), d.path().join("cg"));
        write(&cg.join("cgroup.controllers"), "cpu memory pids\n");
        let svc = cg.join("system.slice/agent-os.service");
        write(&svc.join("cgroup.procs"), "10\n11\n12\n13\n");
        for (pid, comm) in [
            (10, "agent-os"),
            (11, "runsc-fd-parkin"),
            (12, "codex"),
            (13, "runsc-fd-parkin"),
        ] {
            write(
                &proc_root.join(format!("{pid}/cgroup")),
                "0::/system.slice/agent-os.service\n",
            );
            write(&proc_root.join(format!("{pid}/comm")), &format!("{comm}\n"));
        }
        assert_eq!(park_fd_helpers(&proc_root, &cg, 10).unwrap(), 2);
        // 临时目录里的 cgroup.procs 是普通文件：最后一次写入的进程号留在里面。
        assert_eq!(
            std::fs::read_to_string(cg.join(PARKING).join("cgroup.procs")).unwrap(),
            "13"
        );
        // 只有服务自己和其他子进程时什么也不做。
        write(&svc.join("cgroup.procs"), "10\n12\n");
        std::fs::remove_dir_all(cg.join(PARKING)).unwrap();
        assert_eq!(park_fd_helpers(&proc_root, &cg, 10).unwrap(), 0);
        assert!(!cg.join(PARKING).exists());
    }

    #[test]
    fn without_cgroup_v2_does_nothing() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(park_fd_helpers(d.path(), d.path(), 1).unwrap(), 0);
    }
}
