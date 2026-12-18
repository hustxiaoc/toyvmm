// 生成 DTB 并落盘，供 dtc 反编译验证：
// cargo run --example fdtdump -- --smp 4 > /tmp/test.dtb
use std::io::Write;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let smp = args
        .windows(2)
        .find(|pair| pair[0] == "--smp")
        .map(|pair| pair[1].parse::<u64>().expect("--smp 必须是正整数"))
        .unwrap_or(1);
    assert!((1..=32).contains(&smp), "--smp 必须在 1..=32 之间");
    // 与 KVM 在本教学机上的 MPIDR 分配一致：bit31 加上从 0 开始的 Aff0。
    let mpidrs: Vec<u64> = (0..smp).map(|id| 0x8000_0000 | id).collect();
    let fdt = minivm::fdt::build_fdt(
        0x4000_0000,
        512 << 20,
        0x5F00_0000,
        0x5F10_0000,
        "console=ttyAMA0",
        &mpidrs,
        true,
        true,
    );
    std::io::stdout().write_all(&fdt).unwrap();
}
