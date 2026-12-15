//! 裸 guest 观测实验共用的最小 KVM 运行器。
//!
//! 与正式 src/main.rs 保持相同的 VM 创建顺序，但只支持轮询串口，并额外提供：
//! 1. 按 MMIO 方向和寄存器偏移统计访问次数；
//! 2. 可选的 PL011 读写跟踪（过滤高频 UARTFR 轮询）。

use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::sync::{Arc, Mutex};

use kvm_bindings::{
    kvm_userspace_memory_region, kvm_vcpu_init, KVM_REG_ARM64, KVM_REG_ARM_CORE, KVM_REG_SIZE_U64,
};
use kvm_ioctls::{Kvm, VcpuExit};
use toyvmm::bus::Bus;
use toyvmm::serial::{Pl011, PL011_MMIO_BASE};
use toyvmm::term::{InputPump, RawModeGuard};

const GUEST_RAM_START: u64 = 0x4000_0000;
const GUEST_RAM_SIZE: usize = 128 * 1024 * 1024;
const GUEST_IMAGE_OFFSET: u64 = 0x8_0000;
const GUEST_IMAGE_GPA: u64 = GUEST_RAM_START + GUEST_IMAGE_OFFSET;
const GUEST_STACK_TOP: u64 = GUEST_RAM_START + 16 * 1024 * 1024;

fn arm64_core_reg_id(word_offset: u64) -> u64 {
    KVM_REG_ARM64 | KVM_REG_SIZE_U64 | u64::from(KVM_REG_ARM_CORE) | word_offset
}

const PT_REGS_SP_WORD_OFFSET: u64 = 31 * 2;
const PT_REGS_PC_WORD_OFFSET: u64 = 32 * 2;
const PT_REGS_PSTATE_WORD_OFFSET: u64 = 33 * 2;
const PSTATE_EL1H_MASKED: u64 = 0x3c5;

fn access_name(direction: &str, addr: u64) -> String {
    if (PL011_MMIO_BASE..PL011_MMIO_BASE + 0x1000).contains(&addr) {
        format!("{direction} PL011 offset={:#05x}", addr - PL011_MMIO_BASE)
    } else {
        format!("{direction} unknown addr={addr:#010x}")
    }
}

/// 运行轮询 guest。trace=true 时打印除 UARTFR 外的 PL011 MMIO 访问。
pub fn run_poll_guest(image_path: &str, trace: bool) -> Result<(), Box<dyn Error>> {
    let _raw = RawModeGuard::new();
    toyvmm::term::install_sigusr1()?;
    let input = InputPump::start();

    let kvm = Kvm::new()?;
    let vm = kvm.create_vm()?;
    let host_mem = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            GUEST_RAM_SIZE,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    if host_mem == libc::MAP_FAILED {
        return Err("mmap for guest RAM failed".into());
    }

    // KVM_SET_USER_MEMORY_REGION：把宿主匿名内存登记为 guest RAM。
    unsafe {
        vm.set_user_memory_region(kvm_userspace_memory_region {
            slot: 0,
            flags: 0,
            guest_phys_addr: GUEST_RAM_START,
            memory_size: GUEST_RAM_SIZE as u64,
            userspace_addr: host_mem as u64,
        })?;
    }

    let image = fs::read(image_path)?;
    if image.len() as u64 > GUEST_IMAGE_OFFSET {
        return Err("guest image too large".into());
    }
    unsafe {
        std::ptr::copy_nonoverlapping(
            image.as_ptr(),
            host_mem.cast::<u8>().add(GUEST_IMAGE_OFFSET as usize),
            image.len(),
        );
    }

    let mut vcpu = vm.create_vcpu(0)?; // KVM_CREATE_VCPU
    let mut kvi = kvm_vcpu_init::default();
    vm.get_preferred_target(&mut kvi)?; // KVM_ARM_PREFERRED_TARGET
    vcpu.vcpu_init(&kvi)?; // KVM_ARM_VCPU_INIT

    // KVM_SET_ONE_REG：设置入口 PC、SP 和 EL1h 初始状态。
    vcpu.set_one_reg(
        arm64_core_reg_id(PT_REGS_PC_WORD_OFFSET),
        &GUEST_IMAGE_GPA.to_le_bytes(),
    )?;
    vcpu.set_one_reg(
        arm64_core_reg_id(PT_REGS_SP_WORD_OFFSET),
        &GUEST_STACK_TOP.to_le_bytes(),
    )?;
    vcpu.set_one_reg(
        arm64_core_reg_id(PT_REGS_PSTATE_WORD_OFFSET),
        &PSTATE_EL1H_MASKED.to_le_bytes(),
    )?;

    let mut bus = Bus::new();
    // spi=None：本实验专注 MMIO；没有 vGIC 时也不会尝试注入中断。
    let serial = Arc::new(Mutex::new(Pl011::new(None)));
    bus.register(PL011_MMIO_BASE, 0x1000, serial.clone());

    let mut accesses = BTreeMap::<String, u64>::new();
    eprintln!("[实验] image={image_path}, PC={GUEST_IMAGE_GPA:#x}, trace={trace}");
    eprintln!("[实验] 输入字符会回显，输入 q 退出；MMIO 统计在退出时打印");

    loop {
        let bytes = input.drain();
        if !bytes.is_empty() {
            serial.lock().unwrap().push_input(&bytes);
        }

        // KVM_RUN：进入 guest，直到 MMIO、系统事件或信号等原因退出。
        match vcpu.run() {
            Ok(VcpuExit::MmioWrite(addr, data)) => {
                *accesses.entry(access_name("W", addr)).or_default() += 1;
                let is_uartfr = addr == PL011_MMIO_BASE + 0x18;
                if trace && !is_uartfr {
                    eprintln!(
                        "[MMIO W] addr={addr:#010x}, len={}, data={:02x?}",
                        data.len(),
                        data
                    );
                }
                if !bus.dispatch_write(addr, data) {
                    return Err(format!("unknown MMIO write at {addr:#x}").into());
                }
            }
            Ok(VcpuExit::MmioRead(addr, data)) => {
                *accesses.entry(access_name("R", addr)).or_default() += 1;
                if !bus.dispatch_read(addr, data) {
                    data.fill(0);
                }
                let is_uartfr = addr == PL011_MMIO_BASE + 0x18;
                if trace && !is_uartfr {
                    eprintln!(
                        "[MMIO R] addr={addr:#010x}, len={}, data={:02x?}",
                        data.len(),
                        data
                    );
                }
            }
            Ok(VcpuExit::SystemEvent(reason, _)) => {
                eprintln!("[实验] guest system event: reason={reason}");
                break;
            }
            Err(e) if e.errno() == libc::EINTR => {}
            Err(e) => return Err(e.into()),
            Ok(other) => return Err(format!("unhandled vCPU exit: {other:?}").into()),
        }

        if serial.lock().unwrap().shutdown_requested {
            break;
        }
    }

    eprintln!("[实验] ===== MMIO 访问统计 =====");
    for (name, count) in &accesses {
        eprintln!("[实验] {name}: {count}");
    }
    eprintln!(
        "[实验] 总 MMIO={}，串口 TX 字符={}",
        accesses.values().sum::<u64>(),
        serial.lock().unwrap().tx_count
    );
    Ok(())
}
