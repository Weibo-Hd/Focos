# CORE-001 单核用户进程、文件与管道

在 QEMU 上从内嵌标准 `newc` CPIO 根文件系统（默认运行静态 `/sbin/init` 与 `/sbin/runner`）或显式 `root=/dev/vda` 磁盘根卷启动用户程序。父进程可以创建子进程、隔离挂载命名空间、执行新程序，通过管道读取输出并等待退出。关联 [Issue #5](https://github.com/MindScrath/Focos/issues/5)、[Issue #95](https://github.com/MindScrath/Focos/issues/95)。

## 行为约定

- 架构层负责保存用户整数寄存器、浮点寄存器、浮点控制状态和线程指针。异常入口向公共内核交付系统调用、时钟或用户故障。调用者进入用户态前须独占当前硬件线程、持有用户页表并关闭本核中断。
- 公共内核按优先级运行就绪任务，等待管道和子进程时阻塞。非法指令或访问受保护的页会结束出错任务，父进程可读取终止信号。未知系统调用返回 `-ENOSYS`，无效用户地址返回 `-EFAULT`。
- `fork` 复制描述符表。父子共享私有页直到其中一方写入，内核向用户缓冲区写回也会分离该页。继承的描述符共享文件位置。`execve` 成功后替换地址空间、关闭标记为 `FD_CLOEXEC` 的描述符。参数与环境变量按原始字节传给新程序，可以包含非 UTF-8 字节。错误架构 ELF 返回 `-ENOEXEC`，原程序和描述符仍可用。
- 程序和用户文件共用 VFS。普通文件可创建、读写（含 `pread64`/`pwrite64`/`preadv`/`pwritev`）、同步和删除。`statfs` 报告挂载卷的块和 inode 计数，可用空间扣除 Ext4 保留块。`utimensat` 可更新或保留访问与修改时间（整秒精度）：`TmpFs`（`/tmp` 与 `/dev/shm`）支持 64 位有符号秒数，Ext4/FAT32 超出 32 位无符号秒数范围时返回 `-EOVERFLOW`。目录改名后，当前目录及已打开的目录描述符仍指向原目录。
- VFS 拆分为全局共享后端层 `SharedVfsCore` 与任务级引用计数 `Arc<MountNamespace>`（挂载点以 `(MountId, inode)` 标识身份）：`fork`、普通 `clone` 与 `execve` 共享当前挂载命名空间；`clone(CLONE_NEWNS)` 与 `unshare(CLONE_NEWNS)` 复制挂载拓扑（不复制底层文件数据）并隐式解除 `CLONE_FS` 共享，`clone(CLONE_NEWNS | CLONE_FS)` 优先于权限检查返回 `-EINVAL`。用户态（当前按 `euid == 0` 校验特权，未实现 `CAP_SYS_ADMIN`/用户命名空间/LSM）可通过 `mount` 与 `umount2` 挂载/卸载 `/dev` 块设备（`vfat`、`ext4`）、`tmpfs` 以及目录或单文件 `MS_BIND`（支持 `MS_REC`、`MS_RDONLY`、`MS_NOSUID`、单挂载视图 `MS_REMOUNT` 与 `MS_REMOUNT | MS_BIND` 及幂等 `MS_PRIVATE`，兼容忽略 `MS_SILENT` 与 `MS_MGC_VAL`，未实现的 `MS_SHARED`/`MS_SLAVE`/`MS_UNBINDABLE` 及其他命名空间标志显式返回 `-EINVAL`）；不带 `MS_BIND` 的 `MS_REMOUNT` 在可写切为 `MS_RDONLY` 前先对底层文件系统执行 `sync`，现阶段重挂载仅更新当前目标 `Mount` 的 `MS_RDONLY`/`MS_NOSUID` 标志，不跨同一底层文件系统的其他绑定视图同步，也忽略重挂载传入的 `data` 选项（如 `vfat` 的 `dmask=`）；`..` 从绑定挂载根回退到当前命名空间的挂载点父目录；同一块设备不可重复挂载，仍有活跃描述符、工作目录或共享映射时卸载返回 `-EBUSY`；命名空间退出销毁后，仍被历史打开描述符引用的 `Arc<Mount>` 保持有效并在最后句柄关闭时回收。
- 创建目录或链接时，目标名字可以位于符号链接指向的父目录中。已有末级链接时，`mkdirat("link/")` 返回 `-EEXIST`，保留链接及其目标。`readlinkat` 在调用任务当前的 `MountNamespace` 中解析符号链接，按缓冲区大小返回原始链接内容。
- 定时器 `ITIMER_REAL` 到期向进程投递 `SIGALRM`。`kill` 可向进程或进程组发信号。`rt_sigreturn` 从用户信号帧恢复寄存器、浮点状态及信号掩码。处理函数可使用备用栈，阻塞的休眠在信号处理后返回 `-EINTR` 和剩余时长。`ppoll` 和 `pselect6` 被中断时回写可写的剩余时长。父进程可以用 `wait4` 各观察一次停止、继续和退出，`SA_NOCLDSTOP` 可关闭前两种状态的信号通知。
- 同一进程内的线程各有线程号、TLS、信号掩码和用户栈。用户栈初始预分配 32 KiB，缺页时按需扩展至 `RLIMIT_STACK`（默认 8 MiB）。按 `clone` 标志共享地址空间、文件描述符、工作目录和信号处理方式。线程退出时清零子线程号并唤醒等待者，整个进程结束后父进程才可回收退出记录。`futex` 支持比较后等待、唤醒、位掩码和重排队，超时返回 `-ETIMEDOUT`。线程可登记、查询健壮锁链表；持锁线程退出时，等待者可观察到持有者死亡。优先级继承操作返回 `-ENOSYS`。
- 进程资源与调度接口可读取和设置全部 16 项 `RLIMIT_*`、`getsid`/`setsid`、`syslog`、`clock_getres`、`clock_nanosleep`（含 `TIMER_ABSTIME`）、`mlock`/`mlock2`/`munlock`/`mlockall`/`munlockall`、`mincore`、`mremap`、`madvise`（含 `MADV_WILLNEED`/`MADV_DONTNEED`）、`waitid`、`close_range`、`renameat2(RENAME_NOREPLACE)`、`mknodat`（在 `TmpFs`/`Ext4` 上创建目录项与特殊节点元数据，尚未接入命名 FIFO 读写握手与 `st_rdev` 设备号保存）、`fallocate`（`TmpFs`/`Ext4` 预分配与 `FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE` 真实释放块/页，`FAT32` 返回 `-EOPNOTSUPP`）、`lseek(SEEK_DATA/SEEK_HOLE)`、`mount tmpfs`（含 `MS_RDONLY`）、`ITIMER_REAL`/`ITIMER_VIRTUAL`/`ITIMER_PROF`、POSIX 定时器（`timer_create`/`timer_settime`/`timer_gettime`/`timer_getoverrun`/`timer_delete`，含 `SIGEV_SIGNAL`/`SIGEV_NONE`/`SIGEV_THREAD_ID` 与 `SI_TIMER` 投递）、`eventfd2`、`timerfd_create`/`timerfd_settime`/`timerfd_gettime`、`epoll_create1`/`epoll_ctl`/`epoll_pwait`/`epoll_pwait2`（含 `EPOLLET`/`EPOLLONESHOT` 与嵌套深度/环检测）、`rt_sigqueueinfo`、PID 1 默认信号免疫、单核调度策略/优先级与亲和性（`sched_*`/`sched_rr_get_interval`/`sched_getattr`/`sched_setattr`）、进程凭据（`set*uid`/`set*gid`/`getres*id`）、`O_PATH`、`prctl`、`sysinfo`、`flock`、跨进程 `fcntl(F_GETLK/F_SETLK/F_SETLKW)` 字节范围锁（`F_SETLKW` 冲突时阻塞等待并在锁释放后唤醒，支持信号中断 `-EINTR`、死锁环 `-EDEADLK` 及 `close`/`close_range`/`dup3`/`execve(FD_CLOEXEC)`/退出释放）、`fcntl(F_SETPIPE_SZ/F_GETPIPE_SZ)`、`fadvise64`、`memfd_create`、`sendfile`、`copy_file_range`、`splice`/`tee`/`vmsplice`、`execve` 空 `argv` 兜底、System V 共享内存（`shmget`/`shmat`/`shmdt`/`shmctl`）、本地全双工 `socketpair(AF_UNIX)`、`/dev/rtc0`/`/dev/misc/rtc`（`RTC_RD_TIME`）、`/dev/urandom`/`/dev/random`，以及 `/proc/cmdline`、按调用任务 `MountNamespace` 实时生成的 `/proc/mounts` 与 `/proc/self/mounts`、`/proc/cpuinfo`、`/proc/sys/kernel/{pid_max,ngroups_max}`、`/proc/self/{stat,status,exe,fd/<n>}` 动态视图；`/etc/passwd` 与 `/etc/group` 作为普通文件由根文件系统提供，不在 `ProcFs` 或内核路径层伪造。
- 单核就绪等级从高到低为 `SCHED_DEADLINE` 占位桶、`SCHED_FIFO`/`SCHED_RR` 实时等级 99 到 1、`SCHED_OTHER`/`SCHED_BATCH`、`SCHED_IDLE`。同一实时优先级的 FIFO 和 RR 共用队列。高优先级任务就绪或当前任务主动降级使就绪队列出现更高等级任务时，可在时钟中断或系统调用返回前抢占，被抢占的运行任务排入自身当前等级队首。修改已在就绪队列中等待任务的策略或优先级时，排入新等级队尾。FIFO 不按时间片轮转，RR 的时间片为 10 ms，耗尽后排到同级队尾。`sched_yield` 也排到同级队尾，低等级任务仍须等待。
- 父任务设置 `SCHED_RESET_ON_FORK` 后，子任务以 `SCHED_OTHER` 和优先级 0 启动，子任务的标志清零。非 root 只能修改同用户任务，不能清除已设置的标志，也不能把 `SCHED_IDLE` 提升到其他策略。非 root 设置 `SCHED_FIFO` 或 `SCHED_RR` 时，使用目标任务的 `RLIMIT_RTPRIO` 软限制。软限制为 0 时，进入实时策略或在 FIFO 与 RR 之间切换均返回 `-EPERM`。已采用实时策略的任务即使降低了软限制，也可在同一策略下保持或降低优先级。软限制大于 0 时，也可在不提高优先级的情况下切换 FIFO 与 RR。提高优先级时，新值超过软限制则返回 `-EPERM`。PID 1 的 `RLIMIT_RTPRIO` 软硬限制均为 0，子进程继承。非 root 不能提高资源硬限制。权限按有效用户 ID（`euid`）简化处理。当前未实现 `CAP_SYS_NICE`、Linux 安全模块（LSM）、多核调度或 CFS nice 权重。Deadline 支持参数校验、回读与队列位置。周期传 0 时以截止时长为周期，目前尚无截止时间排序或带宽节流。
- `syslog` 读取 16 KiB 静态内核环形日志，`READ`/`SIZE_UNREAD` 共用消费游标，`READ_ALL`/`READ_CLEAR`/`CLEAR` 使用独立清屏游标。当前采用基于 `euid` 的简化凭据模型（对齐 `dmesg_restrict=0` 参考环境，未实现 `CAP_SYSLOG` capability 或 LSM 钩子）：`euid != 0` 仅可调用 `READ_ALL` 和 `SIZE_BUFFER`，其余操作优先返回 `-EPERM`。
- 普通文件的共享映射（`MAP_SHARED`）按 inode 和文件偏移共享页。对同一页的改动可由其他映射、子进程和文件描述符看见。关闭描述符后映射仍有效，`msync`、`fsync` 和 `munmap` 写回有效字节。访问文件末尾以外的整页产生 `SIGBUS`，只读描述符不能创建可写共享映射。
- ELF 按程序头从文件直接读入目标页，文件可以大于内核堆，也可以省略节表。代码与可写数据共享的页先允许重定位，首次取指时仅将该页切成只读可执行，之后写该页会触发异常。动态解释器按 ELF `PT_INTERP` 在当前任务 `MountNamespace` 的 VFS 中直接解析并放入空闲对齐区间，内核不包含任何针对 `/musl`、`/glibc` 或 `/bin/bash` 的路径回退逻辑；比赛镜像的每组运行环境（私有 `/tmp`、`/dev/shm`、`/var/tmp` `tmpfs` 以及 `/lib`、`/bin` 目录与单文件 `MS_BIND`）均由静态 `no_std` 用户态 `/sbin/runner` 在独立 `CLONE_NEWNS` 子进程中显式构建并通过 `/bin/sh` 启动 POSIX 脚本，只读回退如实记录且拒绝将写需求测例误判通过。
- 普通文件的私有映射可通过只读描述符创建。写入对文件及其他进程不可见。`MAP_FIXED` 在新页和页表就绪后替换旧映射，`MAP_FIXED_NOREPLACE` 遇到重叠返回 `-EEXIST`。带 `DT_TEXTREL` 的 ELF 可临时把私有代码页切为可写，恢复执行时页表始终保持写、执行互斥。
- 初始栈始终有 16 字节 `AT_RANDOM`。设备树缺少随机种子时，启动字节仅由时钟生成，熵很低。此时非空 `getrandom` 请求返回 `-ENOSYS`，应用可选择其他随机源。
- 管道的一次写入（含 `writev`）总长不超过 4096 字节时保持原子性，空间不足时阻塞，非阻塞模式返回 `-EAGAIN`。更大的阻塞写在读端腾出空间后继续，直到写完或出错。非阻塞大写入可返回已写入的字节数。
- `ppoll` 和 `pselect6` 可等待管道数据、可写空间或超时。最后一个写端关闭会唤醒读者，已有数据仍可读取，读空后返回 0。最后一个读端关闭会唤醒写者。
- 标准输入、`/dev/tty` 和 `/dev/console` 共用串口输入。空闲时阻塞读等待下一个字节，非阻塞读返回 `-EAGAIN`。`ppoll` 和 `pselect6` 查询就绪状态时保留字节供后续读取。
- 子进程退出时释放地址空间和描述符。`wait4` 按 PID 或进程组回收。`setpgid` 按进程组长 PID 作用于整个线程组，传入非组长线程号返回 `-EINVAL`。`clone` 的退出信号为 0 时用 `__WCLONE` 或 `__WALL` 等待；任一线程调用 `execve` 成功后将进程退出信号重置为 `SIGCHLD`。对于请求 `SIGCHLD` 的子进程，父进程显式忽略该信号或设置 `SA_NOCLDWAIT` 时自动回收。
- 硬件异步中断与用户故障分别处理。单核没有就绪任务时，定时器或串口仍能唤醒等待者。所有任务都在等待彼此且没有外部唤醒源时，内核报告死锁并结束本次运行。

两套 libc 的线程用例通过比赛盘中的 `runtest.exe` 运行。它固定返回 1，验收按原版程序输出的 `START`、`Pass!` 和 `END` 核对，并检查中间有无错误。[冻结版测试驱动](https://github.com/oscomp/testsuits-for-oskernel/blob/8b58dd16d26d30f7c74d48d5832d870d3051b703/libc-test/src/common/runtest.c)

UnixBench 的三个 shell 子项可加 `--unixbench-sort-source <sort.src>` 单独复测。QEMU 临时快照内补入[同版测试输入](https://github.com/oscomp/testsuits-for-oskernel/blob/8b58dd16d26d30f7c74d48d5832d870d3051b703/scripts/unixbench/sort.src)，恢复两个脚本的执行位，核对脚本字节一致后运行原脚本。该入口分别报告缺项和零计数，完整通过要求 27 个正数结果。`--groups shell-workers` 配合同一输入另外运行 8 和 16 路原始任务，每个任务结束才记一次，只验证完成个数。

## 凭据与文件权限

- `Creds::groups` 保存进程补充组。特权调用者可用 `setgroups` 更新（上限 `NGROUPS_MAX = 65536`，只读暴露于 `/proc/sys/kernel/ngroups_max`），组号排序并保留重复项。非 root 的 `setgroups` 优先返回 `-EPERM`。`getgroups(0, …)` 返回组数。`/proc/{self,<pid>}/status` 的 `Uid`、`Gid`、`Groups` 随任务实际凭据生成。`memfd_create` 创建的匿名 `tmpfs` 普通文件固定初始权限为 `0777`（不受 `umask` 掩码影响），并将属主初始化为调用者的 `(euid, egid)`。
- `execve` 根据主 ELF 的 `S_ISUID` 和带组执行位的 `S_ISGID` 更新有效 ID，再将有效 ID 复制到保存 ID，并同步填充新栈辅助向量 `AT_UID`、`AT_EUID`、`AT_GID`、`AT_EGID` 与 `AT_SECURE`。真实 ID 与补充组保留。`no_new_privs` 和文件所在挂载的 `MS_NOSUID` 阻止提权，绑定挂载可独立设置此标志。带特权位的 `#!` 脚本按解释器 ELF 的元数据执行，`PT_INTERP` 指向的动态链接器不替代主 ELF 的凭据。
- 采用 `suid_dumpable=0` 策略。成功执行后，若有效 ID 与真实 ID 不同，或调用者无法读取主 ELF，`dumpable` 为 0。普通可读且无 ID 转换的执行将其置为 1，执行失败保留原值。有效 ID 变更清零该标志。`/proc/<pid>/{exe,fd/<n>}` 允许本进程、root，以及凭据匹配且目标 `dumpable=1` 的访问，其他调用返回 `-EACCES`。
- VFS 用 `FsCreds` 统一检查读、写、执行及中间目录搜索权限。属主、属组（含补充组）、其他用户按匹配的权限位判断。粘滞目录的删除和重命名仅允许目录属主、条目属主或 root，否则返回 `-EPERM`。新建条目继承 SGID 目录的 GID，子目录还继承 SGID。非 root 新建普通文件时若不属于继承组，则清除请求中的 SGID。
- 固定 `protected_regular=1`。在其他用户可写的粘滞目录中用 `O_CREAT` 打开已有普通文件时，文件须属于调用者或目录属主，否则返回 `-EACCES`。root 同样受此规则约束。`O_CREAT|O_EXCL` 遇到已存在的条目优先返回 `-EEXIST`。
- `fchown*` 允许非 root 属主保留 GID，或改到有效组及补充组。非 root 属主用 `fchmod*` 设置 SGID 时，须属于文件的组，否则清除该位。普通文件执行 `chown` 时清除 SUID。有组执行位，或非 root 调用者不属于文件原属组时，同时清除 SGID。即使 UID 和 GID 都传 `-1`，也会执行这两项检查。仅在指定任一 ID 或清除特权位时更新 `ctime`。TmpFs 在内存更新属主，Ext4 更新磁盘 inode。
- 非 root 向普通文件写入至少一字节（含 `writev`、`pwrite64`、`pwritev`、`sendfile`、`copy_file_range`），或者用 `truncate`、`ftruncate` 或可写 `open(O_TRUNC)` 截断已有文件，均清除 SUID。有组执行位或调用者不属于文件组时，同时清除 SGID。长度不变的截断也适用，root 保留两位。
- FAT32（`vfat`）没有磁盘 UID/GID 字段，始终报告挂载默认属主 `0:0`。可写挂载接受 `chown(-1,-1)` 和 `chown(0,0)`，跨 ID 返回 `-EPERM`，只读挂载返回 `-EROFS`。目录权限允许时，非 root 可创建条目，重挂载后仍读到 `0:0`。`dmask` 可指定该挂载的目录权限掩码，默认 `022`。
- 兼容范围采用 `fsuid == euid` 和 `fsgid == egid`，未实现独立 `setfsuid`/`setfsgid`。两项安全策略为固定值，暂无 `/proc/sys` 配置接口。特权检查按 `euid == 0` 简化，未实现 Linux Capabilities 或 Linux 安全模块（LSM）。

## 锁页与资源限制

- `mlock` 和 `munlock` 按页向外取整。空长度成功，范围含未映射页时返回 `-ENOMEM`。重叠锁页只计一次，局部解锁和 `munmap` 扣减计数。`/proc/self/status` 和 `/proc/<pid>/status` 的 `VmLck` 以 KiB 报告锁定虚拟区间，显示单位为 `kB`。
- `mlock` 主动分配懒页并拆分可写的写时复制页。直接锁定 `PROT_NONE` 页时，返回 `-ENOMEM` 并保留锁定状态。`mlock2(MLOCK_ONFAULT)` 当场计入额度，访问时再处理缺页。未知标志返回 `-EINVAL`。`mprotect` 保留锁定状态，`mremap` 移动或伸缩时更新锁页计数。对锁定页执行 `MADV_DONTNEED` 返回 `-EINVAL`。
- `mlockall(MCL_CURRENT)` 锁定当前映射，包含 `PROT_NONE` 页。可组合 `MCL_FUTURE` 锁定随后创建的映射和新增堆页，或组合 `MCL_ONFAULT` 延迟缺页分配。零、未知位和单独的 `MCL_ONFAULT` 返回 `-EINVAL`。只设 `MCL_FUTURE` 保留原锁，省略 `MCL_FUTURE` 清除此设置。`munlockall`、独立地址空间的 `fork` 子进程及成功的 `execve` 均从无锁且未设置 `MCL_FUTURE` 的状态继续。
- `prlimit64` 可读旧值并设置新值。软限制大于硬限制返回 `-EINVAL`，非 root 提高硬限制返回 `-EPERM`。资源限额随 `fork` 复制，成功 `execve` 保留。

| 限制 | 强制行为 |
| --- | --- |
| `RLIMIT_MEMLOCK` | 有效 UID 为 0 时豁免。非 root 的软限制为零时，锁定请求返回 `-EPERM`，包括空长度和未映射地址。解锁仍可执行。显式锁页超额返回 `-ENOMEM`。锁定映射扩容及 `MCL_FUTURE` 下的新映射超额返回 `-EAGAIN`，`brk` 返回原值。 |
| `RLIMIT_AS` | 按虚拟映射字节记账，也限制 root。`mmap`、`mremap` 扩容超额返回 `-ENOMEM`，`MAP_FIXED` 替换时扣除被替换区间。`brk` 扩容失败返回原值，超额栈增长触发 `SIGSEGV`。 |
| `RLIMIT_DATA` | 限制堆和私有可写映射。超额的 `mmap`、`mremap` 扩容及将私有只读映射改为可写的 `mprotect` 返回 `-ENOMEM`，`brk` 返回原值。私有只读和共享可写映射可通过本项检查。 |
| `RLIMIT_FSIZE` | 普通文件写入跨过上限时，只写可容纳的字节。起始偏移已到上限时，非空写入返回 `-EFBIG` 并送达 `SIGXFSZ`。追加模式按文件末尾检查。零长度写入、管道和字符设备写入不受此限。超额扩长的截断返回 `-EFBIG` 并送达 `SIGXFSZ`，缩短到仍高于上限的位置和可写 `open(O_TRUNC)` 均允许。`copy_file_range` 在上限处结束本次部分传输。`sendfile` 仍有数据需要写入时，返回已经传输的字节数并送达 `SIGXFSZ`。 |
| `RLIMIT_NPROC` | 按真实 UID 统计任务、线程及待回收的僵尸进程。`fork` 或 `clone` 超额返回 `-EAGAIN`。回收僵尸后释放名额。真实或有效 UID 为 0 时豁免。 |
| `RLIMIT_CPU` | 按线程组累计用户态和内核态 CPU 时间。达到软限制时送达 `SIGXCPU`（软限制小于硬限制时将可回读软限制递增至下一秒），继续运行时按累计 CPU 秒再次送达。达到硬限制时优先送达 `SIGKILL`。 |
| `RLIMIT_RTPRIO` | 有效 UID 为 0 的调用者豁免。非 root 使用目标任务的软限制。软限制为 0 时禁止进入或切换实时策略；提高优先级且新值超出软限制时返回 `-EPERM`。已处于实时策略时可在同策略下保持或降低优先级（软限制大于 0 时也可在不高于当前优先级的范围内切换 FIFO 与 RR）。 |

`RLIMIT_CORE`、`RLIMIT_RSS`、`RLIMIT_LOCKS`、`RLIMIT_SIGPENDING`、`RLIMIT_MSGQUEUE`、`RLIMIT_NICE` 和 `RLIMIT_RTTIME` 当前只保存和回读数值。相应的 core dump、RSS 限制、锁计数、待处理信号配额、POSIX 消息队列、nice 权限限制和实时 CPU 配额尚未接入强制执行。

## System V IPC

- 消息队列（`msgget`/`msgsnd`/`msgrcv`/`msgctl`）、信号量集（`semget`/`semop`/`semtimedop`/`semctl`）与共享内存（`shmget`/`shmat`/`shmdt`/`shmctl`）共享统一的 `IpcPerm` 权限与属主校验（含补充组），所有用户态 ABI 结构体严格按 RV64 Linux `asm-generic` 布局定义（`Ipc64Perm` 48B、`Msqid64Ds` 120B、`Semid64Ds` 88B、`Shmid64Ds` 112B、`ShmInfo64` 72B、`ShmInfo` 48B、`MsgInfo` 32B、`SemInfo` 40B、`SemBuf` 6B）。
- `msgsnd`/`msgrcv`/`semop`/`semtimedop` 支持 `Wait` 阻塞唤醒、被信号打断返回 `-EINTR`（不自动重启）以及 `IPC_RMID` 唤醒阻塞者返回 `-EIDRM`；`msgsnd` 同时校验字节上限与消息数上限（`msg_qnum + 1 <= msg_qbytes`），`msgrcv` 预检目标用户缓冲可写性且失败不消耗消息。
- 信号量支持按 `CLONE_SYSVSEM` 引用计数共享的 `SEM_UNDO` 撤销表（单任务结束路径在最后持有者退出时回滚，同步更新 `sempid`/`sem_otime`）、`SEM_GETNCNT`/`SEM_GETZCNT` 精确统计实际阻塞项及 `IPC_INFO`/`SEM_INFO`/`SEM_STAT`/`SEM_STAT_ANY`；共享内存强制执行 `SHMALL` 总页数上限，`IPC_RMID` 在 `nattach > 0` 时标记 `SHM_DEST` 并清 `key` 延迟回收，支持按真实 UID 累计 `RLIMIT_MEMLOCK` 的 `SHM_LOCK`/`SHM_UNLOCK` 及 `IPC_INFO`/`SHM_INFO`/`SHM_STAT`/`SHM_STAT_ANY`。

## 回环块设备（`/dev/loop*`）

- `DevFs` 提供 `/dev/loop-control`（字符设备）及默认 `/dev/loop0`..`/dev/loop7`（可扩展至 `16` 个块设备，严格拒绝前导零/`+` 号等非规范路径名，架构无关、`0 unsafe`）。
- 支持 `LOOP_CTL_{ADD,REMOVE,GET_FREE}`、`LOOP_{SET,CLR,CHANGE}_FD`、`LOOP_{GET,SET}_STATUS{,64}`、`LOOP_SET_{CAPACITY,DIRECT_IO,BLOCK_SIZE}`、`LOOP_CONFIGURE` 以及通用块设备 `BLK{ROGET,ROSET,RRPART,GETSIZE,GETSIZE64,SSZGET,BSZGET,FLSBUF}` ioctl；所有 ABI 结构体均按 RV64 Linux UAPI 具名 `#[repr(C)]` 定义（`LoopInfo64` 232B 且 `lo_rdevice = 0`、`LoopConfig` 304B 含 64B 全零 `__reserved` 与已知标志位校验、`LoopInfo` 160B、`BLKBSZGET` 4B `i32`）；有效扇区数在绑定/改配置/`LOOP_SET_CAPACITY` 时缓存并按逻辑块大小向下对齐，`lo_offset`/`lo_sizelimit` 超过 `i64::MAX` 返回 `-EOVERFLOW`；未实现的 `LO_FLAGS_PARTSCAN`、Direct I/O、`BLKRRPART` 分区重扫及非 loop 块设备动态切只读均显式返回错误（`-EINVAL` / `-EOPNOTSUPP`）而不静默假成功。
- `LO_FLAGS_AUTOCLEAR`（及多打开描述符或已挂载状态下的 `LOOP_CLR_FD`）由 `SharedVfsCore` 在 `op_lock` 下以弱引用与单调 `bind_gen` 原子登记，仅在最后一个打开描述符关闭且全部挂载点完成 `unmount()` 后于 `op_lock` 内取出 `backing`、释放锁后再 `drop`；隐式或显式卸载失败时保留底层设备并登记 `pending_unmounts` 供 `sync_all`/`umount_mounts_except` 重试。

## `/proc` 统一视图与只读 `/proc/sys/*` 常量

- `ProcFs` 统一提供 `/proc/sys/kernel/{pid_max,ngroups_max,tainted,shmmax,shmall,shmmni}` 与 `/proc/sys/fs/pipe-max-size` 只读常量（与内核实际 `SHM*` / `PIPE_MAX_SZ` 上限一致，写入返回 `-EROFS`）。
- `/proc/{self,<pid>}/maps` 与 `/proc/{self,<pid>}/fd`（含 `/proc/{self,<pid>}/fd/<n>` 符号链接，支持普通文件/目录路径、`pipe:[ino]`、`socket:[ino]` 与 `anon_inode:[eventfd|timerfd|eventpoll]`）全部归入 `ProcFs` + `ProcStateProvider` 原生 VFS 节点，移除 `syscall.rs` 对 `/proc/<pid>/fd/<n>` 的字符串路径劫持；权限统一复用 `check_proc_ptrace_read`（含 `dumpable` 检查与 `/proc/<pid>/fd` `0500` 属主 DAC），严格拒绝前导零/`+` 号等非规范数字路径名。

## 怎样验收

| 入口 | 可观察结果 |
| --- | --- |
| `python3 -B scripts/runtime_smoke.py --image <比赛盘> --suite musl --groups unixbench lmbench pthread`，另用 `glibc` 重跑 | UnixBench 分项报告正数指标，`--require-all` 要求原版全部 27 项。lmbench 进程、信号用例打印微秒值。静态、动态线程程序均实际执行。 |
| `make process-smoke` | 中断初始开、关均恢复。硬件时钟切换两个用户进程，线程指针和浮点值保持。父进程读到子进程写入的字节及退出状态，结束时页帧计数归还到启动值。宿主从串口分次送入字节，验证重新打开的控制台能从读和轮询等待中唤醒。可写临时盘还需通过一致性检查，并从已卸载的磁盘读回 `Foc!` 和指定的文件时间；同时在 `/dev/vda2` 验证 `vfat` 挂载/只读重挂载、长文件名读写、共享映射与 `EBUSY`/`ENOTBLK` 边界。 |
| `python3 -B scripts/sched_diff_smoke.py --linux-kernel <RISC-V Linux Image>` | 同一静态 ELF 在两套单核 QEMU 中输出一致的调度顺序、权限和 ABI 结果。串口和差分证据写入 `target/evidence/sched-diff/`。 |
| `python3 -B scripts/mountns_diff_smoke.py --linux-kernel <RISC-V Linux Image> [--image <比赛盘>]` | 同一静态 ELF 在 FocOS 与参考 Linux 上验证 39 项 `MountNamespace`、目录/单文件 `MS_BIND`、历史 `fd` 存活与脚本负例（`0` 差异），并在两套内核上双顺序（`musl,glibc` 与 `glibc,musl`）运行同一静态 `/sbin/runner`，同时核对普通 FHS Ext4 根卷与只读回退诚实失败；证据写入 `target/evidence/mountns-diff/`。 |
| `python3 -B scripts/creds_dac_diff_smoke.py --linux-kernel <RISC-V Linux Image>` | 同一静态 ELF 在 FocOS 与参考 Linux 上逐项比较 64 项凭据（含非 root `memfd_create` 属主与权限）、执行（含 `PT_INTERP` 与 `AT_UID..AT_SECURE`）与 tmpfs/Ext4 文件权限契约。Linux 侧设置并回读 `fs.protected_regular=1` 与 `fs.suid_dumpable=0`，有需要时用 `--linux-modules <目录>` 提供与镜像匹配的 Ext4 和 VirtIO 模块。逐项结果写入 `target/evidence/creds-dac-diff/`。参考 Linux `6.18.63-0-lts` 实测 64/64，零差异。该参考镜像缺少 vfat 支持，FAT32 由 Rust 单测与 `process_smoke.py` 验证。 |
| `python3 -B scripts/mlock_rlimit_diff_smoke.py --linux-kernel <RISC-V Linux Image>` | 同一静态 ELF 在单核 QEMU 中逐项比较 54 个独立子进程用例，覆盖锁页、七项资源限制、私有绑定目录及自定义 `PT_INTERP`。FocOS 以 `root=/dev/vda init=/init` 启动可写标准 FHS Ext4 根卷。init 退出码为 0，根卷和工作盘均通过 `e2fsck -fn`，宿主从根卷回读写入文件。用 `--linux-modules <目录>` 指定参考模块，用 `--out <目录>` 覆盖默认证据目录 `target/evidence/mlock-rlimit-diff/`。 |
| 固定比赛盘的 `process_smoke.py --image` | 两套 BusyBox 的 `while read` 都从管道逐行输出 `one`、`two`。加 `--groups basic busybox lua` 可运行三组子用例，配合 `--judge-dir` 核对成绩。basic 显式用 shell 读取内层脚本。Lua 另行创建、写入并重开文件核对字节。 |
| 官方入口 `scripts/official_test.py` | 保留原版外层脚本和完整串口。结合 #4 内存、#7 VFS、#22 Ext4、#23 运行时联调后，复查实际执行的子用例。 |

架构职责见 [ARCH-001](ARCH-001.md)。镜像、命令和结果位置见[上手指南](../docs/getting-started.md)。
