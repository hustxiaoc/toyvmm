//! 终端与信号的基础设施 —— main.rs（裸 guest 模式）和 linux.rs 共用。
//!
//! 包含三件套：
//! 1. RawModeGuard：TTY raw 模式（键盘逐字节可见、不回显），Drop 自动恢复
//! 2. install_sigusr1：空 handler 专门打断 KVM_RUN（EINTR 唤醒主循环）
//! 3. InputPump：stdin 线程 → 共享队列 → SIGUSR1 踢醒主循环
//!    （配合主循环"每轮 KVM_RUN 前检查队列"的兜底策略，见阶段 3 文档 §2.5）

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

// ============================================================================
// 终端 raw 模式
// ============================================================================
pub struct RawModeGuard {
    enabled: bool,
    orig: libc::termios,
}

impl RawModeGuard {
    pub fn new() -> Self {
        let mut orig: libc::termios = unsafe { std::mem::zeroed() };
        let enabled = unsafe { libc::isatty(libc::STDIN_FILENO) == 1 }
            && unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut orig) } == 0;
        if enabled {
            let mut raw = orig;
            unsafe { libc::cfmakeraw(&mut raw) };
            unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) };
        }
        RawModeGuard { enabled, orig }
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if self.enabled {
            unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.orig) };
        }
    }
}

// ============================================================================
// SIGUSR1 踢醒机制（生产 VMM 同款，见阶段 3 文档）
// ============================================================================
extern "C" fn sigusr1_handler(_sig: i32) {
    // 故意什么都不做：这个信号存在的唯一目的是打断 KVM_RUN。
}

pub fn install_sigusr1() -> std::io::Result<()> {
    let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
    sa.sa_sigaction = sigusr1_handler as *const () as usize;
    sa.sa_flags = 0; // 关键：不要 SA_RESTART（否则被中断的 syscall 自动重启）
    let ret = unsafe { libc::sigaction(libc::SIGUSR1, &sa, std::ptr::null_mut()) };
    if ret != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

// ============================================================================
// 输入泵：stdin 线程 → 共享队列 → 信号踢醒
// ============================================================================
pub struct InputPump {
    pub queue: Arc<Mutex<VecDeque<u8>>>,
}

impl InputPump {
    pub fn start() -> Self {
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let q2 = Arc::clone(&queue);
        let main_tid = unsafe { libc::gettid() };
        std::thread::spawn(move || {
            let mut buf = [0u8; 64];
            loop {
                let n = unsafe { libc::read(libc::STDIN_FILENO, buf.as_mut_ptr().cast(), 64) };
                if n <= 0 {
                    break; // EOF
                }
                q2.lock().unwrap().extend(&buf[..n as usize]);
                // 踢醒主循环：KVM_RUN 将带着 EINTR 返回
                // 注意：glibc < 2.36 的 pthread_t 不是 TID（传 TID 会段错误，
                // 见阶段 3 调试档案 ④），所以用 tgkill
                unsafe { libc::tgkill(libc::getpid(), main_tid, libc::SIGUSR1) };
            }
        });
        InputPump { queue }
    }

    /// 非阻塞掏空队列（只在主循环上下文调用）
    pub fn drain(&self) -> Vec<u8> {
        self.queue.lock().unwrap().drain(..).collect()
    }
}
