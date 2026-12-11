# 区域赛：做成能用的内核

2026-11-18 扩围：区域赛从“基础文件闭环”提高到 **2025 初赛全部测试（含比赛 LTP）通过 + vim/gcc/make 可用**。准确验收边界只维护在 [REGION-001](../specs/REGION-001.md)。

## 最终演示

VisionFive2 启动 → vim 编写 C 程序 → make 调用 gcc 编译、链接 → 运行新程序 → 保存文件并同步 → 重启读回。随后展示 QEMU 的完整测例结果和真板 FAT32 缓存对照。

FAT32 是基础与研究对象；Ext4 用于历史原版镜像。动态链接、线程、信号、mmap、管道、终端和网络兼容都进入区域赛范围，不能继续列为全国赛以后再做。

## 冲刺里程碑（2026-11-30 重排）

自 11/30 起按 **M0–M4 垂直闭环**全量冲刺，优先复用成熟 `no_std` crate，原生进度统一跟踪在 GitHub [Milestones](https://github.com/MindScrath/Focos/milestones)：

| 里程碑 | 目标日期 | 完成时能看到什么 | 对应 Issue |
| --- | --- | --- | --- |
| **M0 底座瘦身重构** | 11/30（已完成） | `alloc` 堆、`fdt` 动态 128M/1G 内存、O(1) 页帧分配、简洁 Sv39 页表，官方入口接入 | [PR #64](https://github.com/MindScrath/Focos/pull/64)、[PR #69](https://github.com/MindScrath/Focos/pull/69) |
| **M1 最小用户态垂直闭环** | 12/06（已完成） | 通用 Trap/Timer/Syscall + 进程/ELF/管道（[PR #72](https://github.com/MindScrath/Focos/pull/72)、[PR #87](https://github.com/MindScrath/Focos/pull/87)）+ `virtio-drivers`（[PR #71](https://github.com/MindScrath/Focos/pull/71)）+ Ext4/VFS/FD（[PR #74](https://github.com/MindScrath/Focos/pull/74)、[PR #77](https://github.com/MindScrath/Focos/pull/77)）+ 自研 FAT32 挂载（[PR #82](https://github.com/MindScrath/Focos/pull/82)，`basic` musl/glibc 均 **32/32**）+ `#8` 原 11 组与 LTP 实测差距表（[M1 差距表](reference/m1-gap-report.md)）、12 组官方判分器核对与多组串行/组间清理入口 | `#5`、`#7`、`#8`、`#22`（已完成） |
| **M2 2025 兼容与工具冲刺** | 12/13 | 已合入信号/`ITIMER_REAL`（[PR #79](https://github.com/MindScrath/Focos/pull/79)）、私有定址映射/`fork` COW（[PR #80](https://github.com/MindScrath/Focos/pull/80)）、线程/TLS/`futex`（[PR #81](https://github.com/MindScrath/Focos/pull/81)）、`TmpFs`/按需扩栈/SysV SHM/POSIX 扩展（[PR #87](https://github.com/MindScrath/Focos/pull/87)）、musl LTP 动态入口与高频系统调用（[PR #90](https://github.com/MindScrath/Focos/pull/90)）、进程凭据/`/dev/rtc0`/`/dev/urandom`/`O_PATH`/`/proc/self/exe`/`prctl`/`memfd`/`sendfile`（[PR #93](https://github.com/MindScrath/Focos/pull/93)）、`TmpFs`/`Ext4` 属主更新与跨进程 `fcntl(F_SETLKW)` 记录锁（[PR #96](https://github.com/MindScrath/Focos/pull/96)）、16 KiB `syslog` 环形日志与 37 项 Linux 差分契约（[PR #97](https://github.com/MindScrath/Focos/pull/97)）、单核实时优先级调度与 57 项 Linux 差分契约（[PR #99](https://github.com/MindScrath/Focos/pull/99)）、私有匿名 `mmap` 懒分配/`BTreeMap` 页索引与 `MADV_DONTNEED` 帧回收（[PR #100](https://github.com/MindScrath/Focos/pull/100)）、`MountNamespace`/`MS_BIND` 与静态 `init/runner` 解耦及 39 项 Linux 差分契约（[PR #102](https://github.com/MindScrath/Focos/pull/102)、[PR #104](https://github.com/MindScrath/Focos/pull/104)）、进程补充组/`execve` 凭据转换/统一 VFS DAC/`protected_regular=1`/`FAT32` 固定属主与 64 项 Linux 差分契约（[PR #105](https://github.com/MindScrath/Focos/pull/105)）、VMA 级 `mlock*`/实时 `VmLck`/精确 `RLIMIT_*` 与 54 项 Linux 差分契约（[PR #109](https://github.com/MindScrath/Focos/pull/109)）、PID 1 信号免疫/`mknodat`/`splice`·`tee`·`vmsplice`/管道扩容/`fallocate`/`mincore`（[PR #112](https://github.com/MindScrath/Focos/pull/112)）、`eventfd2`/`timerfd`/`epoll`/POSIX 定时器（[PR #115](https://github.com/MindScrath/Focos/pull/115)）、System V IPC（`msg*`/`sem*`/`shm*`，[PR #117](https://github.com/MindScrath/Focos/pull/117)）、`/dev/loop*` 回环块设备（[PR #120](https://github.com/MindScrath/Focos/pull/120)）、`/proc` 统一视图与只读 `/proc/sys/*` 常量（[PR #121](https://github.com/MindScrath/Focos/pull/121)）及工具镜像基线（[PR #84](https://github.com/MindScrath/Focos/pull/84)）；待审 [PR #123](https://github.com/MindScrath/Focos/pull/123)（`cyclictest-glibc` 32 MiB 静态堆修复）并冲刺 `#24` `smoltcp` 回环、`#23` LTP 剩余缺口与 `#25` `vim`/`gcc`/`make` 闭环 | `#4`、`#23`、`#24`、`#25`、`#95`（已完成） |
| **M3 VF2 真板与 FAT32/缓存** | 12/17 | 公共写穿块缓存、控制器提交遥测、`/sbin/fatbench` 与 QEMU 7 轮基线图表已就绪（[PR #111](https://github.com/MindScrath/Focos/pull/111)）；待推进 VisionFive2 启动/UART/Timer/`visionfive2-sd`、自研 FAT32 真板重启校验与板上缓存复测 | `#2`、`#3`、`#6`、`#9` |
| **M4 冻结与区域赛提交** | 12/20 | 队友独立复现、开源许可、设计/教学文档、演示与赛方 GitLab 提交（留至 12/24 缓冲） | `#10` |

三人按“执行与兼容（Trap/进程/Syscall/ABI）”“存储与设备（VirtIO/Ext4/VFS/FAT32/缓存）”“真板与测试（VF2/工具/官方测试回归）”并行推进，具体认领与阻塞以 Issue 为准。

## 多平台怎样推进

区域赛先验证“同架构换板”，全国赛再验证“跨架构复用”。架构设计见 [分层图](architecture.md)，各环境独立保留结果；下面是验收计划，尚不是通过记录。

| 顺序与环境 | 先补什么 | 该环境的验收门槛 |
| --- | --- | --- |
| 1. QEMU RISC-V | 将固定机器配置归入板级边界；接入 CPU 与驱动接口 | 启动、内存、异常/时钟、任务、块设备；完整兼容目标仍按 REGION-001 |
| 2. VisionFive2 | 固件入口、RAM/保留区、设备时钟/复位、UART/SD 和 DMA 能力 | 冷启动、自有设备读写、用户态、文件同步重启；工具与性能按 REGION-001 |
| 3. QEMU LoongArch | 第二套页表/上下文/ABI；按机器配置接入中断控制器和存储传输 | 独立构建启动、用户隔离、任务与 ABI、同一套文件系统行为回归 |
| 4. 星云 2K1000LA | 实板固件、内存、控制器及连接信息逐项核对 | 同类 CPU/设备冒烟与真板文件闭环；再推进全国赛兼容与性能目标 |

1 与 2 可按模块并行推进；3 先复用公共内核，4 再补板级与驱动差异，不能从 QEMU 成功推定真板支持。星云板的启动协议、存储控制器、DMA 一致性与固件版本须由 #11 调查后锁定，当前不预设它与 QEMU 相同。

每个平台依次提交：资源清单与 SPEC → 最小启动/内存 → 轮询时钟/异常入口 → 控制器与设备 → 上下文/任务 → 用户态和存储回归。每步先写失败测试，再实现；不为尚未接入的平台设置必过 CI。已有目标继续回归，新目标能构建和运行后再加入 CI；板上日志独立归档。

设计审查检查三个替换场景：换同架构板型只补板级/设备差异；换 CPU 补架构/ABI、机器资源及必要设备驱动，保留公共策略；换存储控制器保留 BlockDevice 与 FS/VFS。若公共策略必须识别板名，先修改边界 SPEC 再继续。

## 检查点与风险控制

11/30 盘点时项目仅具备底座启动能力，尚无兼容性运行成绩；20 天内全量冲刺 REGION-001 属高风险目标。各检查点以真实可运行的垂直证据为准：

| 检查点 | 要拿出的证据 | 落后时怎么处理 |
| --- | --- | --- |
| 12/06（M1） | QEMU 1G 挂载官方 Ext4 镜像，跑通 `basic` 并输出原 11 组差距表 | 暂停非阻塞优化，全员集中打通首个用户态程序闭环 |
| 12/13（M2） | 原 11 组 + LTP 扫描结果、`vim`/`gcc`/`make` 闭环记录 | 集中修高影响 syscall 阻塞；不靠删用例美化通过率 |
| 12/17（M3） | VisionFive2 真板闭环、FAT32 同步重启校验与 ≥7 轮缓存对照数据 | 如仍未达标，明确缺项并与负责人确认交付取舍 |
| 12/20（M4） | 可复现候选版本、文档与许可齐备 | 留至 12/24 赛方 GitLab 提交缓冲 |

缩减范围必须显式修改 REGION-001 并经负责人确认；不能删掉失败用例使通过率好看。截止日期依据见 [来源](references.md)。

## 研究主线与全国赛

AI 记忆检索是应用动机：索引放不进内存时，文件访问是否成为瓶颈？区域赛先用正确系统与缓存数据回答存储问题；普通 LRU 是对照，不直接称为算法创新。

必达稳定后可回放真实 HNSW 节点访问轨迹，回放耗时不叫查询延迟。全国赛推进 LoongArch/星云板、当届新增兼容测试（含 LTP 版本差异）、2026 CAgent/BuildStorm 参考任务，以及真实按需读盘的 HNSW 查询；同召回率、同总内存预算比较两板各自的收益。
