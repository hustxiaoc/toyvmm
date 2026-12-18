//! GICv3 中断控制器初始化 —— 内核态 VGIC（Virtual GIC）。
//!
//! 第一性原理回顾：中断控制器虚拟化有两种做法——
//!   1. 用户态模拟 GIC（每次中断来回用户态，慢）
//!   2. 硬件 + 内核支持（GICv3 有虚拟化扩展），KVM 在内核里直接维护
//!      vGIC 状态、直接向 vCPU 投递中断（快）——这就是我们要的。
//!
//! 用户态（我们）的职责只剩"物业交付"：
//!   1. KVM_CREATE_DEVICE 创建 VGICv3 设备
//!   2. 告诉内核 distributor / redistributor 映射在 guest 物理地址空间的哪里
//!      （guest 会自己去读写这些地址做配置，KVM 拦截并模拟）
//!   3. 告诉内核中断总数（NR_IRQS）
//!   4. INIT：内核校验并激活 vGIC
//! 之后注入中断只需要 KVM_IRQ_LINE / set_irq_line(中断号, 电平)。
//!
//! 【顺序是内核强制的，违反会直接报错】：必须先创建好所有 vCPU，
//! 再做 1-4，最后才能 KVM_RUN。firecracker 的
//! src/vmm/src/arch/aarch64/gic/gicv3/mod.rs 是同样的顺序。

use kvm_bindings::{
    kvm_create_device, KVM_DEV_ARM_VGIC_GRP_ADDR, KVM_DEV_ARM_VGIC_GRP_CTRL,
    KVM_DEV_ARM_VGIC_GRP_NR_IRQS, KVM_DEV_ARM_VGIC_CTRL_INIT, KVM_VGIC_V3_ADDR_TYPE_DIST,
    KVM_VGIC_V3_ADDR_TYPE_REDIST,
};
use kvm_ioctls::{DeviceFd, VmFd};

/// GIC distributor 的 guest 物理地址（64 KiB 对齐，放在 MMIO 低址区）。
/// QEMU virt 机器用同一地址；这段 GPA 不能注册为 RAM（guest 访问它
/// 会触发 MMIO exit 由 KVM 的内核 VGIC 代码处理，而不是到我们用户态）。
pub const GICD_BASE: u64 = 0x0800_0000;
/// GIC redistributor 基地址。VGICv3 要求 redistributor 区域紧接在
/// distributor 之后留出，大小 = vCPU 数 × 128 KiB（KVM 隐式推导，不设属性）。
pub const GICR_BASE: u64 = 0x080A_0000;
/// 虚拟中断总数。内核要求 ≥32 且是 32 的倍数。32~63 是 SPI 区，
/// 我们的串口用 SPI 33（QEMU virt 的 PL011 惯例）。
pub const NR_IRQS: u32 = 64;

pub fn create_gicv3(vm: &VmFd) -> Result<DeviceFd, kvm_ioctls::Error> {
    // 第 1 步：KVM_CREATE_DEVICE —— 在 VM fd 上创建 VGICv3。
    // 返回的 DeviceFd 是"中断控制器"专属 fd，后续属性设置都用它。
    let mut gic_spec = kvm_create_device {
        type_: kvm_bindings::kvm_device_type_KVM_DEV_TYPE_ARM_VGIC_V3,
        fd: 0,
        flags: 0,
    };
    let gic = vm.create_device(&mut gic_spec)?;
    println!("[minivm] vGICv3 device created");

    // 第 2 步：KVM_SET_DEVICE_ATTR，组 KVM_DEV_ARM_VGIC_GRP_ADDR ——
    // 声明 distributor 的 guest 物理地址。
    set_addr_attr(&gic, KVM_VGIC_V3_ADDR_TYPE_DIST, GICD_BASE)?;
    // redistributor 同理（attr 里只有基址；大小由 vCPU 数推：每 vCPU 128 KiB）
    set_addr_attr(&gic, KVM_VGIC_V3_ADDR_TYPE_REDIST, GICR_BASE)?;

    // 第 3 步：组 KVM_DEV_ARM_VGIC_GRP_NR_IRQS —— 中断总数。
    // attr 值为指向 u32 的用户态指针（kvm_device_attr.addr 的语义是
    // "用户态数据缓冲区地址"，不是 GPA）。
    let nr_irqs = NR_IRQS;
    let attr = kvm_bindings::kvm_device_attr {
        group: KVM_DEV_ARM_VGIC_GRP_NR_IRQS,
        attr: 0,
        addr: &nr_irqs as *const u32 as u64,
        flags: 0,
    };
    gic.set_device_attr(&attr)?;
    println!("[minivm] vGIC: {NR_IRQS} interrupts, dist @0x{GICD_BASE:08x}, redist @0x{GICR_BASE:08x}");

    // 第 4 步：组 KVM_DEV_ARM_VGIC_GRP_CTRL + KVM_DEV_ARM_VGIC_CTRL_INIT ——
    // 内核此时校验（有 vCPU 吗？地址对齐吗？）并激活 vGIC。
    // 此后 KVM_IRQ_LINE 才能工作。
    let zero: u32 = 0;
    let attr = kvm_bindings::kvm_device_attr {
        group: KVM_DEV_ARM_VGIC_GRP_CTRL,
        attr: u64::from(KVM_DEV_ARM_VGIC_CTRL_INIT),
        addr: &zero as *const u32 as u64,
        flags: 0,
    };
    gic.set_device_attr(&attr)?;
    println!("[minivm] vGIC initialized");

    Ok(gic)
}

fn set_addr_attr(gic: &DeviceFd, addr_type: u32, addr: u64) -> Result<(), kvm_ioctls::Error> {
    let attr = kvm_bindings::kvm_device_attr {
        group: KVM_DEV_ARM_VGIC_GRP_ADDR,
        attr: u64::from(addr_type),
        addr: &addr as *const u64 as u64,
        flags: 0,
    };
    gic.set_device_attr(&attr)
}
