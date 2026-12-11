# FocOS

FocOS（读作 Focus）是 Rust `no_std` 操作系统。我们要在 VisionFive2 上运行常用 Linux 程序，做好 FAT32 文件访问，再研究文件缓存如何帮助有限内存下的 AI 记忆检索。

## 区域赛要交什么

- **兼容性**：2025 初赛全部测试（原 11 组及比赛冻结版本 LTP），RISC-V 的 musl/glibc 都通过。
- **可用性**：vim 编辑保存，gcc 编译并运行新程序，make 完整与增量构建；在 QEMU RISC-V 和 VisionFive2 分别演示。
- **内核与存储**：真板自有设备驱动、内存与任务、用户态；FAT32 同步后重启读回。Ext4 后端运行历史原版镜像。
- **实验**：真板 FAT32 基线与缓存对照，有原始数据和可重画的图表。

准确范围见 [REGION-001](specs/REGION-001.md)。LoongArch 双平台、当届新增兼容测试、2026 复杂负载和真实磁盘 HNSW 查询留到全国赛。新目标工期风险较高，检查点见 [路线](docs/roadmap.md)。


## 当前到哪里了

`main` 已完成 **M0 底座瘦身重构**（[PR #69](https://github.com/MindScrath/Focos/pull/69)）并接入 **官方 RISC-V 测试入口**（[PR #64](https://github.com/MindScrath/Focos/pull/64)）：

- **启动与平台**：QEMU RISC-V 启动、SBI 输出与关机、可嵌套本核中断开关（`with_local_irqs_disabled`）及 CI。2026-11-05 的首次 VisionFive2 启动证据见 [PR #16](https://github.com/MindScrath/Focos/pull/16)，它不代表自有 UART/SD 已完成。
- **内存与分页（M0）**：引入 `buddy_system_allocator`（32 MiB 内核全局堆）、`fdt`、`spin`、`bitflags`；通过 DTB 动态读取物理 RAM 与时钟基频，实现 $O(1)$ 页帧分配与简洁 Sv39 页表（2 MiB 大页加速、高地址 MMIO 映射、支持 `copy_from_user`/`copy_to_user`）。运行 `make check` 可同时验证 `128M` 与 `1G` 启动。
- **块设备、公共缓存与驱动**：已有统一 512 字节 `BlockDevice` trait、内存盘（[HAL-001](specs/HAL-001.md)）、位于具体驱动之上的架构无关写穿 LRU 公共块缓存 `BlockCache`（[PR #111](https://github.com/MindScrath/Focos/pull/111)，`kernel/src/block/cache.rs`，同一实现开关支持 `B0` 直通与 `B1` 固定容量缓存，默认 `512` 块 = `256 KiB` 数据预算，支持启动参数 `focos.bcache=<块数>` 与 `/sys/block/<dev>/{stats,cache_blocks,reset}` 在线配置、冷重置及遥测）及 QEMU VirtIO-MMIO 块设备驱动（[PR #71](https://github.com/MindScrath/Focos/pull/71)，`drivers/virtio_blk.rs`，基于 `virtio-drivers`，含主机向控制器提交读/写/flush/字节/失败计数与固定 DMA 中转预算统计）；已归档 QEMU FAT32 7 轮交错对照与容量消融数据及标准库重绘脚本（[性能实验](docs/benchmarks.md)），VisionFive2 SD 驱动（`#3`）与真板缓存复测待 M3 推进。
- **官方测试入口与 M1 差距表（#8）**：宿主入口 [scripts/official_test.py](scripts/official_test.py) 支持无参默认 `basic` 与 `--groups`/`--suites` 多组串行执行，客体由静态 `/sbin/init` 与 `/sbin/runner` 在每组独立子进程 `MountNamespace` 中装配私有 `/tmp`、`/dev/shm`、`/var/tmp` 并完成组间进程与挂载清理；已完成 12 组官方判分器核对与 [M1 原 11 组 + LTP 实测差距表](docs/reference/m1-gap-report.md)（[TEST-001](specs/TEST-001.md)）。
- **用户进程与运行时（#5 / #4 / #23 / #95，[PR #72](https://github.com/MindScrath/Focos/pull/72)、[PR #77](https://github.com/MindScrath/Focos/pull/77)、[PR #79](https://github.com/MindScrath/Focos/pull/79)、[PR #80](https://github.com/MindScrath/Focos/pull/80)、[PR #81](https://github.com/MindScrath/Focos/pull/81)、[PR #87](https://github.com/MindScrath/Focos/pull/87)、[PR #90](https://github.com/MindScrath/Focos/pull/90)、[PR #93](https://github.com/MindScrath/Focos/pull/93)、[PR #96](https://github.com/MindScrath/Focos/pull/96)、[PR #97](https://github.com/MindScrath/Focos/pull/97)、[PR #99](https://github.com/MindScrath/Focos/pull/99)、[PR #100](https://github.com/MindScrath/Focos/pull/100)、[PR #102](https://github.com/MindScrath/Focos/pull/102)、[PR #104](https://github.com/MindScrath/Focos/pull/104)、[PR #105](https://github.com/MindScrath/Focos/pull/105)、[PR #109](https://github.com/MindScrath/Focos/pull/109)、[PR #112](https://github.com/MindScrath/Focos/pull/112)、[PR #115](https://github.com/MindScrath/Focos/pull/115)、[PR #117](https://github.com/MindScrath/Focos/pull/117)、[PR #120](https://github.com/MindScrath/Focos/pull/120)、[PR #121](https://github.com/MindScrath/Focos/pull/121)）**：默认从内嵌 `newc` CPIO 根文件系统启动 `#![no_std]` 静态用户态 `/sbin/init` 与 `/sbin/runner`（无 `PT_INTERP`/`DT_NEEDED`），支持 `root=/dev/vda` 直接启动标准 FHS 磁盘根卷。已支持时钟与系统调用返回抢占、单核实时优先级调度（`SCHED_FIFO`/`SCHED_RR` `1..=99`、`10 ms` 轮转、`SCHED_RESET_ON_FORK` 与目标任务 `RLIMIT_RTPRIO` 及实时降级，含 57 项参考 RISC-V Linux 差分契约）、子进程创建与 `CLONE_NEWNS` / `unshare(CLONE_NEWNS)` 挂载命名空间隔离（含跨命名空间 `dirfd` 锚点与 39 项参考 RISC-V Linux 差分契约）、ELF 分段加载与 `DT_TEXTREL` 重定位、`execve` 空 `argv` 兜底与主 ELF `S_ISUID`/`S_ISGID` 凭据转换（受 `no_new_privs` 与挂载级 `MS_NOSUID` 约束，同步 `AT_UID..AT_SECURE` 并执行固定 `suid_dumpable=0` 保护）、私有定址映射与 `fork` 写时复制（COW）、`MAP_PRIVATE | MAP_ANONYMOUS` 按需缺页懒分配与 `BTreeMap` 页索引、用户栈按需扩展（至 8 MiB）、`mremap`/`madvise(MADV_WILLNEED/MADV_DONTNEED)` 真实帧回收与 `mincore` 页驻留查询、VMA 级 `mlock`/`mlock2(MLOCK_ONFAULT)`/`munlock`/`mlockall`/`munlockall` 与 `/proc/<pid>/status` 实时 `VmLck`、System V IPC（消息队列 `msg*`、信号量 `sem*` 含 `CLONE_SYSVSEM` 引用计数共享 `SEM_UNDO`、共享内存 `shm*` 统一 `IpcPerm` 与 RV64 `#[repr(C)]` ABI）与 `memfd_create`（固定初始 `0777` 与调用者 `(euid, egid)` 属主）、管道（含 `fcntl(F_SETPIPE_SZ/F_GETPIPE_SZ)` 动态扩容与 `splice`/`tee`/`vmsplice`）/`eventfd2`/`timerfd_*`/`epoll_*`（含 `EPOLLET`/`EPOLLONESHOT` 与嵌套 `epoll`）/本地 `socketpair(AF_UNIX)` 与控制台通信、用户态信号（含 PID 1 默认信号免疫、`rt_sigqueueinfo` 与 `PR_SET_PDEATHSIG`）、`ITIMER_REAL`/`ITIMER_VIRTUAL`/`ITIMER_PROF` 与 POSIX 定时器（`timer_create..timer_delete`，含 `SIGEV_SIGNAL`/`SIGEV_NONE`/`SIGEV_THREAD_ID` 与 `SI_TIMER` 投递）、用户线程/TLS 与 `futex` 同步、完整进程凭据（`set*uid`/`set*gid`/`getres*id`/`getgroups`/`setgroups`，`NGROUPS_MAX=65536` 与 `/proc/<pid>/status` 真实 `Uid`/`Gid`/`Groups`）与统一 VFS DAC/粘滞目录/`protected_regular=1` 权限校验（含 64 项参考 RISC-V Linux 差分契约）、`O_PATH`、`prctl`/`sysinfo`/`flock`、跨进程 `fcntl(F_GETLK/F_SETLK/F_SETLKW)` 字节范围锁（含阻塞唤醒/`EINTR`/`EDEADLK`）、`fadvise64`/`sendfile`/`copy_file_range`、`waitid`/`close_range`、16 项 `RLIMIT_*` 参数读写与 9 项精确强制执行（`STACK`/`NOFILE`/`RTPRIO`/`MEMLOCK`/`AS`/`DATA`/`FSIZE`/`NPROC`/`CPU` 及非 root 硬限制上限保护，含 54 项参考 RISC-V Linux 差分契约与非比赛标准 FHS Ext4 根卷验收）、`pread`/`pwrite`/`clock_nanosleep`、16 KiB 静态内核环形日志 `syslog`（含 37 项参考 RISC-V Linux 差分契约）。运行 `make process-smoke`、`scripts/syslog_diff_smoke.py`、`scripts/sched_diff_smoke.py`、`scripts/mountns_diff_smoke.py`、`scripts/creds_dac_diff_smoke.py`、`scripts/mlock_rlimit_diff_smoke.py` 与 `scripts/runtime_smoke.py` 可核对用户态回归及比赛盘 `pthread`（musl/glibc 26/26）、`libcbench`（musl/glibc 27/27）、`cyclictest`（musl 5/5 含 400 进程 `hackbench` 全通；glibc 400 进程 `hackbench` 堆预算修复见在途 [PR #123](https://github.com/MindScrath/Focos/pull/123)）、`iozone`（单/4 进程全通）、`BusyBox`（原生 `busybox_cmd.txt` 55/55 `success`，0 失败）、`libctest`（未修改原版 `libctest_testcode.sh` musl **215/217**，仅余 `#24` 网络 `socket`；glibc **177/217 零超时**）、`lmbench-musl`（18 项全通）、`UnixBench`（原盘可执行子项全通）与核心系统调用类 musl LTP 抽样。见 [CORE-001](specs/CORE-001.md) 与 [MM-004](specs/MM-004.md)。
- **文件系统与 VFS（#22 / #7 / #6 / #95 / #9 / #23，[PR #74](https://github.com/MindScrath/Focos/pull/74)、[PR #77](https://github.com/MindScrath/Focos/pull/77)、[PR #82](https://github.com/MindScrath/Focos/pull/82)、[PR #87](https://github.com/MindScrath/Focos/pull/87)、[PR #90](https://github.com/MindScrath/Focos/pull/90)、[PR #93](https://github.com/MindScrath/Focos/pull/93)、[PR #96](https://github.com/MindScrath/Focos/pull/96)、[PR #102](https://github.com/MindScrath/Focos/pull/102)、[PR #104](https://github.com/MindScrath/Focos/pull/104)、[PR #105](https://github.com/MindScrath/Focos/pull/105)、[PR #111](https://github.com/MindScrath/Focos/pull/111)、[PR #112](https://github.com/MindScrath/Focos/pull/112)、[PR #120](https://github.com/MindScrath/Focos/pull/120)、[PR #121](https://github.com/MindScrath/Focos/pull/121)）**：已将 VFS 拆分为全局共享后端 `SharedVfsCore` 与任务级引用计数 `MountNamespace`（挂载点以 `(MountId, inode)` 标识、支持跨命名空间 `dirfd` 锚点解析与 `(unreachable)` `getcwd` 且历史 `fd` 跨命名空间销毁存活），接入基于 `rsext4` 的可读写 Ext4 后端（`kernel/src/fs/ext4.rs`，含磁盘 inode 属主持久化更新）、自研 FAT32 核心（`kernel/src/fs/fat32.rs`，含内存态挂载固定属主 `0:0` 与可选 `dmask=`）、内嵌 `newc` CPIO 解包器（`kernel/src/fs/cpio.rs`，在根 `tmpfs` 提供真实 `/etc/passwd` 与 `/etc/group` 普通文件）、稀疏内存 `TmpFs`（`kernel/src/fs/vfs/tmpfs.rs`，支持 `mount(..., "tmpfs", ...)`、`MS_RDONLY`/`MS_NOSUID` 与内存节点属主更新）、目录与单文件 `MS_BIND`（含 `MS_REC`、单挂载视图 `MS_REMOUNT` 切只读前 `sync` 与 `MS_REMOUNT | MS_BIND` 及只读挂载字符设备写入豁免）、统一 `FsCreds` DAC/粘滞目录/`02000` 组继承/`protected_regular=1` 保护、统一 `FdTable`（含 `O_PATH`、`set_mode`/`fchmod*`、`set_owner`/`init_owner`/`fchown*`、非 root 写入与截断清除 `S_ISUID`/`S_ISGID`、`truncate`、`fallocate`（含打洞）、`lseek(SEEK_DATA/SEEK_HOLE)`、`mknodat`、`renameat2(RENAME_NOREPLACE)`、`ENAMETOOLONG`）与 `/dev`（含 `/dev/vda`、`/dev/vda2`、`/dev/loop-control` 与 `/dev/loop0..7` 回环块设备及 `LOOP_*`/`BLK*` ioctl 与 `LO_FLAGS_AUTOCLEAR` 卸载自动解绑、`rtc0`/`misc/rtc`、`urandom`/`random`）、`/proc` 动态视图（`cmdline`、命名空间感知 `mounts`/`self/mounts`、`meminfo`/`version`/`cpuinfo`、只读 `sys/kernel/{pid_max,ngroups_max,tainted,shmmax,shmall,shmmni}` 与 `sys/fs/pipe-max-size`、`self` 原生符号链接及 `{self,<pid>}/{stat,status,exe,maps,fd,fd/<n>}` 统一 `ProcFs` + `ProcStateProvider` + `MagicLinkTarget` 视图）及 `/sys` 块缓存遥测控制伪文件系统（`kernel/src/fs/sysfs.rs`，`/sys/block/<dev>/{stats,cache_blocks,reset}`），支持用户态 `mount`/`umount2`/`sync`。进程系统调用和程序加载器共用这套接口，内核零比赛路径硬编码，由 `make process-smoke` 与 2025 原版 `basic`（musl/glibc 均 32/32）验证。
- **2025 工具镜像基线（#25，[PR #84](https://github.com/MindScrath/Focos/pull/84)）**：已通过 `scripts/tool_inventory.py` 清点现场 Alpine 工具镜像并记录 `vim`/`gcc`/`make` 首个失败点（[工具基线](docs/reference/tools-baseline.md)），待基于 PR #80/#87/#90/#93 复测闭环。

M1 检查点（`basic` 双 libc 32/32 与原 11 组差距表）与 `#95` 合规解耦/语义做实已收口，接下来集中推进 **M2 网络/工具/LTP 冲刺**（`smoltcp` 回环网络 `#24`、`libctest`/`lmbench`/LTP 缺口 `#23` 与 `vim`/`gcc`/`make` 闭环 `#25`）及 **M3 真板与存储研究**（`#2`/`#3`/`#6`/`#9`），详见 [路线](docs/roadmap.md) 与 [任务导航](docs/backlog.md)。

历史镜像的逐组判分方法见[上手指南](docs/getting-started.md)。开发工具、真板文件闭环与性能实验仍待验收。

## 第一天怎么做

1. 按 [上手指南](docs/getting-started.md) 运行 `make check`，看到 `128M` 与 `1G` 均输出 `PASS: BOOT-001`。
2. 从 [任务导航](docs/backlog.md) 或 GitHub [Milestones](https://github.com/MindScrath/Focos/milestones) 认领一个当前里程碑（M2/M3）的 Issue。
3. 按 [AGENTS.md](AGENTS.md) 与 [协作流程](docs/collaboration.md) 直接以“代码 + 简要 PR 说明 + 实测证据”提交 PR。

| 想了解什么 | 去哪里 |
| --- | --- |
| 分层与平台扩展 | [架构与职责](docs/architecture.md) · [平台推进顺序](docs/roadmap.md#多平台怎样推进) |
| 测试版本和通过标准 | [功能验证](docs/verification.md) |
| 缓存实验与图表 | [性能实验](docs/benchmarks.md) |
| 赛规、来源与 AI 记录 | [来源](docs/references.md) · [AI 使用](docs/ai-usage.md) |

## 仓库结构

代码看 `kernel/`，规格看 `specs/`，操作入口看 `docs/`，按模块职责组织如下（仅维护顶级模块概览）：

```text
Focos/
├── README.md                          # 项目首页与模块导航
├── AGENTS.md                          # 冲刺期开发、依赖复用与协作约定
├── Makefile                           # 构建、检查、QEMU 冒烟与官方测试入口
├── Cargo.toml / Cargo.lock            # Rust 工作区与依赖锁定
├── rust-toolchain.toml                # 固定 Rust 版本、组件与目标
├── kernel/                            # Rust no_std 内核
│   ├── Cargo.toml / build.rs          # 内核构建与平台配置
│   └── src/                           # arch / platform / drivers / mm / block / fs / hal / sched / process（用户进程、管道与 I/O 等待）
├── user/                              # 静态用户态入口 init、runner、fatbench 与共用 Linux ABI
├── scripts/                           # 官方测试入口（official_test.py）、FAT32 缓存实验/绘图与 QEMU 冒烟脚本
├── specs/                             # 用户进程 CORE-001、测试入口 TEST-001 与区域赛范围 REGION-001 等
├── tests/                             # 往届测例清单、固定来源与用户态验收程序（含 ELF 测试解释器）
└── docs/                              # 上手指南、架构设计、路线、实验与参考资料
```

固定约定：Rust 内核；FAT32 基础与缓存研究；硬件差异按架构、板级、驱动分层，通过统一接口提供给公共内核；公有 upstream + 成员 fork + PR；保持 `main` 可构建。GitHub 不能替代赛方 GitLab 提交；个人资料与凭据不入库。
