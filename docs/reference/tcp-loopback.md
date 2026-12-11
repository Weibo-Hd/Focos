# 双进程 TCP 回环（2026-12-01）

[#24](https://github.com/MindScrath/Focos/issues/24) 的第二个切片：两个独立的用户进程通过 `127.0.0.1` 建立真实 TCP，核对双向载荷、阻塞唤醒、关闭和资源回收。协议栈用 `smoltcp`，载体是它的 `phy::Loopback`，因此不需要物理网卡。

## 选型与锁定

| 项 | 值 |
|---|---|
| crate | `smoltcp` |
| 版本 | `0.14.0`（`Cargo.lock` 锁定） |
| 许可 | 0BSD（[smoltcp-rs/smoltcp](https://github.com/smoltcp-rs/smoltcp)） |
| MSRV | 1.91，仓库锁 1.99.0 |
| 启用 feature | `medium-ip`、`proto-ipv4`、`socket-tcp`、`socket-udp`、`alloc` |
| 目标 | `riscv64gc-unknown-none-elf` 可编译 |

`medium-ip` 而不是 `medium-ethernet`：回环只需要 IP 报文，省掉 ARP 和以太网头。接真板时把 `Device` 实现换成网卡驱动即可，协议栈和 socket 表都不动。

## 代码落在哪

| 位置 | 内容 |
|---|---|
| `kernel/src/net.rs` | 整个协议栈：`Interface` + `Loopback` + `SocketSet`，以及 socket 生命周期 |
| `kernel/src/process/fd.rs` | `Kind::Socket`，读、写、就绪、`poll_events`、`stat` |
| `kernel/src/process/syscall.rs` | `socket`、`bind`、`listen`、`connect`、`accept`/`accept4`、`sendto`、`recvfrom`、`getsockname`、`getpeername`、`setsockopt`、`shutdown` |
| `kernel/src/process/mod.rs` | 调度循环每轮推进协议栈；socket 等待算作有效唤醒源 |
| `tests/process/net.rs` | 用户态测试程序：父进程客户端、子进程服务端 |
| `scripts/net_smoke.py` | 把测试程序送进镜像并跑完整个验收 |

`net.rs` 里没有任何 `#[cfg(target_arch)]`，只有时钟入口一处宿主垫片（宿主单测没有平台时钟，返回 0）。

## 三个必须这么做的点

**调度循环要泵协议栈。** 回环没有中断，`iface.poll()` 没人调用就既收不到也发不出去。调度器每轮循环先 `net::poll()`，空闲等到下个 tick 再看一次，所以收发最迟晚一个 tick。

**socket 必须算作唤醒源。** 原来的 `Wait::external_wakeup` 只认控制台输入，其他阻塞任务被判定成"没有唤醒源"会直接打印 `FOCOS deadlock`。现在 socket 等待也算，阻塞的 `recvfrom` 才能靠 tick 重试醒来。

**关闭前要排空发送队列。** 直接 `SocketSet::remove` 会把还没发的字节和 FIN 一起丢掉。最后一个引用消失时先 `close()` 再空转几轮，然后才摘掉 socket——这一点是实测踩出来的：服务端 `send` 返回 4 之后进程立刻退出，客户端永远等不到数据。

## 怎么复现

```bash
make build
python scripts/net_smoke.py --image ../inputs/sdcard-rv.img
```

比赛盘是 ext4，宿主没有写入口，所以脚本用一个临时的原始块设备当搬运工：把 ELF 补零到 4 KiB 整块，挂成第二块 virtio-blk；客体里 `dd` 覆盖一个已有的 `0755` 文件（覆盖保留原 inode 权限位，新建文件是 `0644`，`execve` 会拒绝），然后 `exec` 它。整个过程 `-snapshot`，原镜像一个字节都不改。

注意两块盘的顺序：后创建的那块拿到更低的 virtio-mmio 地址，所以先挂载搬运盘、后挂根盘；反了的话内核会把搬运盘当根盘。

验收断言（任一条不满足即失败）：`net: server listening`、`client connected`、`server accepted`、`server got ping`、`server done`、`client got pong through dup`、`net: PASS` 各出现一次，而且 `FocOS init exit=0`、`FOCOS_BOOT_OK` 都在。

## 实测

内核 `release` 构建，QEMU 9.2.4，`-m 1G -smp 1`，镜像 `95973543…`。串口原文在 `target/evidence/net-tcp-loopback.log`。

```text
net: server listening
net: client connected
net: client closed original fd
net: server accepted
net: server got ping
net: server done
net: client got pong through dup
net: PASS
FocOS init exit=0
FOCOS_BOOT_OK
```

测试程序覆盖的路径：

1. 子进程 `socket`/`bind`/`listen`/`accept`，父进程 `socket`/`connect`，握手在回环上完成。
2. 客户端发 `ping`，服务端 `recv` 到完整 4 字节后回 `pong`。
3. 客户端 `dup` 之后关掉原 fd，用剩下的引用读回复——验证多 FD 共享同一连接、最后一个引用才拆栈。
4. 双方都正常退出，`wait4` 拿到服务端状态 0，没有卡住也没有死锁。

## 监听生命周期（2026-12-05 修订）

`accept` 以前每次都在 Established 状态克隆同一个 socket，没有消费标记，连续调用会把同一条连接交付多次。现在：

- 监听 FD 持有监听槽、端口和待接受队列。监听槽一旦建立连接，整体移交给队列，再用一个新的 TCP socket 在同一端口补位，所以每条连接只会出队一次。
- 队列长度由 `listen` 的 backlog 决定（上限 8）。队列满时新连接直接关闭，不让对端干等。
- 空队列时非阻塞 `accept` 返回 `EAGAIN`；阻塞 `accept` 挂在监听 fd 上，队列非空或监听槽建立连接时被唤醒。
- 监听 fd 的 `poll` 读事件随队列变化。关监听时，队列里没人取走的连接被关闭，已经 `accept` 出去的连接照常收发。
- 已接受的 FD 和监听 FD 各自管理句柄，关监听不影响已交出去的连接。

## 还没做到的部分

- **并行连接已修（2026-12-07）。** 根因是原来一次性跑完整个入站队列：第一条 SYN 落下后监听槽变成 SYN-RECEIVED，同批的第二、三条 SYN 没有监听者就被 RST。现在 `poll` 改用 `poll_ingress_single` 逐包处理，每处理一个包就检查一次监听槽；监听槽一旦离开 LISTEN 就移交 `pending` 并立刻在同端口补位。三客户端无重试用例 `tests/process/net_parallel.rs` 三条 `connect` 全返回 0，各自独立收发；iperf3 `-P 5` 也跑通（21.5 MBytes，退出 0）。
- 旧的定位记录（保留作对照）： 用 `tests/process/net_parallel.rs` 让三个客户端在同一毫秒连同一个监听 FD：三个里有两个第一次 `connect` 直接返回 `ECONNREFUSED`（-111），重试第二、三次才成功；服务端随后三条都 accept 到，双向收发正常。所以不是"建连后的等待或就绪问题"，而是**第一批 SYN 里只有一条被接住，其余在监听槽换成 Established 之后到达、没有监听者，被 RST 掉了**。iperf3 不重试，于是直接失败或卡住。试过同端口开多个监听槽，smoltcp 的派发会先命中已建立的 socket，反而整体卡死，已回退。真要解决得在协议栈里加 SYN/半连接队列。
- **UDP 单流通了，并行流卡在连接阶段。** `-u -P 2` 起不来，单流 `-u` 正常（`BASIC_UDP` 已 success）。
- **UDP 只做了最小通路**（bind/connect/sendto/recvfrom），没有测过。
- **阻塞语义只覆盖读。** 写满缓冲返回 `EAGAIN`，不阻塞；`SO_RCVTIMEO` 这类超时选项没有实现。
- **`connect` 是有界轮询**，回环上够用；换成真网络需要靠阻塞等待加超时。
- **`kill(2)`、`setsid` 仍然没有**，netperf 的服务端回收和 iperf 服务端的 `-D` 还要等它们的归属确定。

## 真实 iperf3 结果（2026-12-05）

用镜像自带的 `iperf3`（静态，musl/glibc 各一份）在 QEMU 里跑。

单流（服务端 `./iperf3 -s -p 5001`，客户端 `./iperf3 -c 127.0.0.1 -p 5001 -t 2`）：

| 项 | 结果 |
|---|---|
| TCP 单流 | 23.4 MBytes，`iperf Done.`，退出 0 |
| UDP 单流（`-u -b 1000G`） | success，退出 0 |
| 反向 TCP（`-R`） | 17.1 MBytes，success |
| 并行 TCP（`-P 5`） | 卡住，见上一节 |
| 并行 UDP（`-u -P 2`） | 卡住，见上一节 |

原脚本 `iperf_testcode.sh`（musl）跑到 `PARALLEL_UDP` 就停住，前三项里 `BASIC_UDP`、`BASIC_TCP` 已 `success`。串口原文在 `work/net-tcp/iperf-group-musl4.log`。

两个绕不开的细节：

1. **iperf3 服务端在通配地址上强制 `AF_INET6`**（`net/src/net.c` 的 `netannounce`：`if (domain == AF_UNSPEC && !local) hints.ai_family = AF_INET6`），所以回环必须有 `::1` 并且接受 `AF_INET6` 的 `bind`，否则报 `unable to start listener ... Not supported`。加了 `::1/128` 之后，`IPV6_V6ONLY=0` 的通配监听能接住 IPv4 客户端，因为监听槽的本地地址是 `None`，smoltcp 按端口匹配。
2. **`SO_SNDBUF`/`SO_RCVBUF`/`TCP_NODELAY` 必须接受**，否则 iperf3 直接报 `Protocol not available` 退出。这些选项目前只接受、不改变行为，收发缓冲固定 8 KiB。

还剩 `getsockopt(TCP_INFO)` 没实现，iperf3 会打几行 `getsockopt - Protocol not available`，`Cwnd` 显示 0，但不影响收发和退出码。

## 并行 UDP 和 glibc 守护化（2026-12-07 未解决）

**并行 UDP 卡在 "Connecting to host" 之后、测试开始之前**，单流 UDP 正常。最可能的原因：smoltcp 0.14 的 `udp::Socket` 没有 `connect()`，入站数据报只按本地端口匹配，iperf3 服务端为每条流各绑一个同一端口（5001）的 UDP socket，数据报会全投给第一个，其余流永远等不到。要解决需要按四元组分流，属于 smoltcp 接口缺口，要先定位确认再决定是否做窄补丁。

**glibc 组全部失败在 `-D` 守护化**：`iperf3: error - unable to become a daemon: No such device`，之后 6 项都是 `Connection refused`。前台模式（不加 `-D`）同一份二进制能跑通（11.7 MBytes，`iperf Done.`），所以 TCP 通路没问题，问题只在守护化路径。内核侧加临时跟踪后没有任何 syscall 返回 `-ENODEV`，这个 errno 应该是 glibc 守护化内部留下的陈旧值，还需要进一步定位。musl 的 `-D` 是正常的（`BASIC_UDP`/`BASIC_TCP` 都 success）。

## 清理路径与待接受判定（2026-12-07 修订）

两个 P0：

1. **清理会重入轮询。** `close_and_remove` 原来调 `poll_locked` 排空，而 `poll_locked` 的入站循环会调 `replenish_listeners`，后者正持有 `LISTENERS` 锁——backlog 满时直接自旋卡死。现在关闭只走 `poll_egress` 推 FIN，补位和回收拆成两阶段：先持锁改句柄归属，释放锁和借用后再关。`accept` 回收 Closed 句柄同样放到借用释放之后。
2. **accept 前收到 FIN 的连接会被误判。** 原来只认 Established，`reap_pending` 还会把超时的 CloseWait 当半连接回收。现在统一用 `is_acceptable`：除 `Listen`/`SynReceived`/`Closed` 外都算建好，CloseWait 照常交付；超时只回收还停在 `SynReceived` 的半连接，时长按 `TIMEBASE_HZ` 换算成 tick。

### 监听就绪与 connect 阻塞（2026-12-07 第三轮）

`read_ready` 之前只认 Established，客户端已经发完 FIN 的 CloseWait 连接不会让监听 FD 报可读，阻塞的 `accept` 就醒不过来。现在它和 `accept` 共用 `is_acceptable`。

`connect` 也接进了调度：只有第一次调用真正发起握手，之后只推进结果；回到 `Closed` 判为拒绝。阻塞 socket 没定下来时返回 `Block(Wait::Connect)`，握手定下后再重入拿到成功或 `ECONNREFUSED`，不再直接把 `EINPROGRESS` 抛给用户态。非阻塞 socket 仍然先拿到 `EINPROGRESS`，由调用方跟到终态。

边界用例 `tests/process/net_edge.rs`：

- 客户端建连、发 `hello`、立刻 `shutdown(SHUT_WR)`；服务端 300 ms 后才 accept，仍读到 `hello` 和 EOF。
- 收到 FIN 后先对监听 FD 做 `poll`，确认报 `POLLIN`，再 `accept`。
- `listen(1)` 下：第一条正常接受并核对标记 `A`；阻塞的第二条 `connect` 得到 `ECONNREFUSED`；非阻塞的第四条先 `EINPROGRESS`、跟到终态同样是 `-111`；第一条取走后第三条（非阻塞）能建连、入队并完成收发。

### connect 生命周期（2026-12-07 第四轮）

`connecting` 原来在调用 smoltcp 之前就置位、之后从不清除：第一次参数错误（比如连 `0.0.0.0`）会让这个 FD 永久停在"在途"，后续合法 `connect` 直接返回 `ECONNREFUSED`。现在只有握手**真的发起成功**才标记在途，成功、失败、参数错误都会清掉；内部区分首次/等待/成功/失败四态。

非阻塞终态的常规路径也补上了：握手中只有定下来（成功或失败）才报可写，`getsockopt(SO_ERROR)` 返回并清掉 connect 错误，调用方用 `poll(POLLOUT)` + `SO_ERROR` 就够了，不需要反复调 `connect`。队列满时对不打算交付的连接直接回 RST，客户端立刻拿到明确失败。

边界用例新增：先 `connect(0.0.0.0)` 拿到 `EINVAL`，再用同一个 FD 连 `127.0.0.1` 并能收发（`edge: same fd connected after bad parameter`）。

### 连接完成的统一判定（2026-12-07 第五轮）

对端可能在建连之后、调用方还没读结果之前就发 FIN，本地直接进 CloseWait。原来普通 connect、阻塞唤醒、SO_ERROR 三处都只认 Established：connect 会一直等到超时，阻塞唤醒不触发，SO_ERROR 返回 EINPROGRESS，可 `poll` 已经报可写了。

现在统一成 `connect_completed`：除 `Closed`/`Listen`/`SynSent`/`SynReceived` 外都算握手完成。CloseWait 算成功，调用方接着读就能拿到数据和 EOF。边界用例加了"服务端一接受就发数据并半关闭"：客户端 `connect` 返回 0，读到 `hi`，再读到 EOF。

### 半连接回收的设备级证据（2026-12-07 第五轮）

回收路径拆出了 `reap_entries`，宿主测试可以直接驱动它：用自建的 smoltcp 测试设备喂一条构造好的 SYN，让监听槽停在 `SynReceived`；确认未超时时不动，推进受控时钟超过超时后，走真实回收路径把句柄移除、队列清空，`admits` 确认 backlog 恢复。这就是之前缺的那块设备级证据，不需要生产环境注入接口。

旧的纯函数测试保留作补充：要在 `SynReceived` 停住，得从用户态发一个不回 ACK 的 SYN，现在没有 raw socket，loopback 上握手又总是同步完成。现在是三组宿主单测：`handshake_timeout_ticks` 按 `TIMEBASE_HZ` 换算、`reap_decision` 在受控时钟下"未超时不回收 / 超时回收 / 已建好的永不回收"、`admits` 验证回收后容量恢复。这些都是纯函数级验证，没有经过 smoltcp 设备；要做端到端得构造一个不回 ACK 的 SYN 报文，需要测试设备或生产 raw socket，暂未做。

## UDP 分流验证（2026-12-07）

`tests/process/net_udp_ports.rs`：两个 UDP socket 都绑 `127.0.0.1:5025`，两个对端从不同本地端口各发一条（`alpha` / `beta`）。

```
udp: bind A rc=0
udp: bind B rc=0
udp: client sent bytes 5
udp: client sent bytes 4
udp: pre socket A got alpha
udp: pre socket A got beta
udp: drain end
```

两条报文都落在先绑定的 A 上，B 一条也没收到。iperf3 的并行 UDP 服务端正是每个流各绑一个 5001 的 UDP socket，靠 Linux 的四元组分流；smoltcp 0.14 的 `udp::Socket` 没有 `connect`，入站只按本地端口匹配，所以这里必然全投给第一个 socket。**分流假设成立，首个异常点在"分发"这一步**，不在绑定、就绪或协议协商。

可选的实现位置：在 `net.rs` 里每个本地端口只留一个 smoltcp UDP socket，收包时按报文源地址+端口匹配到对应 FD（已 `connect` 过的优先），未匹配的给端口上第一个未连接 FD。这需要给出 peek + 按 peer 过滤的能力，属于 UDP 收包路径的改造；是否这么做等架构师定。

### UDP 共享接收端点（2026-12-08）

按评审意见在网络层做了共享接收端点：每个本地端口只留一个真正的 smoltcp `udp::Socket`（绑定通配地址），逻辑 socket 只记自己的 peer 和一个 32 条深度的接收队列。

- 收包在网络轮询里**只取一次**，然后按"四元组精确匹配的已连接 socket → 绑定地址匹配的未连接 socket → 通配兜底"分发；
- 每条流有独立队列，一条堵不住另一条；
- 端口上最后一个 socket 关闭时回收端点；
- 绑定地址和地址族仍按各成员自己记录的语义走，共享端点只负责收。

用例 `tests/process/net_udp_ports.rs` 按 iperf3 的实际顺序补了回归：两个 socket 先 `bind` 同一端口，再各自 `connect` 到不同对端；修复前两条报文都落在 A，修复后：

```
udp: conn A got one
udp: conn A closed
udp: conn B got two after close
```

真实 iperf3 `-u -P 5`：musl 与 glibc 都 `iperf Done.`、退出 0；原版组两套各 **6/6 success**（此前 `PARALLEL_UDP` 必挂）。

接收端仍会有丢包（约 60% 丢包率，发送端 11.9 MB / 接收 4.2 MB），原因是每轮轮询才搬一次数据、队列 32 条，追不上 1 Gbps 的发送速率。功能验收不受影响，吞吐优化留待后续。

## 第 14 轮：接收侧最小修订（2026-12-11）

按评审意见只改 `udp_target`，不拆共享端点：绑定到具体地址的候选必须地址族一致且命中本地目的地址；绑定通配地址的**保留双栈**（原版 iperf 的 v6 通配监听要能收 v4 报文）。匹配顺序仍是"已连接对端精确 → 具体地址的未连接 → 合格通配"，都不匹配就丢弃。

单测覆盖：同一远端打给两个本地地址各归各的、地址族不符不投、通配兜底、v6 通配收 v4。

验收：musl/glibc 原版 iperf 组各 **6/6 success**；UDP 定向用例（两条流交错不串、关一条后另一条继续）PASS；TCP 三套冒烟 PASS。

**发送源地址仍是路由选择**，这一片没动，边界记录在下面。

## 第 13 轮：地址语义的尝试与回滚（2026-12-08）

按评审要求补了两处语义：接收侧在 `udp_target` 里先按**地址族**和**本地目的地址**过滤（显式绑定必须命中，通配才兜底），再做已连接优先；发送侧尝试把端点按 `(绑定地址, 端口)` 拆开，让显式 bind 的源地址由底层 socket 自己保证。

单测覆盖了分发规则（同一远端打给两个本地地址各归各的、地址族不匹配不投、通配兜底），这部分是有效的。

但**端到端回归失败了**：拆端点之后 `iperf3 -s -D` 的 UDP 客户端卡在 "Connecting to host"，原版组连 `BASIC_UDP` 都进不去；关掉回收、去掉出站排空都无法恢复。`ad0cdf7` 的实现是 6/6，所以这一轮没有带着回归提交，`kernel/src/net.rs` 回到了 `ad0cdf7`。

留待下一轮的三条结论：

1. 单端点（按端口）方案本身是对的，问题出在"按地址拆端点"这步：同一端口上出现多个底层 socket 后，smoltcp 按插入顺序匹配，先建的通配端点会把报文吃掉。
2. 关闭端点时必须先把排队的数据报发出去（`poll_egress`），否则 `sendto` 之后立刻退出的服务端会丢掉回包——这一点在拆分版本里验证过是有效的。
3. 发送侧要保住显式源地址，归根到底需要底层支持"按报文指定源地址"，否则只能靠端点绑定地址间接做到。

## netperf 的 `not found`（2026-12-08）

`./netperf` 的 ELF 头是 `ELF64 / ET_DYN / RISC-V`，权限 `-rwxr-xr-x` 正常，但 exec 直接返回 ENOENT，shell 报 "not found"。这是动态可执行文件找不到 ELF 解释器的典型表现：镜像根目录没有 `/lib`，`iperf3` 是静态链接所以能跑，`netperf`/`netserver` 是动态链接。

要跑起来得先有动态链接器（或给解释器路径做别名），属于独立的一块工作，不在这一轮改。

第 14 轮补了 PT_INTERP 取证（`work/net-tcp/netperf-interp.log`）：

| 二进制 | PT_INTERP |
|---|---|
| `/musl/netperf` | `/lib/ld-musl-riscv64-sf.so.1` |
| `/glibc/netperf` | `/lib/ld-linux-riscv64-lp64d.so.1` |

原盘根目录只有 `dev glibc lost+found musl proc sys tmp`，**没有 `/lib`**；`/musl/lib` 下只有 `libc.so` 和几个测试用 DSO，没有以加载器命名的文件。所以 execve 在解析解释器时返回 ENOENT，shell 报 "not found"——这就是首个可证实的路径缺口。iperf3 两套都是静态链接（无 PT_INTERP），所以不受影响。

## 第 15 轮：跨族通配收紧（2026-12-11）

`udp_target` 之前对所有 `any_addr` 直接放行，AF_INET 的 IPv4 通配 socket 也能收到 IPv6 报文。现在通配候选只接受同族，外加"IPv6 通配收 IPv4"这一条双栈约定；反向不成立。

单测补了反向负例（IPv4 通配收 IPv6 必须不投），原有的 v6 通配收 v4 正例保留。

**`IPV6_V6ONLY` 的当前限制**：这个双栈行为是写死的一条约定，没有按 socket 配置的能力——`setsockopt(IPV6_V6ONLY)` 现在只被接受（返回 0），不改变分发行为；需要真正可分的时候再补。

验收：定向用例 PASS，musl/glibc 原版 iperf 组各 6/6。
