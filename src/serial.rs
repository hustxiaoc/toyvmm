//! PL011 串口（简化但诚实的状态机）+ 教学用关机寄存器。
//!
//! 寄存器布局参考 ARM PrimeCell UART (PL011, DDI0183)：
//!   0x00 UARTDR    数据寄存器：读弹出 RX 队列首字节，写发出一个字符
//!   0x04 UARTRSR   接收状态（只实现为常 0：无错误状态）
//!   0x18 UARTFR    标志寄存器：bit4 RXFE(RX 空) bit5 TXFF bit6 RXFF bit7 TXFE
//!   0x24/0x28/0x2C/0x30  波特率/线控/控制寄存器：只存值不解释
//!                        （真实 OS 启动时会写它们，写了不该 fault）
//!   0x38 UARTIMSC  中断掩码：bit4 RXIM（1 = 允许 RX 中断）
//!   0x3C UARTRIS   原始中断状态：bit4 = RX 队列非空（状态派生，无独立标志位）
//!   0x40 UARTMIS   屏蔽后中断状态 = RIS & IMSC
//!   0x44 UARTICR   中断清除（RX 中断是状态派生，写它无副作用）
//!   0xFE0-0xFFC    PrimeCell 识别寄存器：PeriphID(0x00041011) + CellID(0xb105f00d)，
//!                  Linux AMBA 总线靠它们识别并匹配 PL011 驱动
//!   0x10           【教学扩展，非标准】关机寄存器：写 0x1 请求 VMM 停机
//!
//! 中断模型（与真实 PL011 一致的电平触发语义）：
//!   中断线电平 = (RIS & IMSC != 0) = RX 队列非空 && 允许 RX 中断
//!   - 数据到达（队列变非空）→ 电平拉高
//!   - guest 读走数据（队列变空）或改写 IMSC → 电平拉低
//! 设备只负责"计算并记录电平变化意图"，真正的 KVM_IRQ_LINE 注入由主循环
//! 统一执行（分层：设备算意图，VMM 做注入——firecracker 里对应
//! `serial.rs` 的 EventFd trigger → vcpu 线程注入 的结构）。

use std::collections::VecDeque;

use crate::bus::MmioDevice;

// ---- 设备契约（VMM、FDT、guest 三方共享的地址/中断号约定）----
/// PL011 的 MMIO 基地址（QEMU virt 惯例地址；KVM 不关心具体值，
/// 只要 VMM 的 bus、FDT 的 reg、guest 的访问三者一致）。
pub const PL011_MMIO_BASE: u64 = 0x0900_0000;
/// PL011 使用的实际 GIC INTID（QEMU virt 的 UART 中断号惯例）。注意 FDT 的
/// SPI 编号从 0 对应 INTID 32，所以设备树里要写 `PL011_SPI - 32`。
pub const PL011_SPI: u32 = 33;

// PL011 寄存器偏移（ARM PrimeCell UART DDI0183）。
// guest 访问的物理地址 = PL011_MMIO_BASE + 偏移；Bus 去掉基地址后，把偏移交给本设备。

// UARTDR（Data Register，数据寄存器，读写）：CPU 与串口 FIFO 之间的数据入口。
// 写入时把低 8 位送入 TX FIFO，真实硬件再经 TXD 引脚逐位发出；本实现直接打印到宿主终端。
// 读取时从 RX FIFO 取出一个字节；真实硬件的 bit8～11 还可报告帧、奇偶、溢出等错误，
// 本实现只返回低 8 位数据。它负责“搬运数据”，读取本身还可能改变 RX 中断状态。
const UARTDR_OFFSET: u64 = 0x00;

// UARTFR（Flag Register，标志寄存器，只读）：报告收发器当前状态，供轮询或驱动判断。
// 关键位：bit3 BUSY=正在发送，bit4 RXFE=RX FIFO 空，bit5 TXFF=TX FIFO 满，
// bit6 RXFF=RX FIFO 满，bit7 TXFE=TX FIFO 空。例如发送前可等 TXFF=0，接收前可等 RXFE=0。
// 本实现发送立即完成，所以 TXFE 恒为 1；RXFE 则由 RX 队列是否为空动态决定。
const UARTFR_OFFSET: u64 = 0x18;

