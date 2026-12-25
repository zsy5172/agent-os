//! USB 网卡进实例（24）。网卡没有设备文件，驱动又在 B 的内核里，所以容器的网卡会先出现在
//! 宿主上，要移进容器的网络命名空间。容器和虚拟机里都用硬件名称作网卡名。

use std::io;
use std::path::Path;
use std::process::{Command, Stdio};

/// 网卡名最长 15 字节。
const MAX_NAME: usize = 15;
/// 一台设备有几块网卡，或名字已被占用时，最多试到这个后缀。
const MAX_SUFFIX: u32 = 9;

/// 依次尝试的网卡名：硬件名称，然后加 `-2`、`-3`……
fn names(hardware: &str) -> impl Iterator<Item = String> {
    (1..=MAX_SUFFIX).map(move |i| {
        let tail = if i == 1 {
            String::new()
        } else {
            format!("-{i}")
        };
        let head: String = hardware.chars().take(MAX_NAME - tail.len()).collect();
        format!("{}{tail}", head.trim_end_matches('-'))
    })
}

fn run(cmd: &str, args: &[&str]) -> io::Result<()> {
    let out = Command::new(cmd)
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| io::Error::new(e.kind(), format!("无法运行 {cmd}：{e}")))?;
    if out.status.success() {
        return Ok(());
    }
    let e = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let kind = if e.contains("File exists") {
        io::ErrorKind::AlreadyExists
    } else {
        io::ErrorKind::Other
    };
    Err(io::Error::new(
        kind,
        format!("{cmd} {}：{e}", args.join(" ")),
    ))
}

/// 试各个名字，直到不与已有的网卡重名。
fn first_free(hardware: &str, mut f: impl FnMut(&str) -> io::Result<()>) -> io::Result<String> {
    let mut last = io::Error::other("没有可用的网卡名");
    for n in names(hardware) {
        match f(&n) {
            Ok(()) => return Ok(n),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => last = e,
            Err(e) => return Err(e),
        }
    }
    Err(last)
}

/// 虚拟机里：改成硬件名称。返回新的网卡名。
pub fn rename(nic: &str, hardware: &str) -> io::Result<String> {
    run("ip", &["link", "set", "dev", nic, "down"])?;
    first_free(hardware, |n| {
        run("ip", &["link", "set", "dev", nic, "name", n])
    })
}

/// 把宿主上的网卡移进进程 `pid` 的网络命名空间。返回它在里面的名字。
pub fn move_into(nic: &str, hardware: &str, pid: u32) -> io::Result<String> {
    let pid = pid.to_string();
    run("ip", &["link", "set", "dev", nic, "down"])?;
    // 无线网卡只能连同它的 phy 一起移。
    let phy = Path::new("/sys/class/net").join(nic).join("phy80211/name");
    if let Ok(phy) = std::fs::read_to_string(phy) {
        run("iw", &["phy", phy.trim(), "set", "netns", &pid])?;
        let ns = format!("--net=/proc/{pid}/ns/net");
        return first_free(hardware, |n| {
            run(
                "nsenter",
                &[&ns, "ip", "link", "set", "dev", nic, "name", n],
            )
        });
    }
    first_free(hardware, |n| {
        run("ip", &["link", "set", "dev", nic, "netns", &pid, "name", n])
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interface_names_fit() {
        let first = |h: &str, n: usize| names(h).nth(n).unwrap();
        assert_eq!(first("lan", 0), "lan");
        assert_eq!(first("lan", 1), "lan-2");
        assert_eq!(first("a-very-long-hardware-name", 0), "a-very-long-har");
        assert_eq!(first("a-very-long-hardware-name", 1), "a-very-long-h-2");
        // 截断处的连字符去掉。
        assert_eq!(first("twelve-chars-x", 1), "twelve-chars-2");
        for h in ["lan", &"x".repeat(32)] {
            assert!(names(h).all(|n| (1..=MAX_NAME).contains(&n.len())));
        }
    }

    #[test]
    fn tries_the_next_name_only_when_taken() {
        let taken = |n: &str| match n {
            "lan" | "lan-2" => Err(io::Error::from(io::ErrorKind::AlreadyExists)),
            _ => Ok(()),
        };
        assert_eq!(first_free("lan", taken).unwrap(), "lan-3");
        assert_eq!(first_free("usb", taken).unwrap(), "usb");
        let mut tried = 0;
        let r = first_free("lan", |_| {
            tried += 1;
            Err(io::Error::other("网卡已不在"))
        });
        assert!(r.is_err());
        assert_eq!(tried, 1);
    }
}
