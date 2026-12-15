//! 实例网络（05、06）：每代一个网络命名空间，经 CNI `bridge` 插件接入网桥；
//! 宿主访问边界用本项目自己的 iptables 链实现，不改动其他规则。

use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::config::NetworkConfig;

pub struct Network {
    cfg: NetworkConfig,
    netns_dir: PathBuf,
    ipam_dir: PathBuf,
    rules: tokio::sync::OnceCell<()>,
}

#[derive(Debug, Clone)]
pub struct NetInfo {
    pub netns: PathBuf,
    pub address: Option<String>,
}

impl Network {
    pub fn new(cfg: &NetworkConfig, data_dir: &Path) -> Self {
        Self {
            cfg: cfg.clone(),
            netns_dir: data_dir.join("netns"),
            ipam_dir: data_dir.join("cni-ipam"),
            rules: tokio::sync::OnceCell::new(),
        }
    }

    pub fn netns_path(&self, runsc_id: &str) -> PathBuf {
        self.netns_dir.join(runsc_id)
    }

    fn cni_config(&self) -> Value {
        json!({
            "cniVersion": "1.0.0",
            "name": "agent-os",
            "type": "bridge",
            "bridge": self.cfg.bridge,
            "isGateway": true,
            "ipMasq": true,
            "hairpinMode": true,
            "ipam": {
                "type": "host-local",
                "ranges": [[{"subnet": self.cfg.subnet.to_string()}]],
                "routes": [{"dst": "0.0.0.0/0"}],
                "dataDir": self.ipam_dir,
            },
        })
    }

    async fn cni(&self, command: &str, runsc_id: &str, netns: &Path) -> Result<Value> {
        let plugin = self.cfg.cni_bin_dir.join("bridge");
        let mut child = Command::new(&plugin)
            .env_clear()
            .env("CNI_COMMAND", command)
            .env("CNI_CONTAINERID", runsc_id)
            .env("CNI_NETNS", netns)
            .env("CNI_IFNAME", "eth0")
            .env("CNI_PATH", &self.cfg.cni_bin_dir)
            .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("无法运行 CNI 插件 {}", plugin.display()))?;
        let mut stdin = child.stdin.take().context("stdin")?;
        stdin
            .write_all(self.cni_config().to_string().as_bytes())
            .await?;
        drop(stdin);
        let out = child.wait_with_output().await?;
        if !out.status.success() {
            bail!(
                "CNI {command} 失败：{}{}",
                String::from_utf8_lossy(&out.stdout).trim(),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(serde_json::from_slice(&out.stdout).unwrap_or(Value::Null))
    }

    /// 建立宿主访问边界（服务内只做一次）。
    async fn ensure_rules(&self) -> Result<()> {
        self.rules
            .get_or_try_init(|| async {
                let subnet = self.cfg.subnet.to_string();
                let input: Vec<Vec<String>> = vec![
                    args(&[
                        "-s",
                        &subnet,
                        "-m",
                        "conntrack",
                        "--ctstate",
                        "ESTABLISHED,RELATED",
                        "-j",
                        "ACCEPT",
                    ]),
                    args(&["-s", &subnet, "-p", "udp", "--dport", "67", "-j", "ACCEPT"]),
                    args(&["-s", &subnet, "-p", "udp", "--dport", "53", "-j", "ACCEPT"]),
                    args(&["-s", &subnet, "-p", "tcp", "--dport", "53", "-j", "ACCEPT"]),
                    args(&["-s", &subnet, "-j", "DROP"]),
                ];
                let forward: Vec<Vec<String>> =
                    vec![args(&["-s", &subnet, "-d", "169.254.0.0/16", "-j", "DROP"])];
                chain("INPUT", "AOS-INPUT", &input).await?;
                chain("FORWARD", "AOS-FORWARD", &forward).await?;
                Ok::<(), anyhow::Error>(())
            })
            .await?;
        Ok(())
    }

    /// 为本代建立命名空间并接入网桥。
    pub async fn setup(&self, runsc_id: &str) -> Result<NetInfo> {
        self.ensure_rules().await?;
        std::fs::create_dir_all(&self.netns_dir)?;
        std::fs::create_dir_all(&self.ipam_dir)?;
        let path = self.netns_path(runsc_id);
        create_netns(&path)?;
        match self.cni("ADD", runsc_id, &path).await {
            Ok(v) => {
                let address = v["ips"][0]["address"]
                    .as_str()
                    .map(|a| a.split('/').next().unwrap_or(a).to_string());
                Ok(NetInfo {
                    netns: path,
                    address,
                })
            }
            Err(e) => {
                remove_netns(&path);
                Err(e)
            }
        }
    }

    /// 停止后释放地址并删除命名空间。
    pub async fn teardown(&self, runsc_id: &str) {
        let path = self.netns_path(runsc_id);
        if !path.exists() {
            return;
        }
        if let Err(e) = self.cni("DEL", runsc_id, &path).await {
            tracing::warn!("{e:#}");
        }
        remove_netns(&path);
    }
}

fn args(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

async fn iptables(a: &[String]) -> Result<bool> {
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

/// 建立（或清空后重建）本项目的链，并确保上级链跳转到它。
async fn chain(parent: &str, name: &str, rules: &[Vec<String>]) -> Result<()> {
    let _ = iptables(&args(&["-N", name])).await?;
    if !iptables(&args(&["-F", name])).await? {
        bail!("无法清空 iptables 链 {name}");
    }
    for r in rules {
        let mut a = args(&["-A", name]);
        a.extend(r.iter().cloned());
        if !iptables(&a).await? {
            bail!("无法添加 iptables 规则到 {name}");
        }
    }
    if !iptables(&args(&["-C", parent, "-j", name])).await?
        && !iptables(&args(&["-I", parent, "1", "-j", name])).await?
    {
        bail!("无法把 {parent} 接到 {name}");
    }
    Ok(())
}

/// 在新线程里 `unshare(CLONE_NEWNET)`，把该线程的网络命名空间绑定挂载到 `path`。
fn create_netns(path: &Path) -> Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("无法创建 {}", path.display()))?;
    let p = path.to_path_buf();
    let res = std::thread::spawn(move || -> Result<()> {
        // SAFETY: 只取消共享网络命名空间，不影响文件表、内存或凭据；
        // 这个线程专门用来挂载命名空间，随后即退出。
        unsafe { rustix::thread::unshare_unsafe(rustix::thread::UnshareFlags::NEWNET) }
            .context("unshare(CLONE_NEWNET)")?;
        rustix::mount::mount_bind("/proc/thread-self/ns/net", &p).context("绑定网络命名空间")?;
        Ok(())
    })
    .join()
    .map_err(|_| anyhow::anyhow!("命名空间线程异常"))?;
    if let Err(e) = res {
        let _ = std::fs::remove_file(path);
        return Err(e);
    }
    Ok(())
}

fn remove_netns(path: &Path) {
    let _ = rustix::mount::unmount(path, rustix::mount::UnmountFlags::DETACH);
    let _ = std::fs::remove_file(path);
}