// UARTIMSC（Interrupt Mask Set/Clear，中断屏蔽寄存器，读写）：决定哪些硬件事件能通知 CPU。
// 注意这里“置 1”是允许对应中断，不是把它关掉；bit4 RXIM 控制接收中断。
// RIS 仍记录未屏蔽的原始事件，IMSC 只参与计算 MIS：MIS = RIS & IMSC。
// Linux 用 16 位 writew() 写它，因此写入路径必须正确处理访问宽度。
const UARTIMSC_OFFSET: u64 = 0x38;

// UARTRIS（Raw Interrupt Status，原始中断状态寄存器，只读）：不受 IMSC 屏蔽影响。
// bit4 RXRIS=1 表示存在接收事件；即使软件关闭了 RXIM，也能从这里看到硬件事件。
// 本实现把它派生为“RX 队列非空”，不保存一个需要手动清除的独立标志位。
const UARTRIS_OFFSET: u64 = 0x3c;

// UARTMIS（Masked Interrupt Status，屏蔽后中断状态寄存器，只读）：值为 RIS & IMSC。
// bit4 RXMIS=1 表示“有 RX 事件，而且 RX 中断已允许”，此时串口应向 GIC 拉高中断线。
// 驱动可在中断处理函数中读它确认本设备是否是中断来源；本实现由队列和 IMSC 即时计算。
const UARTMIS_OFFSET: u64 = 0x40;

// 【教学扩展，非 PL011 标准寄存器】0x10 在 DDI0183 中属于保留区域。
// 本实现借它提供简单的关机接口：裸 guest 写入 0x1 后，VMM 退出运行循环。
// 真实 PL011 没有这个语义，不能把它当作可移植的硬件关机方法；Linux 关机应走 PSCI。
const SHUTDOWN_OFFSET: u64 = 0x10;

// PrimeCell 标识寄存器区的起始偏移，不是单个寄存器：0xFE0～0xFEC 为 PeriphID0～3，
// 0xFF0～0xFFC 为 CellID0～3，均为只读且每个寄存器仅低 8 位有效。
// 它们像设备的“型号与身份证”：Linux AMBA 总线读取这些值来识别 PL011 并匹配驱动。
const PERIPH_ID_START: u64 = 0xfe0;

// PrimeCell 识别寄存器（ARM DDI0183 §3.3，偏移 0xfe0-0xffc，每寄存器仅低 8 位有效）：
// PeriphID = 0x00041011（ARM PL011），CellID = 0xb105f00d（AMBA_CID，include/linux/amba/bus.h）。
// 内核 AMBA 总线（drivers/amba/bus.c 的 amba_read_periphid）读取这 8 个寄存器来匹配驱动，
// 缺了它们会返回 -ENODEV，amba-pl011 驱动永远不会 probe。参照 firecracker gpio_pl061.rs。
const PL011_PERIPH_ID: [u32; 4] = [0x11, 0x10, 0x04, 0x00];
const PL011_CELL_ID: [u32; 4] = [0x0d, 0xf0, 0x05, 0xb1];

// UARTFR 位定义
const FR_RXFE: u8 = 1 << 4; // RX FIFO 空（我们的"FIFO"就是下面这个队列）
const FR_TXFE: u8 = 1 << 7; // TX FIFO 空：我们总是空（发完即走）

// 中断掩码/状态位
const RXIM: u32 = 1 << 4;

/// PL011 同一组寄存器允许不同集成方使用 8/16/32 位 MMIO 访问。Linux 对当前
/// `arm,pl011` 设备使用 writew()（16 位）；若只接受 4 字节，IMSC 会被误写成 0，
/// RX 中断永远无法开启。把实际宽度的小端字节复制到 u32，剩余高位自然补零。
fn mmio_le_u32(data: &[u8]) -> u32 {
    let mut bytes = [0u8; 4];
    let n = data.len().min(bytes.len());
    bytes[..n].copy_from_slice(&data[..n]);
    u32::from_le_bytes(bytes)
}

