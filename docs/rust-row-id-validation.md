# Rust 隐藏 RowID 的分配和验证

## 作用范围

永久表没有用户主键时，行写入通过 `StatementWrite::reserve_row_id()` 或
`reserve_row_ids(NonZeroU64)` 取号。后者返回连续的半开区间。整数范围为
`1..=i64::MAX`，独立号段之间允许空洞和乱序。只承诺同一 Tablet 内唯一。
寻址需要 TabletID 和 RowKey，RowID 本身不能指明版本、分区或数据库。
带主键的 INDEX 表无需在此空间取号。分区父表的虚拟列不能充当叶表物理键。

临时堆表继续通过 `reserve_temporary_row_id(tablet)` 精确分配本地位置。
Catalog 的根计数器、OID 的有界批量预取和允许回退的 SQL Sequence 分别保留
各自的持久化协议。TxID 和 ObjectID 的排序与恢复约束也独立于 RowID。
`RangeAllocator` 只要求调用方在返回区间前持久化上界，并拒绝重叠及短区间。
只有允许空洞与跨分片乱序的命名空间才能复用整个算法。

## 三级号段

| 层级 | 规则 | 代价 |
| --- | --- | --- |
| 持久化预留 | 默认 65,536 个，超大请求按需扩容，到达末尾时截短 | 每次预留一次独立的元数据提交 |
| 实例内切分 | 每个分片最多领取 1,024 个，单次请求达到 1,024 时直接切取 | 仅补段和大批量切取持有分配池互斥锁 |
| 分片消费 | 启动时按可用 CPU 数分配 1 至 128 个分片，首次消费才领段 | 每片对齐 128 字节，线程路由提示仅首次计算，原子 CAS 同时消费一个或多个号码 |

`rust/engine/src/tablet/ranges.rs` 管理号段和分片。发布新块先移动游标，再以
release 写入新上界。消费者 acquire 读取上界，即使组合了旧游标和新上界，
旧游标也无法再次通过 CAS。耗尽、持久化失败或连续区间过短均不会发放部分结果。
普通缓存命中不打开事务、不写 KV 或 WAL。不同批次之间不能用号码推断插入顺序。

## 恢复与导入

- `rust/engine/src/tablet/sequence.rs` 在补段时读最新已提交快照。bootstrap Tablet
  元数据 `InstanceRowIdBound` 使用独立标签 128 和 ID 0，存放 8 字节大端排他上界。
  正常空实例从 1 开始。显式上界合法范围是 2 到 2⁶³，删除、错长度和越界值会被拒绝。
- 元数据通过常规行 WAL 和 checkpoint 恢复。独立提交成功后才给写入者返回号码。
  回滚不会收回已发号码。重启丢弃内存段，并从已重放的持久化上界重新开始。
  不能用当前行最大值代替上界，表重写、回滚和删除可能使这个最大值下降。
- 整实例备份必须包含 bootstrap Tablet 及匹配的 WAL。接收端必须完成恢复并隔离旧主写入后
  才能切换为可写，不能沿用来自其他时间线的缓存。测试覆盖独立目录从完整 WAL 重放后
  首次分配。在线主备协调、分叉时间线合并和跨节点强一致提升不在现有引擎测试范围内。
- 逻辑导入重新取号。未来接入单 Tablet 物理导入时，应先隔离目标 Tablet 写入、排空在途批次，
  再用 `StorageEngine::advance_hidden_row_ids(imported_max, deadline)` 推进到所有导入版本
  （含历史版本）之上，成功后才允许发布。函数先保证上界持久，再抬高所有分片及池游标。
  目标在途批次须由导入调用方排空。当前没有跨实例单 Tablet 生产导入入口。
- 同实例 Fork 可继承已持久化号段覆盖的行键，分支使用各自的 TabletID。
  独立实例 Fork 中相同整数可能对应不同分支的行，合并前必须重新分配或显式检查冲突。

## 验证记录

Linux x86_64，Rust 1.100.0，独立构建目录，数据目录位于本地 NVMe。
以下是取号路径的验证，工作树还包括并行开发的其他模块。

```sh
cargo test --locked --offline -p engine -p transaction -p storage-row
cargo test --locked --offline -p engine --test lifecycle idle_tablets_do_not_grow -- --nocapture
CARGO_PROFILE_RELEASE_DEBUG=0 cargo test --release --locked --offline -p engine --test lifecycle benchmark_hidden_ids -- --ignored --nocapture
```

- 引擎、事务与存储行测试共 77 项通过。分配器测试在 1、3、16 个分片下各用 12 个线程，
  每线程混合请求 8,000 个区间，排序后验证互不重叠。另覆盖失败重试、不回退、缓存作废、
  签名整数末尾的超大请求失败后仍可消费最后两个号码，以及元数据校验。
- 生命周期用例覆盖私有 DDL 回滚、命中缓存时 WAL 不增长、checkpoint 后重开、
  独立 WAL 重放及导入上界。另起子进程取 70,000 个号码再取一个单号，保持语句打开，
  直接退出进程。重开时验证只读事务不能取号，写事务跳过未用尾段。隔离的分配器源码副本删除分片的 `fetch_max` 后，
  `advance_skips_cached_ranges_and_cannot_rewind` 如期失败，原版三个分配测试均通过。
- `idle_tablets_do_not_grow_the_hidden_id_allocator` 在创建 4,096 个空 Tablet 前后各取
  16,384 个号码。两批连续，第二批没有增加 WAL。16 个分片的分配器结构及其堆上分片
  合计均为 2,088 字节。测量范围不含内存分配器元数据、线程 TLS、Tablet 的目录或其他引擎内存。

### 取号微基准

在全新独立目录中比较保留的精确 Tablet 计数器与实例取号器。各运行 512 次调用，
含首次持久化预留。WAL 字节为测试前后 durable LSN 之差。

| 取号方式 | 每次个数 | 纳秒 / 调用 | 纳秒 / 号码 | WAL 字节 |
| --- | ---: | ---: | ---: | ---: |
| 精确 Tablet 计数器 | 1 | 225628.1 | 225628.1 | 144384 |
| 共享实例号段 | 1 | 178.0 | 178.0 | 282 |
| 精确 Tablet 计数器 | 256 | 206631.5 | 807.2 | 144384 |
| 共享实例号段 | 256 | 836.3 | 3.3 | 564 |

这是一轮本机测量，包含冷启动同步提交的影响。每组 WAL 字节数反映 512 次、1 次或
2 次独立元数据提交。该结果无法直接推算整条 SQL DML 吞吐，也不衡量二级索引和数据行的 WAL。
