//! Linux 引导模式：把未修改的 Linux 内核跑起来。
//!
//! 与裸 guest 模式的区别：
//! 1. 镜像 = Linux kernel Image（arm64 引导协议：x0 = DTB 地址，PC = 基址+text_offset）
//! 2. 需要 FDT 告诉内核"这台机器长什么样"（fdt.rs）
//! 3. 需要 initrd（cpio 打包的 busybox 用户态）
//! 4. 关机走真正的 PSCI SYSTEM_OFF → KVM_EXIT_SYSTEM_EVENT（第一次！）
//! 5. 内存要够大：Image 会在 RAM 低端自解压出完整内核（含 bss），512 MiB

use std::cell::RefCell;
use std::error::Error;
use std::fs;
use std::rc::Rc;

use kvm_bindings::{
    kvm_userspace_memory_region, kvm_vcpu_init, KVM_ARM_VCPU_PSCI_0_2, KVM_REG_ARM64,
    KVM_REG_ARM_CORE, KVM_REG_SIZE_U64, KVM_SYSTEM_EVENT_RESET, KVM_SYSTEM_EVENT_SHUTDOWN,
};
use kvm_ioctls::{Kvm, VcpuExit};

use crate::bus::Bus;
use crate::fdt::build_fdt;
use crate::gic;
use crate::serial::{self, Pl011};
use crate::term::{self, InputPump, RawModeGuard};
use crate::virtio_blk::{self, VirtioBlock};

// ---- Linux 模式布局（512 MiB RAM：[0x40000000, 0x60000000)）----
const LINUX_RAM_SIZE: usize = 512 * 1024 * 1024;
const KERNEL_GPA: u64 = 0x4000_0000; // Image 加载点（2 MiB 对齐，协议要求）
const INITRD_GPA: u64 = 0x5F00_0000; // RAM 顶附近，远离内核解压区
const INITRD_MAX_SIZE: u64 = 16 * 1024 * 1024;
const FDT_GPA: u64 = 0x5FF0_0000; // 设备树放在 RAM 顶
const LINUX_STACK_TOP: u64 = 0x5FE0_0000;

/// 内核命令行。console=ttyAMA0 对应 FDT 里 arm,pl011 串口；
/// earlycon 让最早期启动日志就有输出（哪怕正式 console 还没注册）；
/// panic=10 在 init 异常退出时兜底延时重启（触发 PSCI SYSTEM_RESET -> KVM_EXIT_SYSTEM_EVENT）。
/// 注：不加 reboot=t——该参数是 x86 的 BIOS 重启类型提示（kernel/reboot.c），arm64 无意义。
const CMDLINE: &str = "console=ttyAMA0 earlycon=pl011,0x09000000 panic=10";

fn arm64_core_reg_id(word_offset: u64) -> u64 {
    KVM_REG_ARM64 | KVM_REG_SIZE_U64 | (u64::from(KVM_REG_ARM_CORE)) | word_offset
}
const PT_REGS_SP_WORD_OFFSET: u64 = 31 * 2;
const PT_REGS_PC_WORD_OFFSET: u64 = 32 * 2;
const PT_REGS_PSTATE_WORD_OFFSET: u64 = 33 * 2;
const PSTATE_EL1H_MASKED: u64 = 0x3c5;

