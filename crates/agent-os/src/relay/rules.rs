//! 截获端的宿主规则（20，第 5 批）：三条本项目的链，用 `iptables-restore --noflush`
//! 整条原子替换。见 docs/implementation/nodes.md 的“宿主规则”。

use std::net::Ipv4Addr;
use std::process::Stdio;

use anyhow::{Context, Result, bail};
use ipnet::IpNet;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

pub const FORWARD: &str = "AOS-RELAY-FORWARD";
pub const INPUT: &str = "AOS-RELAY-INPUT";
pub const PRE: &str = "AOS-RELAY-PRE";

/// 规则的输入。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub bridge: String,
    pub local: IpNet,
    pub gateway: Ipv4Addr,
    pub port: u16,
    /// 全部远端受管子网：拒绝转发。
    pub blocked: Vec<IpNet>,
    /// 截获的子网（监听正常时）：放行和重定向。
    pub intercept: Vec<IpNet>,
}

/// filter 表：转发拒绝和受限放行。
pub fn filter(p: &Plan) -> String {
    let mut s = String::from("*filter\n");
    s += &format!(":{FORWARD} - [0:0]\n:{INPUT} - [0:0]\n");
    for b in &p.blocked {
        s += &format!("-A {FORWARD} -d {b} -i {} -j DROP\n", p.bridge);
    }
    for i in &p.intercept {
        s += &format!(
            "-A {INPUT} -i {} -s {} -d {}/32 -p tcp -m tcp --dport {} -m conntrack --ctstate DNAT --ctorigdst {i} -j ACCEPT\n",
            p.bridge, p.local, p.gateway, p.port
        );
    }
    s += "COMMIT\n";
    s
}

/// nat 表：截获。`only` 给出时只保留其中的子网（撤掉截获时先换 nat）。
pub fn nat(p: &Plan, only: Option<&[IpNet]>) -> String {
    let mut s = String::from("*nat\n");
    s += &format!(":{PRE} - [0:0]\n");
    for i in &p.intercept {
        if only.is_some_and(|o| !o.contains(i)) {
            continue;
        }
        s += &format!(
            "-A {PRE} -i {} -s {} -d {i} -p tcp -j REDIRECT --to-ports {}\n",
            p.bridge, p.local, p.port
        );
    }
    s += "COMMIT\n";
    s
}

