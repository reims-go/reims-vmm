# Reims VMM

Windows x64 自主 Rust 虚拟机监控器（直接基于 Windows Hypervisor Platform 与 `WinHvEmulation`，不依赖 QEMU / `qemu-img`）。

## 当前里程碑进展

- **M1（已完成）**：`reims-vmm probe` — Windows x64 WHP 最小探针，验证分区创建、vCPU 执行、I/O 退出、xAPIC、看门狗取消与资源回收。
- **M2（已完成）**：`reims-vmm boot` — 直接引导未修改的官方 Debian `amd64` Linux 内核（`bzImage` + `initrd.gz`），支持 64 位直接启动（`startup_64`）、KASLR、最小 ACPI（RSDP/XSDT/FADT/DSDT `\_S5_`/MADT）、IOAPIC、8254 PIT、ACPI PM Timer、CMOS/RTC 与可交互 COM1 16550A 串口控制台（含 IRQ 4 双向中断与 ACPI S5 正常关机）。
- **M3 Part 1（已完成）**：
  - **SMP 多核（`--cpus 1..=8`）**：基于 WHP 原生 xAPIC INIT-SIPI-SIPI（AP 初始 `StartupSuspend`）与每 vCPU 独立 `WinHvEmulation` 实例、每 vCPU CPUID Leaf `0x01` 与 ACPI MADT 拓扑，支持 2/4 核平滑启动与全核优雅退出。
  - **VirtIO-MMIO v2 + ACPI DSDT `LNRO0005` 自动发现**：在 `0xD000_0000`（每槽 4 KiB，安全 GSI 池 `[5, 6, 7, 10..=15]`）挂载 VirtIO 1.1+ MMIO v2 设备并写入 DSDT `LNRO0005`，未修改的 Debian 13 内核通过 ACPI + udev 自动探测。
  - **`virtio-blk`（`--disk <path>[,ro]`，可重复）**：支持多块 RAW 磁盘（`/dev/vda`、`/dev/vdb`…）、读写持久化、`VIRTIO_BLK_F_RO` 只读保护、`VIRTIO_BLK_T_FLUSH`（`FlushFileBuffers`）、`VIRTIO_BLK_T_GET_ID` 与 Windows RW 独占打开。
  - **`virtio-rng`（默认启用，`--no-rng` 关闭）**：通过 Windows CNG `BCryptGenRandom` 向客户机提供硬件随机数（`/dev/hwrng`）。
  - **IOAPIC Level IRQ 与 ACPI 电源键基础**：支持 Remote IRR 追踪、EOI 重投递与固定硬件 Power Button SCI（GSI 9）。
- **尚未实现（后续 M3 Part 2 / M4+）**：VirtIO 网卡、控制面管理 API、磁盘快照、UEFI 固件与桌面图形。

## 构建与验证

在 Windows x64（已启用 Windows Hypervisor Platform）上使用 stable Rust 与 MSYS2 CLANG64（`clang64/bin` 在 `PATH` 中）执行：

```powershell
cargo fmt --check
cargo clippy --locked --offline --all-targets -- -D warnings
cargo test --locked --offline
cargo build --locked --offline --release
```

### 运行 M1 探针（无需镜像）

```powershell
.\target\release\reims-vmm.exe probe
```

### 运行 M2/M3：引导官方 Debian Linux 内核（支持多核与 VirtIO 磁盘）

仅从 Debian 官方源下载原件并核对 `SHA256SUMS`，保存在仓库外的数据目录（例如 `D:\Data\reims-go\images\debian-netboot-amd64`）：

- `https://deb.debian.org/debian/dists/stable/main/installer-amd64/current/images/SHA256SUMS`
- `netboot/debian-installer/amd64/linux`
- `netboot/debian-installer/amd64/initrd.gz`（或含 `virtio_blk.ko.xz` 的官方 `hd-media/initrd.gz`）

**交互式 SMP + 多盘启动（按 `Ctrl+]` 退出）：**

```powershell
.\target\release\reims-vmm.exe boot `
  --kernel "D:\Data\reims-go\images\debian-netboot-amd64\linux" `
  --initrd "D:\Data\reims-go\images\debian-netboot-amd64\hd-media-initrd.gz" `
  --cmdline "console=ttyS0,115200n8 DEBIAN_FRONTEND=text" `
  --cpus 2 `
  --memory-mib 1024 `
  --disk "D:\Build\Temp\disk0.raw" `
  --disk "D:\Build\Temp\seed.raw,ro"
```

可选参数：
- `--cpus <N>`：设置虚拟 CPU 核数（`1..=8`，默认 `1`）。
- `--disk <path>[,ro]`：附加 RAW 磁盘（可重复挂载为 `/dev/vda`、`/dev/vdb`…；文件大小须为 512 字节的非零整数倍）。
- `--no-rng`：禁用默认附加的 `virtio-rng` 熵源设备。

**自动化回归验证（2 核 SMP + 读写盘持久化 + 只读盘校验 + `virtio-rng` + `poweroff` 关机）：**

```powershell
.\target\release\reims-vmm.exe boot `
  --kernel "D:\Data\reims-go\images\debian-netboot-amd64\linux" `
  --initrd "D:\Data\reims-go\images\debian-netboot-amd64\hd-media-initrd.gz" `
  --cmdline "console=ttyS0,115200n8 DEBIAN_FRONTEND=text" `
  --cpus 2 `
  --memory-mib 1024 `
  --disk "D:\Build\Temp\disk0.raw" `
  --disk "D:\Build\Temp\seed.raw,ro" `
  --timeout-secs 25 `
  --send-delay-ms 300 `
  --send-after 'for help=2\r' `
  --send-after 'location=\x012' `
  --send-after 'built-in shell=grep -c ^processor /proc/cpuinfo; ls -la /dev/vd* /dev/hwrng; poweroff\r' `
  --non-interactive
```

## 上游源码核对脚本与选型报告

- 技术选型与决策记录见 [docs/decision.md](docs/decision.md)。
- 上游 WHP 导出核对脚本见 [scripts/Compare-WhpExports.ps1](scripts/Compare-WhpExports.ps1)。

## 开发边界

所有发布级后端均作为独立进程接入，实验代码不进入已有 macOS 启动链。候选运行时必须在无 QEMU 与 `qemu-img` 条件下完成验证。所有操作系统文件只从发行方官方渠道获取并保存在用户数据目录，禁止将镜像、磁盘、快照或第三方二进制提交进仓库。
