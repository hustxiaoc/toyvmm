//! 实验：观察轮询 UARTFR 如何产生大量 MMIO exit。
//!
//! 直接运行：cargo run --example mmio_poll
//! 自动输入：(sleep 1; printf 'hiq') | cargo run --example mmio_poll

mod common;

use std::error::Error;

fn main() -> Result<(), Box<dyn Error>> {
    common::run_poll_guest("guest/guest_poll.bin", false)
}
