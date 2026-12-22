# 存储单元（SU）

替别人跑程序的宿主是按量卖内存的。paragc 用 128 KiB 一个的**存储单元**（SU，`paragc::BYTES_PER_SU`）计量一个堆的占用，并在占用按宿主关心的
方式变化时通知它。计数、触发判断和钩子表都在一个模块里：`src/storageunit.rs`。

## 两个量

`Heap::su_current()`（`Scope` 上也有）返回 `SuUsage`，每次调用现算，哪里都不存。两个数都向上取整，用了一点也算一个单元。

| 字段 | 含义 | 按字节看 |
| --- | --- | --- |
| `total` | 堆持有的总量，含空闲空间与碎片 | `Heap::used()` |
| `effective` | 其中对象真正占用的部分 | `Heap::effective()` |

各自算进了什么：

| | `total` | `effective` |
| --- | --- | --- |
| 活对象，含对象头 | 算 | 算 |
| 还没回收的垃圾 | 算 | 算 |
| 大对象 | 算 | 算 |
| 用 `charge_external` 或 `charge_held` 记账的字节 | 算 | 算 |
| 对象之间的空洞、正在填的块剩下的部分 | 算 | 不算 |
| 留给下一轮备用的空块 | 算 | 不算 |
| cross-heap 里的对象 | 不算 | 不算 |
| 回收器自己的表（根、句柄、队列） | 不算 | 不算 |

`effective` 逐字节准确：对象在分配时计入，在被清扫、被引用计数释放或晋升进跨堆时减掉，搬动不影响。为了让分配不碰共享计数，`Tlab` 在取块和
scope 结束时才上报切出的字节。`Scope::su_current` 会先上报自己的缓冲；**别的**线程上还开着的 scope 从当前块里切出的部分可能还没算进来，每个至多两个块。

该用哪个：

- **计费看 `total`。** 它才是机器少掉的内存。
- **限额看 `effective`，而且要在收集之后看。** 钩子只说明用量过了线，里面还有垃圾：在下一个安全点收集，仍然超限才停程序。
  看 `total` 会误停数据明明放得下的程序：很久没能收集之后，第一次收集完，零星的活对象还占着整块，而整理只挑以前清扫过的块，
  所以 `total` 要到再下一次收集才降下来。
- **评判程序看 `effective`。** 它与块填得满不满无关。
- **两者对比**看碎片。`collect` 之后差距大也可能是备用空块，`shrink` 会还掉。

## 钩子

