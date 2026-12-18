//! DTB（Devicetree Blob）生成器 —— 手写版。
//!
//! 为什么需要它：Linux 内核不像我们的手写 guest，它"不认识"这台机器。
//! 启动时内核从 x0 拿到 DTB 物理地址，通过它了解世界：有多少内存、
//! CPU 怎么启动（PSCI）、中断控制器在哪（GIC）、串口是什么型号、
//! 命令行参数和 initrd 在哪。QEMU/firecracker 都在用户态生成 DTB。
//!
//! DTB 格式（ePAPR / devicetree.org spec，version 17）：
//!   [fdt_header 40B][mem_rsvmap][structure block][strings block]
//! 注意：所有整数都是**大端序**（DTB 规范要求）。
//!
//! structure block 是 token 流：
//!   FDT_BEGIN_NODE(1) + 名字(\0结尾, 4字节对齐)
//!   FDT_END_NODE(2)
//!   FDT_PROP(3) + u32 len + u32 nameoff + 值(4字节对齐)
//!   FDT_END(9)
//! strings block 存属性名（\0 分隔、去重），prop 用 nameoff 引用。

/// FDT token（大端）
const FDT_BEGIN_NODE: u32 = 1;
const FDT_END_NODE: u32 = 2;
const FDT_PROP: u32 = 3;
const FDT_END: u32 = 9;

pub struct FdtWriter {
    /// structure block 的 token 流（大端）
    dt_struct: Vec<u8>,
    /// 字符串池（属性名，去重）
    dt_strings: Vec<u8>,
}

impl FdtWriter {
    pub fn new() -> Self {
        FdtWriter {
            dt_struct: Vec::new(),
            dt_strings: Vec::new(),
        }
    }

    fn push_be32(buf: &mut Vec<u8>, v: u32) {
        buf.extend_from_slice(&v.to_be_bytes());
    }

    /// 填充到 4 字节对齐
    fn pad4(buf: &mut Vec<u8>) {
        while buf.len() % 4 != 0 {
            buf.push(0);
        }
    }

    /// 开一个新节点（名字如 "memory@40000000"，根节点用空字符串）
    pub fn begin_node(&mut self, name: &str) {
        Self::push_be32(&mut self.dt_struct, FDT_BEGIN_NODE);
        self.dt_struct.extend_from_slice(name.as_bytes());
        self.dt_struct.push(0);
        Self::pad4(&mut self.dt_struct);
    }

    pub fn end_node(&mut self) {
        Self::push_be32(&mut self.dt_struct, FDT_END_NODE);
    }

    /// 属性名入池（去重），返回偏移
    fn intern(&mut self, s: &str) -> u32 {
        // 线性查找已存在的同名串（教学版够用；firecracker 的 vm-memory fdt 也是线性）
        let needle = s.as_bytes().to_vec();
        let mut off = 0usize;
        while off < self.dt_strings.len() {
            let end = self.dt_strings[off..]
                .iter()
                .position(|&b| b == 0)
                .map(|p| off + p)
                .unwrap_or(self.dt_strings.len());
            if &self.dt_strings[off..end] == &needle[..] {
                return off as u32;
            }
            off = end + 1;
        }
        let ret = self.dt_strings.len() as u32;
        self.dt_strings.extend_from_slice(&needle);
        self.dt_strings.push(0);
        ret
    }

    /// 任意字节属性
    pub fn property(&mut self, name: &str, value: &[u8]) {
        let nameoff = self.intern(name);
        Self::push_be32(&mut self.dt_struct, FDT_PROP);
        Self::push_be32(&mut self.dt_struct, value.len() as u32);
        Self::push_be32(&mut self.dt_struct, nameoff);
        self.dt_struct.extend_from_slice(value);
        Self::pad4(&mut self.dt_struct);
    }

    /// 无值属性（如 interrupt-controller;）
    pub fn property_null(&mut self, name: &str) {
        self.property(name, &[]);
    }

    pub fn property_u32(&mut self, name: &str, v: u32) {
        self.property(name, &v.to_be_bytes());
    }

    /// u32 数组（reg / interrupts 等属性用这个，cell 为大端 u32）
    pub fn property_array_u32(&mut self, name: &str, vals: &[u32]) {
        let mut buf = Vec::with_capacity(vals.len() * 4);
        for v in vals {
            buf.extend_from_slice(&v.to_be_bytes());
        }
        self.property(name, &buf);
    }

