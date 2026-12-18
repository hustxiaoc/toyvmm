//! Linux 引导模式：把未修改的 Linux 内核跑起来。
//!
//! 与裸 guest 模式的区别：
//! 1. 镜像 = Linux kernel Image（arm64 引导协议：x0 = DTB 地址，PC = 基址+text_offset）
//! 2. 需要 FDT 告诉内核"这台机器长什么样"（fdt.rs）
//! 3. 需要 initrd（cpio 打包的 busybox 用户态）
//! 4. 关机走真正的 PSCI SYSTEM_OFF → KVM_EXIT_SYSTEM_EVENT
//! 5. 内存要够大：Image 会在 RAM 低端自解压出完整内核（含 bss），512 MiB
//! 6. 阶段 6 支持 SMP：每个 vCPU 独占一个宿主线程，共享 MMIO 设备则加锁

use std::error::Error;
use std::fs;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use kvm_bindings::{
    kvm_userspace_memory_region, kvm_vcpu_init, KVM_ARM_VCPU_POWER_OFF, KVM_ARM_VCPU_PSCI_0_2,
    KVM_REG_ARM64, KVM_REG_ARM64_SYSREG, KVM_REG_ARM64_SYSREG_OP0_SHIFT,
    KVM_REG_ARM64_SYSREG_OP2_SHIFT, KVM_REG_ARM_CORE, KVM_REG_SIZE_U64, KVM_SYSTEM_EVENT_RESET,
    KVM_SYSTEM_EVENT_SHUTDOWN,
};
use kvm_ioctls::{IoEventAddress, Kvm, NoDatamatch, VcpuExit, VcpuFd};

use crate::bus::Bus;
use crate::fdt::build_fdt;
use crate::gic;
use crate::serial::{self, Pl011};
use crate::term::{self, InputPump, RawModeGuard};
use crate::virtio_blk::{self, VirtioBlock};
use crate::virtio_net::{self, NetRuntime, VirtioNet};

// ---- Linux 模式布局（512 MiB RAM：[0x40000000, 0x60000000)）----
const LINUX_RAM_START: u64 = 0x4000_0000;
const LINUX_RAM_SIZE: usize = 512 * 1024 * 1024;
const KERNEL_GPA: u64 = LINUX_RAM_START; // Image 加载点（2 MiB 对齐，协议要求）
const INITRD_GPA: u64 = 0x5F00_0000; // RAM 顶附近，远离内核解压区
const INITRD_MAX_SIZE: u64 = 16 * 1024 * 1024;
const FDT_GPA: u64 = 0x5FF0_0000; // 设备树放在 RAM 顶
const LINUX_STACK_TOP: u64 = 0x5FE0_0000;

/// 教学版限制宿主线程数量；32 个 GIC redistributor 占 4 MiB，仍位于 PL011 之前。
const MAX_SMP: usize = 32;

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

// MPIDR_EL1 的 KVM_GET_ONE_REG 编码。op0=3、op2=5，其余字段为 0，
// 出自 arch/arm64/include/asm/sysreg.h 的 SYS_MPIDR_EL1；寄存器 ID 布局出自
// arch/arm64/include/uapi/asm/kvm.h 的 ARM64_SYS_REG 宏。
const MPIDR_EL1: u64 = KVM_REG_ARM64
    | KVM_REG_SIZE_U64
    | KVM_REG_ARM64_SYSREG as u64
    | (3 << KVM_REG_ARM64_SYSREG_OP0_SHIFT)
    | (5 << KVM_REG_ARM64_SYSREG_OP2_SHIFT);

struct Machine {
    vm: kvm_ioctls::VmFd,
    bus: Bus,
    serial: Arc<Mutex<Pl011>>,
    block: Option<Arc<Mutex<VirtioBlock>>>,
    net: Option<Arc<Mutex<VirtioNet>>>,
}

