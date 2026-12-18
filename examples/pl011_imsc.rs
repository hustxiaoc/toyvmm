//! 实验：同一个 RX 事件在 IMSC 屏蔽前后，RIS/MIS 和中断电平如何变化。
//!
//! 运行：cargo run --example pl011_imsc
//! 本实验直接调用真实 Pl011 设备模型，不启动 KVM，便于逐行对照状态变化。

use minivm::bus::MmioDevice;
use minivm::serial::{Pl011, PL011_SPI};

const UARTIMSC: u64 = 0x38;
const UARTRIS: u64 = 0x3c;
const UARTMIS: u64 = 0x40;

fn read_u32(serial: &mut Pl011, offset: u64) -> u32 {
    let mut data = [0u8; 4];
    serial.read(offset, &mut data);
    u32::from_le_bytes(data)
}

fn show(serial: &mut Pl011, label: &str) {
    let ris = read_u32(serial, UARTRIS);
    let mis = read_u32(serial, UARTMIS);
    println!("[状态] {label}: RIS={ris:#04x}, MIS={mis:#04x}");
}

fn drain(serial: &mut Pl011, label: &str) {
    match serial.drain_irq_event() {
        Some((spi, level)) => println!("[注入] {label}: INTID={spi}, level={level}"),
        None => println!("[注入] {label}: 无电平变化"),
    }
}

fn main() {
    let mut serial = Pl011::new(Some(PL011_SPI));
    show(&mut serial, "上电，RX 为空");
    drain(&mut serial, "上电");

    serial.push_input(b"A");
    show(&mut serial, "收到 A，但 RXIM=0");
    drain(&mut serial, "屏蔽时不通知 CPU");

    // 故意使用 2 字节写入，模拟 Linux 的 writew(UARTIMSC, RXIM)。
    serial.write(UARTIMSC, &[0x10, 0x00]);
    show(&mut serial, "打开 RXIM 后");
    drain(&mut serial, "事件变为未屏蔽");

    serial.write(UARTIMSC, &[0x00, 0x00]);
    show(&mut serial, "再次关闭 RXIM");
    drain(&mut serial, "撤销中断线");

    println!("[结论] RIS 只看 RX 事件；MIS=RIS&IMSC；只有 MIS 决定中断线");
}