pub fn run(args: &[String]) -> Result<(), Box<dyn Error>> {
    // ---- 参数：--kernel <path> --initrd <path> [--irq] ----
    let mut kernel_path: Option<String> = None;
    let mut initrd_path: Option<String> = None;
    let mut disk_path: Option<String> = None;
    let mut irq_mode = false;
    let mut it = args.iter().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--kernel" => kernel_path = it.next().cloned(),
            "--initrd" => initrd_path = it.next().cloned(),
            "--disk" => disk_path = it.next().cloned(),
            "--irq" => irq_mode = true,
            _ => {}
        }
    }
    let kernel_path = kernel_path.ok_or("缺少 --kernel <Image 路径>")?;
    let initrd_path = initrd_path.ok_or("缺少 --initrd <cpio 路径>")?;

    let _raw = RawModeGuard::new();
    term::install_sigusr1()?;
    let input = InputPump::start();

    // ---- KVM：VM + 512 MiB RAM ----
    let kvm = Kvm::new()?;
    assert_eq!(kvm.get_api_version(), 12);
    let vm = kvm.create_vm()?;

    let host_mem = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            LINUX_RAM_SIZE,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        ) as *mut u8
    };
    if host_mem == libc::MAP_FAILED as *mut u8 {
        return Err("mmap for guest RAM failed".into());
    }
    // KVM_SET_USER_MEMORY_REGION：登记 512 MiB RAM
    unsafe {
        vm.set_user_memory_region(kvm_userspace_memory_region {
            slot: 0,
            flags: 0,
            guest_phys_addr: 0x4000_0000,
            memory_size: LINUX_RAM_SIZE as u64,
            userspace_addr: host_mem as u64,
        })?;
    }
    println!(
        "[toyvmm] guest RAM: {} MiB at GPA 0x40000000",
        LINUX_RAM_SIZE / 1024 / 1024
    );

    // ---- 加载内核 Image ----
    // arm64 Image 头（Documentation/arch/kvm/api.rst 之外的 booting.rst）：
    //   +0x08: text_offset（u64 LE）——入口 = 加载基址 + text_offset
    let kernel = fs::read(&kernel_path)?;
    if kernel.len() < 0x100 {
        return Err("kernel image too small".into());
    }
    let text_offset = u64::from_le_bytes(kernel[8..16].try_into().unwrap());
    let entry = KERNEL_GPA + text_offset;
    unsafe {
        std::ptr::copy_nonoverlapping(kernel.as_ptr(), host_mem, kernel.len());
    }
    println!(
        "[toyvmm] kernel: {kernel_path} ({} bytes), text_offset=0x{text_offset:x}, entry=0x{entry:08x}",
        kernel.len()
    );

    // ---- 加载 initrd ----
    let initrd = fs::read(&initrd_path)?;
    if initrd.len() as u64 > INITRD_MAX_SIZE {
        return Err("initrd too large".into());
    }
    let initrd_start = INITRD_GPA;
    let initrd_end = initrd_start + initrd.len() as u64;
    unsafe {
        std::ptr::copy_nonoverlapping(
            initrd.as_ptr(),
            host_mem.add((initrd_start - 0x4000_0000) as usize),
            initrd.len(),
        );
    }
    println!(
        "[toyvmm] initrd: {initrd_path} ({} bytes) at 0x{initrd_start:08x}",
        initrd.len()
    );

    // ---- 生成 FDT 并写入 ----
    let fdt = build_fdt(
        0x4000_0000,
        LINUX_RAM_SIZE as u64,
        initrd_start,
        initrd_end,
        CMDLINE,
        disk_path.is_some(),
    );
    unsafe {
        std::ptr::copy_nonoverlapping(
            fdt.as_ptr(),
            host_mem.add((FDT_GPA - 0x4000_0000) as usize),
            fdt.len(),
        );
    }
    println!("[toyvmm] FDT: {} bytes at 0x{FDT_GPA:08x}", fdt.len());

    // ---- vCPU ----
    let mut vcpu = vm.create_vcpu(0)?;
    let mut kvi = kvm_vcpu_init::default();
    // KVM_ARM_PREFERRED_TARGET
    vm.get_preferred_target(&mut kvi)?;
    // 请求 PSCI v0.2 支持：KVM_ARM_VCPU_INIT 会读取 kvi.features 中的能力位。
    // 若不设置 KVM_ARM_VCPU_PSCI_0_2，KVM 默认只实现 PSCI v0.1（见内核 include/kvm/arm_psci.h），
    // 此时 PSCI_VERSION / SYSTEM_OFF / SYSTEM_RESET 全部返回 NOT_SUPPORTED，
    // guest 会打印 "PSCIv65535.65535"，且关机/重启无法触发 KVM_EXIT_SYSTEM_EVENT。
    // 对照 firecracker src/vmm/src/arch/aarch64/vcpu.rs 的 default_kvi()。
    kvi.features[0] |= 1 << KVM_ARM_VCPU_PSCI_0_2;
    // KVM_ARM_VCPU_INIT
    vcpu.vcpu_init(&kvi)?;

    if irq_mode {
        gic::create_gicv3(&vm)?;
    }

    // arm64 引导协议：x0 = DTB 物理地址；PC = 入口；SP 指向 RAM 顶部
    vcpu.set_one_reg(arm64_core_reg_id(0), &FDT_GPA.to_le_bytes())?; // x0
    vcpu.set_one_reg(
        arm64_core_reg_id(PT_REGS_PC_WORD_OFFSET),
        &entry.to_le_bytes(),
    )?;
    vcpu.set_one_reg(
        arm64_core_reg_id(PT_REGS_SP_WORD_OFFSET),
        &LINUX_STACK_TOP.to_le_bytes(),
    )?;
    vcpu.set_one_reg(
        arm64_core_reg_id(PT_REGS_PSTATE_WORD_OFFSET),
        &PSTATE_EL1H_MASKED.to_le_bytes(),
    )?;
    println!("[toyvmm] booting Linux: x0(FDT)=0x{FDT_GPA:08x}, PC=0x{entry:08x}");

    // ---- 串口 ----
    let mut bus = Bus::new();
    let serial_dev = Rc::new(RefCell::new(Pl011::new(if irq_mode {
        Some(serial::PL011_SPI)
    } else {
        None
    })));
    // Linux shell 的键盘输入通常逐字符触发 RX 电平变化；关闭 IRQ 教学日志，
    // 否则每个按键会插入两行 VMM 输出，破坏 ttyAMA0 的交互体验。
    serial_dev.borrow_mut().set_irq_trace(false);
    bus.register(serial::PL011_MMIO_BASE, 0x1000, serial_dev.clone());

    // ---- virtio-blk（可选）----
    // File 同时打开读写，VIRTIO_BLK_T_IN/OUT 最终分别落到 pread/pwrite；设备拿到
    // guest RAM 的 host 映射，是为了按 descriptor 中的 GPA 直接搬运数据。
    let block_dev = if let Some(path) = disk_path {
        let disk = fs::OpenOptions::new().read(true).write(true).open(&path)?;
        let block = Rc::new(RefCell::new(VirtioBlock::new(
            host_mem,
            0x4000_0000,
            LINUX_RAM_SIZE,
            disk,
        )?));
        println!(
            "[toyvmm] virtio-blk: {path} ({} MiB) at MMIO 0x{:08x}, SPI{}",
            block.borrow().capacity_bytes() / 1024 / 1024,
            virtio_blk::VIRTIO_BLK_MMIO_BASE,
            virtio_blk::VIRTIO_BLK_SPI
        );
        bus.register(
            virtio_blk::VIRTIO_BLK_MMIO_BASE,
            virtio_blk::VIRTIO_BLK_MMIO_SIZE,
            block.clone(),
        );
        Some(block)
    } else {
        None
    };

    // ---- 运行循环（与裸 guest 模式同构）----
    println!("[toyvmm] === entering Linux ===");
    loop {
        let bytes = input.drain();
        if !bytes.is_empty() {
            serial_dev.borrow_mut().push_input(&bytes);
        }
        serial::inject_pending_irqs(&vm, &serial_dev)?;
        if let Some(block) = &block_dev {
            virtio_blk::inject_pending_irq(&vm, block)?;
        }

        match vcpu.run() {
            Ok(VcpuExit::MmioWrite(addr, data)) => {
                if !bus.dispatch_write(addr, data) {
                    println!("\n[toyvmm] unknown MMIO write at 0x{addr:08x}");
                }
            }
            Ok(VcpuExit::MmioRead(addr, data)) => {
                if !bus.dispatch_read(addr, data) {
                    data.fill(0);
                }
            }
            // PSCI SYSTEM_OFF / SYSTEM_RESET：KVM 转成 KVM_EXIT_SYSTEM_EVENT 退出
            Ok(VcpuExit::SystemEvent(reason, _)) => {
                let action = match reason {
                    KVM_SYSTEM_EVENT_SHUTDOWN => "powered off",
                    KVM_SYSTEM_EVENT_RESET => "rebooted (reset)",
                    _ => "stopped",
                };
                println!("\n[toyvmm] guest system event (reason={reason}) —— Linux {action}");
                break;
            }
            Err(e) if e.errno() == libc::EINTR => {}
            Err(e) => return Err(e.into()),
            Ok(other) => println!("[toyvmm] unhandled exit: {other:?}"),
        }

        serial::inject_pending_irqs(&vm, &serial_dev)?;
        if let Some(block) = &block_dev {
            virtio_blk::inject_pending_irq(&vm, block)?;
        }
        if serial_dev.borrow().shutdown_requested {
            break;
        }
    }
    if let Some(block) = &block_dev {
        let b = block.borrow();
        println!(
            "[toyvmm] virtio-blk stats: requests={}, read={} KiB, written={} KiB",
            b.requests,
            b.bytes_read / 1024,
            b.bytes_written / 1024
        );
    }
    println!("[toyvmm] === VM stopped ===");
    Ok(())
}