/// 主线程用来踢醒一个可能阻塞在 KVM_RUN 中的 vCPU。
///
/// immediate_exit 指向该 vCPU 私有的 kvm_run mmap，不能用普通 Rust 引用共享：
/// 所有访问都按 KVM API 的约定通过 AtomicU8 完成。state 锁保证 vCPU 退出并
/// munmap 之后，其他线程不会再写这块地址。
struct VcpuControl {
    immediate_exit_addr: usize,
    state: Mutex<VcpuControlState>,
}

struct VcpuControlState {
    tid: libc::pid_t,
    active: bool,
}

impl VcpuControl {
    fn new(vcpu: &mut VcpuFd) -> Self {
        let immediate_exit_addr = &mut vcpu.get_kvm_run().immediate_exit as *mut u8 as usize;
        Self {
            immediate_exit_addr,
            state: Mutex::new(VcpuControlState {
                tid: 0,
                active: true,
            }),
        }
    }

    fn immediate_exit(&self) -> &AtomicU8 {
        // SAFETY：地址来自 VcpuFd::get_kvm_run() 返回的 kvm_run.immediate_exit。
        // new 之后 vCPU 仍存活；drop 前 deactivate 与 kick 通过同一把锁排除并发。
        unsafe { &*(self.immediate_exit_addr as *const AtomicU8) }
    }

    fn register_current_thread(&self) {
        let mut state = self.state.lock().unwrap();
        state.tid = unsafe { libc::gettid() };
    }

    fn arm(&self) {
        self.immediate_exit().store(0, Ordering::SeqCst);
    }

    fn kick(&self) {
        let state = self.state.lock().unwrap();
        if !state.active {
            return;
        }
        // immediate_exit 覆盖“刚检查完停止标志、尚未进入 KVM_RUN”的窗口；
        // tgkill 覆盖“已经阻塞在 KVM_RUN”的情况，两者缺一不可。
        self.immediate_exit().store(1, Ordering::SeqCst);
        if state.tid > 0 {
            unsafe { libc::tgkill(libc::getpid(), state.tid, libc::SIGUSR1) };
        }
    }

    fn deactivate(&self) {
        let mut state = self.state.lock().unwrap();
        state.active = false;
        state.tid = 0;
    }
}

fn request_stop(stop: &AtomicBool, controls: &[VcpuControl]) {
    // 只有第一个请求者负责 kick；重复 kick 没有必要。控制锁仍能保证先退出
    // 的 vCPU 已 deactivate 后，其 kvm_run 地址不会再被访问。
    if !stop.swap(true, Ordering::SeqCst) {
        for control in controls {
            control.kick();
        }
    }
}

#[derive(Debug)]
enum VcpuStop {
    Stopped,
    SystemEvent,
    SerialShutdown,
}

