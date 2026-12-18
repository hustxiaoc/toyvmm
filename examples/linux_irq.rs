//! 实验：启动交互式 Linux，从 guest 内部观察 PL011 中断。
//!
//! 运行：cargo run --example linux_irq
//! 进入 shell 后执行 cat /proc/interrupts，多输入几个字符后再次执行并比较计数。
//! 结束实验：poweroff -f

use std::error::Error;

fn main() -> Result<(), Box<dyn Error>> {
    eprintln!("[实验] 进入 shell 后推荐执行：");
    eprintln!("  cat /proc/interrupts");
    eprintln!("  dmesg | grep -Ei 'pl011|ttyAMA|gic'");
    eprintln!("  readlink -f /sys/class/tty/ttyAMA0/device");

    let args = vec![
        "minivm".to_string(),
        "--kernel".to_string(),
        "assets/kernel.img".to_string(),
        "--initrd".to_string(),
        "assets/initrd-rootfs.cpio.gz".to_string(),
        "--disk".to_string(),
        "assets/rootfs.ext4".to_string(),
        "--irq".to_string(),
    ];
    minivm::linux::run(&args)
}
