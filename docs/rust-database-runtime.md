# 数据库运行时与取号

实施基线为 `cd816a3f57`。本次只支持全新部署。

## 边界与实施顺序

1. 在存储引擎之上增加数据库访问入口，分别持有存储引擎和实例私有的运行时管理器。Directory 继续按名称负责连接准入和删除互斥，连接解析出 OID 后绑定共享句柄。最后一个连接退出不回收号段。
2. 建库事务同时注册固定本地编号的内部 Tablet。建库、删库、启动校验和物理布局读写采用相同的定位规则。存储层仍由实例元数据引导，数据库级状态用普通行提交和恢复。
3. 用同一套有界连续取号算法分配共享目录和库内目录的 OID，保留本地 Tablet 编号与目录 ID 的共用区间。数据库级 RowID 使用独立的分片池。分别验证取号边界、导入、失败、并发和热路径 I/O。
4. 移除序列的独立 Tablet 和专用 WAL。逻辑代次区分 DDL 替换，revision 区分同一代内的并发推进。序列定义保留在目录，持久化行记录可安全恢复的预留边界。普通用户事务回滚不收回已交付的号。未发布的 DDL 状态与事务一起提交或回滚。
5. 运行多库、并发、DROP、缓存失效、故障恢复、全量 SQL 与性能验证。对照组使用相同构建配置的旧版，分别记录取号和端到端测量。

## 实例和数据库的边界

`RowStore` 持有 `DatabaseStore`，后者组合独立的 `Arc<StorageEngine>`、管理器、全局目录取号状态和当前库句柄。存储引擎不持有数据库管理器。全局目录使用 0 号命名空间，适用于建库、角色等跨库共享的对象。普通对象在所属库内分配 OID。表、索引及其本地物理编号沿用同一个有界号码空间，避免两套分配器发出相同本地编号。目录 OID 从 16384 开始，编码为库内计数加 16383。

目录准入负责名称到 DatabaseID 的解析，以及登录与删库的互斥。管理器只按 ID 保存活跃过的数据库。连接绑定一次，目标 Tablet 属于本库时直接借用已有对象。跨库操作按目标高 32 位选择数据库。新库在建库事务里通过未发布根的私有行取号，前台连接不会在提交前绑定它。事务记录待回收项，提交后点查已提交注册行或序列代次，避免误回收保存点回滚恢复的对象。实例关闭随最后一个引用释放状态。

## 行格式和提交边界

数据库内部 Tablet 为 `(u64::from(DatabaseID) << 32) | 1`。实例引导 Tablet 仍为 1。注册本身不建立物理根，建库时实际写入的布局和初始计数使用常规行路径。内部 Tablet 无自身布局，持久业务表的布局从所属库读取，系统全局对象从实例引导 Tablet 读取。启动时用目录枚举验证活动根、布局、序列定义和代次、位置及上下界，拒绝孤立记录。新部署的目录标记为 `pg-catalog-v32`。

| 键（首字节用十进制） | 值 |
| --- | --- |
| 3 + 4 字节本地 TabletID | 物理布局 |
| 5 | OID 计数的排他上界，初始 1，每次预留至少一个 8192 号段，末段截短 |
| 6 | RowID 排他上界，初始 1，上限 2⁶³，预留 65536，按 1024 切分，超大批次直接领取 |
| 7 + 4 字节 SequenceOID | 8 字节代次、8 字节非零修订号、8 字节有符号安全边界、1 字节 is_called、8 字节 WAL 位置标记 |

整数为大端。普通数据库的 5、6 两行随建库写入。全局目录仅初始化 5。事务状态仍使用实例引导 Tablet 的独立前缀。预留提交返回成功前禁止发布新区间。OID 的补段路径冻结可消费游标，防止小请求抢到大批次要用的尾段。RowID 分片按 128 字节对齐，每库首用时按可用 CPU 数量创建 1 至 128 片。空表不引入额外分配器。临时堆表的精确计数以及物理导入镜像上界保持独立。

## Sequence 的三层状态