pub async fn restore(payload: &str) -> Result<()> {
    let mut child = Command::new("iptables-restore")
        .args(["-w", "5", "--noflush"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("无法运行 iptables-restore")?;
    let mut stdin = child
        .stdin
        .take()
        .context("iptables-restore 没有标准输入")?;
    stdin.write_all(payload.as_bytes()).await?;
    drop(stdin);
    let out = child.wait_with_output().await?;
    if !out.status.success() {
        bail!(
            "iptables-restore 失败：{}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

async fn iptables(a: &[&str]) -> Result<bool> {
    let st = Command::new("iptables")
        .args(["-w", "5"])
        .args(a)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .context("无法运行 iptables")?;
    Ok(st.success())
}

/// 建立空链（已有时不动）。
pub async fn ensure_chain(table: &str, name: &str) -> Result<()> {
    if !iptables(&["-t", table, "-L", name, "-n"]).await? {
        let _ = iptables(&["-t", table, "-N", name]).await?;
    }
    if !iptables(&["-t", table, "-L", name, "-n"]).await? {
        bail!("无法建立 iptables 链 {table}/{name}");
    }
    Ok(())
}

/// 确保 `parent` 的开头跳转到 `name`。
pub async fn ensure_jump(table: &str, parent: &str, name: &str) -> Result<()> {
    // 虚拟机和容器的启动器各建一次规则，开机时同时进行。先查再插要连在一起，否则会插两遍。
    static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _one = ONE_AT_A_TIME.lock().await;
    ensure_chain(table, name).await?;
    if !iptables(&["-t", table, "-C", parent, "-j", name]).await?
        && !iptables(&["-t", table, "-I", parent, "1", "-j", name]).await?
    {
        bail!("无法把 {table}/{parent} 接到 {name}");
    }
    Ok(())
}

/// 按顺序应用：新增截获时先 filter 再 nat，撤掉时先 nat 再 filter（20）。
pub async fn apply(p: &Plan, previous: &[IpNet]) -> Result<()> {
    ensure_jump("nat", "PREROUTING", PRE).await?;
    // 先撤掉不再截获的子网，再换 filter（拒绝和放行一起），最后加新的截获。
    let keep: Vec<IpNet> = previous
        .iter()
        .filter(|s| p.intercept.contains(s))
        .copied()
        .collect();
    if keep.len() != previous.len() {
        restore(&nat(p, Some(&keep))).await?;
    }
    restore(&filter(p)).await?;
    restore(&nat(p, None)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> Plan {
        Plan {
            bridge: "aos0".into(),
            local: "10.90.1.0/24".parse().unwrap(),
            gateway: "10.90.1.1".parse().unwrap(),
            port: 7790,
            blocked: vec![
                "10.90.2.0/24".parse().unwrap(),
                "10.90.3.0/24".parse().unwrap(),
            ],
            intercept: vec!["10.90.2.0/24".parse().unwrap()],
        }
    }

    #[test]
    fn drop_covers_all_remote_and_accept_only_intercepted() {
        let f = filter(&plan());
        assert!(f.contains("-A AOS-RELAY-FORWARD -d 10.90.2.0/24 -i aos0 -j DROP"));
        assert!(f.contains("-A AOS-RELAY-FORWARD -d 10.90.3.0/24 -i aos0 -j DROP"));
        assert_eq!(f.matches("-j ACCEPT").count(), 1, "{f}");
        assert!(f.contains("--ctstate DNAT --ctorigdst 10.90.2.0/24"), "{f}");
        assert!(
            f.contains("-d 10.90.1.1/32 -p tcp -m tcp --dport 7790"),
            "{f}"
        );
        let n = nat(&plan(), None);
        assert_eq!(n.matches("REDIRECT").count(), 1, "{n}");
        assert!(n.contains(
            "-i aos0 -s 10.90.1.0/24 -d 10.90.2.0/24 -p tcp -j REDIRECT --to-ports 7790"
        ));
        assert_eq!(nat(&plan(), Some(&[])).matches("REDIRECT").count(), 0);
    }

    /// 在新的网络命名空间里实际应用（需要 root、unshare 和 iptables，否则跳过）。
    #[test]
    fn applies_in_a_fresh_netns() {
        let ok = std::process::Command::new("unshare")
            .args(["-n", "iptables", "-S"])
            .output()
            .is_ok_and(|o| o.status.success());
        if !ok {
            eprintln!("跳过：没有 unshare 或 iptables 权限");
            return;
        }
        let p = plan();
        let mut empty = p.clone();
        empty.intercept.clear();
        let script = format!(
            "set -e
iptables -t nat -N {PRE}; iptables -t nat -I PREROUTING 1 -j {PRE}
for i in 1 2; do printf '%s' \"$F\" | iptables-restore --noflush; printf '%s' \"$N\" | iptables-restore --noflush; done
iptables-save
echo ----
printf '%s' \"$N0\" | iptables-restore --noflush
printf '%s' \"$F0\" | iptables-restore --noflush
iptables-save"
        );
        let out = std::process::Command::new("unshare")
            .args(["-n", "sh", "-c", &script])
            .env("F", filter(&p))
            .env("N", nat(&p, None))
            .env("F0", filter(&empty))
            .env("N0", nat(&empty, None))
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "{text}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let (first, second) = text.split_once("----").unwrap();
        assert_eq!(first.matches("REDIRECT").count(), 1, "{first}");
        assert_eq!(first.matches("-j ACCEPT").count(), 1, "{first}");
        assert_eq!(first.matches("-j DROP").count(), 2, "{first}");
        assert_eq!(second.matches("REDIRECT").count(), 0, "{second}");
        assert_eq!(second.matches("-j ACCEPT").count(), 0, "{second}");
        assert_eq!(second.matches("-j DROP").count(), 2, "{second}");
    }

    /// 几处同时建立同一条跳转，只插入一次（需要 root 和 iptables，否则跳过）。
    #[test]
    fn jump_is_inserted_once_when_ensured_concurrently() {
        let t = std::thread::spawn(|| {
            // SAFETY: 不涉及指针；只影响这个线程和它启动的命令。
            if unsafe { libc::unshare(libc::CLONE_NEWNET) } != 0 {
                return eprintln!("跳过：不能新建网络命名空间");
            }
            let list = || {
                std::process::Command::new("iptables")
                    .args(["-S", "FORWARD"])
                    .output()
            };
            if !list().is_ok_and(|o| o.status.success()) {
                return eprintln!("跳过：没有 iptables 权限");
            }
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let all = (0..6).map(|_| ensure_jump("filter", "FORWARD", "AOS-FORWARD"));
                    for r in futures::future::join_all(all).await {
                        r.unwrap();
                    }
                });
            let text = String::from_utf8(list().unwrap().stdout).unwrap();
            assert_eq!(text.matches("-j AOS-FORWARD").count(), 1, "{text}");
        });
        t.join().unwrap();
    }
}