pub struct Pl011 {
    rx: VecDeque<u8>,
    imsc: u32,
    /// SPI 中断号。None = 未接中断控制器（轮询模式）：此时不产生任何
    /// 注入意图——VMM 没创建 vGIC，贸然 KVM_IRQ_LINE 会 EINVAL。
    spi: Option<u32>,
    /// 当前中断线的电平（镜像我们最近一次通知 KVM 的值）。
    /// 上电默认低电平（Some(false)），只有真的翻转才需要注入——
    /// 避免在 guest 完成 GIC 配置前发出无意义的初始注入。
    notified_level: Option<bool>,
    /// 待注入的电平变化（设备算出意图，主循环取走并调 set_irq_line）。
    pending_level: Option<bool>,
    /// guest 是否已请求关机
    pub shutdown_requested: bool,
    /// 统计：已注入的中断次数（文档实验用）
    pub irq_injections: u64,
    /// 统计：guest 发出的字符数
    pub tx_count: u64,
    /// 裸 guest 教学模式打印中断电平；Linux 交互控制台必须关闭，否则逐字符 RX
    /// 会用两行 IRQ 日志撕碎 shell 的输入和提示符。
    trace_irqs: bool,
}

impl Pl011 {
    pub fn new(spi: Option<u32>) -> Self {
        Pl011 {
            rx: VecDeque::new(),
            imsc: 0,
            spi,
            notified_level: Some(false),
            pending_level: None,
            shutdown_requested: false,
            irq_injections: 0,
            tx_count: 0,
            trace_irqs: true,
        }
    }

    /// 宿主机输入路径：stdin 线程收到的字节从这里进 RX 队列。
    pub fn push_input(&mut self, bytes: &[u8]) {
        self.rx.extend(bytes);
        self.update_irq_level();
    }

    /// Linux 模式用 ttyAMA0 做交互终端，关闭逐字符 IRQ 日志；裸 guest 仍保留教学观测。
    pub fn set_irq_trace(&mut self, enabled: bool) {
        self.trace_irqs = enabled;
    }

    /// 电平触发中断的核心：任何影响 (RIS & IMSC) 状态的操作之后都要调用。
    /// 只记录"想变成什么电平"，变化的实际下发见 drain_irq_events。
    /// 未接中断控制器（spi=None）时直接短路。
    fn update_irq_level(&mut self) {
        if self.spi.is_none() {
            return;
        }
        let ris_rx = !self.rx.is_empty(); // RIS 由队列状态派生
        let level = ris_rx && (self.imsc & RXIM) != 0;
        if self.notified_level != Some(level) {
            self.pending_level = Some(level);
        }
    }

    /// 主循环调用：若设备想改变中断电平，返回 (中断号, 新电平)。
    pub fn drain_irq_event(&mut self) -> Option<(u32, bool)> {
        let level = self.pending_level.take()?;
        self.notified_level = Some(level);
        self.irq_injections += 1;
        Some((self.spi?, level))
    }
}

