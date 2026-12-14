//! 实验：电平中断反映持续状态，而不是每收到一个字节就发一次脉冲。
//!
//! 运行：cargo run --example pl011_irq_level
//! 破坏性实验：暂时删除 src/serial.rs 的 UARTDR 读取分支中的 update_irq_level()，
//! 再运行本入口，最后一次拉低电平事件将消失；观察后恢复该行。

use toyvmm::bus::MmioDevice;
use toyvmm::serial::{Pl011, PL011_SPI};

const UARTDR: u64 = 0x00;
const UARTIMSC: u64 = 0x38;
const UARTFR: u64 = 0x18;

fn read_u32(serial: &mut Pl011, offset: u64) -> u32 {
    let mut data = [0u8; 4];
    serial.read(offset, &mut data);
    u32::from_le_bytes(data)
}

fn drain(serial: &mut Pl011, label: &str) {
    match serial.drain_irq_event() {
        Some((spi, level)) => println!("[电平] {label}: INTID={spi}, level={level}"),
        None => println!("[电平] {label}: 无变化"),
    }
}

fn main() {
    let mut serial = Pl011::new(Some(PL011_SPI));
    serial.push_input(b"A");
    serial.push_input(b"B");
    serial.write(UARTIMSC, &[0x10, 0x00]);
    drain(&mut serial, "RX 队列有 A/B，打开 RXIM");

    serial.push_input(b"C");
    drain(&mut serial, "高电平期间又收到 C");

    let a = read_u32(&mut serial, UARTDR);
    println!("[数据] 第一次读 DR={a:#x}，队列仍有 B/C");
    drain(&mut serial, "读走 A 后仍为高电平");

    let b = read_u32(&mut serial, UARTDR);
    let c = read_u32(&mut serial, UARTDR);
    println!("[数据] 继续读 DR：B={b:#x}, C={c:#x}，队列已空");
    drain(&mut serial, "最后一个字节被读走");

    let fr = read_u32(&mut serial, UARTFR);
    println!("[状态] FR={fr:#04x}，bit4 RXFE=1 表示 RX 已空");
    println!("[结论] 队列非空期间电平持续为高；只有最后一个字节读走才拉低");
}
