//! Main 端的远端启动器和远端工作区（18、19 第 3 批）：把 `Launcher` 和 `WsOps` 的每次
//! 调用转成节点会话上的一个流。见 docs/implementation/nodes.md 的“会话和启动器”。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;

use super::mux::{Mux, Stream};
use super::procstream;
use super::rpc::{self, ErrorBody, Reply, Req, WsAction};
use crate::memory::{FileContent, Listing, MemoryError, MemoryFile, Precondition, Snapshot, WsOps};
use crate::supervisor::launcher::{BridgeIo, ExecIo, Launched, Launcher, SandboxState};
use crate::supervisor::{DriverError, StartRequest, Stats};

/// 答复的等待时间（自定）。
pub const LAUNCH_TIMEOUT: Duration = Duration::from_secs(600);
pub const CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// 查询机器资源：节点慢或断了时，总管的命令不久等。
const MACHINE_TIMEOUT: Duration = Duration::from_secs(3);

pub struct RemoteLauncher {
    node: String,
    mux: Mux,
    boot_id: Arc<Mutex<Option<String>>>,
}

impl RemoteLauncher {
    pub fn new(node: &str, mux: Mux, boot_id: Arc<Mutex<Option<String>>>) -> Self {
        Self {
            node: node.to_string(),
            mux,
            boot_id,
        }
    }

    fn offline(&self, why: impl std::fmt::Display) -> DriverError {
        DriverError::Unavailable(format!("node_offline：节点 {} 不可用：{why}", self.node))
    }

    /// 打开一个流，发请求，读答复。
    async fn open(&self, req: &Req, timeout: Duration) -> Result<(Stream, Reply), DriverError> {
        // 对端不再收包时，开流或写入也会一直等待。
        tokio::time::timeout(timeout, async {
            let mut s = self.mux.open().await?;
            rpc::write_json(&mut s, req).await?;
            let reply = rpc::read_json(&mut s).await?;
            Ok::<_, std::io::Error>((s, reply))
        })
        .await
        .map_err(|_| self.offline("等待答复超时"))?
        .map_err(|e| self.offline(e))
    }

    async fn call(&self, req: Req, timeout: Duration) -> Result<Value, DriverError> {
        match self.open(&req, timeout).await? {
            (_, Reply::Ok(v)) => Ok(v),
            (_, Reply::Error(e)) => Err(e.into_driver()),
        }
    }

    async fn stream(&self, req: Req) -> Result<Stream, DriverError> {
        match self.open(&req, CALL_TIMEOUT).await? {
            (s, Reply::Ok(_)) => Ok(s),
            (_, Reply::Error(e)) => Err(e.into_driver()),
        }
    }
}

impl RemoteLauncher {
    /// 启用硬件前让节点重新识别并检查（24）。答复为检查结果，或 `{"refused": 原因}`。
    pub async fn hardware_check(
        &self,
        key: &str,
        kind: crate::hardware::Kind,
    ) -> Result<Value, DriverError> {
        self.call(
            Req::HardwareCheck {
                key: key.to_string(),
                kind,
                controller: None,
                line: None,
                address: None,
            },
            CALL_TIMEOUT,
        )
        .await
    }

    /// 机器此刻的资源和往返延迟（17）。问两次，取较短的一次作延迟：第一次可能要等
    /// 连接上正在传的数据。
    pub async fn machine(&self) -> Result<(crate::machine::Machine, Duration), DriverError> {
        let mut best = Duration::MAX;
        let mut m = Value::Null;
        for _ in 0..2 {
            let at = std::time::Instant::now();
            m = self.call(Req::Machine {}, MACHINE_TIMEOUT).await?;
            best = best.min(at.elapsed());
        }
        let m = serde_json::from_value(m).map_err(|e| DriverError::Failed(e.to_string()))?;
        Ok((m, best))
    }

    /// 其他一问一答的硬件请求（添加引脚和地址的检查、最近操作）。
    pub async fn hardware_call(&self, req: Req) -> Result<Value, DriverError> {
        self.call(req, CALL_TIMEOUT).await
    }
}

fn launched(v: &Value) -> Launched {
    Launched {
        lan_address: v["lan_address"].as_str().map(str::to_string),
        tools: v["tools"].as_str().map(str::to_string),
    }
}

