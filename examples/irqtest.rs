// 独立实验：vGIC INIT 后测试各种中断注入方式
use kvm_bindings::*;
use kvm_ioctls::Kvm;
fn main() {
    let kvm = Kvm::new().unwrap();
    let vm = kvm.create_vm().unwrap();
    let vcpu = vm.create_vcpu(0).unwrap();
    let mut kvi = kvm_vcpu_init::default();
    vm.get_preferred_target(&mut kvi).unwrap();
    vcpu.vcpu_init(&kvi).unwrap();
    // VGIC
    let mut spec = kvm_create_device { type_: kvm_device_type_KVM_DEV_TYPE_ARM_VGIC_V3, fd: 0, flags: 0 };
    let gic = vm.create_device(&mut spec).unwrap();
    for (ty, addr) in [(KVM_VGIC_V3_ADDR_TYPE_DIST, 0x0800_0000u64), (KVM_VGIC_V3_ADDR_TYPE_REDIST, 0x080A_0000)] {
        let a = kvm_device_attr { group: KVM_DEV_ARM_VGIC_GRP_ADDR, attr: u64::from(ty), addr: &addr as *const u64 as u64, flags: 0 };
        gic.set_device_attr(&a).unwrap();
    }
    let n = 64u32;
    gic.set_device_attr(&kvm_device_attr { group: KVM_DEV_ARM_VGIC_GRP_NR_IRQS, attr: 0, addr: &n as *const u32 as u64, flags: 0 }).unwrap();
    let z = 0u32;
    gic.set_device_attr(&kvm_device_attr { group: KVM_DEV_ARM_VGIC_GRP_CTRL, attr: u64::from(KVM_DEV_ARM_VGIC_CTRL_INIT), addr: &z as *const u32 as u64, flags: 0 }).unwrap();
    println!("vGIC INIT ok");
    // 实验 1: KVM_IRQ_LINE 各种值
    for irq in [0u32, 1, 31, 32, 33, 0x0100_0020] {
        let r = vm.set_irq_line(irq, true);
        println!("KVM_IRQ_LINE irq={irq:#x} -> {r:?}");
    }
    // 实验 2: KVM_IRQFD
    let evt = vmm_sys_util::eventfd::EventFd::new(0).unwrap();
    match vm.register_irqfd(&evt, 33) {
        Ok(()) => {
            println!("IRQFD register(33) ok, writing eventfd...");
            evt.write(1).unwrap();
            println!("IRQFD write ok");
            // 再注入一个不存在的中断号试试
            let r = vm.set_irq_line(33, true);
            println!("after irqfd, KVM_IRQ_LINE(33) -> {r:?}");
        }
        Err(e) => println!("IRQFD register(33) -> err {e:?}"),
    }
}
