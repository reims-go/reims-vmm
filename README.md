# Reims VMM

Windows x64 自主 Rust 虚拟机监控器（直接基于 Windows Hypervisor Platform 与 `WinHvEmulation`，不依赖 QEMU / `qemu-img`）。

## 当前里程碑进展

- **M1（已完成）**：`reims-vmm probe` — Windows x64 WHP 最小探针，验证分区创建、vCPU 执行、I/O 退出、xAPIC、看门狗取消与资源回收。
- **M2（已完成）**：`reims-vmm boot` — 直接引导未修改的官方 Debian `amd64` netboot Linux 内核（`bzImage` + `initrd.gz`），支持 64 位直接启动（`startup_64`）、KASLR、最小 ACPI（RSDP/XSDT/FADT/DSDT `\_S5_`/MADT）、IOAPIC、8254 PIT、ACPI PM Timer、CMOS/RTC 与可交互 COM1 16550A 串口控制台（含 IRQ 4 双向中断与 ACPI S5 正常关机）。
- **尚未实现（后续 M3+）**：SMP 多核、VirtIO 块设备与网卡、持久化磁盘安装、UEFI 固件与桌面图形。

## 构建与验证

在 Windows x64（已启用 Windows Hypervisor Platform）上使用 stable Rust 与 MSYS2 CLANG64（`clang64/bin` 在 `PATH` 中）执行：

```powershell
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked --release
```

### 运行 M1 探针（无需镜像）

```powershell
.\target\release\reims-vmm.exe probe
```

### 运行 M2：引导官方 Debian Netboot 内核

仅从 Debian 官方源下载原件并核对 `SHA256SUMS`，保存在仓库外的数据目录（例如 `D:\Data\reims-go\images\debian-netboot-amd64`）：

- `https://deb.debian.org/debian/dists/stable/main/installer-amd64/current/images/SHA256SUMS`
- `netboot/debian-installer/amd64/linux`
- `netboot/debian-installer/amd64/initrd.gz`

**交互式串口启动（按 `Ctrl+]` 退出）：**

```powershell
.\target\release\reims-vmm.exe boot `
  --kernel "D:\Data\reims-go\images\debian-netboot-amd64\linux" `
  --initrd "D:\Data\reims-go\images\debian-netboot-amd64\initrd.gz" `
  --cmdline "console=ttyS0,115200n8 DEBIAN_FRONTEND=text" `
  --memory-mib 1024
```

**自动化回归验证（交互选择语言 → 切入安装器 shell → 检查中断与时钟源 → `poweroff` 正常关机）：**

```powershell
.\target\release\reims-vmm.exe boot `
  --kernel "D:\Data\reims-go\images\debian-netboot-amd64\linux" `
  --initrd "D:\Data\reims-go\images\debian-netboot-amd64\initrd.gz" `
  --cmdline "console=ttyS0,115200n8 DEBIAN_FRONTEND=text" `
  --memory-mib 1024 `
  --timeout-secs 20 `
  --send-delay-ms 300 `
  --send-after "for help=2\r" `
  --send-after "location=\x012" `
  --send-after "built-in shell=uname -a; grep -E 'LOC:|ttyS0|IO-APIC' /proc/interrupts; poweroff\r" `
  --non-interactive
```

## 上游源码核对脚本与选型报告

- 技术选型与决策记录见 [docs/decision.md](docs/decision.md)。
- 上游 WHP 导出核对脚本见 [scripts/Compare-WhpExports.ps1](scripts/Compare-WhpExports.ps1)。

## 开发边界

所有发布级后端均作为独立进程接入，实验代码不进入已有 macOS 启动链。候选运行时必须在无 QEMU 与 `qemu-img` 条件下完成验证。所有操作系统文件只从发行方官方渠道获取并保存在用户数据目录，禁止将镜像、磁盘、快照或第三方二进制提交进仓库。
