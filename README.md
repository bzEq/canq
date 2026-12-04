# Canq

一个最小可运行的多核 RISC-V 64 内核：

- **上下文切换借鉴 Linux**：`__schedule` / `context_switch` / `switch_to` /
  `finish_task_switch`，每 CPU 一个 runqueue，只保存 callee-saved 寄存器并换栈；
- **阻塞同步借鉴 Solaris turnstile**：FIFO 等待队列 + 直接所有权转交（handoff），
  等待者在 `schedule()` 返回时发现 `owner == self` 即获得锁；
- **数据结构使用 `intrusive-collections`**：runqueue 和 turnstile 等待队列都是
  `LinkedList<UnsafeRef<Task>>`，任务本身内嵌链表节点；
- **并发协议用 TLA+ 建模并用 TLC 模型检查**：调度器、turnstile、以及
  “阻塞者尚未 schedule 就被 handoff” 的关键竞态。

当前 v0 范围：仅内核线程（无用户态/系统调用）、按 CPU 绑定任务、抢占式
round-robin、4 hart QEMU virt、UART 轮询输出、timer + SBI IPI。

## 快速开始

```sh
./run.sh      # 构建并运行内核自测（QEMU，退出码 0 = 通过）
./check.sh    # 内核自测 + TLC 安全性/活性检查 + 竞态可达性见证
```

依赖（本工作区 `tools/` 中已就绪）：

- Rust target `riscv64gc-unknown-none-elf`
- `qemu-system-riscv64` + OpenSBI（本地解包于 `tools/sysroot`）
- JDK 21 + `tla2tools.jar`（`tools/jdk`, `tools/tla2tools.jar`）

`scripts/setup-tools.sh` 记录了这些工具的获取方式。

## 内核自测

```
canq: RISC-V64 multicore kernel
canq: Linux-style context switch + Solaris-style turnstiles
canq: boot hart 0, 4 harts configured
canq: hart 1 start -> 0
...
[test] counter=3400 expected=3400 turnstile_blocks=2400
ALL TESTS PASSED
```

测试内容（4 CPU）：

- 每 CPU 2 个 worker，各做 300 次 `mutex.lock(); counter += 1; unlock()`；
- 每 CPU 2 个 spinner 纯计算、不主动让出，验证 10 ms 定时器抢占；
- 1 个 hog 在持锁状态下连续 `yield` 50 次，强制其他 worker 进入 turnstile 阻塞；
- 1 个 test-main 等待全部任务完成后校验计数器与阻塞次数；
- 期望 `counter = 8*300 + 1000 = 3400`，并断言至少发生过 turnstile 阻塞。

Release 构建连续 5 次运行均通过。

## 上下文切换（Linux 风格）

| Linux | Canq |
|---|---|
| `__schedule()` | `sched::schedule()` |
| `context_switch()` | `schedule()` 内的 `__switch_to()` 调用 |
| `switch_to(prev, next, last)` | `asm/switch.S::__switch_to` |
| `finish_task_switch(prev)` | `sched::finish_task_switch(last)` |
| `TIF_NEED_RESCHED` | `Cpu::need_resched` |
| 每 CPU `rq` | `Cpu::rq: IrqSpinLock<RunQueue>` |
| `ret_from_fork` | `asm/switch.S::first_switch` |

`__switch_to` 只压栈 `ra + s0..s11`（112 字节），把 `sp` 写入
`Task.sp`（offset 0），再从目标任务恢复。被恢复的任务从它自己的调用点
“返回”，`a0` 中是切换它的任务——这正是 Linux `switch_to` 返回 `last` 的
技巧，避免了额外的 bookkeeping。用户态寄存器不在切换时保存（v0 没有
用户态；将来由 trap frame 承担）。

调度流程：

1. 关中断，取当前 CPU 的 runqueue 锁；
2. `prev` 若仍可运行则按 `on_rq` 幂等入队；`TASK_BLOCKED`/`TASK_DEAD` 不入队；
3. 从队首取 `next`，空则选 idle；
4. 设置 `current`、清 `need_resched`、放锁；
5. `__switch_to(prev, next)`；
6. 恢复后对 `last` 执行 `finish_task_switch`（当前仅回收 DEAD 标记）。

定时器/时钟中断里设置 `need_resched`，在 trap 返回前调用 `schedule()`，
与 Linux 在中断返回路径抢占的方式一致。

## Turnstile（Solaris 风格）

`Mutex<T>` 内嵌一个 `Turnstile`：

- `owner`：当前持有者；
- `waiters`：FIFO 等待队列（intrusive linked list）；
- `blocked_total`：阻塞计数（测试用）。

