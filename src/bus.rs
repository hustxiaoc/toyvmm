//! MMIO 总线 —— 把 guest 的物理地址访问路由到设备。
//!
//! 原理回顾（阶段 2）：guest 访问未注册为内存的 GPA，KVM 以 KVM_EXIT_MMIO
//! 退出，我们把 (地址, 数据) 交给对应设备。真实 VMM（QEMU/firecracker）都有
//! 这样一个地址路由器，只是实现从线性扫描到区间树不等——教学版用线性 Vec，
//! 语义与 firecracker 的 `vstate/bus.rs` 完全一致：注册 (基址, 长度, 设备)，
//! 访问时先匹配区间，再把偏移转交设备。

use std::cell::RefCell;
use std::rc::Rc;

/// 一台 MMIO 设备。实现这个 trait 就是"造一块硬件"：
/// - `offset`：访问地址相对设备基地址的偏移（由 Bus 算出）
/// - `data`：读时填出、写时传入的字节（1/2/4/8 字节，取决于 guest 的访存指令）
pub trait MmioDevice {
    fn read(&mut self, offset: u64, data: &mut [u8]);
    fn write(&mut self, offset: u64, data: &[u8]);
}

/// (基址, 长度, 设备) 三元组列表。
/// Rc<RefCell<…>> 是因为一个设备可能同时被总线和别的模块持有（阶段 3 的
/// 串口还要被主循环拿来收发数据），且目前一切发生在主线程。
pub struct Bus {
    devices: Vec<(u64, u64, Rc<RefCell<dyn MmioDevice>>)>,
}

impl Bus {
    pub fn new() -> Self {
        Bus {
            devices: Vec::new(),
        }
    }

    /// 在 [base, base+size) 区间注册设备。生产实现会检查区间重叠，教学版
    /// 约定"后注册的不许与先注册的 overlap"，违约直接 panic（编程错误）。
    pub fn register(&mut self, base: u64, size: u64, dev: Rc<RefCell<dyn MmioDevice>>) {
        for (b, s, _) in &self.devices {
            let overlap = base < *b + *s && *b < base + size;
            assert!(!overlap, "MMIO region overlap at 0x{base:08x}");
        }
        self.devices.push((base, size, dev));
    }

    /// 处理一次 MMIO 读。返回 false 表示没有任何设备认领该地址
    /// （对应"总线上悬空的地址"，生产 VMM 会返回全 1 或 0 并记日志）。
    pub fn dispatch_read(&self, addr: u64, data: &mut [u8]) -> bool {
        for (base, size, dev) in &self.devices {
            if addr >= *base && addr + data.len() as u64 <= *base + *size {
                dev.borrow_mut().read(addr - *base, data);
                return true;
            }
        }
        false
    }

    /// 处理一次 MMIO 写，返回值语义同 dispatch_read。
    pub fn dispatch_write(&self, addr: u64, data: &[u8]) -> bool {
        for (base, size, dev) in &self.devices {
            if addr >= *base && addr + data.len() as u64 <= *base + *size {
                dev.borrow_mut().write(addr - *base, data);
                return true;
            }
        }
        false
    }
}
