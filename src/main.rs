//! toyvmm —— 教学用极简 VMM
//!
//! 阶段 3：设备模型（MMIO 总线 + PL011 串口）+ GICv3 中断注入。
//! 用法：
//!   toyvmm <guest.bin>           轮询模式（无中断控制器，兼容阶段 2 guest）
//!   toyvmm <guest.bin> --irq     中断模式（创建 vGICv3，串口 RX 中断注入）
//!
//! 本文件负责"整机"的创建与运行循环；设备在 bus/serial，vGIC 初始化在 gic。

mod bus;
mod gic;
mod serial;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::error::Error;
use std::fs;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use kvm_bindings::{
    kvm_userspace_memory_region, kvm_vcpu_init, KVM_REG_ARM64, KVM_REG_ARM_CORE,
    KVM_REG_SIZE_U64,
};
use kvm_ioctls::{Kvm, VcpuExit};

use bus::Bus;
use serial::Pl011;

// ============================================================================
// guest 物理内存布局（与阶段 2 相同）
// ============================================================================
const GUEST_RAM_START: u64 = 0x4000_0000;
const GUEST_RAM_SIZE: usize = 128 * 1024 * 1024;
const GUEST_IMAGE_OFFSET: u64 = 0x8_0000;
const GUEST_IMAGE_GPA: u64 = GUEST_RAM_START + GUEST_IMAGE_OFFSET;
const GUEST_STACK_TOP: u64 = GUEST_RAM_START + 16 * 1024 * 1024;

// ============================================================================
// 设备布局
// ============================================================================
const UART_BASE: u64 = 0x0900_0000;
const UART_REG_SIZE: u64 = 0x1000; // 串口寄存器页
const UART_SPI: u32 = 33; // PL011 的 SPI 号（QEMU virt 惯例；GIC SPI 区 32 起）

// ============================================================================
// aarch64 核心寄存器 ID 编码（详见阶段 2 文档第 3.2 节；低 16 位是"字偏移"）
// ============================================================================
fn arm64_core_reg_id(user_pt_regs_word_offset: u64) -> u64 {
    KVM_REG_ARM64 | KVM_REG_SIZE_U64 | (u64::from(KVM_REG_ARM_CORE)) | user_pt_regs_word_offset
}

const PT_REGS_SP_WORD_OFFSET: u64 = 31 * 2; // 248 字节 / 4
const PT_REGS_PC_WORD_OFFSET: u64 = 32 * 2; // 256 字节 / 4
const PT_REGS_PSTATE_WORD_OFFSET: u64 = 33 * 2; // 264 字节 / 4

/// 入口 PSTATE：EL1h + DAIF 全屏蔽（guest 自己决定何时开中断）。
/// PSR_MODE_EL1h=0x5，D/A/I/F 屏蔽位=0x3c0，firecracker 同款
/// （src/vmm/src/arch/aarch64/regs.rs 的 PSTATE_FAULT_BITS_64）。
const PSTATE_EL1H_MASKED: u64 = 0x3c5;

// ============================================================================
// 终端 raw 模式：raw 下键盘输入逐字节可见、不回显（回显由 guest 负责）。
// 仅在 stdin 是 TTY 时生效；管道输入（测试场景）自动跳过。
// ============================================================================
struct RawModeGuard {
    enabled: bool,
    orig: libc::termios,
}