一个库首次访问序列时分配 64 个分片，每个分片按序列身份找到各自的共享计数器。分片锁只保护对象查找和增删。共享计数器用非零修订号校验读写，短暂置零表示正在发布。补段和 setval 只串行化同一个对象。新建或事务性替换的对象先写入初值，事务私有游标跟踪随后发出的号段，提交时写入最终位置。提交后首次取号才装入共享容器。空闲时保留，删除提交时移除。会话缓存仅保存已经领到的值、剩余量和代次。

- CACHE 1 每次从共享计数器领取 1，CACHE N 一次最多领 N，均不跨越循环边界。正负步长使用加宽的中间值计算。共享余量不足时在会话需求以外最多再预留 32 步，边界处截短。
- 运行中 `last_value` 是最近发给会话的末值。`log_cnt` 是共享层剩余覆盖步数。无事务的系统视图在冷读后复查共享计数器，防止并发首次取号泄漏持久边界。重启丢弃内部余量，恢复时 `log_cnt=0`。
- `pg_get_sequence_data` 的 `page_lsn` 记录预留前观察到的持久 WAL 位置，首次预留前为零。没有独立序列页，不能用这个标记定位行的提交记录。序列的 `pg_class.relfilenode` 为 0。
- `setval` 同步持久化新位置，清调用会话的余量，其他会话已领取的值继续有效。RESTART 等替换为新代次，回滚恢复旧定义。下一次申请前比较代次，防止旧缓存跨越已提交替换。`DISCARD SEQUENCES` 仅清本会话状态。

### 保存点和事务快照

序列代次的生存期由 DDL 决定。事务使用按需创建的私有表，以数据库、序列 OID 和代次为键记录会话已领取的末值。ROLLBACK TO 撤销 DDL 时，元数据行恢复至保存点对应的代次。只要代次仍然存在，先前领取的号码和 setval 的推进或重置就继续有效。举例来说，CREATE 后建立保存点，CACHE 3 的首次 nextval 返回 1。回滚到保存点后，会话继续发放 2 和 3，补段从 4 开始。如果回滚同时撤销了 CREATE，新代次的状态不会提交。普通提交和分组提交都在提交决定前检查元数据行，只写入仍然匹配的私有代次。事务结束时释放私有表。

已发布对象的预留由独立事务提交。即使由同一个会话触发，预留版本也可能比 REPEATABLE READ 的事务快照更新。ALTER、DROP 和 TRUNCATE RESTART IDENTITY 在对象锁保护下核实被替换的代次，使用最新目录快照作为内部元数据语句的冲突检测起点。该语句保留普通写入冲突检测及回滚边界，业务表的事务快照不前移。

查询 `pg_sequences` 时，列定义遵守查询快照，`last_value` 则按 OID 找当前代次。若其他会话刚刚 RESTART 且尚未调用，返回 NULL。调用后显示该代次已领取的末值。取号和 DDL 仍要求锁定的代次精确匹配，旧描述符中的缓存大小和步长不能用于新计数器。

## 恢复和后续扩展

已发布序列首次预留前读取最新已提交行，不能使用调用者的旧快照。持久化成功后才能交付新区间，Checkpoint 不用消费游标覆盖预留上界。实例重启允许跳过内部余量。逻辑导入正常取号，物理导入必须隔离目标写入并推进该库上界。独立恢复和 Fork 需覆盖数据库元数据及同一恢复点的目录、数据和 WAL，还需映射实例级 Tablet 注册和数据库标识。转主须隔离旧主并重放所有已确认预留。当前不引入这些产品入口。

## 操作与验证日志