#[async_trait]
impl Launcher for RemoteLauncher {
    fn name(&self) -> &'static str {
        "real"
    }

    fn problem(&self) -> Option<String> {
        None
    }

    fn boot_id(&self, _instance: &str) -> Option<String> {
        self.boot_id.lock().unwrap().clone()
    }

    async fn launch(&self, req: &StartRequest) -> Result<Launched, DriverError> {
        let v = self
            .call(
                Req::Launch {
                    instance: req.instance.clone(),
                    epoch: req.epoch,
                    runtime_id: req.runtime_id.clone(),
                    workspace_id: req.workspace_id.clone(),
                    runtime: req.runtime.clone(),
                    reset_system: req.reset_system,
                    address: req.address.clone(),
                },
                LAUNCH_TIMEOUT,
            )
            .await?;
        Ok(launched(&v))
    }

    async fn bridge(&self, instance: &str, runtime_id: &str) -> Result<BridgeIo, DriverError> {
        let s = self
            .stream(Req::Bridge {
                instance: instance.into(),
                runtime_id: runtime_id.into(),
            })
            .await?;
        let io = procstream::split(s);
        Ok(BridgeIo {
            child: io.child,
            stdin: io.stdin,
            stdout: io.stdout,
        })
    }

    async fn exec(
        &self,
        instance: &str,
        runtime_id: &str,
        argv: &[String],
    ) -> Result<ExecIo, DriverError> {
        let purpose = rpc::purpose_of(argv)
            .ok_or_else(|| DriverError::Failed("远端节点上只能运行 Codex 执行服务".into()))?;
        let s = self
            .stream(Req::Exec {
                instance: instance.into(),
                runtime_id: runtime_id.into(),
                purpose,
            })
            .await?;
        let io = procstream::split(s);
        Ok(ExecIo {
            child: io.child,
            stdin: io.stdin,
            stdout: io.stdout,
            stderr: io.stderr,
        })
    }

    async fn state(&self, runtime_id: &str) -> SandboxState {
        match self
            .call(
                Req::State {
                    runtime_id: runtime_id.into(),
                },
                CALL_TIMEOUT,
            )
            .await
        {
            Ok(v) => match v["state"].as_str() {
                Some("running") => SandboxState::Running,
                Some("stopped") => SandboxState::Stopped,
                Some("missing") => SandboxState::Missing,
                _ => SandboxState::Unknown,
            },
            // 连接失败不能折算成 Missing（18）。
            Err(_) => SandboxState::Unknown,
        }
    }

    async fn kill(&self, runtime_id: &str, force: bool) -> Result<(), DriverError> {
        self.call(
            Req::Kill {
                runtime_id: runtime_id.into(),
                force,
            },
            CALL_TIMEOUT,
        )
        .await
        .map(|_| ())
    }

    async fn destroy(&self, instance: &str, runtime_id: &str) {
        if let Err(e) = self
            .call(
                Req::Destroy {
                    instance: instance.into(),
                    runtime_id: runtime_id.into(),
                },
                CALL_TIMEOUT,
            )
            .await
        {
            tracing::warn!(instance, runtime_id, "远端清理沙箱失败：{e}");
        }
    }

    async fn stats(&self, runtime_id: &str) -> Option<Stats> {
        let v = self
            .call(
                Req::Stats {
                    runtime_id: runtime_id.into(),
                },
                CALL_TIMEOUT,
            )
            .await
            .ok()?;
        if v.is_null() {
            return None;
        }
        Some(Stats {
            cpu_percent: v["cpu_percent"].as_f64(),
            memory_bytes: v["memory_bytes"].as_u64(),
            pids: v["pids"].as_u64(),
            lan_address: v["lan_address"].as_str().map(str::to_string),
            tools: v["tools"].as_str().map(str::to_string),
            protocol: v["protocol"].as_u64().map(|p| p as u32),
        })
    }

    async fn adopt(&self, instance: &str, runtime_id: &str) -> Option<Launched> {
        let v = self
            .call(
                Req::Adopt {
                    instance: instance.into(),
                    runtime_id: runtime_id.into(),
                },
                CALL_TIMEOUT,
            )
            .await
            .ok()?;
        (!v.is_null()).then(|| launched(&v))
    }
}

/// 远端工作区：每次调用是一个 `workspace` 请求。在阻塞线程里等待异步答复。
pub struct RemoteWs {
    pub launcher: Option<Arc<RemoteLauncher>>,
    pub node: String,
    pub instance: String,
    pub workspace_id: String,
    pub handle: tokio::runtime::Handle,
}

