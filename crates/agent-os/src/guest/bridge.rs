//! `agent bridge`：容器里由宿主经 `runc exec` 启动，在自己的标准流与
//! `bridge.sock` 之间双向复制字节，不解析帧。任何一端关闭即退出。

use std::time::{Duration, Instant};

use tokio::net::UnixStream;

pub fn main(args: &[String]) -> i32 {
    let mut dir = super::run_dir();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match (a.as_str(), it.next()) {
            ("--run-dir", Some(d)) => dir = d.into(),
            _ => {
                eprintln!("用法：agent bridge [--run-dir DIR]");
                return 2;
            }
        }
    }
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("agent bridge: {e}");
            return 1;
        }
    };
    let code = rt.block_on(async move {
        let path = dir.join("bridge.sock");
        // daemon 刚启动时 socket 可能还不存在：每 100 毫秒重试，最多 10 秒。
        let deadline = Instant::now() + Duration::from_secs(10);
        let stream = loop {
            match UnixStream::connect(&path).await {
                Ok(s) => break s,
                Err(e) if Instant::now() >= deadline => {
                    eprintln!("agent bridge: 无法连接 {}：{e}", path.display());
                    return 1;
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        };
        let (mut rd, mut wr) = stream.into_split();
        let mut stdin = tokio::io::stdin();
        let mut stdout = tokio::io::stdout();
        let up = async {
            let _ = tokio::io::copy(&mut stdin, &mut wr).await;
        };
        let down = async {
            let _ = tokio::io::copy(&mut rd, &mut stdout).await;
        };
        tokio::select! {
            _ = up => {}
            _ = down => {}
        }
        0
    });
    // 读标准输入的阻塞线程不会自行结束：不等它，直接退出。
    rt.shutdown_background();
    code
}
