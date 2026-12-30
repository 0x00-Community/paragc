# 测试与 Miri

## 测试文件

| 文件 | 覆盖 |
| --- | --- |
| `tests/gc.rs` | 私有堆：存活、析构计数、多线程、大对象、深结构、并发标记与清扫、疏散、年轻回收、引用计数、收缩、串行析构 |
| `tests/weak.rs` | 各种回收下的弱引用、并发标记期间的读屏障 |
| `tests/word.rs` | `WordSlot` 经历完整、年轻、并发回收 |
| `tests/handle.rs` | Handle：各种年轻回收模式下对象在它下面搬动、老对象不经屏障持有、表项重用、并发标记、id 变回 Handle |
| `tests/scope.rs` | 嵌套 scope：在 scope 里回收、在两个小 scope 之间把对象带出去 |
| `tests/image.rs` | 文件里的堆：写出、由别的进程打开、映射到别的地址、损坏或类型不符时拒绝；fat 指针 |
| `tests/ephemeron.rs`、`tests/snapshot.rs`、`tests/storageunit.rs`、`tests/external.rs` | ephemeron、快照、存储单元、堆外计入的字节 |
| `tests/leaks.rs`、`tests/liveness.rs`、`tests/barrier.rs`、`tests/out_of_memory.rs`、`tests/threads.rs` | 不泄漏、不丢活对象、写屏障、内存或线程不够 |

README 的验证表列了每一条测试和它检查什么。`Scope` 上的两个 `compile_fail` 文档测试检查借用规则：回收之后还用
`ScopeLocal`，以及把一个堆的对象写进另一个堆。

## 怎么跑

```sh
cargo test --test gc -- --exact <name>
```

要用到别的进程的测试，会把自己的程序再启动一次，任务写在环境变量里（`tests/image.rs`）。

## Miri

每条测试也在 Miri 下跑，Stacked Borrows 和 Tree Borrows 各一遍（`cfg(miri)` 下缩小规模）：

```sh
MIRIFLAGS="-Zmiri-permissive-provenance -Zmiri-ignore-leaks" cargo +nightly miri test --test gc -- --exact <name>
MIRIFLAGS="-Zmiri-permissive-provenance -Zmiri-ignore-leaks -Zmiri-tree-borrows" cargo +nightly miri test --test gc -- --exact <name>
```

- Miri 不能映射文件，文件里的堆的测试（`tests/image.rs`）在它下面跳过。
- 要 `-Zmiri-ignore-leaks`，因为 crossbeam-epoch 的全局回收器退出时还拿着延迟释放的垃圾。
- 4 个回收线程时 Stacked Borrows 会在 crossbeam-epoch 内部报违规，所以 Miri 下测试用 2 个。少数并发测试在 Stacked Borrows
  下仍会碰到它，在 Tree Borrows 下干净。
