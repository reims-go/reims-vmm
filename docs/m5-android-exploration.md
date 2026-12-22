# M5 Android 路线深度探索报告（零虚拟机实证调研）

> 2026-12-21 · 配套架构见 [m5-android-architecture.md](m5-android-architecture.md) · 本轮结论基于上游源码/规范核验，尚未启动 Android 实机测试（标注「待真机验证」）。

## 1. 核心结论：三条 Android 路线的现实边界

在 Windows x64 宿主上推进去 QEMU 的 Android 虚拟机，必须把**三条经常被混为一谈的技术路线**拆开决策：

| 路线 | 代表系统 | CPU 执行方式 | 图形栈要求 | 官方原件与合规状态 | 推荐定位 |
| --- | --- | --- | --- | --- | --- |
| **路线 1：PC Android x86_64** | Bliss OS / Android-x86 | WHP 原生 x86_64 硬件虚拟化（近原生速度）；ARM App 可靠客体内用户态转译（如 `libndk_translation` / `libhoudini`） | 首期 `virtio-gpu` 2D DRM KMS（`HWC=drm_minigbm`）；进阶 `virtio-gpu` 3D | Bliss OS 官方发布 ISO（GPL/Apache-2.0 开源发行版），无搬运风险 | **M5 首发验证目标**（M4 `virtio-pci` + `virtio-gpu` 2D 完成后即可实跑） |
| **路线 2：AOSP GKI / GSI + Cuttlefish 范式** | AOSP x86_64 GSI、Cuttlefish | WHP 原生 x86_64 硬件虚拟化 | 依赖 `virtio-gpu` + 3D（`rutabaga_gfx` + `gfxstream`）以及 `bootconfig`、`virtio-vsock`、多分区 `virtio-blk` | Google 官方 GSI / `platform-tools`（直连下载，GMS 构建须由用户确认 Google 测试许可条款） | **M5 进阶标准体系**（统一通用 Android 运行基座） |
| **路线 3：原厂手机 ARM64 ROM** | ColorOS / HyperOS / OneUI | **Windows x64**：须全系统 ARM64 动态二进制转译（性能瓶颈在转译器而非 VMM）；<br>**Windows ARM64 (WoA)**：可走原生 WHP（如 `RanchuWoA`） | 同上 + 厂商专有 HAL/Vendor 适配 | 用户自厂商官方渠道获取原厂包，Reims 只提供开源适配配方，**永不托管搬运 ROM** | **M6 独立长期专项**（不阻塞 M5 x86_64 主线） |

**重要产品洞察**：对普通 Windows x64 桌面用户而言，**路线 1（x86_64 Android + WHP 加速）在 CPU 流畅度上远胜在 x64 上硬跑全系统 ARM64 转译**；只有当目标明确是验证手机原厂 ARM64 系统本身（如 ColorOS）时，才需要路线 3。

---

## 2. 关键二进制格式与引导协议核验

为彻底贯彻「去 QEMU / 去 `qemu-img` / 去外部刷机黑盒工具」原则，本轮核验了 Android 启动链涉及的三大二进制格式，并同步在两仓沉淀了零依赖基础实现：

### 2.1 Linux / Android `bootconfig`（`include/linux/bootconfig.h`、`lib/bootconfig.c`）
- **作用**：Android 12+（GKI / Cuttlefish）通过追加在 `initrd` 末尾的 `bootconfig` 区块向内核与 `init` 传递 `androidboot.*` 参数，避免受限于传统 cmdline 长度。
- **二进制布局**：
  ```text
  [initrd 原始字节][bootconfig UTF-8 文本][0..3 字节 NUL 填充至总长 4 字节对齐][size: le32][checksum: le32]["#BOOTCONFIG\n" (12 字节)]
  ```
- **校验算法**：`xbc_calc_checksum` 为填充后 bootconfig 区块逐字节无符号 32 位累加和（`wrapping_add`）；`size` 为含填充字节的 bootconfig 长度；内核 cmdline 须附带 `bootconfig`。
- **已落地基础件**：`reims-vmm/src/android_bootconfig.rs`（支持 `--bootconfig <path>` 与 `--bootconfig-param <k=v>`，自动追加至 `initrd` 并注入 `bootconfig` 内核参数，带完整单测）。

