//! `agent call`：跟用户语音通话（live.md 的“从设备上通话”）。麦克风的声音从 stdin 来，
//! 要放的声音写到 stdout；本程序在一个端口上等 Main 连过来，声音经 Main 转给语音服务。

use std::collections::VecDeque;
use std::io::{IsTerminal, Read, Write};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::sync::mpsc;

use super::cli::new_key;
use crate::protocol::{Frame, Msg, read_frame, write_frame};
use crate::voice::{self, FRAME, Noise, Packet, RATE, UPLOAD, level};

pub const HELP: &str = "agent call：用这台电脑的麦克风和音箱，让用户直接跟你说话

  arecord -q -D 声卡 -f S16_LE -r 24000 -c 1 -t raw | agent call | aplay -q -D 声卡 -B 200000 -f S16_LE -r 24000 -c 1 -t raw

  --idle SECS       没有人说话这么久就挂断，默认 15
  --full-duplex     声卡自带回声消除时用：放音时也一直收音。不写时，放音期间只有用户
                    明显比音箱响才收音，并停下正在放的话
  --captions        把听到和说出的话写到 stderr

  agent call --wake-script > /workspace/wake/wake.py
                    唤醒词程序：平时只在本机听，听到唤醒词才接通。准备步骤写在文件开头

提示音上行两声表示可以说话，下行两声是挂断，一声低音是没有接通。跟用户交谈的是语音模型，它把要办的事
作为来信交给你，信头是麦克风@console；你用 agent reply 回复，它念给用户听，所以用一两句口语说结论。
用户告别、没有人说话或到 15 分钟时挂断，没做完的事接着做。接通后按分钟计费，等唤醒词不收费。
退出码：0 正常挂断，1 没有接通或中断，2 用法错误，3 不能通话（原因见 stderr）。
";

const WAKE: &str = include_str!("wake.py");

/// 接通之前最多留这么多声音，接通后补发（自定）。
const BACKLOG: usize = 5 * RATE * 2;
/// 还没放完的声音最多留这么多（自定）。
const QUEUE: usize = 120 * RATE * 2;
/// 排队超过这么多时跳过静音，网络停顿后能赶上进度，说话的部分不丢。
const LAG: usize = RATE * 2 * 6 / 10;
const TICK: Duration = Duration::from_millis(20);

struct Options {
    idle: u64,
    full: bool,
    captions: bool,
}

pub fn main(args: &[String]) -> i32 {
    let mut o = Options {
        idle: 15,
        full: false,
        captions: false,
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--help" | "-h" | "help" => {
                print!("{HELP}");
                return 0;
            }
            "--wake-script" => {
                print!("{WAKE}");
                return 0;
            }
            "--full-duplex" => o.full = true,
            "--captions" => o.captions = true,
            "--idle" => match it.next().and_then(|v| v.parse().ok()) {
                Some(n) => o.idle = n,
                None => {
                    eprintln!("agent: --idle 需要秒数");
                    return 2;
                }
            },
            _ => {
                eprintln!("agent: 未知参数 {a}；见 agent call --help");
                return 2;
            }
        }
    }
    if std::io::stdin().is_terminal() || std::io::stdout().is_terminal() {
        eprintln!("agent: stdin 要接麦克风，stdout 要接音箱；见 agent call --help");
        return 2;
    }
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("agent: {e}");
            return 1;
        }
    };
    let code = rt.block_on(run(&o));
    // 读 stdin 的线程可能还停在读上，不等它。
    rt.shutdown_background();
    code
}

/// 没有回声消除的声卡会把音箱的声音录回去，语音模型就跟自己说话。放音期间把麦克风换成静音，
/// 用户明显比回声响时才放行，并停下正在放的话。
struct Gate {
    /// 最近放出的音量，覆盖声卡和房间的延迟。
    played: VecDeque<f32>,
    /// 回声与放音音量之比的上沿，从保守的 1 开始降到实际值。
    coupling: f32,
    noise: Noise,
    loud: u32,
    /// 用户插话后还放行多少帧。
    open: u32,
    /// 开始放音前用户正在说话时，还放行多少帧。
    talking: u32,
    recent: VecDeque<Vec<u8>>,
}

/// 按 20 毫秒的帧数计（自定）。
const ECHO_WINDOW: usize = 40;
const PREROLL: usize = 20;
const BARGE: u32 = 8;
const HANG: u32 = 25;

impl Gate {
    fn new() -> Self {
        Self {
            played: VecDeque::new(),
            coupling: 1.0,
            noise: Noise::default(),
            loud: 0,
            open: 0,
            talking: 0,
            recent: VecDeque::new(),
        }
    }