`lock()` 冲突路径：

```
irq_save
turnstile.lock_raw()
if owner == null       -> owner = self; 返回
else                   -> state = BLOCKED; waiters.push_back(self)
turnstile 解锁
schedule()             // 关中断进入调度
```

`unlock()`：

```
irq_save
turnstile.lock_raw()
w = waiters.pop_front()
if w: owner = w; woken[w] = true; 把 w 入队到它的 CPU runqueue
else: owner = null
turnstile 解锁
if w 在别的 CPU: SBI IPI
irq_restore
```

关键点：

- **不会丢唤醒**：等待者在 turnstile 锁内完成 `state=BLOCKED` 和入队，
  解锁者只能在之后弹出它；等待者调用 `schedule()` 时若已被唤醒并被
  入队，`on_rq` 使入队幂等，调度器可能直接选中它继续运行。
- **直接 handoff**：被唤醒者返回 `lock()` 循环后看到 `owner == self`，
  无需重新竞争，FIFO 公平且无惊群。
- **与 Solaris 的差异**（有意为之，见 `src/sync.rs`）：turnstile 内嵌在
  互斥量中而非全局哈希表；wake-one + 所有权转交而非唤醒全部；暂未实现
  turnstile chain 优先级继承（`owner` 指针就是后续 PI 的挂接点）。

## TLA+ 模型检查

`specs/Canq.tla` 对上述协议建模，`specs/Canq.cfg` 检查安全性：

```sh
make tlc     # 安全性 + 活性
make race    # 证明关键竞态可达（预期“违反”某个安全性断言）
```

已验证的不变式（2 个任务 / 2 CPU / 最多 3 次竞争入队）：

- `MutualExclusion`：任意时刻至多一个任务在临界区；
- `OwnerConsistent`：临界区任务即 owner；handoff 期间 owner 必有 `woken`；
- `NoLostWaiter`：turnstile 队列非空 ⇒ 必有 owner（不会出现“队列里有人
  却无人可唤醒”）；
- `QueueMatchesInq` / `QueueUnique`：等待队列与 `inq` 一致且无重复；
- `OnRqConsistent` / `RqUnique`：`on_rq` 与各 CPU runqueue 精确对应，
  任务不会同时出现在两个队列；
- `OnCpuState` / `BlockedState`：运行/阻塞/就绪/死亡与 CPU、runqueue 状态一致；
- `Fifo`：直接 handoff 严格按 ticket FIFO 顺序；
- 活性：公平性假设下，`blocked ⇒ 最终进入临界区`。

TLC 结果：安全性 `371 distinct states`，活性 `742 total distinct states`，
均 `No error has been found`。`specs/CanqRace.cfg` 会找到一个状态
`pc = <<S_BLOCKING, S_RUNNING>>, woken = <<TRUE, ...>>, onrq = <<TRUE, ...>>`，
证明“等待者仍在本 CPU 上运行、却已被另一 CPU 的 unlock 转交锁”这一
最微妙的交错确实被模型覆盖。

模型边界：任务 CPU 亲和、无优先级继承、`MaxTickets` 限界保证状态空间有限、
不建模弱内存序与汇编切换本身（后者由 QEMU 测试覆盖）。

## 目录

```
src/
  asm/boot.S      启动、BSS 清零、HSM secondary 入口
  asm/trap.S      完整 trap frame 保存/恢复
  asm/switch.S    __switch_to 与 first_switch
  cpu.rs          每 hart 状态（tp 寄存器）、IRQ 原语
  sched.rs        Task、runqueue、schedule、switch、exit
  sync.rs         IrqSpinLock、Turnstile、Mutex（handoff）
  trap.rs         timer / SSIP(IPI) / 异常
  sbi.rs          TIME / IPI / HSM
  alloc.rs        bump allocator
  console.rs      16550 UART
  main.rs         启动流程与自测
specs/
  Canq.tla        调度器 + turnstile 的 TLA+ 模型
  Canq.cfg        安全性检查
  CanqLive.cfg    活性检查
  CanqRace.cfg    竞态可达性见证（预期失败）
```

## 限制与下一步

- 仅内核线程；下一步加用户态、trap frame 中的用户上下文、系统调用；
- 任务按 CPU 绑定，无负载均衡/迁移；下一步实现 stealing 或 push/pull；
- bump allocator 不释放任务栈；`finish_task_switch` 已留出回收点；
- 无优先级与 PI；下一步在 `Turnstile` 上实现 Solaris turnstile chain；
- 只有 UART 轮询；下一步接 PLIC 外部中断与块设备；
- TLA+ 模型是协议级抽象，和 Rust 代码之间没有机械化 refinement 证明。
