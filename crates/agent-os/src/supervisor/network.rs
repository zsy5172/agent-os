//! 实例网络（05、06）：每代一个网络命名空间，经 CNI `bridge` 插件接入网桥；
//! 宿主访问边界和出网地址转换用本项目自己的 iptables 链实现，不改动其他规则。

use std::collections::BTreeSet;
use std::os::fd::BorrowedFd;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::config::NetworkConfig;
use crate::relay::rules as relay_rules;
use ipnet::IpNet;

/// CNI 网络名。旧版本由插件建立的地址转换规则在注释里带着它。
const CNI_NAME: &str = "agent-os";

pub struct Network {
    cfg: NetworkConfig,
    netns_dir: PathBuf,
    ipam_dir: PathBuf,
    subnet_file: PathBuf,
    data_dir: PathBuf,
    /// 宿主规则是按哪个网段建立的（网段确定或改变后重建）。
    rules: tokio::sync::Mutex<Option<IpNet>>,
}

/// 本机实例网段的记录文件：Main 确定本机子网后写入，节点确认子网后写入（20）。
pub fn subnet_file(data_dir: &Path) -> PathBuf {
    data_dir.join("network").join("subnet")
}

/// 原子写入网段记录。
pub fn write_subnet(data_dir: &Path, subnet: &IpNet) -> Result<()> {
    let p = subnet_file(data_dir);
    std::fs::create_dir_all(p.parent().expect("parent"))?;
    let tmp = p.with_extension("tmp");
    std::fs::write(&tmp, format!("{subnet}\n"))?;
    std::fs::rename(&tmp, &p)?;
    Ok(())
}