    /// 字符串属性（值自带 \0 结尾）
    pub fn property_string(&mut self, name: &str, s: &str) {
        let mut v = s.as_bytes().to_vec();
        v.push(0);
        self.property(name, &v);
    }

    /// 序列化成完整 DTB 字节流
    pub fn finish(mut self) -> Vec<u8> {
        Self::push_be32(&mut self.dt_struct, FDT_END);
        Self::pad4(&mut self.dt_struct);

        // ---- 组装四个区域 ----
        let header_size = 40usize;
        // mem_rsvmap：至少一个 (0,0) 终止项；保留 initrd 区域不需要（内核已用 chosen 传递）
        let rsv_size = 16usize; // 一个空终止 entry
        let off_rsv = header_size;
        let off_struct = off_rsv + rsv_size;
        let struct_size = self.dt_struct.len();
        let off_strings = off_struct + struct_size;
        let strings_size = self.dt_strings.len();
        let total = off_strings + strings_size;

        let mut out = Vec::with_capacity(total);
        // header
        Self::push_be32(&mut out, 0xd00dfeed); // magic
        Self::push_be32(&mut out, total as u32); // totalsize
        Self::push_be32(&mut out, off_struct as u32); // off_dt_struct
        Self::push_be32(&mut out, off_strings as u32); // off_dt_strings
        Self::push_be32(&mut out, off_rsv as u32); // off_mem_rsvmap
        Self::push_be32(&mut out, 17); // version
        Self::push_be32(&mut out, 16); // last_comp_version
        Self::push_be32(&mut out, 0); // boot_cpuid_phys
        Self::push_be32(&mut out, strings_size as u32); // size_dt_strings
        Self::push_be32(&mut out, struct_size as u32); // size_dt_struct
                                                       // rsvmap（空）
        out.extend_from_slice(&[0u8; 16]);
        // struct + strings
        out.extend_from_slice(&self.dt_struct);
        out.extend_from_slice(&self.dt_strings);
        out
    }
}

