//! 实验：逐次跟踪 PL011 的 MMIO 读写，过滤高频 UARTFR 轮询。
//!
//! 直接运行：cargo run --example pl011_trace
//! 保存跟踪：(sleep 0.2; printf 'aq') | cargo run --example pl011_trace 2>/tmp/pl011.trace

mod common;

use std::error::Error;

fn main() -> Result<(), Box<dyn Error>> {
    common::run_poll_guest("guest/guest_poll.bin", true)
}