    fn speaker(&mut self, level: f32) {
        self.played.push_back(level);
        if self.played.len() > ECHO_WINDOW {
            self.played.pop_front();
        }
    }

    /// 返回要发出去的声音，和用户是不是刚刚插话。
    fn mic(&mut self, frame: Vec<u8>) -> (Vec<u8>, bool) {
        let source = self.played.iter().copied().fold(0.0, f32::max);
        let loudness = level(&frame);
        self.noise.hear(&frame);
        if source < 50.0 {
            self.loud = 0;
            self.open = 0;
            self.recent.clear();
            self.talking = match loudness > self.noise.limit() {
                true => HANG,
                false => self.talking.saturating_sub(1),
            };
            return (frame, false);
        }
        let limit = (1.6 * self.coupling * source).max(self.noise.limit());
        if self.open > 0 {
            self.open = if loudness > limit {
                HANG
            } else {
                self.open - 1
            };
            return (frame, false);
        }
        if self.talking > 0 {
            self.talking -= 1;
            return (frame, false);
        }
        if loudness > limit {
            self.loud += 1;
        } else {
            self.loud = self.loud.saturating_sub(1);
            self.coupling = (self.coupling * 0.97).max((loudness / source).min(1.0));
        }
        let silence = vec![0; frame.len()];
        self.recent.push_back(frame);
        if self.recent.len() > PREROLL {
            self.recent.pop_front();
        }
        if self.loud < BARGE {
            return (silence, false);
        }
        self.loud = 0;
        self.open = HANG;
        (self.recent.drain(..).flatten().collect(), true)
    }
}

/// 提示音：开始是上行两声，挂断是下行两声，失败是一声低音。
fn tone(notes: &[f32]) -> Vec<u8> {
    let n = RATE * 9 / 100;
    let mut out = Vec::with_capacity(notes.len() * n * 2);
    for hz in notes {
        for i in 0..n {
            let t = i as f32 / RATE as f32;
            // 两头渐变，不出“咔”声。
            let edge = (i.min(n - i) as f32 / 480.0).min(1.0);
            let v = (t * hz * std::f32::consts::TAU).sin() * edge * 2600.0;
            out.extend_from_slice(&(v as i16).to_le_bytes());
        }
    }
    out
}

/// 从 stdin 一帧一帧读，读完时关闭通道。
fn microphone() -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel(64);
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        loop {
            let mut f = vec![0; FRAME];
            if stdin.read_exact(&mut f).is_err() || tx.blocking_send(f).is_err() {
                return;
            }
        }
    });
    rx
}

/// 写 stdout。音箱那边的程序退出时关闭通道。
fn speaker() -> mpsc::Sender<Vec<u8>> {
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(2);
    // 管道默认能积 1.3 秒，插话后还会继续放，缩小到约 0.2 秒。
    let _ = rustix::pipe::fcntl_setpipe_size(std::io::stdout(), 8192);
    std::thread::spawn(move || {
        let mut out = std::io::stdout().lock();
        while let Some(f) = rx.blocking_recv() {
            if out.write_all(&f).and_then(|_| out.flush()).is_err() {
                return;
            }
        }
    });
    tx
}

/// 请 Main 连过来，返回接通的连接；失败时是退出码和原因。
async fn dial(idle: u64) -> Result<TcpStream, (i32, String)> {
    let fail = |e: std::io::Error| (1, format!("agent: {e}\n"));
    let listener = TcpListener::bind("0.0.0.0:0").await.map_err(fail)?;
    let port = listener.local_addr().map_err(fail)?.port();
    let token = new_key() + &new_key();
    let args = ["call", "dial", &port.to_string(), &token, &idle.to_string()]
        .map(String::from)
        .to_vec();
    let ask = async {
        let mut s = UnixStream::connect(super::run_dir().join("cli.sock"))
            .await
            .map_err(|e| (1, format!("agent: 无法连接本机 daemon：{e}\n")))?;
        let msg = Msg::Cli { args, job: None };
        write_frame(&mut s, &Frame::new(msg)).await.map_err(fail)?;
        match read_frame(&mut s).await.map_err(fail)? {
            Some(Frame {
                msg: Msg::CliOut { code: 0, .. },
                ..
            }) => Ok(()),
            Some(Frame {
                msg: Msg::CliOut { code, stderr },
                ..
            }) => Err((code, stderr)),
            _ => Err((1, "agent: daemon 没有回应\n".into())),
        }
    };
    let accept = async {
        loop {
            let (mut c, _) = listener.accept().await.map_err(fail)?;
            // 别的程序连上来时说不出令牌。
            let hello = tokio::time::timeout(Duration::from_secs(3), voice::read(&mut c)).await;
            if let Ok(Ok(Some(Packet::Note(v)))) = hello
                && v["type"] == "hello"
                && v["token"] == token.as_str()
            {
                let _ = c.set_nodelay(true);
                return Ok(c);
            }
        }
    };
    let (_, c) = tokio::try_join!(ask, accept)?;
    Ok(c)
}

