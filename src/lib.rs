//! minivm 库目标：让 examples/ 里的实验工具能复用各模块。
//! 二进制本体见 src/main.rs（裸 guest 模式）和 src/linux.rs（Linux 引导模式）。

pub mod bus;
pub mod linux;
pub mod fdt;
pub mod gic;
pub mod serial;
pub mod term;
pub mod virtio;
pub mod virtio_blk;
pub mod virtio_net;