`Heap::watch_su(编号, 触发条件, &阈值, 钩子)` 把钩子放进堆的函数表（[functable](https://crates.io/crates/functable) 的 `FnTable`），编号由宿主定。
钩子数量不限，用已有的编号再设一次就是替换。触发条件写明看哪个量、等哪种变化；阈值以单元计，可以给一个，也可以给多个：

```rust
// 100 个单元的 50%、80%、100%
heap.watch_su(1, SuTrigger { measure: SuMeasure::Total, edge: SuEdge::Rising }, &[50, 80, 100].map(units), hook);
```

（`units` 代表 `|su| NonZeroUsize::new(su).unwrap()`。）每个阈值各自等自己的变化，互不影响：

| `SuEdge` | 什么时候调用 | 什么时候再次调用 |
| --- | --- | --- |
| `Rising`（上升沿） | 用量从 `su` 以下升到 `su` 或以上 | 降到 `su` 以下之后再升上来 |
| `Falling`（下降沿） | 用量从 `su` 或以上降到 `su` 以下 | 回到 `su` 之后再降下去 |
| `Growth { within }`（增速） | 在这段时间内增长了 `su` 或更多 | 从上次调用时算起又增长了 `su` |

- **上升沿**：设钩子时用量已经到了 `su` 也算，下一次查看时就调用。
- **下降沿**：用量要先到过 `su`。想在两个阈值之间留出距离，就用两个编号：一个 `Rising` 钩子，一个阈值更低的 `Falling` 钩子。
- **增速**：从这段时间里的最低用量算起，精度是时长的八分之一。在 7/8 时长之内的增长一定能看到，跨度超过整个时长的增长一定不算。
  短于 8 ms 的时长按 8 ms 算。停了一阵之后的一次大分配，从停之前的用量算起。

钩子收到 `SuEvent`：编号（`watch`）、是第几个阈值（`level`，按给出的次序从 0 数）、那个阈值是多少单元（`su`），以及触发时的用量。
一次越过多个阈值时，按给出的次序逐个调用，几次调用里的用量相同。几个线程同时越过阈值时，只有一个线程调用。

钩子一直有效，直到被撤掉或堆销毁：

| 要做什么 | 调用 | scope 里能用吗 |
| --- | --- | --- |
| 改一个阈值 | `set_su_level(编号, 第几个, Some(su))` | 能 |
| 撤销一个阈值 | `set_su_level(编号, 第几个, None)` | 能 |
| 撤掉整个钩子和它的全部阈值 | `Heap::unwatch_su(编号)` | 不能：它要释放闭包，所以需要 `&mut Heap` |

`set_su_level(编号, 第几个, Some(su))` 改其中一个阈值并重新开始等；撤销后的阈值不再出声，之后再设 `Some` 就重新生效，
其他阈值不受影响。两者在 `Scope` 上也有，程序运行中就能调。没有这个编号或这个阈值时返回 `false`。阈值的个数在设钩子时定下：
要更多就重新设一次，或者先多给几个再关掉备用。

## 什么时候查看用量

| 时机 | 在哪个线程 |
| --- | --- |
| `Tlab` 取了一个块 | 分配线程 |
| 造了一个大对象 | 分配线程 |
| 用 `charge_external` 或 `charge_held` 记了账 | 记账线程 |
| 清扫结束：`collect`、`collect_young`、`collect_group`、`shrink`、`sweep_concurrently` 的末尾 | 调用它们的线程 |

由此有三点要注意：

- 钩子可能晚到，至多晚一个块能放下的量；大对象和记账则是已经发生了钩子才知道。
- 丢弃 `ExternalCharge` 不会调用任何钩子，`Falling` 要到下一个查看时机才知道。
- `finish_marking` 和 `finish_young` 只是把块交给清扫器。用量随清扫下降，等 mutator 下次取块或 `sweep_concurrently` 返回时才查看。

块内分配从不查看。没设钩子时，每次查看只比一次长度；设了钩子则是几次原子读，`Growth` 还要读一次时钟。

## 钩子里能做什么

钩子**在分配或回收里面**运行，不能使用堆，也不该阻塞：置一个标志，或者唤醒做决定的线程。运行时在下一个安全点处理，那时它持有的东西都挂在根上。
任何分配线程都可能调用钩子，所以闭包必须是 `Send + Sync`。

## 给堆设上限

堆从不拒绝分配，也不会因为到了阈值就自己回收。所谓上限，就是在允许用量**之上**的第一个单元设 `Rising` 钩子（下面另加一个较低的预警阈值），再到安全点做决定：

```rust
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use paragc::{Heap, SuEdge, SuMeasure, SuTrigger, Trace};

#[derive(Trace)]
struct Page([u64; 128]);

/// 宿主给这个钩子定的编号
const USAGE: u32 = 1;
/// 程序可以用多少：64 个单元，8 MiB
const PAID: usize = 64;
/// 48 个单元时预警，超过上限的第一个单元时处理
const LEVELS: [NonZeroUsize; 2] = [NonZeroUsize::new(48).unwrap(), NonZeroUsize::new(PAID + 1).unwrap()];

Heap::new(NonZeroUsize::MIN, |mut heap| {
    let [low, over] = [(); 2].map(|()| Arc::new(AtomicBool::new(false)));
    let flags = [Arc::clone(&low), Arc::clone(&over)];
    // 钩子在分配里面运行：只置标志，每个阈值一个
    heap.watch_su(USAGE, SuTrigger { measure: SuMeasure::Total, edge: SuEdge::Rising }, &LEVELS, move |event| {
        flags[event.level].store(true, Ordering::Relaxed);
    });

    heap.scope(|s| {
        for _ in 0..20_000 {
            let _ = s.alloc(Page([0; 128]));
            // 运行时的安全点：这里除了根什么都不持有
            if low.swap(false, Ordering::Relaxed) {
                // 快用完了：通知买家，或者趁早回收
            }
            if over.swap(false, Ordering::Relaxed) {
                s.shrink();
                assert!(s.su_current().total <= PAID, "还超：中止程序，或者再卖给它几个单元");
            }
        }
    });
});
```

这里有两个细节：

- **先回收，再判断。** 用量里含垃圾。`collect` 还会留下备用空块，它们仍在 `total` 里，所以要么像上面那样调 `shrink`，要么看 `effective`。
- **用量没降下来时要重新等。** 如果用量还在阈值上、程序却继续跑，`Rising` 在用量降到阈值以下之前不会再出声。用新阈值调 `set_su_level`；
  用原来的阈值调，则下一次查看时会再通知一次。

## 从 `set_limit` 迁移

存储单元顶替了 0.7 的字节上限：

| 0.7 | 现在 |
| --- | --- |
| `heap.on_limit(钩子)` 加 `heap.set_limit(Some(bytes))` | `heap.watch_su(n, 触发条件, &阈值, 钩子)`：对 `Total` 设 `Rising`，一个阈值 `bytes / BYTES_PER_SU + 1` |
| 用 `set_limit(Some(bytes))` 重新设 | `set_su_level(n, 0, Some(..))`；用量降到过阈值以下就不需要 |
| `set_limit(None)` | `set_su_level(n, 0, None)` |

旧上限精确到字节，调用一次就不再出声。阈值是整数个单元：`bytes` 不是整单元时先向上取整，否则钩子最多会早一个单元触发。
