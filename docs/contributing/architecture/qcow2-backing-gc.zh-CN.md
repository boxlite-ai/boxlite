# QCOW2 backing 依赖索引与 GC

**Issue：** ENG-2807
**状态：** 已实现

BoxLite 将每个 QCOW2 文件的直接 backing 关系存入 SQLite。创建或发布磁盘时，先写入 `intent`；文件就位后再改为 `committed`。日常删除和 GC 查询该索引，不再遍历 Runtime 中所有 QCOW2 header。

## 为什么需要依赖索引

克隆基础盘可能依赖源 Box 的快照，而源 Box 和克隆的 overlay 又都依赖克隆基础盘：

```text
source/disks/disk.qcow2 ─┐
                         ├──> bases/A.qcow2 ───> source/snapshots/S1/disk.qcow2
clone/disks/disk.qcow2 ──┘
```

如果先删源 Box 目录，可能在 `A.qcow2` 仍被克隆使用时删掉 `S1`。`base_disk_ref` 只表示 Box 对基础盘的逻辑所有权，不能表示所有文件之间的依赖。

## 持久化数据与存量兼容

Schema v12 增加：

- `backing_dependency(child_path, backing_path, state)`，`state` 为 `intent` 或 `committed`。
- 持久化就绪标记 `backing_dependency_state.initialized`。

新数据库和 v11→v12 migration 都将 `initialized` 设为 `0`。在普通清理逻辑使用索引前，`RuntimeImpl::initialize` 会调用 `BaseDiskManager::initialize_backing_dependencies`：

1. 标记为 `0` 时，仅在这次首次启动回填中，遍历 Box 下 `disks/`、`snapshots/` 和 `bases/` 顶层的 QCOW2 文件，读取 header 并收集直接依赖边。
2. 在一个 SQLite transaction 中替换索引内容并把标记改为 `1`。若 Box 磁盘或已注册基础盘的 header 损坏，或 backing 路径无法解析，transaction 不提交，标记保持 `0`，依赖操作 fail closed。`bases/` 顶层未注册且不完整的文件只有在没有其他已扫描边指向它时，才会作为尚未发布的孤儿忽略。
3. 标记已经为 `1` 时，不再全盘扫描。启动只恢复遗留 intent（按需核对对应 child 的 header），并清理 child 文件已不存在的边。

这个标记表示存量磁盘已经完成回填。首次扫描失败会在下次启动重试，不会把不完整索引误标为可供纯数据库查询。

## 两阶段更新依赖边

`BackingDependencyStore` 管理依赖写入协议：

- `begin(child, backing)` 在创建新 child header 或发布暂存 child 前写入 intent。intent 同样算作引用，操作期间不会误回收 parent。
- `retarget(intent, final_child)` 在克隆暂存目录移动到最终 Box 目录时更新 child 路径。
- `commit(intent)` 在一个 transaction 中替换该 child 之前的 committed 边，并将 intent 标记为 committed。
- 只有确认 child 没有发布时，操作才能调用 `cancel(intent)`。
- Runtime 重启后，child header 与 intent 一致则提交；child 缺失或不匹配则取消。header 无法读取等不确定情况会 fail closed。

`begin`、`retarget` 和 `commit` 写入使用 SQLite `synchronous=FULL`。断电后不会出现 child 已落盘但 intent 记录丢失的情况。

该协议覆盖 rootfs COW、快照创建/复制/恢复、克隆 overlay 创建以及基础盘 fork/copy。克隆 intent 会跨越暂存阶段，在 Box metadata 持久化后提交。

## 删除与 GC

`SnapshotManager::remove` 通过 `has_dependents` 查询 SQLite，再决定能否删快照。`BaseDiskManager::try_gc_base` 也从数据库检查依赖，并从索引取候选基础盘的父边。Runtime 删除 Box 时从索引查询外部引用，不需要逐个打开 QCOW2 header。

`gc_orphans` 仍会列举 `bases/` 文件，以发现没有数据库记录的孤儿候选；它使用索引中的 backing 路径和基础盘记录判断候选是否仍被引用。删除某一个基础盘前，`try_gc_base` 仍保留完整 backing 链校验作为定点安全检查；这不是 Runtime 范围的全盘 header 扫描。

child 文件或目录删除后会清理对应行。如果进程在文件删除后、清理数据库行前退出，启动时会 prune 失效边。遗留 intent 在启动恢复完成前仍保护 backing。

## 验证

`db/backing_dependency.rs` 的单测覆盖存量关系首次回填、intent 恢复以及扫描不完整时 fail closed。磁盘和快照测试覆盖删除与 GC 路径。可运行：

```sh
make test:unit:rust FILTER=db::backing_dependency
make test:unit:rust FILTER=disk::
make fmt:check:rust
```