/// 生成 minivm 这台虚拟机的完整设备树。
///
/// 节点设计对照 firecracker src/vmm/src/arch/aarch64/fdt.rs，教学版最小集：
///   /            根：地址语义（2 个 cell 表示 64 位地址）
///   chosen       启动参数、stdout、initrd 范围（内核最依赖的节点）
///   aliases      serial0 → 控制台设备
///   memory       物理内存（reg = <起始高32 起始低32 大小高32 大小低32>）
///   cpus/cpu@N   每个 vCPU 的 MPIDR affinity + PSCI 启动方法
///   psci         电源标准接口（关机/重启/核启动都靠它）
///   intc         GICv3 中断控制器（phandle=1，其它节点用 interrupt-parent 引用）
///   timer        ARM 通用定时器（4 个 PPI）
///   uart@9000000 PL011 串口（内核 console）
///   uartclk      固定时钟（pl011 驱动需要时钟源算波特率）
pub fn build_fdt(
    mem_start: u64,
    mem_size: u64,
    initrd_start: u64,
    initrd_end: u64,
    cmdline: &str,
    vcpu_mpidrs: &[u64],
    has_virtio_blk: bool,
    has_virtio_net: bool,
) -> Vec<u8> {
    assert!(!vcpu_mpidrs.is_empty(), "FDT 至少需要一个 vCPU");
    const GIC_PHANDLE: u32 = 2; // 1 留给 uartclk
    const UART_PHANDLE: u32 = 3;
    const CLK_PHANDLE: u32 = 1;

    let mut f = FdtWriter::new();

    f.begin_node("");
    f.property_u32("#address-cells", 2); // 64 位地址需要 2 个 cell
    f.property_u32("#size-cells", 2);
    f.property_string("compatible", "minivm,toy-virt");
    f.property_u32("interrupt-parent", GIC_PHANDLE);

    // ---- chosen：内核的"启动配置单" ----
    f.begin_node("chosen");
    f.property_string("bootargs", cmdline);
    f.property_string("stdout-path", "serial0:115200n8");
    // initrd 范围（64 位物理地址，各 2 个 cell）
    f.property_array_u32(
        "linux,initrd-start",
        &[(initrd_start >> 32) as u32, initrd_start as u32],
    );
    f.property_array_u32(
        "linux,initrd-end",
        &[(initrd_end >> 32) as u32, initrd_end as u32],
    );
    f.end_node();

    // ---- aliases：给设备起人类可读的名字 ----
    f.begin_node("aliases");
    f.property_string("serial0", "/uart@9000000");
    f.end_node();

    // ---- memory ----
    f.begin_node(&format!("memory@{:x}", mem_start));
    f.property_string("device_type", "memory");
    f.property_array_u32(
        "reg",
        &[
            (mem_start >> 32) as u32,
            mem_start as u32,
            (mem_size >> 32) as u32,
            mem_size as u32,
        ],
    );
    f.end_node();

    // ---- cpus ----
    f.begin_node("cpus");
    f.property_u32("#address-cells", 1);
    f.property_u32("#size-cells", 0);
    for mpidr in vcpu_mpidrs {
        // MPIDR_EL1 的 Aff0/Aff1/Aff2 是低 24 位；bit31 是 ARM 规定的
        // 单核/多核标志，不属于 CPU 编号。FDT reg 只描述 affinity。
        let affinity = (*mpidr & 0x00ff_ffff) as u32;
        f.begin_node(&format!("cpu@{affinity:x}"));
        f.property_string("device_type", "cpu");
        f.property_string("compatible", "arm,armv8");
        f.property_u32("reg", affinity);
        // 次要 CPU 上电时保持 POWER_OFF，Linux 通过 PSCI CPU_ON 唤醒它们。
        f.property_string("enable-method", "psci");
        f.end_node();
    }
    f.end_node();

    // ---- psci ----
    f.begin_node("psci");
    f.property_string("compatible", "arm,psci-0.2");
    // KVM 对 HVC 和 SMC 两种 conduit 的 PSCI 调用都截获处理；
    // firecracker 用 "hvc"，照抄（与 firecracker fdt.rs 的 create_psci_node 一致）
    f.property_string("method", "hvc");
    f.end_node();

    // ---- GICv3 ----
    f.begin_node(&format!("intc@{:x}", crate::gic::GICD_BASE));
    f.property_string("compatible", "arm,gic-v3");
    f.property_null("interrupt-controller");
    f.property_u32("#interrupt-cells", 3); // <类型 号 触发方式>
    f.property_u32("phandle", GIC_PHANDLE);
    // reg = <GICD 地址+长度>, <GICR 地址+长度>（每个 u64 用 2 个 cell）。
    // GICv3 每个 vCPU 占 RD_base(64 KiB) + SGI_base(64 KiB)，所以区域必须
    // 随 vCPU 数增长；仍写死 128 KiB 会让 Linux 找不到次要 CPU 的 redistributor。
    let redist_size = 0x2_0000u64 * vcpu_mpidrs.len() as u64;
    f.property_array_u32(
        "reg",
        &[
            (crate::gic::GICD_BASE >> 32) as u32,
            crate::gic::GICD_BASE as u32,
            0,
            0x1_0000, // distributor：64 KiB
            (crate::gic::GICR_BASE >> 32) as u32,
            crate::gic::GICR_BASE as u32,
            (redist_size >> 32) as u32,
            redist_size as u32,
        ],
    );
    f.end_node();

    // ---- virtio-mmio block ----
    // 只有命令行传了 --disk 才发布节点：FDT 是 guest 看见硬件的唯一事实来源，
    // 声明一个 VMM 没注册的设备会让驱动访问悬空 MMIO。compatible/reg/interrupts
    // 三个属性分别回答“用什么驱动、寄存器在哪、完成后从哪条中断通知我”。
    if has_virtio_blk {
        f.begin_node(&format!(
            "virtio_mmio@{:x}",
            crate::virtio_blk::VIRTIO_BLK_MMIO_BASE
        ));
        f.property_string("compatible", "virtio,mmio");
        f.property_array_u32(
            "reg",
            &[
                (crate::virtio_blk::VIRTIO_BLK_MMIO_BASE >> 32) as u32,
                crate::virtio_blk::VIRTIO_BLK_MMIO_BASE as u32,
                0,
                crate::virtio_blk::VIRTIO_BLK_MMIO_SIZE as u32,
            ],
        );
        // GIC binding 的 SPI 编号从 0 对应 INTID 32，所以 KVM 注入的 INTID 34
        // 在这里必须写 34-32=2。virtio interrupt status 会保持为 1，
        // 直到 guest 写 InterruptACK，所以这里必须如实声明高电平触发；guest ACK 后
        // VMM 再用 KVM_IRQ_LINE 拉低。声明 edge-rising 会被本机 vGIC 的 set_type 拒绝。
        f.property_array_u32(
            "interrupts",
            &[0, crate::virtio_blk::VIRTIO_BLK_SPI - 32, 4],
        );
        f.end_node();
    }

    // ---- virtio-mmio network ----
    // 与 block 使用不同 MMIO slot 和 SPI。Linux 仅凭同一个 "virtio,mmio"
    // compatible 先绑定 transport，再读取 DeviceID=1 加载 virtio_net 驱动。
    if has_virtio_net {
        f.begin_node(&format!(
            "virtio_mmio@{:x}",
            crate::virtio_net::VIRTIO_NET_MMIO_BASE
        ));
        f.property_string("compatible", "virtio,mmio");
        f.property_array_u32(
            "reg",
            &[
                (crate::virtio_net::VIRTIO_NET_MMIO_BASE >> 32) as u32,
                crate::virtio_net::VIRTIO_NET_MMIO_BASE as u32,
                0,
                crate::virtio_net::VIRTIO_NET_MMIO_SIZE as u32,
            ],
        );
        // GIC DT binding：0=SPI、3 表示 INTID 35、1=edge-rising。普通 KVM irqfd
        // 每次 eventfd write 产生一个脉冲，没有对应的 deassert 路径，所以必须声明边沿；
        // 这与 block 的 KVM_IRQ_LINE level-high（显式 true/false）恰好形成对照。
        f.property_array_u32("interrupts", &[0, crate::virtio_net::VIRTIO_NET_GSI, 1]);
        f.end_node();
    }

    // ---- ARM 通用定时器 ----
    // 4 个 PPI（firecracker fdt.rs 同款：13,14,11,10），触发方式 8=level-low
    f.begin_node("timer");
    f.property_string("compatible", "arm,armv8-timer");
    let mut irqs = Vec::new();
    for ppi in [13u32, 14, 11, 10] {
        irqs.extend_from_slice(&[1, ppi, 8]); // 1=PPI, 8=IRQ_TYPE_LEVEL_LOW
    }
    f.property_array_u32("interrupts", &irqs);
    f.end_node();

    // ---- PL011 串口 ----
    f.begin_node(&format!("uart@{:x}", crate::serial::PL011_MMIO_BASE));
    // 必须同时声明 "arm,primecell"：amba-pl011 是 AMBA 总线驱动，靠 PrimeCell 外设 ID
    // (0x00041011) 匹配；内核 drivers/of/platform.c 只有看到 "arm,primecell" 才会把该节点
    // 创建为 amba_device，否则建成 platform_device，驱动永远不 probe，ttyAMA0 不存在。
    // compatible 是字符串列表属性，每个字符串以 \0 结尾。
    f.property("compatible", b"arm,pl011\0arm,primecell\0");
    f.property_u32("phandle", UART_PHANDLE);
    f.property_array_u32(
        "reg",
        &[0, crate::serial::PL011_MMIO_BASE as u32, 0, 0x1000],
    );
    // GIC binding 中 SPI cell 从 0 对应实际 INTID 32；KVM_IRQ_LINE 使用实际 INTID，
    // 因此这里写 33-32=1，而 VMM 注入仍传 PL011_SPI=33。
    f.property_array_u32("interrupts", &[0, crate::serial::PL011_SPI - 32, 4]);
    f.property_u32("clocks", CLK_PHANDLE);
    // AMBA 总线探测时（drivers/amba/bus.c 的 amba_get_enable_pclk）会按名字获取
    // "apb_pclk" 时钟；QEMU virt 机器同样使用该名称。pl011_probe 传 NULL 取第一个时钟。
    f.property_string("clock-names", "apb_pclk");
    f.end_node();

    // ---- 固定时钟（pl011 驱动算波特率要用）----
    f.begin_node("uartclk");
    f.property_string("compatible", "fixed-clock");
    f.property_u32("#clock-cells", 0);
    f.property_u32("phandle", CLK_PHANDLE);
    f.property_u32("clock-frequency", 24_000_000); // 24MHz，随意但合法
    f.end_node();

    f.end_node(); // 根节点结束
    f.finish()
}