fn run_vcpu(
    id: usize,
    vcpu: &mut VcpuFd,
    machine: &Machine,
    input: Option<&InputPump>,
    stop: &AtomicBool,
    controls: &[VcpuControl],
) -> Result<VcpuStop, String> {
    controls[id].register_current_thread();
    let outcome = loop {
        // 顺序很重要：先清 immediate_exit，再检查 stop。若停机发生在两者之间，
        // 此处会直接退出；若发生在检查之后，kick 会把 immediate_exit 重新置 1。
        controls[id].arm();
        if stop.load(Ordering::Acquire) {
            break Ok(VcpuStop::Stopped);
        }

        // 只有运行 vCPU0 的主线程接收 stdin；InputPump 的 SIGUSR1 也只发给主线程。
        if let Some(input) = input {
            let bytes = input.drain();
            if !bytes.is_empty() {
                machine.serial.lock().unwrap().push_input(&bytes);
            }
        }
        if let Err(e) = serial::inject_pending_irqs(&machine.vm, &machine.serial) {
            break Err(format!("vCPU{id} 注入串口中断失败: {e}"));
        }
        if let Some(block) = &machine.block {
            if let Err(e) = virtio_blk::inject_pending_irq(&machine.vm, block) {
                break Err(format!("vCPU{id} 注入块设备中断失败: {e}"));
            }
        }

        match vcpu.run() {
            // KVM_RUN：普通指令和 RAM 访问在 guest 内执行，MMIO 才退到对应线程。
            Ok(VcpuExit::MmioWrite(addr, data)) => {
                if !machine.bus.dispatch_write(addr, data) {
                    eprintln!("\n[minivm] vCPU{id}: unknown MMIO write at 0x{addr:08x}");
                }
            }
            Ok(VcpuExit::MmioRead(addr, data)) => {
                if !machine.bus.dispatch_read(addr, data) {
                    data.fill(0);
                }
            }
            // PSCI SYSTEM_OFF / SYSTEM_RESET：KVM 转成 KVM_EXIT_SYSTEM_EVENT。
            Ok(VcpuExit::SystemEvent(reason, _)) => {
                let action = match reason {
                    KVM_SYSTEM_EVENT_SHUTDOWN => "powered off",
                    KVM_SYSTEM_EVENT_RESET => "rebooted (reset)",
                    _ => "stopped",
                };
                println!("\n[minivm] vCPU{id} system event (reason={reason}) —— Linux {action}");
                break Ok(VcpuStop::SystemEvent);
            }
            Err(e) if e.errno() == libc::EINTR => {}
            Err(e) => break Err(format!("vCPU{id} KVM_RUN 失败: {e}")),
            Ok(other) => break Err(format!("vCPU{id} unhandled exit: {other:?}")),
        }

        if let Err(e) = serial::inject_pending_irqs(&machine.vm, &machine.serial) {
            break Err(format!("vCPU{id} 注入串口中断失败: {e}"));
        }
        if let Some(block) = &machine.block {
            if let Err(e) = virtio_blk::inject_pending_irq(&machine.vm, block) {
                break Err(format!("vCPU{id} 注入块设备中断失败: {e}"));
            }
        }
        if machine.serial.lock().unwrap().shutdown_requested {
            break Ok(VcpuStop::SerialShutdown);
        }
    };

    if !matches!(outcome, Ok(VcpuStop::Stopped)) {
        request_stop(stop, controls);
    }
    outcome
}

