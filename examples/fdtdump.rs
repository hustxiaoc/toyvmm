// 生成 DTB 并落盘，供 dtc 反编译验证（cargo run --example fdtdump > /tmp/test.dtb）
use std::io::Write;
fn main() {
    let fdt = toyvmm::fdt::build_fdt(
        0x4000_0000,
        512 << 20,
        0x5F00_0000,
        0x5F10_0000,
        "console=ttyAMA0",
        true,
    );
    std::io::stdout().write_all(&fdt).unwrap();
}
