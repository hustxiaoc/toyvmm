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

// PL011 寄存器偏移（DDI0183）
const UARTDR_OFFSET: u64 = 0x00;
const UARTFR_OFFSET: u64 = 0x18;
const UARTIMSC_OFFSET: u64 = 0x38;
const UARTRIS_OFFSET: u64 = 0x3c;
const UARTMIS_OFFSET: u64 = 0x40;
const SHUTDOWN_OFFSET: u64 = 0x10;

// UARTFR 位定义
const FR_RXFE: u8 = 1 << 4; // RX FIFO 空（我们的"FIFO"就是下面这个队列）
const FR_TXFE: u8 = 1 << 7; // TX FIFO 空：我们总是空（发完即走）

// 中断掩码/状态位
const RXIM: u32 = 1 << 4;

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
        }
    }

    /// 宿主机输入路径：stdin 线程收到的字节从这里进 RX 队列。
    pub fn push_input(&mut self, bytes: &[u8]) {
        self.rx.extend(bytes);
        self.update_irq_level();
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

impl MmioDevice for Pl011 {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        match offset {
            UARTDR_OFFSET => {
                // 读数据 = 弹出队首；空队列读 0（真实硬件是未定义，教学取 0）
                let b = self.rx.pop_front().unwrap_or(0);
                if data.len() == 1 {
                    data[0] = b;
                }
                // 数据被读走，RX 中断电平可能拉低
                self.update_irq_level();
            }
            UARTFR_OFFSET => {
                // TX 永远"空"（发送即完成）；RX 空标志看队列
                let mut fr = FR_TXFE;
                if self.rx.is_empty() {
                    fr |= FR_RXFE;
                }
                if data.len() == 1 {
                    data[0] = fr;
                }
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
                self.imsc = u32::from_le_bytes(data.try_into().unwrap_or([0; 4]));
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