impl RawModeGuard {
    fn new() -> Self {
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
// 信号踢醒机制（生产 VMM 同款，firecracker vcpu 线程也用信号打断 KVM_RUN）
//
// 问题：主线程阻塞在 KVM_RUN 里时，stdin 线程收到了新输入，
//       谁来更新串口状态并注入中断？
// 解法：stdin 线程向主线程发 SIGUSR1 → KVM_RUN 立即以 EINTR 返回 →
//       主循环 drain 输入、更新中断电平、重新进入 KVM_RUN。
// 注意 sigaction 必须【不带】SA_RESTART：带了这个标志被中断的
// 系统调用会自动重启，KVM_RUN 就永远回不来了。
// ============================================================================
extern "C" fn sigusr1_handler(_sig: i32) {
    // 故意什么都不做：这个信号存在的唯一目的是打断 KVM_RUN。
}

fn install_sigusr1() -> std::io::Result<()> {
    let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
    sa.sa_sigaction = sigusr1_handler as *const () as usize;
    sa.sa_flags = 0; // 关键：不要 SA_RESTART
    let ret = unsafe { libc::sigaction(libc::SIGUSR1, &sa, std::ptr::null_mut()) };
    if ret != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    // ------------------------------------------------------------------
    // 参数：toyvmm <guest.bin> [--irq]
    // ------------------------------------------------------------------
    let mut args = std::env::args().skip(1);
    let image_path = args.next().unwrap_or_else(|| "guest/guest.bin".to_string());
    let irq_mode = args.any(|a| a == "--irq");

    let _raw = RawModeGuard::new(); // 进程退出时自动恢复终端
    let main_tid = unsafe { libc::gettid() };

    // stdin → 共享队列 → SIGUSR1 踢醒主循环。
    // 两种模式都启用：轮询模式下信号打断 KVM_RUN 后把输入喂给串口，
    // guest 的轮询循环随后就能读到。
    install_sigusr1()?;
    let input_queue: Arc<Mutex<VecDeque<u8>>> = Arc::new(Mutex::new(VecDeque::new()));
    let running = Arc::new(AtomicBool::new(true));
    {
        let queue = Arc::clone(&input_queue);
        let running = Arc::clone(&running);
        std::thread::spawn(move || {
            let mut buf = [0u8; 64];
            while running.load(Ordering::Relaxed) {
                // 阻塞读宿主键盘；raw 模式下逐字节返回
                let n = unsafe { libc::read(libc::STDIN_FILENO, buf.as_mut_ptr().cast(), 64) };
                if n <= 0 {
                    break; // EOF（stdin 被关闭/测试管道结束）
                }
                queue.lock().unwrap().extend(&buf[..n as usize]);
                // 踢醒主循环：KVM_RUN 将带着 EINTR 返回
                unsafe { libc::tgkill(libc::getpid(), main_tid, libc::SIGUSR1) };;
            }
        });
    }

    // ------------------------------------------------------------------
    // 整机创建（阶段 2 第 0-5 步：/dev/kvm → VM → 内存 → vCPU）
    // ------------------------------------------------------------------
    let kvm = Kvm::new()?;
    assert_eq!(kvm.get_api_version(), 12, "KVM API version mismatch");
    let vm = kvm.create_vm()?;

    let mem_size = GUEST_RAM_SIZE;
    let host_mem = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            mem_size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        ) as *mut u8
    };
    if host_mem == libc::MAP_FAILED as *mut u8 {
        return Err("mmap for guest RAM failed".into());
    }
    let mem_region = kvm_userspace_memory_region {
        slot: 0,
        flags: 0,
        guest_phys_addr: GUEST_RAM_START,
        memory_size: mem_size as u64,
        userspace_addr: host_mem as u64,
    };
    // KVM_SET_USER_MEMORY_REGION
    unsafe { vm.set_user_memory_region(mem_region)? };
    println!("[toyvmm] guest RAM: {} MiB at GPA 0x{GUEST_RAM_START:08x}", mem_size / 1024 / 1024);

    let image = fs::read(&image_path)?;
    assert!(image.len() as u64 <= GUEST_IMAGE_OFFSET, "guest image too large");
    unsafe {
        std::ptr::copy_nonoverlapping(image.as_ptr(), host_mem.add(GUEST_IMAGE_OFFSET as usize), image.len());
    }
    println!("[toyvmm] loaded {image_path} ({} bytes) at GPA 0x{GUEST_IMAGE_GPA:08x}", image.len());

    let mut vcpu = vm.create_vcpu(0)?; // KVM_CREATE_VCPU
    let mut kvi = kvm_vcpu_init::default();
    vm.get_preferred_target(&mut kvi)?; // KVM_ARM_PREFERRED_TARGET
    vcpu.vcpu_init(&kvi)?; // KVM_ARM_VCPU_INIT

    // ------------------------------------------------------------------
    // 中断模式：初始化 vGICv3。
    // 【顺序要求】必须在所有 vCPU 创建之后、第一次 KVM_RUN 之前。
    // ------------------------------------------------------------------
    if irq_mode {
        gic::create_gicv3(&vm)?;
    }

    // ------------------------------------------------------------------
    // 入口上下文（KVM_SET_ONE_REG）：PC / SP / PSTATE
    // ------------------------------------------------------------------
    vcpu.set_one_reg(arm64_core_reg_id(PT_REGS_PC_WORD_OFFSET), &GUEST_IMAGE_GPA.to_le_bytes())?;
    vcpu.set_one_reg(arm64_core_reg_id(PT_REGS_SP_WORD_OFFSET), &GUEST_STACK_TOP.to_le_bytes())?;
    vcpu.set_one_reg(
        arm64_core_reg_id(PT_REGS_PSTATE_WORD_OFFSET),
        &PSTATE_EL1H_MASKED.to_le_bytes(),
    )?;
    println!("[toyvmm] entry: PC = 0x{GUEST_IMAGE_GPA:08x}, SP = 0x{GUEST_STACK_TOP:08x} ({mode})",
             mode = if irq_mode { "irq" } else { "poll" });

