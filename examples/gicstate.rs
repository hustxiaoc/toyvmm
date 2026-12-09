// 观测实验 v2：guest 的 GIC 配置到底写进内核没有？
// 通过 SIGUSR1 打断 KVM_RUN + stop 标志干净地停止 vCPU 线程，然后读 VGIC 寄存器。
use kvm_bindings::*;
use kvm_ioctls::Kvm;
use std::os::unix::io::AsRawFd;
use std::fs;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::Arc;

const GUEST_RAM_START: u64 = 0x4000_0000;
const GUEST_IMAGE_GPA: u64 = GUEST_RAM_START + 0x8_0000;

extern "C" fn on_sig(_: i32) {}

fn get_reg32(gic: &kvm_ioctls::DeviceFd, group: u32, mpidr: u64, offset: u64, name: &str) -> u32 {
    let mut val: u32 = 0;
    let mut attr = kvm_device_attr {
        group,
        attr: (mpidr << 32) | offset,
        addr: &mut val as *mut u32 as u64,
        flags: 0,
    };
    match unsafe { gic.get_device_attr(&mut attr) } {
        Ok(()) => println!("  {name:20} [0x{offset:04x}] = {val:#010x}"),
        Err(e) => println!("  {name:20} [0x{offset:04x}] = <err {e:?}>"),
    }
    val
}