### 2.2 Android Sparse Image（`system/core/libsparse/sparse_format.h`）
- **作用**：官方 Android 构建产出的 `system.img`、`userdata.img`、`super.img` 常为 Sparse 格式，不能直接作为原始块设备挂给 `virtio-blk`。
- **二进制结构**：
  - 文件头（≥28 字节）：`magic = 0xED26FF3A`（LE）、`major_version = 1`、`minor_version = 0`、`file_hdr_sz`、`chunk_hdr_sz`（≥12）、`blk_sz`（4 字节倍数，通常 4096）、`total_blks`、`total_chunks`、`image_checksum`。
  - Chunk 头（12 字节）：`0xCAC1`（RAW 原始块）、`0xCAC2`（FILL 4 字节重复填充，全零时可直接稀疏跳过）、`0xCAC3`（DONT_CARE 稀疏空洞跳过）、`0xCAC4`（CRC32 校验块）。
- **已落地基础件**：`reims-go/internal/distro/sparse.go`（纯 Go 零外部依赖转换器，直接复用 `qcow2` 同款 NTFS `FSCTL_SET_SPARSE` 稀疏文件写入与原子提交，彻底免除 `simg2img` / `qemu-img`）。

### 2.3 Android `boot.img` v0–v4（`system/tools/mkbootimg/include/bootimg/bootimg.h`）
- **版本差异核验**：
  - 魔数固定为 `"ANDROID!"`（偏移 `0..8`），`header_version` 在 **v0/v1/v2/v3/v4 全部版本中统一位于偏移 `40..44`**（LE u32）。
  - **v0–v2**：可变 `page_size`（偏移 `36..40`），`kernel_size`（`8..12`）、`ramdisk_size`（`16..20`）、`cmdline[512]`（`64..576`）+ `extra_cmdline[1024]`（`608..1632`）。
  - **v3–v4（现代 GKI）**：`page_size` 固定 **4096 字节**，`kernel_size`（`8..12`）、`ramdisk_size`（`12..16`）、`os_version`（`16..20`）、`header_size`（`20..24`）、`cmdline[1536]`（`44..1580`），v4 额外在 `1580..1584` 携带 `signature_size`；`vendor_boot.img` 另存板级 ramdisk 与 vendor bootconfig。
- **已落地基础件**：`reims-go/internal/distro/bootimg.go`（纯 Go 只读头解析与内核/ramdisk 提取器，免除外部 `unpack_bootimg` / Python 依赖）。

---

## 3. 图形栈（`rutabaga_gfx` + `gfxstream`）Windows 评估

- **上游解耦利好**：`rutabaga_gfx` 已从 `crosvm` 拆分为独立开源 Rust crate（核心采用 **MIT / BSD-3-Clause** 许可），无需为了 3D 图形把整个 `crosvm` 引入 `reims-vmm`。
- **分级实施策略**（遵循前期对抗审计，不把「能亮屏」等同于「3D 加速」）：
  1. **M5 阶段 A（纯 2D + 软件合成验证）**：直接复用 M4 `virtio-gpu` 2D + `virtio-tablet` + `virtio-keyboard` 启动 Bliss OS x86_64（`HWC=drm_minigbm`），先验证桌面渲染、触控/点击、APK 安装与 `127.0.0.1:<port> -> 5555` ADB 闭环。
  2. **M5 阶段 B（3D 硬件加速）**：作为独立 Cargo feature（`--features gfxstream`）评估接入 `rutabaga_gfx` + `gfxstream-host`（Windows Vulkan ICD），需单独验证 `x86_64-pc-windows-gnullvm` vs `msvc` 链接兼容性与宿主驱动稳健性（**待真机验证**）。

---

## 4. 官方上游介质与调试工具清单（不自建镜像站）

| 组件 | 官方渠道 | 许可 / 合规要点 |
| --- | --- | --- |
| **Bliss OS x86_64** | Bliss OS 官方发布站 / SourceForge 官方项目页 | 开源发行版；优先使用带校验和的官方 ISO |
| **AOSP / Google GSI** | `https://developer.android.com/topic/generic-system-image/releases` | AOSP 构建为 Apache-2.0；GMS 构建受 Google 测试许可约束，须由用户主动确认下载 |
| **Android `platform-tools` (`adb.exe`)** | `https://dl.google.com/android/repository/platform-tools-latest-windows.zip` | Apache-2.0 / Android SDK 条款；客户端按需直连官方 zip 获取或复用用户已有 `adb.exe`，不随客户端仓库提交二进制 |

---

## 5. 国产主流手机厂商 ROM 官网下载路径实测核对（2026-12-21）

为落实「只认官方原件、绝不自建镜像站、不绑定第三方搬运站」的合规红线，本轮对主要国产厂商的官方网页入口做了实时 HTTP 与页面内容核验：

