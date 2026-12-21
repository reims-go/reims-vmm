# M4 架构规格：UEFI 固件引导、PCIe ECAM / `virtio-pci` 与 2D 桌面显示

> 状态：设计定稿（待低负载/空闲窗口实施） · 适用仓库：`D:\Reims\reims-vmm`（v0.3.0+） · 2026-12-21

## 1. 目标与边界

M4 解决 M3 直接内核引导的两大局限：
1. **任意官方 Linux ISO 引导与标准安装**：无需发行方提供独立解包的 `vmlinuz` + `initrd`，用户放入一张未登记过的官方 x86_64 Linux ISO 即可经 UEFI 固件启动、安装到持久化磁盘并正常重启。
2. **现代桌面图形与输入**：提供 `virtio-gpu`（2D 扫描输出 / Framebuffer）与 `virtio-input`（绝对定位指针 `virtio-tablet` + `virtio-keyboard`），同时为 M5（Android x86_64）与后续 Windows 客体打下统一总线基础。

**硬约束**：
- **零 QEMU / `qemu-img` 依赖**：不引入 QEMU 二进制或 GPL 固件代码。
- **放弃 `mu_msvm`**：经前期对抗审计确认，OpenVMM 使用的 `mu_msvm` 为 Hyper-V Gen2 专用固件，依赖 VMBus / OpenVMM 固件配置接口，不原生适配 VirtIO。M4 统一采用 **TianoCore EDK II OVMF**（来自 Debian 官方 `ovmf` 包，`BSD-2-Clause-Patent` 许可）。
- **不自托管固件与镜像**：客户端/用户按官方校验清单直连获取，仅存放在用户数据目录。

---

## 2. 固定物理地址空间（沿用并扩展 M3 布局）

以下物理地址映射从 M3 起保持稳定，避免 M4/M5 破坏内存布局或 ACPI 保留区：

| 物理地址范围 (GPA) | 大小 | 用途 | E820 类型 |
| --- | --- | --- | --- |
| `0x0000_0000 .. 0x0009_FBFF` | ~639 KiB | 常规低端 RAM | `USABLE` |
| `0x0009_FC00 .. 0x0009_FFFF` | 1 KiB | EBDA | `RESERVED` |
| `0x000E_0000 .. 0x000F_FFFF` | 128 KiB | ACPI 表（RSDP/XSDT/FADT/DSDT/MADT/MCFG） | `RESERVED` |
| `0x0010_0000 .. min(RAM, 0xBFFF_FFFF)` | ≤ 3 GiB - 1 MiB | 主低端 RAM | `USABLE` |
| `0xC000_0000 .. 0xCFFF_FFFF` | 256 MiB | **32 位 PCI MMIO BAR 分配窗**（`virtio-pci` 通知/配置/显存 BAR） | 空洞（不映射 RAM） |
| `0xD000_0000 .. 0xD001_FFFF` | 128 KiB | M3 `virtio-mmio` 槽位（32 × 4 KiB，直接引导模式保留） | 空洞 |
| `0xE000_0000 .. 0xEFFF_FFFF` | 256 MiB | **PCIe ECAM**（256 Bus × 32 Dev × 8 Fn × 4 KiB，ACPI `MCFG` 声明） | **`RESERVED`**（必须写入 E820，否则 Linux 拒绝 MCFG） |
| `0xFEC0_0000 .. 0xFEC0_0FFF` | 4 KiB | IOAPIC（ID = 8，24 引脚，支持边沿 + 电平 + Remote IRR） | 空洞 |
| `0xFEE0_0000 .. 0xFEE0_0FFF` | 4 KiB | Local APIC（WHP xAPIC 原生模拟） | 空洞 |
| `0xFFC0_0000 .. 0xFFFF_FFFF` | 4 MiB | **OVMF 4M 固件闪存映射**（顶部 `OVMF_CODE_4M.fd` 只读 + 下方 `OVMF_VARS_4M.fd` 可写 NVRAM） | `RESERVED` |
| `0x1_0000_0000 ..` | 高端 RAM | 超出 3 GiB 部分的客体 RAM（`GuestRam` 已支持 `gpa - 0x4000_0000` 平移） | `USABLE` |

---

