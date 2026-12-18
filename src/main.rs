//! minivm —— 教学用极简 VMM
//!
//! 两种模式：
//!   minivm <guest.bin> [--irq]                 裸 guest 模式（阶段 2/3）
//!   minivm --kernel Image --initrd x.cpio.gz [--disk rootfs.ext4] [--tap tap0] [--irq] [--smp N]
//!       Linux 引导模式（阶段 4～7，见 linux.rs）
//!
//! 裸 guest 模式的整机创建与运行循环在本文件；共享件在 term.rs（终端/信号）。

use std::error::Error;
use std::fs;
use std::sync::{Arc, Mutex};

use kvm_bindings::{
    kvm_userspace_memory_region, kvm_vcpu_init, KVM_REG_ARM64, KVM_REG_ARM_CORE,
    KVM_REG_SIZE_U64,
};
use kvm_ioctls::{Kvm, VcpuExit};

use minivm::bus::Bus;
use minivm::serial::Pl011;
use minivm::term::{InputPump, RawModeGuard};

// ============================================================================
// guest 物理内存布局（裸 guest 模式）
// ============================================================================
const GUEST_RAM_START: u64 = 0x4000_0000;
const GUEST_RAM_SIZE: usize = 128 * 1024 * 1024;
const GUEST_IMAGE_OFFSET: u64 = 0x8_0000;
const GUEST_IMAGE_GPA: u64 = GUEST_RAM_START + GUEST_IMAGE_OFFSET;
const GUEST_STACK_TOP: u64 = GUEST_RAM_START + 16 * 1024 * 1024;

// ============================================================================
// aarch64 核心寄存器 ID 编码（低 16 位是"字偏移"，阶段 2 文档 §3.2）
// ============================================================================
fn arm64_core_reg_id(user_pt_regs_word_offset: u64) -> u64 {
    KVM_REG_ARM64 | KVM_REG_SIZE_U64 | (u64::from(KVM_REG_ARM_CORE)) | user_pt_regs_word_offset
}

const PT_REGS_SP_WORD_OFFSET: u64 = 31 * 2; // 248 字节 / 4
const PT_REGS_PC_WORD_OFFSET: u64 = 32 * 2; // 256 字节 / 4
const PT_REGS_PSTATE_WORD_OFFSET: u64 = 33 * 2; // 264 字节 / 4

/// 入口 PSTATE：EL1h + DAIF 全屏蔽（guest 自己决定何时开中断）。
const PSTATE_EL1H_MASKED: u64 = 0x3c5;

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--kernel") {
        return minivm::linux::run(&args);
    }
    run_bare_guest(&args)
}

