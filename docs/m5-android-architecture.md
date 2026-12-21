# M5 架构预研：Android 客体虚拟硬件矩阵、官方镜像边界与图形栈路线

> 状态：技术预研定稿（不启动重算力构建，待 M4 `virtio-pci` + `virtio-gpu` 就绪后分期实施） · 2026-12-21

## 1. 核心判断与分层策略

将 Android 客体盲目做成「直接启动任意手机原厂 ROM」是不可持续的——原厂手机 ROM（ColorOS / HyperOS / OneUI）绑定了 **ARM64 指令集、专有 SoC HAL、闭源 vendor 分区与特定内核 ABI**。

为保证每一阶段都能产出**合规、可验证、可流畅运行**的能力，M5 严格按「**同架构硬件加速优先，跨架构与厂商适配独立分层**」推进：

| 层级 | 目标客体 | 宿主/客体架构 | 底层加速 | 官方原件合规路径 | 预计前置依赖 |
| --- | --- | --- | --- | --- | --- |
| **L1（M5 首发）** | **Bliss OS / Android-x86 官方 PC Android** | Windows x64 → x86_64 | WHP 硬件虚拟化（近原生 CPU 性能） | Bliss OS 官方发布 ISO/内核 + SHA 校验 | M4 (`virtio-pci` + `virtio-gpu` 2D + `virtio-input`) |
| **L2（M5 进阶）** | **AOSP Cuttlefish / 通用 x86_64 Android (GSI)** | Windows x64 → x86_64 | WHP + `rutabaga_gfx` / `gfxstream` 3D | 用户本机直连 Google/AOSP 官方构建 + 开源虚拟 Vendor 基座 | M5 L1 + `bootconfig` + `virtio-vsock` + 3D 图形管线 |
| **L3（M6 独立专项）** | **ARM64 Android GSI 与原厂厂商系统（ColorOS / HyperOS 等）** | Windows x64 → ARM64（或 Windows ARM64 原生 WHP） | x64 需动态二进制转译；WoA 可走 WHP 原生 | 用户从厂商官方渠道获取原厂包 + 社区开源适配配方（**不托管/不搬运 ROM**） | 独立 ARM64 执行器或 WoA 宿主支持 |

---

## 2. `reims-vmm` Android 虚拟硬件矩阵（对比 M3 / M4 增量）

下表列出运行现代 Android x86_64 客体相对 M3/M4 的精确增量：

| 子系统 | M3 现状 | M4 交付 | M5 Android 增量需求 | 关键实现要点 |
| --- | --- | --- | --- | --- |
| **CPU / SMP / ACPI** | ✅ WHP 1–8 vCPU + ACPI | ✅ 补 `MCFG` + `_PRT` | 复用 | Android 至少建议 2–4 vCPU、2–4 GiB RAM |
| **引导协议** | ✅ Linux `bzImage` + `initrd` | ✅ OVMF UEFI | **新增 `bootconfig` 尾部附加** | 现代 Android 12+（Cuttlefish/GKI）在 `initrd` 末尾附加 `bootconfig` 文本与 12 字节 trailer（size + checksum + `#BOOTCONFIG\n`），同时 cmdline 传 `bootconfig` |
| **块存储 (`virtio-blk`)** | ✅ 多盘 RW/RO + FLUSH | ✅ 切至 `virtio-pci` | **多分区组合挂载** | 支持 `vda`（system/super/OS 盘）、`vdb`（`userdata` 稀疏盘）、可选 `vendor`/`misc`/`vbmeta`；Bliss OS 直接支持 `DATA=/dev/vdb` |
| **网络 (`virtio-net`)** | ✅ `smoltcp` NAT + `127.0.0.1:0` 转发 | ✅ 切至 `virtio-pci` | **ADB TCP 端口自动转发** | 默认增加 `--port-forward 127.0.0.1:0:5555`，经 Control Plane `ready` 上报给 `reims-go`，形成 `VMEndpoint{Kind: "adb", Serial: "127.0.0.1:<port>"}` |
| **图形 (`virtio-gpu`)** | ❌ | ✅ 2D Scanout + 截屏 | **分级升级至 3D 加速** | **阶段 A**：Bliss OS 软件渲染 / 2D DRM KMS（`HWC=drm_minigbm`）先跑通桌面与安装；<br>**阶段 B**：集成独立开源 crate `rutabaga_gfx` + `gfxstream`（Apache-2.0 / BSD-3-Clause，无需引入整个 crosvm），通过宿主 Vulkan 提供客体 GLES 3.x / Vulkan 加速 |
| **输入 (`virtio-input`)** | ❌ | ✅ 键盘 + 绝对指针 (`virtio-tablet`) | **多点触控 (`virtio-multitouch`) 可选** | `virtio-tablet` 绝对坐标在 Android 中即开即用且无光标偏移；后续可按需补 `ABS_MT_*` 触控事件 |
| **串口 / 调试** | ✅ COM1 16550A | ✅ 保留 | **`virtio-console`（可选）+ ADB** | COM1 承接内核/earlycon 日志；Cuttlefish 进一步需要多端口 `virtio-console` 与 `virtio-vsock`（`DeviceID=19`） |
| **音频 (`virtio-snd`)** | ❌ | 延后 | **可选（Windows WASAPI 后端）** | 放在 M5 亮屏与 ADB 稳定之后，避免阻塞首屏验收 |