| 厂商 / 系统 | 核验的官方入口 | 2026-12-21 实测状态 | 官方分发方式与包格式 | Reims-Go 接入策略 |
| --- | --- | --- | --- | --- |
| **魅族 Meizu（Flyme / AIOS）** | `https://www.flyme.cn/firmware.html` | **200 · 活跃更新**（可见魅族 22 / 21 PRO / Note 16 等新机型） | 官网公开按机型提供 `update.zip`（现代机型内含 A/B OTA `payload.bin`） | **最友好的国产官方网页源**；可官方链接跳转 + 本地导入 |
| **vivo / iQOO（OriginOS）** | `https://www.vivo.com.cn/upgrade/index.html`（`iqoo.com/upgrade/` 已 404，国行归口 vivo） | **200 · 可访问**（涵盖 vivo / iQOO 机型导航） | 官网升级页按机型提供卡刷 `.zip`（多含 `payload.bin`），部分新机收缩至系统 OTA / PC 套件 | 引导用户至官网自取对应机型包后本地导入 |
| **OPPO（ColorOS）** | `https://www.coloros.com/rom` | **200 · SPA 壳页** | 近年新机已基本不再公开网页全量包，主推「ColorOS 助手」PC 工具；老包为专有加密 `.ozip`，新包多为 `payload.bin` `.zip` | **仅支持用户本地导入**；严禁内置第三方搬运站（如大侠阿木等） |
| **一加 OnePlus（ColorOS / 氢OS）** | `https://www.oneplus.com/cn/support/softwareupgrade` | **200 · 停更旧模板**（含历史占位内容） | 国行并入 ColorOS 后官网不再持续放新机全量包；仅社区偶发回退/降级包 | 仅支持用户本地导入官方包 |
| **真我 realme（realme UI）** | `https://www.realme.com/support/software-update`、`https://www.realmebbs.com/` | **200 · 说明页 / 社区** | 官网支持页以更新说明为主，回退/尝鲜包零散发布于官方社区帖（多含时效/地域限制） | 仅支持用户本地导入官方包 |
| **小米 / REDMI（HyperOS 澎湃OS）** | `https://hyperos.mi.com/`（介绍页）、`https://www.miui.com/download.html`（**已失效报错**） | 官网已取消统一 ROM 下载页；`hyperos.mi.com` 仅宣传页 | 手机端「系统更新 → 下载最新完整包」（卡刷 `.zip`），或小米社区帖内指向小米官方 CDN（如 `*.d.miui.com`）的卡刷 `.zip` / 线刷 `.tgz`（线刷包直接含 `images/*.img` / `super.img`，带防盗链） | 不接入第三方聚合站；支持用户本地导入官方 `.zip` / `.tgz` |
| **努比亚 / 红魔（MyOS / REDMAGIC OS）** | `https://ui.nubia.cn/` → 跳转 `/rom/lists`；`https://help.redmagic.gg/hc/en-us` | `/rom/lists` **已变为驱动下载页**（外设/笔记本驱动）；旧社区失效 | 国行已无统一公开手机 ROM 列表；海外部分机型在 RedMagic Help 客服文档中附带 `.zip` | 仅支持用户本地导入官方包 |
| **荣耀 HONOR（MagicOS）** | `https://www.honor.com/cn/tech/honor-suite/` | **200 · 仅 PC 客户端** | **无公开网页 ROM 目录**；仅支持「荣耀手机助理」连机按设备恢复 | 不适合自动化下载；仅支持用户自有合规包导入 |
| **华为 Huawei（HarmonyOS）** | `https://consumer.huawei.com/cn/support/hisuite/` | **200 · 仅 PC 客户端** | **最封闭、无公开 ROM 目录**；仅支持 HiSuite 连机/售后；且 HarmonyOS NEXT 已脱离 Android/AOSP 体系 | **不在 Android 客体支持范围**（HarmonyOS NEXT 非 Android） |
| **联想 / 拯救者 / 摩托罗拉（ZUI / MyUX）** | `https://www.zui.com/`、`https://club.lenovo.com.cn/`、Software Fix（原 RSA） | 官网无统一固件列表；海外支持页 403 反爬 | 社区版主整理历史底包，新机固件强绑定登录后的 **RSA / Software Fix** PC 工具按设备拉取 | 仅支持用户本地导入官方包 |