fn run_bare_guest(args: &[String]) -> Result<(), Box<dyn Error>> {
    // ------------------------------------------------------------------
    // 参数：minivm <guest.bin> [--irq]
    // ------------------------------------------------------------------
    let mut positional = args.iter().skip(1).filter(|a| !a.starts_with("--"));
    let image_path = positional
        .next()
        .cloned()
        .unwrap_or_else(|| "guest/guest.bin".to_string());
    let irq_mode = args.iter().any(|a| a == "--irq");

    let _raw = RawModeGuard::new();
    minivm::term::install_sigusr1()?;
    let input = InputPump::start();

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
    unsafe {
        vm.set_user_memory_region(kvm_userspace_memory_region {
            slot: 0,
            flags: 0,
            guest_phys_addr: GUEST_RAM_START,
            memory_size: mem_size as u64,
            userspace_addr: host_mem as u64,
        })?; // KVM_SET_USER_MEMORY_REGION
    }
    println!("[minivm] guest RAM: {} MiB at GPA 0x{GUEST_RAM_START:08x}", mem_size / 1024 / 1024);

    let image = fs::read(&image_path)?;
    assert!(image.len() as u64 <= GUEST_IMAGE_OFFSET, "guest image too large");
    unsafe {
        std::ptr::copy_nonoverlapping(image.as_ptr(), host_mem.add(GUEST_IMAGE_OFFSET as usize), image.len());
    }
    println!("[minivm] loaded {image_path} ({} bytes) at GPA 0x{GUEST_IMAGE_GPA:08x}", image.len());

    let mut vcpu = vm.create_vcpu(0)?; // KVM_CREATE_VCPU
    let mut kvi = kvm_vcpu_init::default();
    vm.get_preferred_target(&mut kvi)?; // KVM_ARM_PREFERRED_TARGET
    vcpu.vcpu_init(&kvi)?; // KVM_ARM_VCPU_INIT

    // 中断模式：vGICv3 初始化（必须在所有 vCPU 创建之后、第一次 KVM_RUN 之前）
    if irq_mode {
        minivm::gic::create_gicv3(&vm)?;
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
    println!("[minivm] entry: PC = 0x{GUEST_IMAGE_GPA:08x}, SP = 0x{GUEST_STACK_TOP:08x} ({mode})",
             mode = if irq_mode { "irq" } else { "poll" });

    // ------------------------------------------------------------------
    // 设备总线：PL011 串口（含关机寄存器 @0x10 教学扩展）
    // ------------------------------------------------------------------
    let mut bus = Bus::new();
    let serial = Arc::new(Mutex::new(Pl011::new(if irq_mode {
        Some(minivm::serial::PL011_SPI)
    } else {
        None
    })));
    bus.register(minivm::serial::PL011_MMIO_BASE, 0x1000, serial.clone());

    // ------------------------------------------------------------------
    // vCPU 运行循环
    // ------------------------------------------------------------------
    println!("[minivm] === entering guest ===");
    let mut mmio_ops = 0u64;
    loop {
        // 【正确性兜底】标准信号不排队会丢（阶段 3 文档 §2.5），每轮直接查队列；
        // 【时序关键】收输入后立刻注入中断——注入与 KVM_RUN 之间不能隔任何东西。
        let bytes = input.drain();
        if !bytes.is_empty() {
            serial.lock().unwrap().push_input(&bytes);
        }
        minivm::serial::inject_pending_irqs(&vm, &serial)?;

        match vcpu.run() {
            Ok(VcpuExit::MmioWrite(addr, data)) => {
                //println!("\n[minivm] MMIO write at 0x{addr:08x}");
                mmio_ops += 1;
                if !bus.dispatch_write(addr, data) {
                    println!("\n[minivm] unknown MMIO write at 0x{addr:08x}");
                }
            }
            Ok(VcpuExit::MmioRead(addr, data)) => {
                mmio_ops += 1;
                //println!("\n[minivm] MMIO read at 0x{addr:08x}");
                if !bus.dispatch_read(addr, data) {
                    println!("\n[minivm] unknown MMIO read at 0x{addr:08x}, returning zeros");
                    data.fill(0);
                }
            }
            Ok(VcpuExit::SystemEvent(reason, _)) => {
                println!("\n[minivm] guest system event (reason={reason}), shutting down");
                break;
            }
            // KVM_RUN 被 SIGUSR1 打断：低延迟快路径，重新进 KVM_RUN 即可
            Err(e) if e.errno() == libc::EINTR => {}
            Err(e) => return Err(e.into()),
            Ok(other) => return Err(format!("unhandled vCPU exit: {other:?}").into()),
        }

        // MMIO 访问可能改变设备电平（guest 读走数据 / 改写 IMSC）
        minivm::serial::inject_pending_irqs(&vm, &serial)?;

        if serial.lock().unwrap().shutdown_requested {
            println!("\n[minivm] guest requested shutdown");
            break;
        }
    }

    let s = serial.lock().unwrap();
    println!(
        "[minivm] === guest exited: MMIO ops {mmio_ops}, TX chars {}, IRQ injections {} ===",
        s.tx_count, s.irq_injections
    );
    Ok(())
}
