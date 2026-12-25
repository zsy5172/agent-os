//! runsc 启动器（05、06）。所有调用都用参数数组，不经 Shell。全局参数固定为
//! `--root <data_dir>/runsc --platform=systrap --overlay2=none`，`run` 另加
//! `--network=none|sandbox --net-raw=false --allow-packet-socket-write=false`。

use std::collections::HashMap;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::Value;
use tokio::process::Command;

use super::launcher::{BridgeIo, ExecIo, Launched, Launcher, SandboxState};
use super::network::Network;
use super::oci::{self, OciParams, TOOLS_MOUNT};
use super::rootfs;
use super::tools::ToolStore;
use super::{DriverError, StartRequest, Stats};
use crate::config::RuntimeConfig;
use crate::store::Network as NetMode;

pub struct RunscLauncher {
    runsc: PathBuf,
    tools_dir: PathBuf,
    images_dir: PathBuf,
    data_dir: PathBuf,
    network: Network,
    tools: ToolStore,
    problem: Option<String>,
    /// 上一次的 CPU 用量样本，用来计算百分比。
    cpu: Mutex<HashMap<String, (u64, Instant)>>,
}

fn fail(e: impl std::fmt::Display) -> DriverError {
    DriverError::Failed(e.to_string())
}

fn mkdir_private(p: &Path) -> std::io::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(p)
}

fn executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

impl RunscLauncher {
    pub fn new(cfg: &RuntimeConfig) -> Self {
        let mut me = Self {
            runsc: cfg.runsc.clone(),
            tools_dir: cfg.tools_dir.clone(),
            images_dir: cfg.images_dir.clone(),
            data_dir: cfg.data_dir.clone(),
            network: Network::new(&cfg.network, &cfg.data_dir),
            tools: ToolStore::new(&cfg.tools_dir, &cfg.data_dir),
            problem: None,
            cpu: Mutex::new(HashMap::new()),
        };
        me.problem = me.check();
        if me.problem.is_none() {
            me.tools.gc();
        }
        me
    }

    /// 宿主检查：runsc 能执行并报告版本，工具目录完整，数据目录可建私有子目录。
    fn check(&self) -> Option<String> {
        match std::process::Command::new(&self.runsc)
            .arg("--version")
            .stdin(Stdio::null())
            .output()
        {
            Ok(o) if o.status.success() => {
                let v = String::from_utf8_lossy(&o.stdout);
                tracing::info!("runsc：{}", v.lines().next().unwrap_or("").trim());
            }
            Ok(o) => {
                return Some(format!(
                    "runsc 无法读取版本：{}",
                    String::from_utf8_lossy(&o.stderr).trim()
                ));
            }
            Err(e) => return Some(format!("无法执行 runsc（{}）：{e}", self.runsc.display())),
        }
        for tool in ["bin/agent", "bin/bash"] {
            let p = self.tools_dir.join(tool);
            if !executable(&p) {
                return Some(format!("工具目录缺少可执行的 {}", p.display()));
            }
        }
        if let Err(e) = mkdir_private(&self.data_dir.join("runsc")) {
            return Some(format!("无法创建 runsc 状态目录：{e}"));
        }
        None
    }

    fn instance_dir(&self, instance: &str) -> PathBuf {
        self.data_dir.join("instances").join(instance)
    }

    fn bundle_dir(&self, instance: &str, runtime_id: &str) -> PathBuf {
        self.instance_dir(instance).join("bundles").join(runtime_id)
    }

    fn base(&self) -> Command {
        let mut c = Command::new(&self.runsc);
        c.arg("--root")
            .arg(self.data_dir.join("runsc"))
            .args([
                "--platform=systrap",
                "--overlay2=none",
                "--in-sandbox-cgroup=v2",
            ])
            .stdin(Stdio::null())
            .kill_on_drop(true);
        c
    }

    async fn output(&self, args: &[&str]) -> std::io::Result<std::process::Output> {
        self.base()
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await
    }

