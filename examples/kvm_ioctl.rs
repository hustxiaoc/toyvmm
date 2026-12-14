//! 实验：把同一个 KVM 运行器放到 strace 下，统计 VMM 发起的 ioctl。
//!
//! 直接运行：(sleep 1; printf 'hiq') | cargo run --example kvm_ioctl
//! 父进程负责调用 strace，带环境变量的子进程才运行 VM，避免递归跟踪。

mod common;

use std::env;
use std::error::Error;
use std::fs;
use std::process::Command;

const CHILD_FLAG: &str = "TOYVMM_IOCTL_CHILD";
const TRACE_PATH: &str = "/tmp/toyvmm-ioctl-full.txt";
const KVM_CALLS: &[&str] = &[
    "KVM_CREATE_VM",
    "KVM_SET_USER_MEMORY_REGION",
    "KVM_CREATE_VCPU",
    "KVM_ARM_PREFERRED_TARGET",
    "KVM_ARM_VCPU_INIT",
    "KVM_SET_ONE_REG",
    "KVM_RUN",
];

fn main() -> Result<(), Box<dyn Error>> {
    if env::var_os(CHILD_FLAG).is_some() {
        return common::run_poll_guest("guest/guest_poll.bin", false);
    }

    let exe = env::current_exe()?;
    let status = Command::new("strace")
        .args(["-f", "-e", "trace=ioctl", "-o", TRACE_PATH])
        .arg(exe)
        .env(CHILD_FLAG, "1")
        .status()?;
    if !status.success() {
        return Err(format!("strace 运行失败：{status}").into());
    }

    let trace = fs::read_to_string(TRACE_PATH)?;
    println!("[实验] KVM ioctl 调用次数：");
    for name in KVM_CALLS {
        let count = trace.lines().filter(|line| line.contains(*name)).count();
        println!("  {name}: {count}");
    }
    println!("[实验] 完整 ioctl 跟踪：{TRACE_PATH}");
    Ok(())
}