- 核对开发规范、目录根枚举、连接准入、写入上下文、元数据编码、后台退役及恢复顺序，确认原有 Directory 在连接数归零时移除条目，不能持有跨连接的消费游标。
- 核对原有分片、按目录根预取及序列 KV 安装链路。将布局、目录代次、取号算法和存储集成分开验证。
- 接通目录、SQL 写入和恢复路径。修复首次联调发现的启动校验递归调用、跨库写入路由、同键重建序列的删除顺序及分区身份列描述符刷新问题。移除旧 SET_POSITION 安装器、序列专用 KV 入口、实例级 RowID 投影和冗余目录接口。
- 复现无显式事务读到预留边界的情况，分离运行时读取和启动校验。加入首次取号并发时的二次查找。建立初始上界行并增加缺失 OID、损坏 RowID 的启动拒绝测试。
- 修改原先依赖 pg_class 根的耗尽测试，直接预留到 OID 最后一个可用值之前，验证大请求失败后重启仍可发放最后一个值，再次重启能识别耗尽。
- 在隔离副本中分别允许过短 OID 号段、丢弃 OID 补段失败前的尾段、允许单个 RowID 重叠。最后一项暴露了仅检查多值重叠的缺口，补充只重叠一个值的测试后，三个变异均被检出。
- 首轮将显式 TIME 和 TIMETZ 参数在 Parse 阶段拒绝，导致带类型的 NULL 绑定回退。审查后恢复 Parse 和 Describe 的类型解析。文本和二进制 NULL 均可绑定，尚无标量解码器的非空参数在 Bind 阶段返回 0A000。
- 对照原版与新版的热点、独立序列和 DML。复测较大缓存 UPSERT 的波动及 DROP 后磁盘差异。详见[取号性能与内存报告](rust-database-allocation-benchmarks.md)。将并行开发分支中须同步生效的接口、实现、调用者和预期结果合为一次切换，保留单独的前置、测试、清理和测量提交，核对重排前后 Git 文件树。

## 验证

### 首轮重构（8fb0a00637）

Linux x86_64，Rust 1.100.0，本地 NVMe 数据目录。使用新建实例。存储和 SQL 性能样本取自协议修复前的 release。修复后 release 的 SHA-256 为 `af1e9dbde5d4866ef413ffd0c4e6b78c037a1438be9f3833d9075c1fc301c1d4`。比对 1,346 个 Rust 构建输入文件，快照与首轮源码仅一行注释和两处测试断言不同。

| 校验 | 实际结果 |
| --- | --- |
| catalog、catalog-storage、ddl、engine、row-store、sql、storage-row、transaction | 235 项通过。两个默认忽略的基准另行执行成功 |
| engine、kv、server 复跑 | 76 项通过，其中 54 项与上一组重叠。含多实例隔离、保存点回滚及提交后对象数 |
| 全量 pgtest | 最终 release 以 6 个 worker 运行 1,804 项，全部首次通过，无跳过、重试或启动失败，用时 126.393 秒 |
| 内存热路径 | 同一库各 32 次 OID、RowID、Sequence 缓存取号，提交版本、WAL 末端、KV begin 及快照计数均不变。补段会推进版本。同步 WAL 测试 512 次单号申请产生 271 字节，512 次 256 连号产生 542 字节。这里比较精确计数和号段机制，不用它推算旧版整库收益 |
| 恢复和维护 | 9 个启动点、6 个建库点、5 个删库点、11 个序列或自增 DDL 各 3 个决策点，共 53 个中断点全部通过，另验 WAL 独立重放。早期 release 验证 100 次定时启动中断。引擎测试覆盖 Checkpoint、Flush、Compaction 和物理回收 |
| 并发 SIGKILL | 2 库 4 会话 3 轮，最终构建共确认 5,355 组未提交行的 RowID、递增和递减序列值。重启后行均回滚，下一批在旧号段之外，回滚 DDL 的 OID 未复用 |
| 接口与协议 | 18 类行键、二级回表、psql 元数据、COPY、目录格式和跨库登录均通过。系统默认 Python 3.8 无法解析 catalog_isolation 的组合上下文，用 Python 3.11 和 libpq 18 对照独立 PostgreSQL 19beta2，重绑、序列依赖、取消结果一致。libpq 19 的协议扩展探测仍不兼容，未将它计为通过 |
| PostgreSQL 序列对照 | 核对多会话缓存、setval、循环与 RESTART。独立分区实验中回滚后原会话从缓存得到 2，提交新代次后等待者得到 202，修改者继续领取 201。私有 DDL 的 log_cnt 和物理文件号区别见上文 |

复现命令如下。故障注入脚本要求以 `server/catalog-test` 特性构建的独立二进制。普通构建、注入构建和基准数据均使用各自目录。