    // ------------------------------------------------------------------
    // 设备总线：注册 PL011 串口（含教学扩展的关机寄存器 @0x10）
    // ------------------------------------------------------------------
    let mut bus = Bus::new();
    let serial = Rc::new(RefCell::new(Pl011::new(if irq_mode {
        Some(UART_SPI)
    } else {
        None
    })));
    bus.register(UART_BASE, UART_REG_SIZE, serial.clone());

    // ------------------------------------------------------------------
    // vCPU 运行循环
    // ------------------------------------------------------------------
    println!("[toyvmm] === entering guest ===");
    let mut mmio_ops = 0u64;
    loop {
        // 【正确性兜底】标准信号不排队，SIGUSR1 可能丢失（主线程此刻若不在
        // KVM_RUN，信号会被别的系统调用"吃掉"），所以每轮都直接检查输入队列；
        // 【时序关键】收输入后必须立刻下发中断——注入和 KVM_RUN 之间
        // 不能隔任何东西，否则电平意图会卡在一次不返回的 KVM_RUN 里
        // （guest 睡 wfe 时正是如此）。
        let bytes = input_queue_bytes(&input_queue);
        if !bytes.is_empty() {
            serial.borrow_mut().push_input(&bytes);
        }
        inject_pending_irqs(&vm, &serial)?;

        match vcpu.run() {
            // ---- 正常退出：按原因分发 ----
            Ok(VcpuExit::MmioWrite(addr, data)) => {
                mmio_ops += 1;
                if !bus.dispatch_write(addr, data) {
                    println!("\n[toyvmm] unknown MMIO write at 0x{addr:08x}");
                }
            }
            Ok(VcpuExit::MmioRead(addr, data)) => {
                mmio_ops += 1;
                if !bus.dispatch_read(addr, data) {
                    println!("\n[toyvmm] unknown MMIO read at 0x{addr:08x}, returning zeros");
                }
            }
            Ok(VcpuExit::SystemEvent(reason, _)) => {
                println!("\n[toyvmm] guest system event (reason={reason}), shutting down");
                break;
            }
            Ok(other) => return Err(format!("unhandled vCPU exit: {other:?}").into()),

            // ---- KVM_RUN 被 SIGUSR1 打断：低延迟快路径 ----
            // 输入已按上述兜底路径入队，这里什么都不用做，重新进 KVM_RUN 即可。
            Err(e) if e.errno() == libc::EINTR => {}
            Err(e) => return Err(e.into()),
        }

        // MMIO 访问可能改变设备电平（guest 读走数据 / 改写 IMSC），
        // 同样在下一轮 KVM_RUN 之前完成注入。
        inject_pending_irqs(&vm, &serial)?;

        // guest 请求关机（写 0x0900_0010 = 0x1）
        if serial.borrow().shutdown_requested {
            println!("\n[toyvmm] guest requested shutdown");
            break;
        }
    }

    let s = serial.borrow();
    println!(
        "[toyvmm] === guest exited: MMIO ops {mmio_ops}, TX chars {}, IRQ injections {} ===",
        s.tx_count, s.irq_injections
    );
    running.store(false, Ordering::Relaxed);
    Ok(())
}

/// 把设备待注入的中断电平统一下发给 KVM（KVM_IRQ_LINE）。
///
/// 【ARM 特有的编码】KVM_IRQ_LINE 的 irq 字段不是裸中断号，而是：
///   type << KVM_ARM_IRQ_TYPE_SHIFT | 中断号
/// 类型：0=CPU(SGI/PPI 到指定 vCPU)、1=SPI、2=PPI。裸传 33 会被内核
/// 解码成"type=CPU → intid=33 越界"而返回 ENXIO——本阶段调试实录。
/// 对应内核头文件 arch/arm64/include/uapi/asm/kvm.h 的 KVM_ARM_IRQ_SPI() 宏。
fn inject_pending_irqs(
    vm: &kvm_ioctls::VmFd,
    serial: &Rc<RefCell<Pl011>>,
) -> Result<(), Box<dyn Error>> {
    let mut s = serial.borrow_mut();
    while let Some((spi, level)) = s.drain_irq_event() {
        let irq = u32::from(kvm_bindings::KVM_ARM_IRQ_TYPE_SPI) << kvm_bindings::KVM_ARM_IRQ_TYPE_SHIFT | spi;
        vm.set_irq_line(irq, level)?; // KVM_IRQ_LINE
        println!("[toyvmm] IRQ SPI{spi} -> {level}");
    }
    Ok(())
}

/// 非阻塞地把共享队列掏空（只在主循环上下文调用）。
fn input_queue_bytes(queue: &Arc<Mutex<VecDeque<u8>>>) -> Vec<u8> {
    let mut q = queue.lock().unwrap();
    let out: Vec<u8> = q.drain(..).collect();
    out
}