pub fn run(args: &[String]) -> Result<(), Box<dyn Error>> {
    // ---- 参数：--kernel <path> --initrd <path> [--disk <path>] [--tap <name>] [--irq] [--smp N] ----
    let mut kernel_path: Option<String> = None;
    let mut initrd_path: Option<String> = None;
    let mut disk_path: Option<String> = None;
    let mut tap_name: Option<String> = None;
    let mut irq_mode = false;
    let mut smp_count = 1usize;
    let mut it = args.iter().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--kernel" => kernel_path = it.next().cloned(),
            "--initrd" => initrd_path = it.next().cloned(),
            "--disk" => disk_path = it.next().cloned(),
            "--tap" => tap_name = Some(it.next().ok_or("--tap 缺少接口名")?.clone()),
            "--irq" => irq_mode = true,
            "--smp" => {
                let value = it.next().ok_or("--smp 缺少 vCPU 数量")?;
                smp_count = value
                    .parse::<usize>()
                    .map_err(|_| format!("无效 --smp 数量: {value}"))?;
            }
            _ => {}
        }
    }
    let kernel_path = kernel_path.ok_or("缺少 --kernel <Image 路径>")?;
    let initrd_path = initrd_path.ok_or("缺少 --initrd <cpio 路径>")?;
    if smp_count == 0 || smp_count > MAX_SMP {
        return Err(format!("--smp 必须在 1..={MAX_SMP} 之间").into());
    }
    if smp_count > 1 && !irq_mode {
        return Err("SMP 需要 --irq：次要 vCPU 的 timer 与 IPI 都依赖 vGIC".into());
    }
    if tap_name.is_some() && !irq_mode {
        return Err("virtio-net 需要 --irq：收包完成必须通过 vGIC 通知 guest".into());
    }

    let _raw = RawModeGuard::new();
    term::install_sigusr1()?;
    let input = InputPump::start();

    // ---- KVM：VM + 512 MiB RAM ----
    let kvm = Kvm::new()?;
    assert_eq!(kvm.get_api_version(), 12);
    // KVM_CHECK_EXTENSION(KVM_CAP_MAX_VCPUS)：先给调用者清晰错误，避免创建到一半才失败。
    let max_vcpus = kvm.get_max_vcpus();
    if smp_count > max_vcpus {
        return Err(format!("本机 KVM 最多支持 {max_vcpus} 个 vCPU，请求了 {smp_count}").into());
    }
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
    // KVM_SET_USER_MEMORY_REGION：登记 512 MiB RAM。
    unsafe {
        vm.set_user_memory_region(kvm_userspace_memory_region {
            slot: 0,
            flags: 0,
            guest_phys_addr: LINUX_RAM_START,
            memory_size: LINUX_RAM_SIZE as u64,
            userspace_addr: host_mem as u64,
        })?;
    }
    println!(
        "[minivm] guest RAM: {} MiB at GPA 0x{LINUX_RAM_START:08x}",
        LINUX_RAM_SIZE / 1024 / 1024
    );

    // ---- 加载内核 Image ----
    // arm64 Image 头 +0x08 是 text_offset（u64 LE），入口 = 加载基址 + text_offset。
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
        "[minivm] kernel: {kernel_path} ({} bytes), text_offset=0x{text_offset:x}, entry=0x{entry:08x}",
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
            host_mem.add((initrd_start - LINUX_RAM_START) as usize),
            initrd.len(),
        );
    }
    println!(
        "[minivm] initrd: {initrd_path} ({} bytes) at 0x{initrd_start:08x}",
        initrd.len()
    );

    // ---- 创建全部 vCPU，再建 vGIC ----
    let mut vcpus = Vec::with_capacity(smp_count);
    let mut mpidrs = Vec::with_capacity(smp_count);
    for id in 0..smp_count {
        let vcpu = vm.create_vcpu(id as u64)?; // KVM_CREATE_VCPU
        let mut kvi = kvm_vcpu_init::default();
        vm.get_preferred_target(&mut kvi)?; // KVM_ARM_PREFERRED_TARGET
                                            // KVM_ARM_VCPU_PSCI_0_2 提供 CPU_ON、SYSTEM_OFF 等 PSCI v0.2+ 服务。
        kvi.features[0] |= 1 << KVM_ARM_VCPU_PSCI_0_2;
        if id > 0 {
            // KVM_ARM_VCPU_POWER_OFF 让次要 vCPU 初始休眠。Linux 发出 PSCI CPU_ON 后，
            // KVM 在内核中设置目标 PC/上下文并唤醒它，不需要用户态伪造一个入口。
            kvi.features[0] |= 1 << KVM_ARM_VCPU_POWER_OFF;
        }
        vcpu.vcpu_init(&kvi)?; // KVM_ARM_VCPU_INIT

        let mut mpidr_bytes = [0u8; 8];
        vcpu.get_one_reg(MPIDR_EL1, &mut mpidr_bytes)?; // KVM_GET_ONE_REG
        let mpidr = u64::from_le_bytes(mpidr_bytes);
        println!("[minivm] vCPU{id}: MPIDR_EL1=0x{mpidr:016x}");
        mpidrs.push(mpidr);
        vcpus.push(vcpu);
    }

    // ---- 用 KVM 实际分配的 MPIDR 生成 FDT 并写入 ----
    let fdt = build_fdt(
        LINUX_RAM_START,
        LINUX_RAM_SIZE as u64,
        initrd_start,
        initrd_end,
        CMDLINE,
        &mpidrs,
        disk_path.is_some(),
        tap_name.is_some(),
    );
    unsafe {
        std::ptr::copy_nonoverlapping(
            fdt.as_ptr(),
            host_mem.add((FDT_GPA - LINUX_RAM_START) as usize),
            fdt.len(),
        );
    }
    println!("[minivm] FDT: {} bytes at 0x{FDT_GPA:08x}", fdt.len());

    // vGIC 必须在所有 vCPU 创建之后、第一次 KVM_RUN 之前初始化。
    let _gic = if irq_mode {
        Some(gic::create_gicv3(&vm)?)
    } else {
        None
    };

    // arm64 Linux 引导协议只直接启动 CPU0：x0 = DTB，PC = Image 入口。
    // 次要 vCPU 保持 POWER_OFF，不能把它们也指向同一内核入口并行执行。
    vcpus[0].set_one_reg(arm64_core_reg_id(0), &FDT_GPA.to_le_bytes())?; // x0
    vcpus[0].set_one_reg(
        arm64_core_reg_id(PT_REGS_PC_WORD_OFFSET),
        &entry.to_le_bytes(),
    )?; // KVM_SET_ONE_REG：PC
    vcpus[0].set_one_reg(
        arm64_core_reg_id(PT_REGS_SP_WORD_OFFSET),
        &LINUX_STACK_TOP.to_le_bytes(),
    )?; // KVM_SET_ONE_REG：SP
    vcpus[0].set_one_reg(
        arm64_core_reg_id(PT_REGS_PSTATE_WORD_OFFSET),
        &PSTATE_EL1H_MASKED.to_le_bytes(),
    )?; // KVM_SET_ONE_REG：PSTATE
    println!("[minivm] booting Linux: SMP={smp_count}, x0(FDT)=0x{FDT_GPA:08x}, PC=0x{entry:08x}");

    // ---- 串口 ----
    let mut bus = Bus::new();
    let serial_dev = Arc::new(Mutex::new(Pl011::new(if irq_mode {
        Some(serial::PL011_SPI)
    } else {
        None
    })));
    serial_dev.lock().unwrap().set_irq_trace(false);
    bus.register(serial::PL011_MMIO_BASE, 0x1000, serial_dev.clone());

    // ---- virtio-blk（可选）----
    let block_dev = if let Some(path) = disk_path {
        let disk = fs::OpenOptions::new().read(true).write(true).open(&path)?;
        let block = Arc::new(Mutex::new(VirtioBlock::new(
            host_mem,
            LINUX_RAM_START,
            LINUX_RAM_SIZE,
            disk,
        )?));
        println!(
            "[minivm] virtio-blk: {path} ({} MiB) at MMIO 0x{:08x}, SPI{}",
            block.lock().unwrap().capacity_bytes() / 1024 / 1024,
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

    // ---- virtio-net + TAP（可选）----
    // TAP 必须已由 host 配好地址并处于 UP；minivm 只拥有数据 fd，不偷偷修改宿主路由。
    let (net_dev, net_runtime) = if let Some(name) = tap_name {
        let tap = virtio_net::open_tap(&name)?;
        let mac = [0x02, 0xfc, 0x00, 0x00, 0x00, 0x01]; // 本地管理、单播 MAC
        let net = Arc::new(Mutex::new(VirtioNet::new(
            host_mem,
            LINUX_RAM_START,
            LINUX_RAM_SIZE,
            mac,
        )));
        let runtime = NetRuntime::start(net.clone(), tap)?;
        // KVM_IOEVENTFD：guest 写 QueueNotify(0x50) 时直接增加 eventfd，vCPU 不退出。
        vm.register_ioevent(
            &runtime.kick_evt,
            &IoEventAddress::Mmio(virtio_net::QUEUE_NOTIFY_ADDR),
            NoDatamatch,
        )?;
        // KVM_IRQFD：aarch64 这里传 GSI=3（SPI35 相对 INTID32 的编号），不是
        // KVM_IRQ_LINE 所需的实际 INTID35；worker 写 eventfd 后 KVM 注入边沿脉冲。
        vm.register_irqfd(&runtime.irq_evt, virtio_net::VIRTIO_NET_GSI)?;
        bus.register(
            virtio_net::VIRTIO_NET_MMIO_BASE,
            virtio_net::VIRTIO_NET_MMIO_SIZE,
            net.clone(),
        );
        println!(
            "[minivm] virtio-net: TAP {name}, MAC 02:fc:00:00:00:01 at MMIO 0x{:08x}, SPI{} (ioeventfd + irqfd)",
            virtio_net::VIRTIO_NET_MMIO_BASE,
            virtio_net::VIRTIO_NET_SPI
        );
        (Some(net), Some(runtime))
    } else {
        (None, None)
    };

    let machine = Arc::new(Machine {
        vm,
        bus,
        serial: serial_dev,
        block: block_dev,
        net: net_dev,
    });
    let controls = Arc::new(
        vcpus
            .iter_mut()
            .map(VcpuControl::new)
            .collect::<Vec<VcpuControl>>(),
    );
    let stop = Arc::new(AtomicBool::new(false));

    // ---- 每个次要 vCPU 一个宿主线程；vCPU0 留在主线程接收输入 ----
    println!("[minivm] === entering Linux with {smp_count} vCPU(s) ===");
    let mut workers: Vec<JoinHandle<Result<VcpuStop, String>>> = Vec::new();
    let mut boot_vcpu = vcpus.remove(0);
    for (index, mut vcpu) in vcpus.into_iter().enumerate() {
        let id = index + 1;
        let machine = Arc::clone(&machine);
        let worker_controls = Arc::clone(&controls);
        let worker_stop = Arc::clone(&stop);
        let spawn = thread::Builder::new()
            .name(format!("minivm-vcpu{id}"))
            .spawn(move || {
                let machine_ref = &*machine;
                let stop_ref = &*worker_stop;
                let controls_ref = &worker_controls[..];
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_vcpu(id, &mut vcpu, machine_ref, None, stop_ref, controls_ref)
                }))
                .unwrap_or_else(|_| Err(format!("vCPU{id} 线程 panic")));
                request_stop(stop_ref, controls_ref);
                controls_ref[id].deactivate();
                result
            });
        match spawn {
            Ok(handle) => workers.push(handle),
            Err(e) => {
                // spawn 失败时闭包和其中的 VcpuFd 已 drop，先禁止后续 kick 访问其 mmap。
                controls[id].deactivate();
                request_stop(&stop, &controls);
                for worker in workers {
                    let _ = worker.join();
                }
                return Err(format!("创建 vCPU{id} 线程失败: {e}").into());
            }
        }
    }

    let boot_result = run_vcpu(0, &mut boot_vcpu, &machine, Some(&input), &stop, &controls);
    request_stop(&stop, &controls);

    let mut first_error = boot_result.err();
    for worker in workers {
        match worker.join() {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                if first_error.is_none() {
                    first_error = Some(e);
                }
            }
            Err(_) => {
                if first_error.is_none() {
                    first_error = Some("vCPU 线程 join 失败".to_string());
                }
            }
        }
    }
    controls[0].deactivate();

    // vCPU 全停后再停止网络 worker，避免它继续改 guest RAM 中的 used ring。
    if let Some(runtime) = net_runtime {
        runtime.stop()?;
    }

    if let Some(block) = &machine.block {
        let b = block.lock().unwrap();
        println!(
            "[minivm] virtio-blk stats: requests={}, read={} KiB, written={} KiB",
            b.requests,
            b.bytes_read / 1024,
            b.bytes_written / 1024
        );
    }
    if let Some(net) = &machine.net {
        let n = net.lock().unwrap();
        println!(
            "[minivm] virtio-net stats: rx={} frames/{} bytes (dropped {}), tx={} frames/{} bytes",
            n.rx_frames, n.rx_bytes, n.rx_dropped, n.tx_frames, n.tx_bytes
        );
    }
    println!("[minivm] === VM stopped ===");
    if let Some(e) = first_error {
        return Err(e.into());
    }
    Ok(())
}