    /// 实例内 `systemctl --no-block poweroff`。只读取退出码，实例输出不能占满宿主
    /// 内存或拖住停机。
    async fn poweroff(&self, id: &str) -> Result<(), DriverError> {
        let mut cmd = self.base();
        cmd.args(["exec", id, "/usr/bin/systemctl", "--no-block", "poweroff"])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let status = tokio::time::timeout(Duration::from_secs(5), cmd.status())
            .await
            .map_err(|_| DriverError::Timeout)?
            .map_err(fail)?;
        if !status.success() && self.state(id).await == SandboxState::Running {
            return Err(fail(format!("实例内关机命令失败：{status}")));
        }
        Ok(())
    }

    async fn state_json(&self, runtime_id: &str) -> Option<Value> {
        let o = self.output(&["state", runtime_id]).await.ok()?;
        if !o.status.success() {
            return None;
        }
        serde_json::from_slice(&o.stdout).ok()
    }

    fn net_state_path(&self, instance: &str, runtime_id: &str) -> PathBuf {
        self.bundle_dir(instance, runtime_id).join("net.json")
    }
}

#[async_trait]
impl Launcher for RunscLauncher {
    fn name(&self) -> &'static str {
        "runsc"
    }

    fn problem(&self) -> Option<String> {
        self.problem.clone()
    }

    async fn launch(&self, req: &StartRequest) -> Result<Launched, DriverError> {
        let inst_dir = self.instance_dir(&req.instance);
        let system = inst_dir.join("system");
        let bundle = self.bundle_dir(&req.instance, &req.runtime_id);
        let logs = inst_dir.join("logs");
        for d in [&inst_dir, &logs, &bundle] {
            mkdir_private(d).map_err(fail)?;
        }
        // 与备份、恢复互斥；锁到本次启动准备完成（backup.md）。
        let _ops = crate::backup::lock_instance(&inst_dir).map_err(|e| fail(format!("{e:#}")))?;
        // 系统目录：首次启动、重建或缺失时从归档建立，并写系统目录标识。标识已是本次
        // 目标代次时不再解包：重建中断后继续时目标可能已经启动过（14）。
        if let Some(m) = rootfs::read_marker(&inst_dir)
            && m.epoch > req.epoch
        {
            return Err(DriverError::Failed(format!(
                "系统目录标识的代次 {} 高于本次目标代次 {}，现场不明，请确认后再启动或重建",
                m.epoch, req.epoch
            )));
        }
        if req.reset_system {
            // 从虚拟机改过来时，旧的系统盘随重建删除（25）。
            let _ = std::fs::remove_dir_all(inst_dir.join("disk"));
        } else {
            rootfs::check_format(&inst_dir, false)
                .map_err(|e| DriverError::Failed(format!("{e:#}")))?;
        }
        if req.reset_system || rootfs::missing(&system) {
            let (images, name, dir, sys, epoch) = (
                self.images_dir.clone(),
                req.runtime.base_system.clone(),
                inst_dir.clone(),
                system.clone(),
                req.epoch,
            );
            tokio::task::spawn_blocking(move || rootfs::prepare(&images, &name, &dir, &sys, epoch))
                .await
                .map_err(fail)?
                .map_err(|e| DriverError::Failed(format!("{e:#}")))?;
        }
        if !req.workspace.exists() {
            mkdir_private(&req.workspace).map_err(fail)?;
        }
        rootfs::check_dir(&system, "系统目录").map_err(|e| fail(format!("{e:#}")))?;
        rootfs::check_dir(&req.workspace, "工作区").map_err(|e| fail(format!("{e:#}")))?;
        rootfs::prepare_etc(&system).map_err(|e| fail(format!("{e:#}")))?;

        let net = match req.runtime.network {
            NetMode::Lan => Some(
                self.network
                    .setup(
                        &req.runtime_id,
                        req.address
                            .as_deref()
                            .ok_or_else(|| fail("联网实例没有固定地址".to_string()))?,
                        None,
                    )
                    .await
                    .map_err(|e| fail(format!("实例网络初始化失败：{e:#}")))?,
            ),
            NetMode::Offline => None,
        };
        // 固定本次启动的工具版本并写进 bundle；写入之前清理不会删除它。版本锁不能
        // 跨越 await，所以整段同步完成。
        let written = (|| -> Result<String, DriverError> {
            let pinned = self.tools.pin().map_err(|e| fail(format!("{e:#}")))?;
            let cfg = oci::config(&OciParams {
                instance: &req.instance,
                epoch: req.epoch,
                runtime_id: &req.runtime_id,
                system: &system,
                workspace: &req.workspace,
                tools_dir: &pinned.dir,
                cpu: req.runtime.cpu,
                memory_mb: req.runtime.memory_mb,
                pids: req.runtime.pids,
                netns: net.as_ref().map(|n| n.netns.as_path()),
            });
            std::fs::write(
                bundle.join("config.json"),
                serde_json::to_vec_pretty(&cfg).map_err(fail)?,
            )
            .map_err(fail)?;
            Ok(pinned.id.clone())
        })();
        let tools = match written {
            Ok(id) => id,
            Err(e) => {
                if net.is_some() {
                    self.network.teardown(&req.runtime_id).await;
                }
                return Err(e);
            }
        };
        if let Some(n) = &net {
            let _ = std::fs::write(
                self.net_state_path(&req.instance, &req.runtime_id),
                serde_json::json!({"address": n.address}).to_string(),
            );
        }
        let log_path = logs.join("runsc.log");
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .map_err(fail)?;
        let start = log.metadata().map(|m| m.len()).unwrap_or(0);
        // 沙箱和 gofer 会继承标准输出和错误输出：两者都写日志文件，不用管道，
        // 否则 `run --detach` 返回后管道永远等不到结束。
        let status = self
            .base()
            .arg(if net.is_some() {
                "--network=sandbox"
            } else {
                "--network=none"
            })
            .arg("--net-raw=false")
            // 05 要求显式关闭，不依赖上游默认值。
            .arg("--allow-packet-socket-write=false")
            .arg("run")
            .arg("--detach")
            .arg("--bundle")
            .arg(&bundle)
            .arg(&req.runtime_id)
            .stdout(log.try_clone().map_err(fail)?)
            .stderr(log)
            .status()
            .await
            .map_err(fail)?;
        if !status.success() {
            if net.is_some() {
                self.network.teardown(&req.runtime_id).await;
            }
            let text = log_since(&log_path, start);
            let tail = String::from_utf8_lossy(&text);
            return Err(fail(format!(
                "runsc run 失败：{}",
                tail.lines()
                    .rfind(|l| !l.trim().is_empty())
                    .unwrap_or("")
                    .trim()
            )));
        }
        // `runsc run` 带出的 fd-parking 进程留在服务 cgroup 里：移走（Runtime“runsc 调用”）。
        super::cgroup::park_fd_helpers_here();
        Ok(Launched {
            lan_address: net.and_then(|n| n.address),
            tools: Some(tools),
        })
    }

    async fn bridge(&self, _instance: &str, runtime_id: &str) -> Result<BridgeIo, DriverError> {
        let mut c = self.base();
        c.arg("exec")
            .arg(runtime_id)
            .arg(format!("{TOOLS_MOUNT}/bin/agent"))
            .arg("bridge");
        BridgeIo::spawn(c)
    }

    async fn exec(
        &self,
        _instance: &str,
        runtime_id: &str,
        argv: &[String],
    ) -> Result<ExecIo, DriverError> {
        if argv.is_empty() {
            return Err(DriverError::Failed("命令为空".into()));
        }
        // 与 bridge 相同的全局参数；环境变量沿用 OCI 模板，进程不属于任何 unit。
        let mut c = self.base();
        c.arg("exec")
            .args(["--cwd", "/workspace"])
            .arg(runtime_id)
            .args(argv);
        ExecIo::spawn(c)
    }

    fn running(&self) -> Result<Vec<String>, DriverError> {
        oci::list_running(&self.runsc, &self.data_dir.join("runsc"))
            .map_err(|e| DriverError::Failed(e.to_string()))
    }

    async fn state(&self, runtime_id: &str) -> SandboxState {
        match self.state_json(runtime_id).await {
            None => SandboxState::Missing,
            Some(v) => match v["status"].as_str() {
                Some("running" | "created" | "paused") => SandboxState::Running,
                _ => SandboxState::Stopped,
            },
        }
    }

    async fn kill(&self, runtime_id: &str, force: bool) -> Result<(), DriverError> {
        // systemd 把 TERM 解释为重新执行自身，runsc kill 又不接受实时信号
        // （SIGRTMIN+4 和编号 38 都报 unknown signal），所以正常停机在实例内
        // 执行关机命令（03）。
        if !force {
            return self.poweroff(runtime_id).await;
        }
        let o = self
            .output(&["kill", runtime_id, "KILL"])
            .await
            .map_err(fail)?;
        if !o.status.success() && self.state(runtime_id).await == SandboxState::Running {
            return Err(fail(format!(
                "停止沙箱失败：{}",
                String::from_utf8_lossy(&o.stderr).trim()
            )));
        }
        Ok(())
    }

    async fn destroy(&self, instance: &str, runtime_id: &str) {
        let _ = self.output(&["delete", "--force", runtime_id]).await;
        self.network.teardown(runtime_id).await;
        self.cpu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(runtime_id);
        let _ = std::fs::remove_dir_all(self.bundle_dir(instance, runtime_id));
        self.tools.gc();
    }

    async fn stats(&self, runtime_id: &str) -> Option<Stats> {
        let o = self.output(&["events", "--stats", runtime_id]).await.ok()?;
        if !o.status.success() {
            return None;
        }
        let v: Value = serde_json::from_slice(&o.stdout).ok()?;
        let d = &v["data"];
        let total = d["cpu"]["usage"]["total"].as_u64();
        let now = Instant::now();
        let cpu_percent = total.and_then(|t| {
            let mut g = self.cpu.lock().unwrap_or_else(|e| e.into_inner());
            let prev = g.insert(runtime_id.to_string(), (t, now));
            prev.map(|(pt, pi)| {
                let dt = now.duration_since(pi).as_nanos().max(1) as f64;
                (t.saturating_sub(pt) as f64 / dt * 100.0 * 10.0).round() / 10.0
            })
        });
        Some(Stats {
            cpu_percent,
            memory_bytes: d["memory"]["usage"]["usage"].as_u64(),
            pids: d["pids"]["current"].as_u64(),
            ..Default::default()
        })
    }

    async fn adopt(&self, instance: &str, runtime_id: &str) -> Option<Launched> {
        let v = self.state_json(runtime_id).await?;
        if !matches!(v["status"].as_str(), Some("running")) || v["id"] != runtime_id {
            return None;
        }
        let bundle = self.bundle_dir(instance, runtime_id);
        if v["bundle"].as_str().map(Path::new) != Some(bundle.as_path()) {
            return None;
        }
        let address = std::fs::read_to_string(self.net_state_path(instance, runtime_id))
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v["address"].as_str().map(str::to_string));
        if address.is_some()
            && let Err(e) = self.network.resume().await
        {
            tracing::warn!("接回 {runtime_id} 时恢复网络失败：{e:#}");
        }
        let tools = super::tools::mounted_tools(&bundle.join("config.json"))
            .and_then(|d| self.tools.id_of(&d));
        // 旧版本服务留下的 fd-parking 进程也移走。
        super::cgroup::park_fd_helpers_here();
        Some(Launched {
            lan_address: address,
            tools,
        })
    }
}

