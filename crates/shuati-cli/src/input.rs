//! 可中断的行读取：把 stdin 交给独立线程，主线程带超时轮询，Ctrl-C 时立刻返回 EOF。
//!
//! # 为什么需要它
//! 原来的 REPL 用 `stdin.lock().read_line()` 阻塞读。进程收到 SIGINT 时（默认处理）会直接退出，
//! 于是"写了一半的会话"留在库里：`practice_session.status='active'`、计数没回填、
//! `review` 的会话既没 finished 也没 abandoned。而如果在主线程里装信号处理器，
//! 阻塞的 `read` 会被内核重启（SA_RESTART），Ctrl-C 看上去像没反应。
//!
//! 这里把读取搬到独立线程，主线程用 100 ms 超时轮询：
//! - 有行 → 正常返回；
//! - 收到中断标记 → 返回 `Ok(0)`（看起来就是 EOF）。
//!
//! 于是所有流程**不需要为"中断"写新分支**：它们本来就有 EOF 分支（关会话、回写计数），
//! 中断走同一条路。硬杀（kill -9 / 断电）无法通知进程，由启动时的
//! `db::close_stale_sessions` 兜底。

use std::io::{self, BufRead};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::Duration;

/// 轮询间隔：决定 Ctrl-C 后多久让出 EOF（100 ms 内）。
const POLL: Duration = Duration::from_millis(100);

/// 全局中断位。信号处理器只碰这个（原子写是 async-signal-safe 的）。
static INTERRUPTED: AtomicBool = AtomicBool::new(false);
/// 按了几次 Ctrl-C：第一次优雅收尾，第二次强制退出
static HITS: AtomicU32 = AtomicU32::new(0);

/// 中断标记。
///
/// 生产环境读全局位（信号处理器只能安全地写静态原子量）；测试用 [`Flag::local`] 拿一个
/// 独立的标记，避免多个用例并行跑时互相踩到全局中断位。
#[derive(Clone, Debug, Default)]
pub struct Flag {
    local: Option<std::sync::Arc<AtomicBool>>,
}

impl Flag {
    /// 复位全局中断位并返回"全局标记"（每次进程启动调一次）
    pub fn new() -> Self {
        INTERRUPTED.store(false, Ordering::SeqCst);
        HITS.store(0, Ordering::SeqCst);
        Self { local: None }
    }

    /// 进程内独立的标记，只影响这个实例（测试用）
    pub fn local() -> Self {
        Self {
            local: Some(std::sync::Arc::new(AtomicBool::new(false))),
        }
    }

    pub fn set(&self) {
        match &self.local {
            Some(local) => local.store(true, Ordering::SeqCst),
            None => INTERRUPTED.store(true, Ordering::SeqCst),
        }
    }

    pub fn is_set(&self) -> bool {
        match &self.local {
            Some(local) => local.load(Ordering::SeqCst),
            None => INTERRUPTED.load(Ordering::SeqCst),
        }
    }
}

/// SIGINT 处理器：只做两件 async-signal-safe 的事——置位、计数。
///
/// 第一次 Ctrl-C：置位，读取端在下一次轮询（≤100 ms）返回 EOF，各流程走正常的收尾分支；
/// 第二次 Ctrl-C：`_exit(130)` 立刻退出（用于"卡住了不想等"的场景，代价是当前会话可能没回写，
/// 由下次启动的 `db::close_stale_sessions` 兜底）。
extern "C" fn on_sigint(_sig: libc::c_int) {
    INTERRUPTED.store(true, Ordering::SeqCst);
    let hits = HITS.fetch_add(1, Ordering::SeqCst) + 1;
    if hits >= 2 {
        // SAFETY: `_exit` 是 async-signal-safe 的；这里只做退出，不碰任何锁或堆。
        unsafe { libc::_exit(130) };
    }
}

/// 装上 SIGINT 处理器（幂等）。必须在起读线程之前调用。
#[allow(function_casts_as_integer)] // rustc 内置 lint：`fn item → sighandler_t` 就是"函数地址转整数"
pub fn install_sigint_handler() {
    // SAFETY: 处理器只操作静态原子量与 `_exit`，不分配、不加锁，满足 async-signal-safe。
    unsafe {
        libc::signal(libc::SIGINT, on_sigint as libc::sighandler_t);
    }
}