/// 把设备待注入的中断电平统一下发给 KVM（KVM_IRQ_LINE）。
///
/// 【ARM 特有的编码】KVM_IRQ_LINE 的 irq 字段不是裸中断号，而是：
///   type << KVM_ARM_IRQ_TYPE_SHIFT | 中断号
/// 类型：0=CPU(SGI/PPI 到指定 vCPU)、1=SPI、2=PPI。裸传 33 会被内核
/// 解码成"type=CPU → intid=33 越界"而返回 ENXIO——阶段 3 调试实录。
/// 对应内核头文件 arch/arm64/include/uapi/asm/kvm.h 的 KVM_ARM_IRQ_SPI() 宏。
pub fn inject_pending_irqs(
    vm: &kvm_ioctls::VmFd,
    serial: &std::sync::Arc<std::sync::Mutex<Pl011>>,
) -> Result<(), kvm_ioctls::Error> {
    let mut s = serial.lock().unwrap();
    while let Some((spi, level)) = s.drain_irq_event() {
        let irq = u32::from(kvm_bindings::KVM_ARM_IRQ_TYPE_SPI)
            << kvm_bindings::KVM_ARM_IRQ_TYPE_SHIFT
            | spi;
        // KVM_IRQ_LINE
        vm.set_irq_line(irq, level)?;
        if s.trace_irqs {
            println!("[minivm] IRQ SPI{spi} -> {level}");
        }
    }
    Ok(())
}

impl MmioDevice for Pl011 {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        match offset {
            UARTDR_OFFSET => {
                // 读数据 = 弹出队首；空队列读 0（真实硬件是未定义，教学取 0）。
                // 注意按访问宽度填充：Linux 驱动用 32 位 readl，裸 guest 用 ldrb。
                let b = self.rx.pop_front().unwrap_or(0);
                data.fill(0);
                data[0] = b;
                // 数据被读走，RX 中断电平可能拉低
                self.update_irq_level();
            }
            UARTFR_OFFSET => {
                // TX 永远"空"（发送即完成）；RX 空标志看队列。
                // 同样必须填满整个访问宽度：驱动 readl(FR) 若读到垃圾的
                // TXFF 位 =1 会死循环等待（本阶段实测踩坑）。
                let mut fr = FR_TXFE;
                if self.rx.is_empty() {
                    fr |= FR_RXFE;
                }
                data.fill(0);
                data[0] = fr;
            }
            UARTRIS_OFFSET => {
                let ris: u32 = if self.rx.is_empty() { 0 } else { RXIM };
                data.copy_from_slice(&ris.to_le_bytes()[..data.len()]);
            }
            UARTMIS_OFFSET => {
                let ris: u32 = if self.rx.is_empty() { 0 } else { RXIM };
                let mis = ris & self.imsc;
                data.copy_from_slice(&mis.to_le_bytes()[..data.len()]);
            }
            UARTIMSC_OFFSET => {
                data.copy_from_slice(&self.imsc.to_le_bytes()[..data.len()]);
            }
            offset @ PERIPH_ID_START..=0xffc if offset % 4 == 0 => {
                let idx = ((offset - PERIPH_ID_START) / 4) as usize;
                let id = if idx < 4 {
                    PL011_PERIPH_ID[idx]
                } else {
                    PL011_CELL_ID[idx - 4]
                };
                data.copy_from_slice(&id.to_le_bytes()[..data.len()]);
            }
            _ => {
                // 未实现的寄存器读 0（RSR/波特率等），不在主路径上
                for b in data.iter_mut() {
                    *b = 0;
                }
            }
        }
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        match offset {
            UARTDR_OFFSET => {
                // guest 发字符：转发到宿主机终端
                if let Some(&b) = data.first() {
                    print!("{}", b as char);
                    use std::io::Write as _;
                    let _ = std::io::stdout().flush();
                    self.tx_count += 1;
                }
            }
            UARTIMSC_OFFSET => {
                self.imsc = mmio_le_u32(data);
                self.update_irq_level();
            }
            SHUTDOWN_OFFSET => {
                if data.first() == Some(&0x1) {
                    self.shutdown_requested = true;
                }
            }
            _ => {
                // 波特率/线控/ICR 等：只接受不解释（真实硬件语义不影响我们的目标）
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::mmio_le_u32;

    #[test]
    fn mmio_value_zero_extends_all_pl011_access_widths() {
        assert_eq!(mmio_le_u32(&[0x10]), 0x10);
        assert_eq!(mmio_le_u32(&[0x50, 0x00]), 0x50);
        assert_eq!(mmio_le_u32(&[0x78, 0x56, 0x34, 0x12]), 0x1234_5678);
    }
}