/// 日志文件从 `start` 开始的本次输出，最多读 64 KiB（日志一直追加，不整个读进内存）。
pub(crate) fn log_since(path: &Path, start: u64) -> Vec<u8> {
    use std::io::{Read, Seek, SeekFrom};
    const CAP: u64 = 64 * 1024;
    let Ok(mut f) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    // 太长时只留结尾，失败原因在最后几行。
    let from = start.max(len.saturating_sub(CAP));
    let mut buf = Vec::new();
    if f.seek(SeekFrom::Start(from)).is_ok() {
        let _ = f.take(CAP).read_to_end(&mut buf);
    }
    buf
}

#[cfg(test)]
mod log_tests {
    use super::*;

    #[test]
    fn log_since_reads_only_this_run_and_caps_it() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("runsc.log");
        std::fs::write(&p, b"old run\nnew run failed\n").unwrap();
        assert_eq!(log_since(&p, 8), b"new run failed\n");
        let big = vec![b'x'; 200 * 1024];
        std::fs::write(&p, [&big[..], b"\nlast line\n"].concat()).unwrap();
        let tail = log_since(&p, 0);
        assert_eq!(tail.len(), 64 * 1024);
        assert!(tail.ends_with(b"last line\n"));
        assert!(log_since(&d.path().join("missing"), 0).is_empty());
    }
}
