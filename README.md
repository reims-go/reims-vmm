# Reims VMM 技术验证

本仓库用于决定 Reims-Go 的新虚拟化后端。当前只包含 Windows x64 的 WHP 最小探针、上游核查脚本和[技术选型报告](docs/decision.md)。尚无系统引导器、虚拟磁盘、网络、图形或用户镜像执行功能。项目暂未选定发行许可证，不发布软件包。

## 在 Windows x64 上重复验证

在具有 Windows Hypervisor Platform 接口和正常 Rust 链接环境的机器上运行。使用 stable Rust，首轮由 Cargo 按锁文件获取 windows-sys 和 windows-link。本机使用 Rust 1.100.1 的 x86_64-pc-windows-gnullvm 工具链及 MSYS2 CLANG64 链接器。令 clang64/bin 可从 PATH 找到。

```powershell
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo run --locked --release
```

探针不修改 Windows 设置。使用系统 DLL 静态导入，缺失 WinHvPlatform.dll 时进程可能在 main 前加载失败，尚不可作为客户端启动依赖。非 Windows x64 构建返回不支持。程序不接受外部客体代码。单元测试不创建分区，最后一条命令才执行硬件验证。

每次先运行基础配置。若 WHP 报告支持本地 APIC，再单独创建开启 xAPIC 的分区。1 个 vCPU 在 4 KiB 只读可执行客体页运行 8 字节固定指令。每次端口写入只由宿主检查，验证顺序、值、端口和指令位置。两次写入均须成功。基础模式要求 HLT 退出。xAPIC 模式允许最后一次运行由看门狗取消，并明确报告 CANCELED_AFTER_IO，不将取消计为观测到 HLT。报告 PASS 前显式清理分区。看门狗依赖系统支持取消，不能代替生产环境的进程级超时。

## 核对上游源码与系统 DLL

使用 PowerShell 7 和 llvm-readobj。参数指向[报告](docs/decision.md)指定版本的本地源码目录。脚本只读取文件，不调用上游构建脚本，不下载运行时。以下为调用形式。

```powershell
./scripts/Compare-WhpExports.ps1 -OpenVmm $openVmmRoot -Crosvm $crosvmRoot -ReadObj $llvmReadObj | ConvertTo-Json -Depth 4
```

OpenVMM 的 .def、延迟加载声明和 crosvm 三个源文件中的直接调用使用不同统计范围。结果仅用于筛查潜在缺失接口，不代表二进制导入表或操作系统支持率。

## 开发边界

所有发布级后端均作为独立进程接入，实验代码不进入已有 macOS 启动链。候选运行时必须能在无 QEMU 和 qemu-img 的条件下完成预定路径。所有操作系统文件只从发行方正式渠道获取，保存在用户数据目录，禁止提交镜像、磁盘、快照或第三方二进制。