struct Captions {
    on: bool,
    role: String,
}

impl Captions {
    fn show(&mut self, v: &Value) {
        if !self.on {
            return;
        }
        let role = v["role"].as_str().unwrap_or_default();
        if role != self.role {
            let who = if role == "user" { "用户" } else { "语音" };
            eprint!("\n{who}：");
            self.role = role.to_owned();
        }
        eprint!("{}", v["delta"].as_str().unwrap_or_default());
    }

    fn line(&mut self) {
        if !self.role.is_empty() {
            eprintln!();
            self.role.clear();
        }
    }
}

async fn run(o: &Options) -> i32 {
    let mut mic = microphone();
    let out = speaker();
    let mut gate = Gate::new();
    let mut captions = Captions {
        on: o.captions,
        role: String::new(),
    };
    // 提示音不算回声来源：用户听到它就开口。
    let mut chime: VecDeque<u8> = tone(&[660.0, 990.0]).into();
    let mut queue: VecDeque<u8> = VecDeque::new();
    let mut backlog: Vec<u8> = Vec::new();
    let mut line = None;
    let mut from: Option<mpsc::Receiver<Option<Packet>>> = None;
    let mut ready = false;
    let mut hearing = true;
    // 结束后的退出码；放完已收到的话再退出。
    let mut done: Option<i32> = None;
    let mut calling = std::pin::pin!(dial(o.idle));
    let mut dialing = true;
    let started = Instant::now();
    let mut clock = tokio::time::interval(TICK);
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("signal handler");
    loop {
        let mut said: Option<Vec<u8>> = None;
        tokio::select! {
            r = &mut calling, if dialing => {
                dialing = false;
                match r {
                    Ok(c) => {
                        let (r, w) = c.into_split();
                        line = Some(w);
                        from = Some(packets(r));
                    }
                    Err((code, why)) => {
                        eprint!("{why}");
                        chime.extend(tone(&[330.0]));
                        done = Some(code);
                    }
                }
            }
            p = next(&mut from) => match p {
                Some(Packet::Audio(b)) => {
                    let skip = queue.len() > LAG && level(&b) < 30.0;
                    if gate.open == 0 && queue.len() < QUEUE && !skip {
                        queue.extend(b);
                    }
                }
                Some(Packet::Note(v)) => match v["type"].as_str().unwrap_or_default() {
                    "ready" => ready = true,
                    "caption" => captions.show(&v),
                    "closed" => {
                        captions.line();
                        eprintln!("agent: 已挂断：{}", v["reason"].as_str().unwrap_or("通话结束"));
                        chime.extend(tone(&[990.0, 660.0]));
                        done = Some(0);
                        from = None;
                    }
                    "error" => {
                        captions.line();
                        eprintln!("agent: {}", v["message"].as_str().unwrap_or("通话中断"));
                        chime.extend(tone(&[330.0]));
                        done = Some(1);
                        from = None;
                    }
                    _ => (),
                },
                None => {
                    captions.line();
                    eprintln!("agent: 通话中断");
                    done = Some(1);
                    from = None;
                }
            },
            f = mic.recv(), if hearing => match f {
                Some(f) => said = Some(f),
                None => hearing = false,
            },
            _ = clock.tick() => {
                // 按墙上时间放音；音箱那边来不及时先不取。
                if out.is_closed() {
                    captions.line();
                    eprintln!("agent: 音箱那边的程序结束了，已挂断");
                    return 1;
                }
                if let Ok(slot) = out.try_reserve() {
                    let mut f: Vec<u8> = queue.drain(..queue.len().min(FRAME)).collect();
                    gate.speaker(level(&f));
                    if f.is_empty() {
                        f = chime.drain(..chime.len().min(FRAME)).collect();
                    }
                    if f.is_empty() && let Some(code) = done {
                        // 关闭 stdout，aplay 放完剩下的再退出。
                        return code;
                    }
                    f.resize(FRAME, 0);
                    slot.send(f);
                }
                if !hearing {
                    // stdin 结束后按安静处理。
                    said = Some(vec![0; FRAME]);
                }
            }
            _ = tokio::signal::ctrl_c() => return hang_up(line).await,
            _ = term.recv() => return hang_up(line).await,
        }
        let Some(frame) = said else { continue };
        if done.is_some() {
            continue;
        }
        let (sound, barged) = if o.full {
            // 声音照常发，只用来判断用户插话。
            let (_, barged) = gate.mic(frame.clone());
            (frame, barged)
        } else {
            gate.mic(frame)
        };
        if barged {
            queue.clear();
        }
        backlog.extend(sound);
        if !ready {
            let over = backlog.len().saturating_sub(BACKLOG);
            backlog.drain(..over);
            // 一直没有接通也没有报错时不无限等。
            if started.elapsed() > Duration::from_secs(30) {
                eprintln!("agent: 30 秒没有接通");
                return 1;
            }
            continue;
        }
        if let Some(w) = &mut line {
            for part in backlog.chunks(UPLOAD) {
                if voice::write(w, &Packet::Audio(part.to_vec()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
        backlog.clear();
    }
}

async fn hang_up(line: Option<tokio::net::tcp::OwnedWriteHalf>) -> i32 {
    if let Some(mut w) = line {
        let _ = voice::write(&mut w, &Packet::Note(json!({"type":"hangup"}))).await;
        let _ = w.shutdown().await;
    }
    0
}

/// 读包不能中途取消，另起一个任务。断开时发 `None`。
fn packets(mut r: tokio::net::tcp::OwnedReadHalf) -> mpsc::Receiver<Option<Packet>> {
    let (tx, rx) = mpsc::channel(64);
    tokio::spawn(async move {
        loop {
            let p = voice::read(&mut r).await.ok().flatten();
            let more = p.is_some();
            if tx.send(p).await.is_err() || !more {
                return;
            }
        }
    });
    rx
}

async fn next(from: &mut Option<mpsc::Receiver<Option<Packet>>>) -> Option<Packet> {
    match from {
        Some(rx) => rx.recv().await.flatten(),
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(level: f32) -> Vec<u8> {
        (0..FRAME / 2)
            .flat_map(|i| ((if i % 2 == 0 { level } else { -level }) as i16).to_le_bytes())
            .collect()
    }

    /// 放 `n` 帧音量 3000 的话，麦克风录到 `mic`，返回放行的帧数和插话次数。
    fn play(g: &mut Gate, n: usize, mic: f32) -> (usize, usize) {
        let (mut heard, mut barged) = (0, 0);
        for _ in 0..n {
            g.speaker(3000.0);
            let (f, b) = g.mic(noise(mic));
            heard += usize::from(level(&f) > 0.0);
            barged += usize::from(b);
        }
        (heard, barged)
    }

    #[test]
    fn own_echo_is_held_back_and_a_louder_user_gets_through() {
        let mut g = Gate::new();
        // 没有放音时原样通过。
        assert_eq!(g.mic(noise(60.0)).0, noise(60.0));
        assert_eq!(play(&mut g, 250, 900.0), (0, 0));
        // 用户的声音比回声响一倍以上：很快放行，带上开头那几帧。
        g.speaker(3000.0);
        let (heard, barged) = play(&mut g, 20, 2500.0);
        assert_eq!(barged, 1);
        assert!(heard >= 12, "{heard}");
        // 用户说完、放音停下后恢复原样。
        for _ in 0..ECHO_WINDOW {
            g.speaker(0.0);
        }
        assert_eq!(g.mic(noise(100.0)).0, noise(100.0));
    }

    #[test]
    fn a_short_reply_does_not_cut_off_someone_who_is_talking() {
        let mut g = Gate::new();
        g.mic(noise(60.0));
        g.mic(noise(900.0));
        let (heard, barged) = play(&mut g, 40, 900.0);
        assert_eq!((heard, barged), (HANG as usize, 0));
    }

    #[test]
    fn preroll_keeps_the_first_syllable() {
        let mut g = Gate::new();
        play(&mut g, 300, 300.0);
        let mut first = 0;
        for i in 1.. {
            g.speaker(3000.0);
            let (f, b) = g.mic(noise(4000.0));
            if b {
                first = f.len() / FRAME;
                assert_eq!(i, BARGE as usize);
                break;
            }
        }
        assert_eq!(first, PREROLL);
    }

    #[test]
    fn tones_are_short_and_quiet() {
        let t = tone(&[660.0, 990.0]);
        assert_eq!(t.len(), RATE * 18 / 100 * 2);
        assert!((500.0..2600.0).contains(&level(&t)));
    }
}
