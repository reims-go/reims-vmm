# Windows 虚拟化后端选型与实测

2026-12-20 · 第一轮决策 · Reims-Go 85e9fcd1

## 结论

**下一笔投入优先让 OpenVMM 在 Windows 11 引导官方 Linux。Windows 10 兼容性单独验收。crosvm 作为第二条验证路径，优先验证它的 Windows 设备、依赖和 Android 适配价值。自研 Rust/WHP 保留可运行探针，按缺口决定是否扩大。** 第一阶段只维护一个产品级后端，两个上游都不做永久分叉。

这一路线保留未来自有 VMM 的选择，避免先承担两套运行时的发版、数据迁移和安全维护。WSL 仍走系统接口，可以独立交付。已有 macOS 后端与数据格式保持不变。x64 Windows 上运行完整 ARM64 手机系统需要跨架构执行方案，这三条同架构 WHP 路线都不能直接兑现这一目标。

### 研究方法与证据范围

核对了 [Microsoft OpenVMM 6824df69](https://github.com/microsoft/openvmm/blob/6824df693a0fc9b971b5343fdfe6cba310250314/README.md)、[Google crosvm c3078afc](https://github.com/google/crosvm/blob/c3078afcdee84145688de0416cc82095d10b0765/README.md) 的源码归档、Windows 引导流程、构建脚本、接口和文档。crosvm 的 GitHub 快照与核对时 Chromium 上游 HEAD 一致。两边都运行了离线 Cargo metadata --no-deps，未编译或运行上游完整程序。仅本仓探针在真机执行。数据来自单台 Intel 主机，未测 AMD 或 Windows 11。

## 1. 方案选择

| 维度 | OpenVMM 二次开发 | crosvm 二次开发 | 自研 Rust + WHP |
|---|---|---|---|
| 第一交付 | Linux 直接引导及现代 UEFI 安装 | Linux 内核引导、VirtIO 设备、Android 技术验证 | 固定客体程序已运行，Linux 引导待做 |
| 管理 | CLI 后接固定版本 RPC 适配层 | Windows 代理及控制通道需逐项对接 | 可按 Reims 语义设计，协议升级也由团队负责 |
| 存储 | RAW、VHD(X)、VMBus SCSI 等，支持范围按配置确认 | VirtIO block、磁盘后端与快照路径，Windows 组合实测 | 自建内存映射、块设备、写屏障、崩溃恢复、格式升级 |
| 图形 | 帧缓冲和 VNC 可做首屏，VGA 实验性。无已证实的 Reims 3D 路径 | 有 virtio-gpu、rutabaga 和 gfxstream 接口，公开构建是否能交付硬件加速待测 | 需要独立显示管线、输入、音频、资源同步和来宾驱动 |
| 宿主 | Windows x64/ARM64 有 WHP 实现，Win10 存在支持风险 | Windows WHPX 源码有 x86_64 直接依赖，不能从跨平台支持推导 WoA 可用 | 可以限定基础 API，但旧系统支持及回归归团队 |
| 成本重点 | 管理协议变化、固件与设备组合、上游重心 | Windows 构建闭环、预编译依赖、图形后端和平台差异 | 从启动到设备全栈，测试、隔离、更新、兼容和响应漏洞 |
| 选用条件 | 两个官方 Linux 样本通过，能合法分发所需组件，控制面可维护 | 前者未覆盖的平台或设备在此得到实测验证，供应链可复现 | 两个候选均存在不可局部解决的硬阻碍，或测出能由自研解决的关键瓶颈 |

**授权边界。** OpenVMM [主仓 MIT](https://github.com/microsoft/openvmm/blob/6824df693a0fc9b971b5343fdfe6cba310250314/LICENSE)，crosvm [主仓 BSD-3-Clause](https://github.com/google/crosvm/blob/c3078afcdee84145688de0416cc82095d10b0765/LICENSE)。二者均用 Rust，仍需按实际产物审核固件、子模块、DLL 与依赖。不要将仓库许可证外推到所有随包组件。既有 reims-vgpu 的授权独立，复用需另审。客户机原件只从发行方获取，社区提供配置、测试与独立代码，不提供 ROM 转存或下载替代源。

## 2. OpenVMM 的可用部分和限制

- [项目说明](https://github.com/microsoft/openvmm/blob/6824df693a0fc9b971b5343fdfe6cba310250314/README.md)明确研发重心在 OpenHCL。Reims 需要的是普通独立 VMM。先把上游视为固定版本进程，独立实现版本适配，不把其内部 crate、命令行或 protobuf 直接设为客户端协议。[RPC 文档](https://github.com/microsoft/openvmm/blob/6824df693a0fc9b971b5343fdfe6cba310250314/Guide/src/reference/openvmm/management/grpc.md)提供 Unix socket 上的 gRPC/ttrpc，声明跨版本兼容无保证，列出的接口也可能未打通。逐项验证 Create、Pause、Resume、Teardown、Save、Restore 和断线重连。
- [Windows 构建指南](https://github.com/microsoft/openvmm/blob/6824df693a0fc9b971b5343fdfe6cba310250314/Guide/src/dev_guide/getting_started/windows.md)要求较新 Windows 11，Windows 10 不再作为开发平台。它没有证明所有二进制在 Windows 10 均不能运行。首个 Windows 11 构建必须单独在 19045 实测，按能力报告缺失原因。
- **有一条适合避开固件和磁盘转换工具的 Linux 首测路径。** [示例](https://github.com/microsoft/openvmm/blob/6824df693a0fc9b971b5343fdfe6cba310250314/Guide/src/user_guide/openvmm/alpine.md)使用 qemu-img 并要求解压 vmlinuz；新版[引导文档](https://github.com/microsoft/openvmm/blob/6824df693a0fc9b971b5343fdfe6cba310250314/Guide/src/reference/devices/firmware/linux_direct.md)、[加载器](https://github.com/microsoft/openvmm/blob/6824df693a0fc9b971b5343fdfe6cba310250314/vm/loader/src/linux.rs)及[上游测试](https://github.com/microsoft/openvmm/blob/6824df693a0fc9b971b5343fdfe6cba310250314/vmm_tests/vmm_tests/tests/tests/x86_64_exclusive.rs#L38)显示 x64 支持 bzImage。应以固定版本的实际启动结果裁决文档差异。优先官方 netboot 内核和 initrd。
- 现代 ISO 使用 [mu_msvm](https://github.com/microsoft/openvmm/blob/6824df693a0fc9b971b5343fdfe6cba310250314/Guide/src/reference/devices/firmware/mu_msvm_uefi.md)。核对 UEFI 组件授权、固件接口与版本，不绕过不兼容检查。[PCAT BIOS](https://github.com/microsoft/openvmm/blob/6824df693a0fc9b971b5343fdfe6cba310250314/Guide/src/reference/devices/firmware/pcat_bios.md)依赖微软专有固件，项目明确无法随包再分发。首发不承诺传统 BIOS。
- [保存恢复矩阵](https://github.com/microsoft/openvmm/blob/6824df693a0fc9b971b5343fdfe6cba310250314/Guide/src/user_guide/openvmm/snapshots.md)显示文件支持的来宾内存与快照目录要在同一文件系统，恢复需匹配 CPU、内存和设备参数。VMBus 存储、网络及帧缓冲可优先试验。NVMe、VGA、PCIe 根复合体、virtio-fs 和 virtio-console 等存在限制。即使 virtio-blk 自身支持保存，包含不支持保存的 PCIe 总线时整机也可能失败。运行状态快照与持久磁盘一致性分别验收。
- WHP 能力按使用路径判断。[创建 VP 和映射内存](https://github.com/microsoft/openvmm/blob/6824df693a0fc9b971b5343fdfe6cba310250314/vm/whp/src/lib.rs#L327)在普通实例可走旧函数，NUMA 或跨进程映射会走新版接口。[分区重置](https://github.com/microsoft/openvmm/blob/6824df693a0fc9b971b5343fdfe6cba310250314/vmm_core/virt_whp/src/lib.rs#L626)有条件开放。针对本机实际返回的 UNKNOWN_CAPABILITY，[合成处理器特性](https://github.com/microsoft/openvmm/blob/6824df693a0fc9b971b5343fdfe6cba310250314/vm/whp/src/lib.rs#L126)已有零值回退。不要根据缺少的延迟加载符号数量直接淘汰它。

## 3. crosvm 的可用部分和限制

- [Windows 实现](https://github.com/google/crosvm/blob/c3078afcdee84145688de0416cc82095d10b0765/src/sys/windows.rs#L2102)有内核、initrd 与 BIOS 分支。[x64 内核加载器](https://github.com/google/crosvm/blob/c3078afcdee84145688de0416cc82095d10b0765/x86_64/src/lib.rs#L1799)支持 ELF 和 bzImage。可用同一组官方 Linux 文件做对照。[WHPX 入口](https://github.com/google/crosvm/blob/c3078afcdee84145688de0416cc82095d10b0765/hypervisor/src/whpx.rs)直接使用 x86_64 指令查询，当前研究仅针对 Windows x64。
- [Windows 中断分支](https://github.com/google/crosvm/blob/c3078afcdee84145688de0416cc82095d10b0765/src/sys/windows.rs#L2432)优先选择可用的 split irqchip，另有用户态路径。WHPX 分支显式拒绝嵌套虚拟化。Windows 控制循环中 VFIO 热插拔等操作仍有未实现分支，不能照搬 Linux 版功能表。
- **能力位有一处值得上游复核的差异。** [枚举及按位判断](https://github.com/google/crosvm/blob/c3078afcdee84145688de0416cc82095d10b0765/hypervisor/src/whpx.rs#L82)将 LocalApicEmulation 当成掩码 1，Xsave 当成 2；[同仓绑定](https://github.com/google/crosvm/blob/c3078afcdee84145688de0416cc82095d10b0765/hypervisor/src/whpx/whpx_sys/bindings.rs#L172)的位位置为 1 和 2，对应掩码 2 和 4。本机低位均为 1，两种解读恰好相同。没有在真机重现错误，不据此推定其他机器故障。集成前用每次仅一位的模拟输入验证。
- [Windows 构建文档](https://github.com/google/crosvm/blob/c3078afcdee84145688de0416cc82095d10b0765/docs/book/src/building_crosvm/windows.md)给出 all-msvc64,whpx。核对 [Cargo 特性](https://github.com/google/crosvm/blob/c3078afcdee84145688de0416cc82095d10b0765/Cargo.toml#L552)发现 Windows 集合中的 gpu、vulkan_display 与 gfxstream 分开控制，不能把窗口或 Vulkan 显示等同于来宾 3D 加速。先验证无图形启动，再验证 2D、输入、应用级 GLES 和 Vulkan，最后才对外声明性能。
- [net_util](https://github.com/google/crosvm/blob/c3078afcdee84145688de0416cc82095d10b0765/net_util/build.rs)、[sandbox](https://github.com/google/crosvm/blob/c3078afcdee84145688de0416cc82095d10b0765/sandbox/build.rs)、[win_audio](https://github.com/google/crosvm/blob/c3078afcdee84145688de0416cc82095d10b0765/win_audio/build.rs)存在下载预编译库路径，涉及 libslirp、libsandbox 和 r8Brain。核实目标构建实际启用哪些库、来源、校验、授权和可替换性。官方脚本涉及开发环境配置，调研没有运行该脚本或更改执行策略。Windows 进程隔离需独立验收，Linux 的 Minijail 结论不直接适用。
- 图形设备、Android 稀疏磁盘和 ADB 都无法单独启动手机 ROM。Android 的虚拟硬件、内核、vendor、HAL、分区、架构与显示驱动需要匹配。现阶段仅把 crosvm 当候选，不承诺任意 GSI 或 x64 上的 ARM64 整机可用。

## 4. 自研 Rust/WHP 的实测和工程边界

实测环境为 Windows 10 x64 19045、Core i7-12700K、Rust 1.100.1 gnullvm。上游源文件与 Windows DLL 通过[只读脚本](../scripts/Compare-WhpExports.ps1)比对。OpenVMM .def 的 16 项均存在，43 项延迟声明中存在 8 项。crosvm 针对三个 WHPX 源文件的 24 个直接调用，在 WinHvPlatform 和 WinHvEmulation 各自对应的导出表中均找到。三个统计分母与语义不同，不能换算成性能、稳定性或支持率。

[探针](../src/whp.rs)不需要镜像，使用[微软 WHP 接口](https://learn.microsoft.com/en-us/virtualization/api/hypervisor-platform/funcs/whvrunvirtualprocessor)。初版开启 xAPIC 后，等待 HLT 返回的调用没有及时结束，手动停止该探针后加入看门狗与第二次端口写入。修订版 release 连续启动 20 次，每次均测试两种配置，40 个分区均完成创建、执行、取消或停机、清理。三项单元测试、格式和 Clippy 检查通过。

| 配置 | 每次观测 | 能得出的结论 |
|---|---|---|
| 基础模式 | 依次写出 42、43，最后收到 HLT | 映射、寄存器初始化、来宾执行、I/O 退出与重入可用 |
| WHP xAPIC | 两次写入通过，最后一次运行在 150 ms 后由宿主取消 | 可取消与回收，未观测到 HLT 退出。不可把取消视为客体已关机 |
| 特性 | 0x7f，合成特性查询返回 0x80370300 | 基础能力和可选查询需分别处理，不能依赖一套统一门槛 |

探针没有操作系统加载、设备 DMA、SMP、固件、磁盘、真实中断注入、显示或隔离保证。150 ms 是人工取消阈值，不能用作速度指标。完全自研在此指自行实现用户态 VMM 和设备，依然使用 Windows 提供的 WHP。CPU 计算、用户态退出、调度与虚拟 I/O 要分别测量。

如果继续自研，先做可取消的多 vCPU 事件循环、时钟与中断，然后是内存布局、启动参数、串口与官方 Linux 内核，最后才是块设备、网络、桌面输入输出和恢复。没有独立审计前不执行用户提供的不可信客体。每一项带来的长期责任包括持久化格式、升级兼容、异常清理与安全响应。

## 5. 可执行的决策关卡

1. **先证实同一客体可引导。** 从 [Debian 官方 installer-amd64 清单](https://deb.debian.org/debian/dists/stable/main/installer-amd64/current/images/SHA256SUMS)核对 netboot/debian-installer/amd64 下的 linux 和 initrd.gz，本轮已确认两个条目存在。实际试验固定同一发行版本和可信摘要，在数据目录保存原件。使用同样的 CPU 数量、内存、串口参数，不配磁盘、不接网络，先到安装器串口可交互。两个后端的参数由各自适配器生成。不要通过示例下载改装镜像。
2. **再证实完整 Linux 生命周期。** OpenVMM 优先 Windows 11 x64，另测 Windows 10 19045；crosvm 优先干净的 Windows x64 构建与同一套引导。通过后再用第二个发行版官方 ISO 或原始盘，完成 UEFI、安装、独立写盘、断电后重启、网络、输入与图形。校验工作目录、临时盘和日志位置。没有对应固件许可的路径不打包。
3. **验证接入成本。** 沿用 Reims-Go 的 driver.Driver、VMRef、hosted、reportState 和驱动控制台。以独立进程连接固定版本 CLI/RPC。适配层持有实例身份、子进程树、命令超时和重连。缺失 API、未启用后端、依赖缺失、镜像不兼容分别报告。先探测再创建，按实际设备组合声明能力。客户端不依赖上游 protobuf、QMP 或命令行语法。
4. **对照性能与稳定性。** 在 Intel 和 AMD 主机分别固定电源策略、VBS、vCPU、内存、存储、内核和工作负载。基线使用已有独立测试环境的 QEMU/WHPX，不将其带入新运行时。分别测同架构计算、串口往返或 I/O 退出次数、空闲占用、随机读写延迟、网络吞吐、首帧与关机恢复。报告重复次数、中位数、尾延迟和错误率。差异较大时先定位瓶颈再决定是否替换模块。
5. **决定维护形态。** 能靠参数或协议解决就保留原版进程。需要产品特有设备时先尝试边界清晰的局部补丁和版本锁定。若要持续修改核心内存、IRQ 和设备树，先比较子模块的依赖与升级成本。只有两条上游路线都无法覆盖明确需求，或可重复测量证明架构级瓶颈，才扩展自研。定期回放同一套启动和恢复测试，候选失败时保持旧实例可用。

**最终交付判据**为一条可从官方介质完成安装、重启、管理、升级和回退的路径。任一候选只能通过固定指令或显示首帧时仍按实验状态管理。
