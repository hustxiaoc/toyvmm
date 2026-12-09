// 干净的投递实验：vCPU 持续运行中注入中断，分离"暂停时注入"的变量。
//
// 背景：之前所有实验都是"暂停 vCPU → 注入 → 再跑"，三种注入方式全部
// "成功但无效"。本实验让 vCPU 在 KVM_RUN 里（wfe 睡眠）时注入。
use kvm_bindings::*;
use kvm_ioctls::{Kvm, VcpuExit};
use std::fs;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Arc;
use std::os::unix::io::AsRawFd;

const GUEST_RAM_START: u64 = 0x4000_0000;
const GUEST_IMAGE_GPA: u64 = GUEST_RAM_START + 0x8_0000;

fn get_reg32(gic: &kvm_ioctls::DeviceFd, group: u32, offset: u64, name: &str) -> u32 {
    let mut val: u32 = 0;
    let mut attr = kvm_device_attr {
        group,
        attr: offset,
        addr: &mut val as *mut u32 as u64,
        flags: 0,
    };
    match unsafe { gic.get_device_attr(&mut attr) } {
        Ok(()) => println!("  {name} [0x{offset:04x}] = {val:#010x}"),
        Err(e) => println!("  {name} [0x{offset:04x}] = <err {e:?}>"),
    }
    val
}

extern "C" fn on_sig(_: i32) {}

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
    unsafe {
        vm.set_user_memory_region(kvm_userspace_memory_region {
            slot: 0, flags: 0, guest_phys_addr: GUEST_RAM_START,
            memory_size: mem_size as u64, userspace_addr: mem as u64,
        }).unwrap()
    };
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

    let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
    sa.sa_sigaction = on_sig as *const () as usize;
    unsafe { libc::sigaction(libc::SIGUSR1, &sa, std::ptr::null_mut()) };

    let tid = Arc::new(AtomicI32::new(0));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let tid2 = Arc::clone(&tid);
    let stop2 = Arc::clone(&stop);
    let h = std::thread::spawn(move || {
        tid2.store(unsafe { libc::gettid() }, Ordering::SeqCst);
        loop {
            match vcpu.run() {
                Ok(VcpuExit::MmioRead(_, d)) => d.fill(0),
                Ok(VcpuExit::MmioWrite(..)) => {}
                Ok(VcpuExit::SystemEvent(..)) => break,
                Err(e) if e.errno() == libc::EINTR => {
                    if stop2.load(Ordering::SeqCst) { break; }
                }
                _ => {}
            }
        }
    });

    // 等 guest 完成 bring-up（banner 出现 = GIC 配置完成）
    std::thread::sleep(std::time::Duration::from_millis(400));

    // 【实验 A】vCPU 正在 KVM_RUN（wfe）中注入 SPI33
    const KVM_IRQ_LINE: libc::c_ulong = 0x4008_AE61;
    let mut irq_level = kvm_irq_level::default();
    irq_level.__bindgen_anon_1.irq = u32::from(KVM_ARM_IRQ_TYPE_SPI) << KVM_ARM_IRQ_TYPE_SHIFT | 33;
    irq_level.level = 1;
    let r = unsafe { libc::ioctl(vm.as_raw_fd(), KVM_IRQ_LINE, &mut irq_level) };
    let e = std::io::Error::last_os_error();
    println!("=== A: SPI33 ret={r} errno={e} ===");
    // 【实验 B】PPI27（type=2, vcpu0）——timer 中断号，走 redistributor
    irq_level.__bindgen_anon_1.irq = (2u32 << KVM_ARM_IRQ_TYPE_SHIFT) | (0 << KVM_ARM_IRQ_VCPU_SHIFT) | 27;
    irq_level.level = 1;
    let r2 = unsafe { libc::ioctl(vm.as_raw_fd(), KVM_IRQ_LINE, &mut irq_level) };
    let e2 = std::io::Error::last_os_error();
    println!("=== B: PPI27 ret={r2} errno={e2} ===");
    std::thread::sleep(std::time::Duration::from_millis(500));

    // 停 vCPU 再读状态
    stop.store(true, Ordering::SeqCst);
    unsafe { libc::tgkill(libc::getpid(), tid.load(Ordering::SeqCst), libc::SIGUSR1) };
    h.join().unwrap();
    // 让出 vCPU 线程（它在 EINTR 后又会进 run；用粗暴方式：直接读，多个 fd 的 EBUSY 问题
    // 通过 kill 线程解决——见下）
    get_reg32(&gic, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, 0x208, "ISPENDR2(33)");
    get_reg32(&gic, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, 0x384, "ISACTIVER1(SPI33)");
    get_reg32(&gic, KVM_DEV_ARM_VGIC_GRP_REDIST_REGS, 0x300, "GICR_ISACTIVER0(PPI27)");
    get_reg32(&gic, KVM_DEV_ARM_VGIC_GRP_REDIST_REGS, 0x380, "GICR_ICACTIVER0");
    // 读 ICC_RPR? 直接看 CPU 侧：KVM_GET_DEVICE_ATTR CPU_REGS 组
    let _ = h;
    println!("（如果两个都是 0 且 guest 无反应，说明 vCPU 运行中注入同样无效）");
}