/// 网段的网关：第一个可用地址。
pub fn gateway(subnet: &IpNet) -> Option<std::net::IpAddr> {
    subnet.hosts().next()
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
            subnet_file: subnet_file(data_dir),
            data_dir: data_dir.to_path_buf(),
            rules: tokio::sync::Mutex::new(None),
        }
        .with_relay_port()
    }

    fn with_relay_port(self) -> Self {
        crate::relay::Mesh::for_dir(&self.data_dir).set_port(self.cfg.relay_port);
        self
    }

    /// 当前的实例网段：配置写了就用配置，否则读记录文件。
    pub fn subnet(&self) -> Result<IpNet> {
        if let Some(s) = self.cfg.subnet {
            return Ok(s);
        }
        let text = std::fs::read_to_string(&self.subnet_file)
            .with_context(|| "实例网段还没有确定（Main 未分配本机子网或节点未确认子网）")?;
        text.trim()
            .parse()
            .with_context(|| format!("{} 内容无效", self.subnet_file.display()))
    }

    pub fn netns_path(&self, runtime_id: &str) -> PathBuf {
        self.netns_dir.join(runtime_id)
    }

    fn cni_config(&self, ipam: Value) -> Value {
        json!({
            "cniVersion": "1.0.0",
            "name": CNI_NAME,
            "type": "bridge",
            "bridge": self.cfg.bridge,
            "isGateway": true,
            // 不用插件的 ipMasq：runsc `--network=sandbox` 把地址从命名空间的网卡移进
            // gVisor，插件 DEL 按网卡上的地址删规则，找不到地址就把本代的 nat 规则留在
            // 宿主上，带不带 prevResult 都一样。地址转换由 `ensure_rules` 按网段建立。
            "ipMasq": false,
            "hairpinMode": true,
            "ipam": ipam,
        })
    }

    /// static IPAM：固定地址、网关和默认路由（20）。
    fn static_ipam(subnet: &IpNet, address: &str) -> Result<Value> {
        let ip: std::net::IpAddr = address.parse().context("实例地址无效")?;
        if !subnet.contains(&ip)
            || ip == subnet.network()
            || ip == subnet.broadcast()
            || Some(ip) == gateway(subnet)
        {
            bail!("实例地址 {ip} 不在网段 {subnet} 的可用范围内");
        }
        Ok(json!({
            "type": "static",
            "addresses": [{
                "address": format!("{ip}/{}", subnet.prefix_len()),
                "gateway": gateway(subnet).map(|g| g.to_string()),
            }],
            "routes": [{"dst": "0.0.0.0/0"}],
        }))
    }

    async fn cni(
        &self,
        command: &str,
        runtime_id: &str,
        netns: &Path,
        ipam: Value,
    ) -> Result<Value> {
        let plugin = self.cfg.cni_bin_dir.join("bridge");
        let mut child = Command::new(&plugin)
            .env_clear()
            .env("CNI_COMMAND", command)
            .env("CNI_CONTAINERID", runtime_id)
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
            .write_all(self.cni_config(ipam).to_string().as_bytes())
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

    /// 节点或 Main 重启时，旧实例的网络命名空间和网桥仍然存在。
    pub async fn resume(&self) -> Result<()> {
        self.ensure_rules(&self.subnet()?).await
    }

    /// 建立宿主访问边界（同一网段只做一次），之后交给截获端建立跨节点转发的规则（20）。
    /// 每条链用 `iptables-restore --noflush` 整条替换，替换期间没有规则缺失的间隙。
    async fn ensure_rules(&self, net: &IpNet) -> Result<()> {
        let mut built = self.rules.lock().await;
        if built.as_ref() == Some(net) {
            return Ok(());
        }
        install_host_rules(&self.cfg.bridge, net).await?;
        remove_legacy_masq().await;
        crate::relay::Mesh::for_dir(&self.data_dir)
            .enable(&self.cfg.bridge, *net)
            .await?;
        *built = Some(*net);
        Ok(())
    }

    /// 为本代建立命名空间并以固定地址接入网桥（20）。`userns` 为容器的用户命名空间，
    /// 网络命名空间建在里面；其他运行方式为空。
    pub async fn setup(
        &self,
        runtime_id: &str,
        address: &str,
        userns: Option<BorrowedFd<'_>>,
    ) -> Result<NetInfo> {
        let net = self.subnet()?;
        let ipam = Self::static_ipam(&net, address)?;
        self.ensure_rules(&net).await?;
        std::fs::create_dir_all(&self.netns_dir)?;
        std::fs::create_dir_all(&self.ipam_dir)?;
        let path = self.netns_path(runtime_id);
        create_netns(&path, userns)?;
        let _ = std::fs::write(
            self.netns_dir.join(format!("{runtime_id}.address")),
            address,
        );
        match self.cni("ADD", runtime_id, &path, ipam).await {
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
    pub async fn teardown(&self, runtime_id: &str) {
        let path = self.netns_path(runtime_id);
        if !path.exists() {
            return;
        }
        // DEL 用与 ADD 相同的配置；升级前用 host-local 建立的接口按旧配置删除。
        let addr_file = self.netns_dir.join(format!("{runtime_id}.address"));
        // 这一代的跨节点连接先关闭（20）。
        if let Ok(a) = std::fs::read_to_string(&addr_file)
            && let Ok(ip) = a.trim().parse()
        {
            crate::relay::Mesh::for_dir(&self.data_dir).close_address(ip);
        }
        let ipam = match (std::fs::read_to_string(&addr_file), self.subnet()) {
            (Ok(a), Ok(net)) => Self::static_ipam(&net, a.trim()).ok(),
            _ => None,
        };
        let ipam = ipam.unwrap_or_else(|| {
            json!({
                "type": "host-local",
                "ranges": [[{"subnet": self.subnet().map(|s| s.to_string())
                    .unwrap_or_else(|_| crate::config::LEGACY_SUBNET.to_string())}]],
                "routes": [{"dst": "0.0.0.0/0"}],
                "dataDir": self.ipam_dir,
            })
        });
        if let Err(e) = self.cni("DEL", runtime_id, &path, ipam).await {
            tracing::warn!("{e:#}");
        }
        remove_netns(&path);
        let _ = std::fs::remove_file(addr_file);
    }
}

pub(crate) async fn install_host_rules(bridge: &str, net: &IpNet) -> Result<()> {
    for c in [relay_rules::FORWARD, relay_rules::INPUT] {
        relay_rules::ensure_chain("filter", c).await?;
    }
    relay_rules::restore(&filter_payload(bridge, net)).await?;
    relay_rules::restore(&nat_payload(net)).await?;
    relay_rules::ensure_jump("filter", "INPUT", "AOS-INPUT").await?;
    relay_rules::ensure_jump("filter", "FORWARD", "AOS-FORWARD").await?;
    relay_rules::ensure_jump("nat", "POSTROUTING", "AOS-POSTROUTING").await?;
    Ok(())
}

/// 一次读出本项目的规则，防火墙重载后按需恢复。忽略计数器及其他服务的链。
pub(crate) async fn rules_present(
    bridge: &str,
    net: &IpNet,
    blocked: usize,
    intercept: usize,
) -> Result<bool> {
    let out = Command::new("iptables-save").output().await?;
    if !out.status.success() {
        bail!(
            "iptables-save 失败：{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let host = filter_payload(bridge, net) + &nat_payload(net);
    Ok(["INPUT", "FORWARD", "POSTROUTING"].iter().all(|p| {
        let prefix = format!("-A AOS-{p} ");
        text.contains(&format!("-A {p} -j AOS-{p}\n"))
            && text.matches(&prefix).count() == host.matches(&prefix).count()
    }) && text.contains("-A PREROUTING -j AOS-RELAY-PRE\n")
        && text.matches("-A AOS-RELAY-FORWARD ").count() == blocked
        && text.matches("-A AOS-RELAY-INPUT ").count() == intercept
        && text.matches("-A AOS-RELAY-PRE ").count() == intercept)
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

async fn iptables_output(a: &[String]) -> Result<String> {
    let out = Command::new("iptables")
        .args(["-w", "5"])
        .args(a)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .await
        .context("无法运行 iptables")?;
    if !out.status.success() {
        bail!("iptables {} 失败：{}", a.join(" "), out.status);
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// filter 表：宿主访问边界和转发。来自实例的流量先经截获端的链（20）。
///
/// 宿主可能默认拒绝转发（装了 Docker 就是），所以实例互访、实例主动访问外面和外面的答复由
/// 这里放行，不放行外面主动连进来。去往 Docker 网桥的不管，仍由 Docker 自己的规则决定：它的
/// 容器没有公开的端口靠默认拒绝挡着。
fn filter_payload(bridge: &str, net: &IpNet) -> String {
    format!(
        "*filter
:AOS-INPUT - [0:0]
:AOS-FORWARD - [0:0]
-A AOS-INPUT -s {net} -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
-A AOS-INPUT -s {net} -p udp -m udp --dport 67 -j ACCEPT
-A AOS-INPUT -s {net} -p udp -m udp --dport 53 -j ACCEPT
-A AOS-INPUT -s {net} -p tcp -m tcp --dport 53 -j ACCEPT
-A AOS-INPUT -s {net} -j {input}
-A AOS-INPUT -s {net} -j DROP
-A AOS-FORWARD -s {net} -j {forward}
-A AOS-FORWARD -s {net} -d 169.254.0.0/16 -j DROP
-A AOS-FORWARD -o {bridge} -d {net} -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
-A AOS-FORWARD -i {bridge} -o {bridge} -s {net} -j ACCEPT
-A AOS-FORWARD -o docker0 -j RETURN
-A AOS-FORWARD -o br-+ -j RETURN
-A AOS-FORWARD -i {bridge} -s {net} -j ACCEPT
COMMIT
",
        input = relay_rules::INPUT,
        forward = relay_rules::FORWARD,
    )
}

/// nat 表：与插件的 ipMasq 相同，网段内不转换，组播不转换，其余伪装成宿主地址。
fn nat_payload(net: &IpNet) -> String {
    format!(
        "*nat
:AOS-POSTROUTING - [0:0]
-A AOS-POSTROUTING -s {net} -d {net} -j ACCEPT
-A AOS-POSTROUTING -s {net} ! -d 224.0.0.0/4 -j MASQUERADE
COMMIT
"
    )
}

/// 旧版本由 CNI ipMasq 为某一代建立的一条 POSTROUTING 规则。
#[derive(Debug, PartialEq, Eq)]
struct LegacyMasq {
    source: String,
    id: String,
    chain: String,
}

/// 从 `iptables -t nat -S POSTROUTING` 的输出中找出旧版本 CNI ipMasq 的规则：
/// `-A POSTROUTING -s <地址> -m comment --comment "name: \"agent-os\" id: \"aos-…\"" -j CNI-…`。
/// 只认本项目的网络名和沙箱 ID 前缀，其他程序的规则不动。
fn legacy_masq_rules(listing: &str) -> Vec<LegacyMasq> {
    let marker = format!(" -m comment --comment \"name: \\\"{CNI_NAME}\\\" id: \\\"");
    let plain = |s: &str, extra: &[char]| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || extra.contains(&c))
    };
    listing
        .lines()
        .filter_map(|line| {
            let rest = line.trim_end().strip_prefix("-A POSTROUTING -s ")?;
            let (source, rest) = rest.split_once(&marker)?;
            let (id, chain) = rest.split_once("\\\"\" -j ")?;
            let ok = plain(source, &['.', ':', '/'])
                && id.starts_with("aos-")
                && plain(id, &['-', '_', '.'])
                && chain.starts_with("CNI-")
                && plain(chain, &['-']);
            ok.then(|| LegacyMasq {
                source: source.into(),
                id: id.into(),
                chain: chain.into(),
            })
        })
        .collect()
}

/// 删除旧版本留在宿主上的 CNI ipMasq 规则和它们跳转的链（每停一代留下一组）。
/// 失败只记日志，不影响启动。
async fn remove_legacy_masq() {
    let listing = match iptables_output(&args(&["-t", "nat", "-S", "POSTROUTING"])).await {
        Ok(l) => l,
        Err(e) => {
            tracing::warn!("无法列出 nat 规则，跳过清理旧的地址转换规则：{e:#}");
            return;
        }
    };
    let legacy = legacy_masq_rules(&listing);
    if legacy.is_empty() {
        return;
    }
    let mut chains = BTreeSet::new();
    let mut removed = 0;
    for r in &legacy {
        let comment = format!("name: \"{CNI_NAME}\" id: \"{}\"", r.id);
        let rule = args(&[
            "-t",
            "nat",
            "-D",
            "POSTROUTING",
            "-s",
            &r.source,
            "-m",
            "comment",
            "--comment",
            &comment,
            "-j",
            &r.chain,
        ]);
        if iptables(&rule).await.unwrap_or(false) {
            removed += 1;
            chains.insert(r.chain.clone());
        }
    }
    for c in &chains {
        let _ = iptables(&args(&["-t", "nat", "-F", c])).await;
        let _ = iptables(&args(&["-t", "nat", "-X", c])).await;
    }
    tracing::info!(
        rules = removed,
        found = legacy.len(),
        "已删除旧版本遗留的 CNI 地址转换规则"
    );
}

/// 建一个网络命名空间，绑定挂载到 `path`。没有指定用户命名空间时在新线程里
/// `unshare(CLONE_NEWNET)`。
fn create_netns(path: &Path, userns: Option<BorrowedFd<'_>>) -> Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("无法创建 {}", path.display()))?;
    if let Some(ns) = userns {
        return super::idmap::netns_in(ns, path)
            .inspect_err(|_| {
                let _ = std::fs::remove_file(path);
            })
            .context("在用户命名空间里建立网络命名空间");
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_masq_rules_only_match_this_projects_cni_rules() {
        // `iptables -t nat -S POSTROUTING` 的输出，注释里的引号带反斜杠。
        let listing = r#"-P POSTROUTING ACCEPT
-A POSTROUTING -j AOS-POSTROUTING
-A POSTROUTING -s 172.17.0.0/16 ! -o docker0 -j MASQUERADE
-A POSTROUTING -s 10.89.0.2/32 -m comment --comment "name: \"agent-os\" id: \"aos-inst-64vkzq7fukfd-e1\"" -j CNI-0300b01f45cc402900eb1c17
-A POSTROUTING -s 10.88.0.5/32 -m comment --comment "name: \"podman\" id: \"aos-inst-x-e1\"" -j CNI-aaaaaaaaaaaaaaaaaaaaaaaa
-A POSTROUTING -s 10.89.0.3/32 -m comment --comment "name: \"agent-os\" id: \"7f3c9e\"" -j CNI-bbbbbbbbbbbbbbbbbbbbbbbb
-A POSTROUTING -s 10.89.0.4/32 -m comment --comment "name: \"agent-os\" id: \"aos-inst-a b\"" -j CNI-cccccccccccccccccccccccc
-A POSTROUTING -s 10.89.0.5/32 -m comment --comment "name: \"agent-os\" id: \"aos-inst-y-e2\"" -j MASQUERADE
-A POSTROUTING -s 10.89.0.6/32 -m comment --comment "name: \"agent-os\" id: \"aos-inst-z-e3\"" -j CNI-dddddddddddddddddddddddd
"#;
        assert_eq!(
            legacy_masq_rules(listing),
            vec![
                LegacyMasq {
                    source: "10.89.0.2/32".into(),
                    id: "aos-inst-64vkzq7fukfd-e1".into(),
                    chain: "CNI-0300b01f45cc402900eb1c17".into(),
                },
                LegacyMasq {
                    source: "10.89.0.6/32".into(),
                    id: "aos-inst-z-e3".into(),
                    chain: "CNI-dddddddddddddddddddddddd".into(),
                },
            ]
        );
    }

    /// 宿主边界的两张表能被 iptables-restore 接受，反复应用不重复（需要 root、unshare
    /// 和 iptables，否则跳过）。
    #[test]
    fn host_rules_apply_in_a_fresh_netns() {
        let ok = std::process::Command::new("unshare")
            .args(["-n", "iptables", "-S"])
            .output()
            .is_ok_and(|o| o.status.success());
        if !ok {
            eprintln!("跳过：没有 unshare 或 iptables 权限");
            return;
        }
        let net: IpNet = "10.90.1.0/24".parse().unwrap();
        let script = format!(
            "set -e
iptables -N {i}; iptables -N {f}
for n in 1 2; do printf '%s' \"$F\" | iptables-restore --noflush; printf '%s' \"$N\" | iptables-restore --noflush; done
iptables-save",
            i = relay_rules::INPUT,
            f = relay_rules::FORWARD
        );
        let out = std::process::Command::new("unshare")
            .args(["-n", "sh", "-c", &script])
            .env("F", filter_payload("aos0", &net))
            .env("N", nat_payload(&net))
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "{text}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(text.matches("-j MASQUERADE").count(), 1, "{text}");
        assert_eq!(text.matches("-A AOS-INPUT").count(), 6, "{text}");
        assert_eq!(text.matches("-j AOS-RELAY-INPUT").count(), 1, "{text}");
        assert_eq!(text.matches("-j AOS-RELAY-FORWARD").count(), 1, "{text}");
        // 先拒绝其他节点的子网和元数据地址，再放行；去往 Docker 网桥的在放行之前返回。
        let forward: Vec<&str> = text
            .lines()
            .filter(|l| l.starts_with("-A AOS-FORWARD "))
            .collect();
        assert_eq!(forward.len(), 7, "{text}");
        let at = |s: &str| forward.iter().position(|l| l.contains(s)).unwrap();
        assert_eq!(at("-j AOS-RELAY-FORWARD"), 0, "{text}");
        assert_eq!(at("-d 169.254.0.0/16"), 1, "{text}");
        assert!(at("-o br-+ -j RETURN") < 6 && at("-o docker0 -j RETURN") < 6);
        assert!(forward[6].contains("-i aos0") && forward[6].ends_with("-j ACCEPT"));
    }
}
