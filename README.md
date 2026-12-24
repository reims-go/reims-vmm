# Reims VMM

Windows x64 自主 Rust 虚拟机监控器（直接基于 Windows Hypervisor Platform 与 `WinHvEmulation`，不依赖 QEMU / `qemu-img`）。

## 当前里程碑进展

- **M1（已完成）**：`reims-vmm probe` — Windows x64 WHP 最小探针，验证分区创建、vCPU 执行、I/O 退出、xAPIC、看门狗取消与资源回收。
- **M2（已完成）**：`reims-vmm boot` — 直接引导未修改的官方 Debian `amd64` Linux 内核（`bzImage` + `initrd.gz`），支持 64 位直接启动（`startup_64`）、KASLR、最小 ACPI（RSDP/XSDT/FADT/DSDT `\_S5_`/MADT）、IOAPIC、8254 PIT、ACPI PM Timer、CMOS/RTC 与可交互 COM1 16550A 串口控制台（含 IRQ 4 双向中断与 ACPI S5 正常关机）。
- **M3 Part 1（已完成）**：
  - **SMP 多核（`--cpus 1..=8`）**：基于 WHP 原生 xAPIC INIT-SIPI-SIPI（AP 初始 `StartupSuspend`）与每 vCPU 独立 `WinHvEmulation` 实例、每 vCPU CPUID Leaf `0x01` 与 ACPI MADT 拓扑，支持多核平滑启动与全核优雅退出。
  - **VirtIO-MMIO v2 + ACPI DSDT `LNRO0005` 自动发现**：在 `0xD000_0000`（每槽 4 KiB，安全 GSI 池 `[5, 6, 7, 10..=15]`）挂载 VirtIO 1.1+ MMIO v2 设备并写入 DSDT `LNRO0005`，未修改的 Debian 13 内核通过 ACPI + udev 自动探测。
  - **`virtio-blk`（`--disk <path>[,ro]`，可重复）**：支持多块 RAW 磁盘（`/dev/vda`、`/dev/vdb`…）、读写持久化、`VIRTIO_BLK_F_RO` 只读保护、`VIRTIO_BLK_T_FLUSH`（`FlushFileBuffers`）、`VIRTIO_BLK_T_GET_ID` 与 Windows RW 独占打开。
  - **`virtio-rng`（默认启用，`--no-rng` 关闭）**：通过 Windows CNG `BCryptGenRandom` 向客户机提供硬件随机数（`/dev/hwrng`）。
  - **IOAPIC Level IRQ 与 ACPI 电源键基础**：支持 Remote IRR 追踪、EOI 重投递与固定硬件 Power Button SCI（GSI 9）。
- **M3 Part 2（已完成）**：
  - **控制面 RPC v1（`--control stdio` / `--control pipe:\\.\pipe\<name>`）**：基于 64 KiB 限长 JSON-lines 协议，支持 `ready` / `state=stopped` 事件与 `hello`、`status`、`shutdown`（`acpi` / `force`）、`serial.write`、`forward.list` 方法；`stdio` 模式自动隔离 COM1 串口与控制流，支持 `--serial-log <path>` 与 `--quiet-serial`；标准化退出码（`0` 正常、`1` 运行错误、`2` 参数错误、`3` WHP 不可用、`10` 客户机重启）。
  - **`virtio-net` 用户态网络（`--net`、`--mac`、`--port-forward`）**：基于纯 Rust `smoltcp`（0BSD）提供 `10.0.2.0/24` 子网（客户机 `10.0.2.15`、网关 `10.0.2.2`、DNS `10.0.2.3`），内置 ARP、DHCPv4、ICMP Echo、UDP DNS 中继与出站 UDP/TCP NAT，以及仅限 `127.0.0.1` 回环绑定的宿主机到客户机 TCP 端口转发（支持 `host_port=0` 动态分配）。
  - **纯 Rust NoCloud `CIDATA` 镜像生成器（`--cloud-init-user-data` / `--cloud-init-meta-data` / `--cloud-init-network-config`）**：零外部工具内存构造带 Rock Ridge 扩展的 ISO-9660 `CIDATA` 卷并挂载为只读 `virtio-blk`。
- **尚未实现（后续 M4+）**：磁盘快照、UEFI 固件与桌面图形。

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

### 运行 M2/M3：引导官方 Debian Linux 内核（SMP + VirtIO 磁盘/网络 + 控制面 + Cloud-Init）

仅从 Debian 官方源下载原件并核对 `SHA256SUMS`，保存在仓库外的数据目录（例如 `D:\Data\reims-go\images\debian-netboot-amd64`）：

- `https://deb.debian.org/debian/dists/stable/main/installer-amd64/current/images/SHA256SUMS`
- `netboot/debian-installer/amd64/linux`
- `netboot/debian-installer/amd64/initrd.gz`（含 `virtio_net.ko.xz`）
- `hd-media/initrd.gz`（含 `virtio_blk.ko.xz`）