/// 从 stdin 起一个读线程，返回可中断的读取器。
///
/// 读线程的生命周期跟随进程：主线程退出后它随进程一起消失，不需要 join。
pub fn spawn_stdin(flag: Flag) -> InterruptibleReader {
    let (tx, rx) = mpsc::channel::<String>();
    std::thread::Builder::new()
        .name("stdin-reader".into())
        .spawn(move || {
            let stdin = io::stdin();
            let mut lock = stdin.lock();
            let mut buf = String::new();
            loop {
                buf.clear();
                match lock.read_line(&mut buf) {
                    Ok(0) => break, // 真 EOF（Ctrl-D / 管道关闭）
                    Ok(_) => {
                        if tx.send(buf.clone()).is_err() {
                            break; // 主线程已退出
                        }
                    }
                    Err(_) => break,
                }
            }
        })
        .expect("启动 stdin 读线程失败");
    InterruptibleReader::new(rx, flag)
}

/// 可中断的读取器：实现 `Read`，配合 `BufReader` 即可当作 `BufRead` 传给各流程。
pub struct InterruptibleReader {
    rx: Receiver<String>,
    pending: Vec<u8>,
    pos: usize,
    eof: bool,
    flag: Flag,
}

impl InterruptibleReader {
    pub fn new(rx: Receiver<String>, flag: Flag) -> Self {
        Self {
            rx,
            pending: Vec::new(),
            pos: 0,
            eof: false,
            flag,
        }
    }
}

impl io::Read for InterruptibleReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.pos < self.pending.len() {
                let n = (self.pending.len() - self.pos).min(out.len());
                out[..n].copy_from_slice(&self.pending[self.pos..self.pos + n]);
                self.pos += n;
                return Ok(n);
            }
            if self.eof {
                return Ok(0);
            }
            if self.flag.is_set() {
                // 中断：对上层表现成 EOF，让流程走正常的收尾分支
                self.eof = true;
                return Ok(0);
            }
            match self.rx.recv_timeout(POLL) {
                Ok(line) => {
                    self.pending = line.into_bytes();
                    self.pos = 0;
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    self.eof = true;
                    return Ok(0);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;
    use std::sync::mpsc::channel;

    fn reader(flag: Flag) -> (mpsc::Sender<String>, BufReader<InterruptibleReader>) {
        let (tx, rx) = channel();
        (tx, BufReader::new(InterruptibleReader::new(rx, flag)))
    }

    #[test]
    fn passes_lines_through_until_eof() {
        let (tx, mut rd) = reader(Flag::local());
        tx.send("第一行\n".into()).unwrap();
        tx.send("ac\n".into()).unwrap();
        let mut buf = String::new();
        rd.read_line(&mut buf).unwrap();
        assert_eq!(buf, "第一行\n");
        buf.clear();
        rd.read_line(&mut buf).unwrap();
        assert_eq!(buf, "ac\n");
    }

    #[test]
    fn interrupt_turns_into_eof_within_one_poll() {
        let flag = Flag::local();
        let (tx, mut rd) = reader(flag.clone());
        tx.send("先来一行\n".into()).unwrap();
        let mut buf = String::new();
        rd.read_line(&mut buf).unwrap();
        assert_eq!(buf, "先来一行\n");

        flag.set();
        buf.clear();
        // 中断后即便队列里还有内容，也必须立刻给 EOF（否则 Ctrl-C 要等到下一次输入才生效）
        tx.send("这行不该再被读到\n".into()).unwrap();
        assert_eq!(rd.read_line(&mut buf).unwrap(), 0);
        assert!(buf.is_empty());
    }

    #[test]
    fn dropped_sender_is_eof() {
        let flag = Flag::local();
        let (tx, mut rd) = reader(flag);
        drop(tx);
        let mut buf = String::new();
        assert_eq!(rd.read_line(&mut buf).unwrap(), 0);
    }
}