fn main() {
    let kvm = Kvm::new().unwrap();
    let vm = kvm.create_vm().unwrap();
    let mut vcpu = vm.create_vcpu(0).unwrap();
    let mut kvi = kvm_vcpu_init::default();
    vm.get_preferred_target(&mut kvi).unwrap();
    vcpu.vcpu_init(&kvi).unwrap();

    let mem_size = 128usize << 20;
    let mem = unsafe {
        libc::mmap(std::ptr::null_mut(), mem_size, libc::PROT_READ | libc::PROT_WRITE,
                   libc::MAP_PRIVATE | libc::MAP_ANONYMOUS, -1, 0)
    };
    let region = kvm_userspace_memory_region {
        slot: 0, flags: 0, guest_phys_addr: GUEST_RAM_START,
        memory_size: mem_size as u64, userspace_addr: mem as u64,
    };
    unsafe { vm.set_user_memory_region(region).unwrap() };
    let image = fs::read("guest/guest_irq.bin").unwrap();
    unsafe { std::ptr::copy_nonoverlapping(image.as_ptr(), (mem as *mut u8).add(0x8_0000), image.len()) };

    let mut spec = kvm_create_device { type_: kvm_device_type_KVM_DEV_TYPE_ARM_VGIC_V3, fd: 0, flags: 0 };
    let gic = vm.create_device(&mut spec).unwrap();
    for (ty, addr) in [(KVM_VGIC_V3_ADDR_TYPE_DIST, 0x0800_0000u64), (KVM_VGIC_V3_ADDR_TYPE_REDIST, 0x080A_0000)] {
        let a = kvm_device_attr { group: KVM_DEV_ARM_VGIC_GRP_ADDR.into(), attr: u64::from(ty), addr: &addr as *const u64 as u64, flags: 0 };
        gic.set_device_attr(&a).unwrap();
    }
    let n = 64u32;
    gic.set_device_attr(&kvm_device_attr { group: KVM_DEV_ARM_VGIC_GRP_NR_IRQS.into(), attr: 0, addr: &n as *const u32 as u64, flags: 0 }).unwrap();
    let z = 0u32;
    gic.set_device_attr(&kvm_device_attr { group: KVM_DEV_ARM_VGIC_GRP_CTRL.into(), attr: u64::from(KVM_DEV_ARM_VGIC_CTRL_INIT), addr: &z as *const u32 as u64, flags: 0 }).unwrap();

    const ARM64_CORE: u64 = 0x0010_0000;
    let reg = |off: u64| KVM_REG_ARM64 | KVM_REG_SIZE_U64 | ARM64_CORE | off;
    vcpu.set_one_reg(reg(64), &GUEST_IMAGE_GPA.to_le_bytes()).unwrap();
    vcpu.set_one_reg(reg(62), &(GUEST_RAM_START + 16 * 1024 * 1024).to_le_bytes()).unwrap();
    vcpu.set_one_reg(reg(66), &0x3c5u64.to_le_bytes()).unwrap();

    // SIGUSR1：空 handler，专门用来打断 KVM_RUN
    let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
    sa.sa_sigaction = on_sig as *const () as usize;
    unsafe { libc::sigaction(libc::SIGUSR1, &sa, std::ptr::null_mut()) };

    let stop = Arc::new(AtomicBool::new(false));
    let tid = Arc::new(AtomicI32::new(0));

    let dump = |gic: &kvm_ioctls::DeviceFd, tag: &str| {
        println!("--- {tag} ---");
        get_reg32(gic, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, 0, 0x000, "GICD_CTLR");
        get_reg32(gic, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, 0, 0x084, "GICD_IGROUPR1");
        get_reg32(gic, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, 0, 0x104, "GICD_ISENABLER1");
        get_reg32(gic, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, 0, 0x420, "GICD_IPRIORITYR8");
        get_reg32(gic, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, 0, 0xc08, "GICD_ICFGR2");
        get_reg32(gic, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, 0, 0x6108, "GICD_IROUTER33");
        get_reg32(gic, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, 0, 0x208, "GICD_ISPENDR2(33)");
        get_reg32(gic, KVM_DEV_ARM_VGIC_GRP_REDIST_REGS, 0, 0x14, "GICR_WAKER");
        get_reg32(gic, KVM_DEV_ARM_VGIC_GRP_REDIST_REGS, 0, 0x80, "GICR_IGROUPR0(PPI/SGI)");
        get_reg32(gic, KVM_DEV_ARM_VGIC_GRP_REDIST_REGS, 0, 0x100, "GICR_ISENABLER0");
    };

    dump(&gic, "复位后");

    // vCPU 线程
    let stop2 = Arc::clone(&stop);
    let tid2 = Arc::clone(&tid);
    let handle = std::thread::spawn(move || {
        use kvm_ioctls::VcpuExit;
        tid2.store(unsafe { libc::gettid() }, Ordering::SeqCst);
        loop {
            match vcpu.run() {
                Ok(VcpuExit::MmioRead(_, d)) => d.fill(0),
                Ok(VcpuExit::MmioWrite(..)) => {}
                Ok(VcpuExit::SystemEvent(..)) => break,
                Err(e) if e.errno() == libc::EINTR => {
                    if stop2.load(Ordering::SeqCst) {
                        break;
                    }
                }
                _ => {}
            }
        }
        vcpu // 线程结束后归还，让主线程可以继续驱动同一个 vCPU
    });

    // 等 guest 完成 bring-up（banner 打印只需毫秒级）
    std::thread::sleep(std::time::Duration::from_millis(500));
    stop.store(true, Ordering::SeqCst);
    unsafe { libc::tgkill(libc::getpid(), tid.load(Ordering::SeqCst), libc::SIGUSR1) };
    let mut vcpu = handle.join().unwrap();
    stop.store(false, Ordering::SeqCst);

    dump(&gic, "guest bring-up 并暂停后");

    // ============ 投递实验：IROUTER + MPIDR ============
    // 读 vCPU 的 MPIDR_EL1（S3_0_C0_C0_5）
    let mpidr_id = KVM_REG_ARM64
        | KVM_REG_SIZE_U64
        | u64::from(KVM_REG_ARM64_SYSREG)
        | (3u64 << KVM_REG_ARM64_SYSREG_OP0_SHIFT)
        | (0u64 << KVM_REG_ARM64_SYSREG_OP1_SHIFT)
        | (0u64 << KVM_REG_ARM64_SYSREG_CRN_SHIFT)
        | (0u64 << KVM_REG_ARM64_SYSREG_CRM_SHIFT)
        | (5u64 << KVM_REG_ARM64_SYSREG_OP2_SHIFT);
    let mut mpidr_buf = [0u8; 8];
    vcpu.get_one_reg(mpidr_id, &mut mpidr_buf).unwrap();
    let mpidr = u64::from_le_bytes(mpidr_buf);
    println!("--- vCPU0 MPIDR_EL1 = {mpidr:#018x} ---");

    // 写 IROUTER33 = vCPU 的 affinity 值（MPIDR 低 32 位即 Aff3..Aff0）
    let route: u32 = (mpidr as u32) & 0x00ff_ffff;
    let mut wa = kvm_device_attr {
        group: KVM_DEV_ARM_VGIC_GRP_DIST_REGS.into(),
        attr: 0x6108,
        addr: &mut (route as u32) as *mut u32 as u64,
        flags: 0,
    };
    let wret = unsafe { gic.set_device_attr(&mut wa) };
    println!("--- 写 IROUTER33 = {route:#x} -> {wret:?} ---");
    get_reg32(&gic, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, 0, 0x6108, "IROUTER33 确认");

    // 注入 SPI33 level=1（编码格式：type<<24 | intid）
    const KVM_IRQ_LINE: libc::c_ulong = 0x4008_AE61;
    let spi33 = u32::from(KVM_ARM_IRQ_TYPE_SPI) << KVM_ARM_IRQ_TYPE_SHIFT | 33;
    let mut irq_level = kvm_irq_level::default();
    irq_level.__bindgen_anon_1.irq = spi33;
    irq_level.level = 1;
    let r1 = unsafe { libc::ioctl(vm.as_raw_fd(), KVM_IRQ_LINE, &mut irq_level) };
    println!("--- 注入 IRQ_LINE(SPI33,1): ret={r1} ---");
    get_reg32(&gic, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, 0, 0x208, "ISPENDR2 注入后");

    // irqfd 对照（裸号注册）
    let evt = vmm_sys_util::eventfd::EventFd::new(0).unwrap();
    match vm.register_irqfd(&evt, 33) {
        Ok(()) => { evt.write(1).unwrap(); println!("--- irqfd(33) 写入完成 ---"); }
        Err(e) => println!("--- irqfd(33) -> {e:?} ---"),
    }

    // 恢复 vcpu 运行：若投递成功，guest 的 ISR 会激活 SPI33
    let stop3 = Arc::clone(&stop);
    let tid3 = Arc::clone(&tid);
    let handle2 = std::thread::spawn(move || {
        use kvm_ioctls::VcpuExit;
        tid3.store(unsafe { libc::gettid() }, Ordering::SeqCst);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        loop {
            match vcpu.run() {
                Ok(VcpuExit::MmioRead(_, d)) => d.fill(0),
                Ok(VcpuExit::MmioWrite(..)) => {}
                Ok(VcpuExit::SystemEvent(..)) => break,
                Err(e) if e.errno() == libc::EINTR => {
                    if stop3.load(Ordering::SeqCst) { break; }
                }
                _ => {}
            }
            if std::time::Instant::now() > deadline { break; }
        }
        vcpu
    });
    std::thread::sleep(std::time::Duration::from_millis(1200));
    stop.store(true, Ordering::SeqCst);
    unsafe { libc::tgkill(libc::getpid(), tid.load(Ordering::SeqCst), libc::SIGUSR1) };
    let _vcpu = handle2.join().unwrap();

    println!("--- vCPU 又跑了 1.2 秒后 ---");
    get_reg32(&gic, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, 0, 0x384, "GICD_ISACTIVER1");
    get_reg32(&gic, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, 0, 0x208, "GICD_ISPENDR2(33)");

    // 终极分离实验：注入 SGI9（编码 type=CPU, vcpu=0, intid=9）。
    // SGI 不需要任何 distributor 配置（只需 CPU interface 使能），
    // 若它能激活，说明 CPU interface 链路通、distributor 配置是问题；
    // 若它也不行，问题在更底层的 vcpu/CPU interface。
    let sgi9: u32 = (0u32 << KVM_ARM_IRQ_TYPE_SHIFT) | (0 << KVM_ARM_IRQ_VCPU_SHIFT) | 9;
    irq_level.__bindgen_anon_1.irq = sgi9;
    irq_level.level = 1;
    let rs = unsafe { libc::ioctl(vm.as_raw_fd(), KVM_IRQ_LINE, &mut irq_level) };
    println!("--- 注入 SGI9 (irq={sgi9:#x}): ret={rs} ---");
    get_reg32(&gic, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, 0, 0x200, "ISPENDR0(SGI9)");
    // 再让 vcpu 跑一下
    stop.store(false, Ordering::SeqCst);
    let mut vcpu3 = vm.create_vcpu(0).unwrap();
    let stop4 = Arc::clone(&stop);
    let tid4 = Arc::clone(&tid);
    let h3 = std::thread::spawn(move || {
        use kvm_ioctls::VcpuExit;
        tid4.store(unsafe { libc::gettid() }, Ordering::SeqCst);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        loop {
            match vcpu3.run() {
                Ok(VcpuExit::MmioRead(_, d)) => d.fill(0),
                Ok(VcpuExit::MmioWrite(..)) => {}
                Ok(VcpuExit::SystemEvent(..)) => break,
                Err(e) if e.errno() == libc::EINTR => { if stop4.load(Ordering::SeqCst) { break; } }
                _ => {}
            }
            if std::time::Instant::now() > deadline { break; }
        }
    });
    std::thread::sleep(std::time::Duration::from_millis(800));
    stop.store(true, Ordering::SeqCst);
    unsafe { libc::tgkill(libc::getpid(), tid.load(Ordering::SeqCst), libc::SIGUSR1) };
    h3.join().unwrap();
    println!("--- vCPU 跑 0.8 秒后 ---");
    get_reg32(&gic, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, 0, 0x380, "GICD_ISACTIVER0(SGI)");
}