## 3. 核心模块拆解（分 4 个独立子里程碑）

### M4.1：PCIe ECAM 总线 + `virtio-pci` 现代传输层

- **设计原则**：完全复用 M3 已抽离的 `VirtioDevice` trait（`blk` / `net` / `rng` 零重写！），仅新增 PCI 传输封装 `src/devices/pci/` 与 `src/devices/virtio/pci.rs`。
- **关键组件**：
  1. **PCIe Host Bridge（00:00.0）**：标准 Q35 兼容 ID（Vendor `0x8086` / Device `0x29C0`），实现 0xCF8/0xCFC 传统配置端口与 `0xE000_0000` ECAM MMIO 双入口统一路由。
  2. **VirtIO 1.0+ Modern PCI Capability 链表**：
     - `VIRTIO_PCI_CAP_COMMON_CFG`（type 1）
     - `VIRTIO_PCI_CAP_NOTIFY_CFG`（type 2）
     - `VIRTIO_PCI_CAP_ISR_CFG`（type 3）
     - `VIRTIO_PCI_CAP_DEVICE_CFG`（type 4）
     - 全部映射到单个 64 位/32 位 MMIO BAR（位于 `0xC000_0000..0xCFFF_FFFF` 静态分配器）。
  3. **中断路由**：
     - 阶段 1：支持标准 PCI INTx（INTA#–INTD# 经 ACPI DSDT `_PRT` 路由到 IOAPIC GSI 10/11/12/13，利用 M3 已补齐的 IOAPIC `set_level` + Remote IRR + EOI 重投递机制）。
     - 阶段 2：补齐 **MSI-X**（写入目标地址 `0xFEE0_0000 | (apic_id << 12)` + 数据 `vector` 直接映射到 `WHvRequestInterrupt`，彻底消除共享中断竞争并降低退出开销）。
  4. **ACPI `MCFG` 与 DSDT `PCI0`**：在 `src/acpi.rs` 中新增 `MCFG` 表（Base `0xE000_0000`，Bus `0..=0` 或 `0..=255`），DSDT `\_SB.PCI0` 声明 `_HID "PNP0A08"`、`_CID "PNP0A03"`、`_CRS`（32 位 PCI BAR 窗与 ECAM `PNP0C02` 保留项）及 `_PRT`。

### M4.2：OVMF 固件引导 + 最小 `fw_cfg` + ISO 挂载

- **固件来源与合规**：
  - 采用 Debian 官方 `ovmf` 包中的 `OVMF_CODE_4M.fd`（共享只读）与 `OVMF_VARS_4M.fd`（每台 VM 独立拷贝至 `<vmDir>/ovmf_vars.fd`），许可证为 `BSD-2-Clause-Patent`。
  - CLI 参数：`--firmware-code <path> [--firmware-vars <path>]`。
- **vCPU 复位态（UEFI 启动入口）**：
  - 与 Linux 直接启动的 `startup_64` 不同，UEFI 模式保持 x86 16 位复位向量启动：`CS.Selector = 0xF000`、`CS.Base = 0xFFFF_0000`、`RIP = 0xFFF0`（映射到闪存顶部 `0xFFFF_FFF0`），由 OVMF SEC/PEI 自行切入保护模式和长模式。
- **最小 `fw_cfg`（I/O 端口 `0x510` 选择器、`0x511` 数据、`0x514..0x51B` DMA）**：
  - OVMF 标准发行版启动仅需以下少量 `fw_cfg` 条目即可无补丁直接运行：
    - `FW_CFG_SIGNATURE` (`"QEMU"`) / `FW_CFG_ID` (`0x3` 含 DMA)
    - `FW_CFG_NB_CPUS` / `FW_CFG_MAX_CPUS`
    - `etc/e820`（与前文地址表一致的完整 E820 列表）
    - `etc/acpi/tables` + `etc/acpi/rsdp` + `etc/table-loader`（或直接让 OVMF 读取我们预置于 `0xE0000` 的 ACPI 表；使用标准 `etc/table-loader` 可完全复用现有 `acpi.rs` 生成器！）
    - `bootorder`（OpenFirmware 设备路径，如 `/pci@i0cf8/scsi@.../disk@0,0` 或 VirtIO 块设备顺序，支持 ISO 优先安装后切回硬盘）。