```sh
cargo test --locked --offline --tests -p engine -p transaction -p catalog -p sql -p ddl -p row-store -p storage-row -p catalog-storage
cargo test --locked --offline --tests -p engine -p kv -p server
cargo test --locked --offline --tests -p engine -p kv -p server -- --ignored --nocapture
go -C tools/sqltest run . --test-root ../../tests/pgtest -j 6 --seekdb "$RELEASE" --run-dir "$RUN"
python3 tests/recovery/allocation_crash.py "$RELEASE"
python3 tests/recovery/catalog_crash.py "$HOOKS" --databases-only
python3 tests/recovery/catalog_crash.py "$HOOKS" --sequence-decisions-only
python3 tests/recovery/catalog_isolation.py "$RELEASE" "$PG19_DSN"
```

### 审查后复验（860835b0e8）

先在 8fb0a00637 上复现，再分别修复内部元数据写入的快照、私有序列的保存点回滚、旧快照下的序列显示和带类型的 NULL 绑定。新增三组 pgtest、分组提交重启测试及扩展协议检查。逐文件比对 1,346 个 Rust 构建输入，和提交一致。release 的 SHA-256 为 `33b32485261456601bd39d92dfefc762bd44c85f6f171d5fcf13ec8394bc5836`。

| 校验 | 实际结果 |
| --- | --- |
| Rust | engine、transaction、catalog、sql、ddl、row-store、storage-row、catalog-storage、server 和 kv 共 258 项通过，0 失败。另跑两个基准。对改动文件执行 rustfmt 检查仍有格式差异，未做整文件重排 |
| 全量 pgtest | 6 个 worker 两轮各 1,807 项通过，无跳过，分别耗时 149.903 秒和 132.861 秒。首轮 `ddl.rename_relation`、次轮 `ddl.trigger_cascade_replaced` 各重试一次。交叉轮次和各自独立重复 12 次均首次通过。运行器未输出首次错误详情，原因未确定 |
| 修复前后对照 | `recovery.sequence_savepoint`、`recovery.sequence_repeatable_read`、`concurrency.sequence_snapshot` 在原版分别触发 23505、40001、XX000。新版三例和相邻 12 例均首次通过。普通行仍能重复读到 10，并发更新后写入返回 40001，回滚后读到 20 |
| PostgreSQL 对照 | Python 3.11、libpq 18 连接独立 PostgreSQL 19beta2。12 个正负步长序列交替使用 CACHE 1、3、32，固定种子 6448，组合测试新建、重置、嵌套保存点、setval 和再次取号。1,656 条语句的结果一致。另验同步和分组提交后重启 |
| 中断恢复 | 启动、建删库和序列 DDL 的 53 个中断点及独立 WAL 重放均通过。2 库 4 会话 3 轮 SIGKILL 共确认 1,260 组取号，恢复后未复用。另验行键、18 类键值、psql 元数据及 COPY |
| 协议和目录 | `catalog_isolation.py` 和 `native_server.py` 的 run_catalog_format、run_database_login、run_extended_protocol 通过。TIME 和 TIMETZ 的文本和二进制 NULL 绑定成功，非空参数返回 0A000 |
| 取号复测 | 两个默认忽略的 Rust 基准均通过。512 次单号和 512 次 256 连号分别产生 271 和 542 字节 WAL。运行 `database_allocations.py --trials 1` 的 18 组负载，重启核对 99 个序列和 12 张表。与其他测试并行运行，仅检查行为和计数，不据此比较吞吐 |

### 下游回归申请

检查 `seekdb_test` 的 `a1474a517`，包括 `singlejob/mysqltest/cases/database/t/database_create.test`、`database/t/database_drop_use.test` 和 `auto_inc/t/auto_increment.test`。这些场景依赖 C++ MySQL 服务、租户、USE 及 NO_AUTO_VALUE_ON_ZERO，无法覆盖 Rust PostgreSQL 服务的目录、数据库准入和 Sequence。未改动这些断言。申请跳过该流水线，以 Rust pgtest、PostgreSQL 对照和上述故障注入覆盖本次变更。未运行下游流水线，尚待维护者确认，不能据此推断 MySQL 兼容性。