impl RemoteWs {
    fn run(&self, action: WsAction) -> Result<Value, MemoryError> {
        let Some(l) = self.launcher.clone() else {
            return Err(MemoryError::Unavailable(format!(
                "node_offline：节点 {} 未连接",
                self.node
            )));
        };
        let req = Req::Workspace {
            instance: self.instance.clone(),
            workspace_id: self.workspace_id.clone(),
            action,
        };
        let fut = async move { l.open(&req, CALL_TIMEOUT).await.map(|(_, r)| r) };
        // 上下文构造在异步任务里同步调用：让出工作线程再等待（需要多线程运行时）。
        let res = tokio::task::block_in_place(|| self.handle.block_on(fut));
        match res {
            Ok(Reply::Ok(v)) => Ok(v),
            Ok(Reply::Error(ErrorBody::Memory { error })) => Err(error.into()),
            Ok(Reply::Error(e)) => Err(MemoryError::Unavailable(format!("{}", e.into_driver()))),
            Err(e) => Err(MemoryError::Unavailable(e.to_string())),
        }
    }

    fn parse<T: for<'de> serde::Deserialize<'de>>(v: Value) -> Result<T, MemoryError> {
        serde_json::from_value(v).map_err(|e| MemoryError::Io(std::io::Error::other(e)))
    }

    pub fn create(&self) -> Result<(), MemoryError> {
        self.run(WsAction::Create).map(|_| ())
    }
}

impl WsOps for RemoteWs {
    fn list(&self) -> Result<Listing, MemoryError> {
        Self::parse(self.run(WsAction::List)?)
    }
    fn read(&self, f: &MemoryFile) -> Result<FileContent, MemoryError> {
        Self::parse(self.run(WsAction::Read { file: f.api_name() })?)
    }
    fn write(
        &self,
        f: &MemoryFile,
        content: &str,
        pre: Precondition<'_>,
    ) -> Result<FileContent, MemoryError> {
        let if_match = match pre {
            Precondition::IfMatch(v) => Some(v.to_string()),
            Precondition::IfNoneMatch => None,
        };
        Self::parse(self.run(WsAction::Write {
            file: f.api_name(),
            content: content.to_string(),
            if_match,
        })?)
    }
    fn delete(&self, f: &MemoryFile, if_match: &str) -> Result<(), MemoryError> {
        self.run(WsAction::Delete {
            file: f.api_name(),
            version: if_match.to_string(),
        })
        .map(|_| ())
    }
    fn snapshot(&self, auto_memory: bool) -> Result<Snapshot, MemoryError> {
        Self::parse(self.run(WsAction::Snapshot { auto_memory })?)
    }
    fn inbox_put(
        &self,
        message_id: &str,
        name: &str,
        offset: u64,
        data: &[u8],
        last: bool,
    ) -> Result<Option<String>, MemoryError> {
        use base64::Engine as _;
        // 上层每块最多 4 MiB。编码并带上 JSON 字段后，单个请求仍须放进 1 MiB 帧。
        const PART: usize = super::wire::MAX_FRAME / 2;
        let mut sent = 0;
        loop {
            let end = (sent + PART).min(data.len());
            let result = self.run(WsAction::InboxPut {
                message_id: message_id.to_string(),
                name: name.to_string(),
                offset: offset
                    .checked_add(sent as u64)
                    .ok_or(MemoryError::TooLarge)?,
                data: base64::engine::general_purpose::STANDARD.encode(&data[sent..end]),
                last: last && end == data.len(),
            })?;
            // 空附件也需发一次，节点才能创建文件。
            if end == data.len() {
                return Self::parse(result);
            }
            sent = end;
        }
    }
    fn usage(&self) -> Result<crate::workspace_usage::Usage, MemoryError> {
        Self::parse(self.run(WsAction::Usage)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::mux::Mode;
    use tokio_util::compat::TokioAsyncReadCompatExt;

    #[tokio::test]
    async fn timeout_includes_writing_to_a_stalled_node() {
        let (io, _stalled_peer) = tokio::io::duplex(256);
        let (mux, _incoming, _driver) = Mux::spawn(io.compat(), Mode::Client);
        let remote = RemoteLauncher::new("test", mux, Arc::new(Mutex::new(None)));
        let req = Req::Workspace {
            instance: "test".into(),
            workspace_id: "ws-test".into(),
            action: WsAction::InboxPut {
                message_id: "m1".into(),
                name: "test.bin".into(),
                offset: 0,
                data: "A".repeat(650_000),
                last: true,
            },
        };
        let err = tokio::time::timeout(
            Duration::from_secs(3),
            remote.call(req, Duration::from_millis(100)),
        )
        .await
        .expect("写入没有在调用期限内结束")
        .unwrap_err();
        assert!(
            err.is_node_offline() && err.to_string().contains("超时"),
            "{err}"
        );
    }
}