- **只读 ISO 介质挂载**：
  - 复用 `virtio-blk`（`--disk <distro.iso>,ro`）或最小 `virtio-scsi` CD-ROM：现代 Debian/Ubuntu/Fedora UEFI ISO 为混合镜像（含 EFI System Partition），OVMF `VirtioBlkDxe` 可直接识别只读 `virtio-blk` 分区上的 `\EFI\BOOT\BOOTX64.EFI` 并启动 GRUB！

### M4.3：2D 显示（`virtio-gpu`）与键鼠输入（`virtio-input`）

- **`virtio-gpu`（DeviceID = 16，2D 模式优先，无 VirGL 3D 耦合）**：
  - 实现 2 个队列：`controlq (0)` 与 `cursorq (1)`。
  - 支持标准 2D 命令集：`GET_DISPLAY_INFO`、`RESOURCE_CREATE_2D`、`RESOURCE_UNREF`、`SET_SCANOUT`、`RESOURCE_FLUSH`、`TRANSFER_TO_HOST_2D`、`RESOURCE_ATTACH_BACKING`、`RESOURCE_DETACH_BACKING`、`UPDATE_CURSOR`、`MOVE_CURSOR`。
  - 宿主帧缓冲输出解耦为 `DisplaySink` trait：
    - **Headless / 自动化模式**：保存最新 BGRA 帧缓冲到共享内存，通过 Control Plane 新增 `display.screenshot`（PNG）与 `display.info` 供 `reims-agent` 与自动化测试使用。
    - **桌面窗口模式**：基于原生 Win32 窗口（`CreateWindowExW` + `StretchDIBits` / D3D11 2D 纹理提交，不引入重型 GUI 框架），支持动态分辨率切换（通过 `VIRTIO_GPU_EVENT_DISPLAY` 配置中断通知客体）。
- **`virtio-input`（DeviceID = 18）**：
  - 暴露两台独立 PCI 设备：`virtio-keyboard`（Linux `evdev` `EV_KEY` 键码映射）与 `virtio-tablet`（绝对坐标 `EV_ABS` `ABS_X`/`ABS_Y` `0..=32767` + `EV_KEY` 按键 + 滚轮 `EV_REL`），避免相对鼠标指针漂移。
  - 同时为 Control Plane 增加 `input.key` / `input.pointer`，直接对接 `reims-go` `ConsoleDriver` 协议。

### M4.4：宿主文件共享（`virtio-fs` 预留）与性能基线

- 在 M4.1–M4.3 全部验收后，再单独推进 `virtio-fs`（FUSE-over-VirtIO，只开放显式授权目录、做路径穿越防护）与性能对照基线。

---

## 4. M4 验收关卡（Definition of Done）

| 关卡 | 验收标准（Windows 10 x64 19045 与 Windows 11 x64） |
| --- | --- |
| **G1 · `virtio-pci` 回归** | Debian 13 直接引导模式下改走 `virtio-pci`（关闭 `virtio-mmio`），`lspci` 识别 blk/net/rng，磁盘持久化与 NAT/端口转发全部通过 |
| **G2 · OVMF UEFI + 官方 ISO** | 使用 Debian 官方 `ovmf` 包 + 一张未登记过的官方 Linux x64 ISO，成功进入 GRUB 并启动 Live/安装器，串口与帧缓冲均可见 |
| **G3 · 全流程持久化安装** | 从官方 ISO 安装系统至稀疏 RAW 虚拟盘 → 弹出 ISO → 冷重启经 OVMF 从硬盘启动进入已安装系统，NVRAM 引导项保留 |
| **G4 · 2D 桌面与输入** | 启动带轻量桌面（XFCE/GNOME）的官方 Linux，窗口正常显示、键鼠无偏移、调整窗口触发客体分辨率自适应、`display.screenshot` 可正常抓图 |
| **G5 · 性能基线** | 固定 CPU/RAM/电源策略，对比 `reims-vmm` 与独立基线 QEMU/WHPX：`fio` 4K 随机读写、1 GiB `scp` 吞吐、空闲宿主机 CPU 占用、12 小时稳态 RSS |