### 架构与工程结论（对 Reims-Go 的直接影响）
1. **不要试图为国产厂商维护官方网页爬虫或直链目录**：除魅族（Flyme）和部分 vivo/iQOO 机型外，绝大多数国产厂商已将官方固件收口到 **手机端 OTA、社区帖或绑定设备 SN 的 PC 救砖工具**，直链极易失效且容易触发风控/合规风险。
2. **Reims-Go 的标准入口必须是「本地官方原件导入器（BYO-ROM）」**：客户端统一提供「官方入口引导链接 + 本地文件拖入」，并由纯 Go 解析器自动识别包形态：
   - **Android A/B OTA `payload.bin`（封装在 `update.zip` 内）**：覆盖魅族、vivo、OPPO/一加/真我、小米卡刷包、红魔等绝大多数现代国产 ROM（已落地纯 Go 零新依赖解析/解包器 `reims-go/internal/distro/{payload.go,payload_proto.go}`，支持直读未压缩 `update.zip` 内 `payload.bin` 及 `REPLACE/BZ/XZ/ZSTD/ZERO/DISCARD` 与 SHA-256 校验，免外部 Python `payload-dumper`）；
   - **小米 Fastboot `.tgz`（内含 `boot.img` + Sparse `super.img` / `system.img`）**：已可复用 `reims-go/internal/distro/{bootimg.go,sparse.go}`；
   - **专有加密格式（如早期 OPPO `.ozip`）**：明确提示不支持直接解密，由用户自行准备未加密官方原件。
3. **架构边界再次确认**：上述国产手机官方包**全部为 ARM64 手机硬件构建**，在 Windows x64 宿主上无法靠 WHP 原生运行（需 M6 ARM64 全系统转译 + 虚拟 HAL/Vendor 适配）；Windows x64 现阶段测试与首发仍应聚焦 **Bliss OS x86_64** 与 **AOSP x86_64 GSI**。

---

## 6. M5 L1 真机 WHP 实测记录（2026-12-22）

在 M4.1（PCIe ECAM + `virtio-pci`）、M4.2（未修改 Debian 13 OVMF UEFI + `fw_cfg` DMA + ACPI `etc/table-loader`）与 M4.3（`virtio-gpu` 2D + `virtio-input` + Display/Input RPC）落地后，已在 Windows 10 x64 WHP 真机完成官方 Bliss OS 16.9.7 ISO 启动验证：

- **测试介质**：`Bliss-v16.9.7-x86_64-OFFICIAL-foss-20241011.iso`（2,234.00 MiB，SHA-256 校验通过，只读挂载至 `virtio-blk` PCI `00:01.0`）
- **固件与硬件配置**：未修改 `OVMF_CODE_4M.fd` + `OVMF_VARS_4M.fd`、`4 vCPU`、`3072 MiB RAM`、`virtio-gpu` 2D、`virtio-net`（`smoltcp` 用户态 NAT + `127.0.0.1:15555 -> 5555`）、`virtio-rng`、`virtio-keyboard`、`virtio-tablet`
- **实测启动里程碑**：
  1. **T+0s ~ T+35s**：OVMF `VirtioBlkDxe` 自动加载 ISO 内 GRUB，启动 Bliss OS x86_64 4 vCPU SMP 内核，通过 `virtio-blk` 识别 `/dev/vda` 并打印 Bliss OS 启动标语（`virtio-gpu` 202 帧）；
  2. **T+45s**：DRM `virtio-gpu` 切至 `1280x768` 显示模式，完整渲染 Bliss OS 16 莲花 Android 开机动画（364 帧）；
  3. **T+75s**：成功进入 **Android 13 / Bliss OS 16.9.7 完整 SystemUI**（958 帧），顶部状态栏显示时钟与以太网已连接图标（`<->`，`virtio-net` + `smoltcp` DHCP 生效），主界面渲染 **"Select a Home app"**（Taskbar for Bliss OS / Launcher3 / Smart Dock）；
  4. **输入与电源管理**：
     - 通过 Named Pipe 控制面调用 `input.pointer` 注入 `virtio-tablet` 指针事件后，Android `InputReader` 立即渲染出原生鼠标指针并触发 83–86 帧界面更新（当前绝对坐标到桌面指针的映射需按 `INPUT_PROP_DIRECT` 触控模式与鼠标模式细分校准）；
     - 调用 `shutdown(acpi)` 后，ACPI SCI Power Button 事件正确触发 Android 原生电源菜单（Power off / Restart / Sleep / Advanced）；
  5. **网络与进程收尾**：宿主转发端口 `127.0.0.1:15555` TCP 监听已就绪（Live ISO 默认未在系统设置中开启无线/TCP `adbd`，后续持久化数据盘模式将支持预设 `persist.adb.tcp.port=5555`）；每次测试结束后均验证 `reims-vmm` 与 `adb` 残留进程数为 `0`。

### 后续演进项
1. 校准 `virtio-tablet` `INPUT_PROP_DIRECT` 绝对触控坐标与 `virtio-keyboard` 键位映射，并接入 `reims-go` 前端画布流与键鼠透传；
2. 增加 Bliss OS 持久化 `data.img` 写入盘与 `adbd`（`5555`）自动连通校验；
3. M5 阶段 B：评估 `rutabaga_gfx` + `gfxstream`（3D 硬件加速）及 AOSP x86_64 GSI + `bootconfig` 多分区启动。