**常用启动参数：**

- `--cpus <N>`：设置虚拟 CPU 核数（`1..=8`，默认 `1`）。
- `--memory-mib <MiB>`：设置客户机内存大小（默认 `1024`）。
- `--disk <path>[,ro]`：附加 RAW 磁盘（可重复挂载为 `/dev/vda`、`/dev/vdb`…；文件大小须为 512 字节的非零整数倍）。
- `--cloud-init-user-data <path>`、`--cloud-init-meta-data <path>`、`--cloud-init-network-config <path>`：在内存中生成 NoCloud ISO-9660 `CIDATA` 种子盘并作为只读 `virtio-blk` 附加。
- `--net`：启用 `virtio-net` 用户态网络（`10.0.2.0/24`，DHCP 自动分配 `10.0.2.15`）。
- `--mac <xx:xx:xx:xx:xx:xx>`：自定义单播 MAC 地址（隐含 `--net`，默认 `52:54:00:12:34:56`）。
- `--port-forward <[127.0.0.1:]host_port:guest_port>`：仅绑定 `127.0.0.1` 的 TCP 端口转发（可重复，隐含 `--net`；`host_port=0` 时由操作系统自动分配端口并在 `ready` 事件中回报）。
- `--control <stdio|pipe:\\.\pipe\<name>>`：启用控制面 JSON-lines RPC v1（`stdio` 自动分离串口输出与控制面）。
- `--serial-log <path>`：将客户机 COM1 输出写入/追加到日志文件。
- `--quiet-serial`：禁止将 COM1 输出打印到宿主机 stdout。
- `--no-rng`：禁用默认附加的 `virtio-rng` 熵源设备。
- `--gpu-backend <auto|2d|virgl>`：选择 `virtio-gpu` 后端（隐含 `--gpu`，默认 `auto`）。`virgl` 在运行时动态加载 `libvirglrenderer-1.dll`（先查可执行文件所在目录，再查标准搜索路径；依赖 `libepoxy-0.dll`、`libwinpthread-1.dll`），由宿主 GPU 执行客户机 OpenGL；`auto` 在 DLL 或 WGL 不可用时回退到内置 `2d` 软件后端，`virgl` 则直接报错退出。

**示例：2 核 SMP + 用户态网络 + 动态端口转发 + 控制面 RPC v1（`stdio`）：**

```powershell
.\target\release\reims-vmm.exe boot `
  --kernel "D:\Data\reims-go\images\debian-netboot-amd64\linux" `
  --initrd "D:\Data\reims-go\images\debian-netboot-amd64\initrd.gz" `
  --cmdline "console=ttyS0,115200n8 DEBIAN_FRONTEND=text" `
  --cpus 2 `
  --memory-mib 1024 `
  --net `
  --port-forward 127.0.0.1:0:8080 `
  --control stdio `
  --serial-log "D:\Build\Temp\serial.log"
```

**示例：附加 NoCloud `CIDATA` 种子盘（内存 ISO-9660）：**

```powershell
.\target\release\reims-vmm.exe boot `
  --kernel "D:\Data\reims-go\images\debian-netboot-amd64\linux" `
  --initrd "D:\Data\reims-go\images\debian-netboot-amd64\hd-media-initrd.gz" `
  --cmdline "console=ttyS0,115200n8 DEBIAN_FRONTEND=text" `
  --cpus 2 `
  --cloud-init-user-data "D:\Build\Temp\user-data" `
  --cloud-init-meta-data "D:\Build\Temp\meta-data"
```

### 退出码约定

- `0`：正常停止（`poweroff` / `--expect` 命中 / `Ctrl+]` / `shutdown force`）
- `1`：VMM 运行时错误
- `2`：CLI 参数或配置错误
- `3`：Windows Hypervisor Platform（WHP）不可用
- `10`：客户机请求重启（`reboot`）

## 上游源码核对脚本与架构文档

- 技术选型与决策记录见 [docs/decision.md](docs/decision.md)。
- M4 UEFI / PCIe ECAM / `virtio-pci` / 2D 桌面规格见 [docs/m4-uefi-desktop-spec.md](docs/m4-uefi-desktop-spec.md)。
- M5 Android 虚拟硬件、官方镜像与图形栈预研见 [docs/m5-android-architecture.md](docs/m5-android-architecture.md) 与 [docs/m5-android-exploration.md](docs/m5-android-exploration.md)。
- 上游 WHP 导出核对脚本见 [scripts/Compare-WhpExports.ps1](scripts/Compare-WhpExports.ps1)。

## 开发边界

所有发布级后端均作为独立进程接入，实验代码不进入已有 macOS 启动链。候选运行时必须在无 QEMU 与 `qemu-img` 条件下完成验证。所有操作系统文件只从发行方官方渠道获取并保存在用户数据目录，禁止将镜像、磁盘、快照或第三方二进制提交进仓库。
