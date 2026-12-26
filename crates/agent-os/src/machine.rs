//! 机器的处理器、内存、磁盘和负载（17）。总管按这些数字选机器，读取时现算，不保存。

use std::path::Path;

use serde::{Deserialize, Serialize};

/// 一台机器此刻的资源。读不到的项为空。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Machine {
    pub cpus: Option<u32>,
    /// 最近一分钟的平均负载。
    pub load: Option<f64>,
    pub memory_mb: Option<u64>,
    pub memory_free_mb: Option<u64>,
    /// 数据目录所在磁盘。
    pub disk_mb: Option<u64>,
    pub disk_free_mb: Option<u64>,
}

fn meminfo(text: &str, key: &str) -> Option<u64> {
    let rest = text.lines().find_map(|l| l.strip_prefix(key))?;
    let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
    Some(kb / 1024)
}

/// 读取本机。`data_dir` 不存在时磁盘两项为空。
pub fn read(data_dir: &Path) -> Machine {
    let mem = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let load = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
    let disk = rustix::fs::statvfs(data_dir).ok();
    let mb = |blocks: u64, size: u64| blocks.saturating_mul(size) / (1024 * 1024);
    Machine {
        cpus: std::thread::available_parallelism()
            .ok()
            .and_then(|n| u32::try_from(n.get()).ok()),
        load: load.split_whitespace().next().and_then(|s| s.parse().ok()),
        memory_mb: meminfo(&mem, "MemTotal:"),
        memory_free_mb: meminfo(&mem, "MemAvailable:"),
        disk_mb: disk.as_ref().map(|d| mb(d.f_blocks, d.f_frsize)),
        disk_free_mb: disk.as_ref().map(|d| mb(d.f_bavail, d.f_frsize)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_meminfo_lines() {
        let t =
            "MemTotal:       16302452 kB\nMemFree:          200 kB\nMemAvailable:    8151226 kB\n";
        assert_eq!(meminfo(t, "MemTotal:"), Some(15920));
        assert_eq!(meminfo(t, "MemAvailable:"), Some(7960));
        assert_eq!(meminfo(t, "SwapTotal:"), None);
    }
}