---

## 3. L1 首期落地样本：Bliss OS x86_64 最小启动规格

Bliss OS 官方 x86_64 构建在开源社区已有成熟 VirtIO 驱动支持，是最适合在 M4 完成后**第一时间验证零 QEMU 启动 Android 桌面**的目标：

- **引导方式**（二选一，均无 QEMU 依赖）：
  1. **OVMF UEFI 直接启动官方 Bliss OS ISO**（零解包，最贴近普通用户习惯）。
  2. **直接内核引导**：从官方 ISO 提取 `kernel` + `initrd.img`，cmdline 传入：
     ```text
     console=ttyS0,115200n8 root=/dev/ram0 androidboot.hardware=android_x86_64 HWC=drm_minigbm GRALLOC=minigbm_arcvm DATA=/dev/vdb
     ```
- **持久化存储**：`reims-vmm` 挂载只读系统盘 + 可写 NTFS 稀疏 RAW 数据盘（`DATA=/dev/vdb`），数据跨冷重启保留。
- **ADB 连接闭环**：Android 启动后开启 `adbd`（TCP 5555），通过 `reims-vmm` 既有 `127.0.0.1:<ephemeral> -> 5555` 转发，直接在 `reims-go` 中点「ADB Shell」或供 `reims-agent` MCP 自动化操控。

---

## 4. `reims-go` 侧 Android 驱动与合规边界

沿用 `D3`、`D6`、`D7` 的隔离架构：

1. **驱动形态**：独立 L3 Sidecar 插件 `reims.driver.android-vmm`（`runtimeKind: "reims-vmm"`，`vmRoots: ["vms/android-vmm"]`），声明能力 `["hosted", "console", "adb", "window", "create_plan"]`，**绝不写入宿主硬编码白名单**。
2. **端点复用**：`reims-go` 前端 [endpoints.tsx](file:///D:/Reims/reims-go/frontend/src/components/vmPage/endpoints.tsx) 与后端 [endpoints.go](file:///D:/Reims/reims-go/internal/driver/endpoints.go) **已原生支持 `EndpointADB`**（含「打开 ADB Shell」与「复制 ADB 命令」动作），无需改造宿主端点框架。
3. **版权与官方源边界**：
   - `internal/distro` 仅记录官方发布渠道元数据与校验规则（例如 Bliss OS 官方发布页、AOSP/Google 官方 GSI 发布说明）；
   - 对于 Google 带 GMS 的 GSI（`developer.android.com/topic/generic-system-image/releases`）等带有特定测试许可条款的构建，客户端必须在引导页展示原厂条款链接并由用户主动确认下载，**绝不缓存搬运、不二次打包、不附带闭源固件或厂商提取包**。
   - 社区贡献的厂商系统适配（如未来的 L3 配方）仅允许包含**配置 JSON、HAL 映射参数与兼容性实测报告**。

---

## 5. M5 分级验收标准（严格区分「亮屏」与「3D 加速」）

1. **M5-G1（内核与 ADB 闭环）**：`reims-vmm` 引导官方 x86_64 Android 内核至 `sys.boot_completed=1`，`adb connect 127.0.0.1:<port>` 与 `adb shell getprop ro.build.version.release` 通过。
2. **M5-G2（2D 桌面与输入）**：Launcher 正常渲染并响应 `virtio-tablet` 点击/滑动与 `virtio-keyboard` 输入，安装并运行至少一个标准 APK，冷重启后应用与数据保留。
3. **M5-G3（3D 硬件加速，独立验收）**：接入 `rutabaga_gfx` + `gfxstream` 后，验证 `dumpsys SurfaceFlinger` / OpenGL ES 3.x 与 Vulkan 渲染器确实走宿主 GPU（非 SwiftShader/llvmpipe 软件回退），再对外声明 3D 加速能力。
4. **M5-G4（ARM64 / 厂商 ROM 独立门禁）**：在 Windows ARM64 原生 WHP 或独立 ARM64 转译引擎完成基准测试前，对外明确标注「x64 宿主首期仅支持 x86_64 Android 客体」，不夸大手机原厂 ARM64 ROM 兼容性。
