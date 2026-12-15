# toyvmm 一页架构总结

toyvmm 的本质是每颗 guest CPU 各一条循环：让 guest CPU 在 KVM 中直接运行，遇到用户态设备地址时退出，由 Rust
模拟设备，再继续运行。KVM 负责“必须靠内核/硬件才能高效且正确完成”的 CPU、内存映射、vGIC
和 timer；toyvmm 负责“机器长什么样”和“设备做什么”的策略。

```text
                 ┌──────────── guest ────────────┐
                 │ Linux SMP / virtio-blk/net / PL011 │
                 └───────┬──────────────┬────────┘
                         │ RAM load/store│ MMIO
                  直接执行│              │ trap
┌────────────────────────▼──────────────▼─────────────────────┐
│ KVM: N × vCPU + stage-2 memory + vGICv3 + arch timer       │
└────────────────────────┬──────────────┬─────────────────────┘
                         │ KVM_RUN      │ KVM_EXIT_MMIO
                         │ 每核一线程    │
┌────────────────────────▼──────────────▼─────────────────────┐
│ toyvmm                                                    │
│ 机器：RAM layout + MPIDR + vCPU registers + FDT + PSCI    │
│ 总线：GPA range -> MmioDevice（注册后只读）                 │
│ 设备：PL011；virtio-blk；virtio-net worker + TAP           │
│ 通知：KVM_IRQ_LINE(level)；ioeventfd/irqfd(edge) -> vGIC   │
└────────────────────────────────────────────────────────────┘
```

启动链是 `/dev/kvm → VM fd → guest RAM memory slot → N × vCPU fd → vGIC → CPU0 PC/x0(FDT) → 每核 KVM_RUN`。
次要 vCPU 初始为 `POWER_OFF`，由 Linux 通过 PSCI `CPU_ON` 唤醒。FDT 是硬件清单：Linux 据此找到
CPU、GIC、timer、PL011 和 virtio-mmio。运行时，普通 RAM 与指令不退出；PL011/virtio 寄存器访问
触发 MMIO exit，由发生退出的 vCPU 线程处理。virtio 的大块数据不经过 MMIO，而在 guest RAM
descriptor 中零散描述，VMM 用 GPA 找到 buffer，读写宿主镜像或 TAP，推进 used ring 并注入中断。
同一设备的寄存器和队列状态由 Mutex 串行化，锁不覆盖 `KVM_RUN`。

网卡进一步展示了生产数据面的基本形状：QueueNotify 由 KVM ioeventfd 直接送往独立 epoll
worker，host TAP 帧也由该 worker 异步接收，完成中断经 irqfd 直接送入 vGIC；因此网络等待
不会阻塞任一 vCPU 线程。块盘仍保留阶段 5 的同步 KVM_EXIT_MMIO 路径，便于对照两种模型。

toy 之所以仍然是 toy，不在于“少几个设备”，而在于生产边界尚未建立：

- **隔离**：没有 jailer、chroot/pivot_root、uid/gid 降权、mount/network namespace、cgroup；
- **系统调用面**：没有 seccomp filter，设备代码被攻破后仍拥有 VMM 进程的全部权限；
- **内存安全边界**：已有 GPA 范围检查，但没有 Firecracker 成熟的 guest-memory/queue 全套验证；
- **性能**：网卡已有 irqfd/ioeventfd worker，但块盘同步文件 I/O 仍会阻塞发起请求的 vCPU；两者都没有 io_uring、多队列和 rate limiter；
- **生命周期**：没有 API server、状态机、热插拔/受控设备更新、优雅 reset 和 watchdog；
- **快照**：没有冻结 vCPU/设备 worker、保存 RAM/vCPU/vGIC/queue/磁盘层的一致时间点；
- **可观测性**：只有教学日志和计数，没有 metrics、结构化日志、错误分类和故障注入；
- **兼容与测试**：只针对 Linux aarch64、一个单队列块盘，SMP 教学上限 32 vCPU；缺规范矩阵、模糊测试和长期回归。

因此最合适的理解是：toyvmm 已经贯通 microVM 的完整因果链，而 Firecracker 把同一条链做成了
可隔离、可限流、可快照、可运维、能承受恶意 guest 的产品。
