# Rust 主键重构的实施与验证记录

范围是新部署的 Rust PostgreSQL 服务。实现从 `a9b36e9500` 的代码开始，设计讨论基线为 `38372807a9`。参见[决策与演进边界](rust-row-key-design.md)、[号段、空间和 WAL 测量](rust-row-id-validation.md)和[编解码与索引微基准](rust-row-key-codec-validation.md)。

## 操作日志

以下按依赖归并操作和原因。每一步的文件、理由和验证命令或结果保留在提交记录中。可在本分支上运行 `git log --reverse --stat 38372807a9..HEAD` 查看逐次变更。

| 阶段 | 操作与原因 | 对应提交或证据 |
| --- | --- | --- |
| 基线 | 阅读 Rust 重构指南及仓库规则，审计目录、数据键、二级项、MVCC、取号、DDL、读写计划和恢复调用方。保留旧服务二进制和独立目录，用于区分原有问题和回归 | `9b00020c80`、`1af2e432da` |
| 行格式 | 统一分量比较、还原和范围端点，按主键声明顺序组装键。用内联短键保留整数路径，把变长定位符传给回表、位图、外键和锁，避免截断或错取同前缀记录 | `0beae6af46`、`11501aa2f0`、`07725d4986`、`f36254425a`、`753a1f5d5e` |
| 号段 | 剥离永久表的逐 Tablet 取号状态，先持久化独立上界，再分片领取和消费。模拟并发、边界、未完成事务、导入、掉电和 WAL 回收以检查安全性 | `a0a0323bad`、`8edcc80590`、`a4c339866a`、`ef2a2a9cf1`、`9aa12ca0d9` |
| 目录 | 即时主键的目录对象引用主表，清理旧独立根。测试建表、重写、挂接分区、主键增删、采用现有索引、回滚和恢复。校验非默认顺序和类型运算符类，避免错误采用索引 | `ea68846dbb`、`d3aa10073e`、`b2e7cdff67`、`12a0f3f875`、`177586591b`、`f4774a3933` |
| DML | 将声明键传给冲突探测、参数化查询、视图和分区。按实际叶表和完整键定位，普通更新跳过未受影响的索引。用缺失索引测试区分无关列更新和必须回滚的写入 | `71ce23c86a`、`05520b0626`、`b9ae9cd883`、`4150b5b690` |
| 复杂键 | 对比 SQL 和字节顺序，处理相等但显示不同的数值、浮点、时间、JSONB 和数组。重启后检查枚举插值与命名记录，防止归一化相等的键重复 | `9fca519db5`、`594b52bf7d`、`7cc9e08707`、`5d9ecb37c3`、`f316189c55` |
| 查询计划 | 首次全量 pgtest 在开发中的构建上通过 1741/1778。对失败项复跑原版和新构建。发现规划器把独立索引清单当成所有索引，遂分离目录可见性与写入目标。补回排序、前缀、点查、位图、参数化连接和 EXPLAIN，消除聚簇探测的二次取行 | `1980739eaf`、`85ceb7da2b`、`a1c2631842`、`cdfb49b03f`、`b40fcf4da9`、`fbffc80231` |
| 运行验证 | 在单独数据目录中执行索引、锁、事务、DDL、恢复以及宽键读写。杀掉持有未完成事务的实例，只替换旧快照的行 WAL 后重放，检查键、索引和号段。先测单个组件，再交替执行相同的 SQL 工作负载，核对行数和载荷 | `b838cf1c52`、`72cef19831`、`da18f0930e` 及两份测量记录 |
| 集成 | 恢复整数缓存点查，修复域数组类型传递、聚簇采样和空输入计划。复用非唯一项的整数后缀，并使自定义回填保留编解码器的完整输出 | `b70780f1d3`、`a733e0fe71`、`720701a484`、`abb5badb96`、`7e340e1e1b`、`4308da15de` |
| 最后复核 | 将排序对照、CPU 计量、目录检查和主键故障注入固化为可复跑的脚本。检查 17 个包、完整 SQL 用例、两版恢复与下游适用条件，核对源码和最终部署包构建输入 | `1f1fae3cc2`、`3f25dfe295`、`459b5ccf66`、`e22c1747ea`、`ef8bbbf79a` |

## 验证

### 版本和运行方式

产品代码提交 `7e340e1e1ba5bddbc1b8ac2c90ff3c659d8cedf6` 完成了整数索引项去重。将该提交的 `rust/`、`Cargo.toml`、`Cargo.lock` 和 `rust-toolchain.toml` 从 Git 归档读取，与构建目录的 1,346 个文件逐字节对比，全部一致。正常 release 二进制 SHA-256 为 `d43a9852bbd3bb314b085f4005aac29c1b4273a116e6acec99c88189e620f440`。独立的数据目录和临时 PostgreSQL 19beta2 实例只用于测试。

本节首次验收的产品代码为 `4308da15de7345daae9a9a18bd8dabb2f5f24058`。重新比较同样范围内的 1,346 个文件，零差异。最终正常 release 二进制 SHA-256 为 `39e221544e0d60e38564b5a1bef55f2e70be3c5c62942bf44b694bb07c34dec7`。首次验收结果截至 `274461a9ae`。其后关于 SQL 行定位的变更和复测见文末。

Linux x86_64，仓库固定的 Rust 工具链。调试构建使用 `CARGO_PROFILE_DEV_DEBUG=0`、`CARGO_PROFILE_TEST_DEBUG=0`、`CARGO_INCREMENTAL=0`。每轮使用独立数据目录，测试程序以绝对路径指向对应的二进制。调试构建的触发器递归测试在原版和新版均可能耗尽默认线程栈，复测时设置 `RUST_MIN_STACK=33554432`，保留 SQL 错误断言。

```sh
cargo build --locked --offline -p server --bin seekdb
RUST_MIN_STACK=33554432 RUST_TEST_THREADS=8 cargo test -j 4 --locked --offline --no-fail-fast -p sql -p row-store -p executor -p codegen \
  -p row-format -p storage-row -p transaction -p engine -p catalog -p ddl \
  -p catalog-types -p values -p sql-types -p json -p storage -p binding -p charset
cargo test --locked --offline -p engine --test lifecycle benchmark_hidden_ids -- --ignored --nocapture
RUST_MIN_STACK=33554432 go -C tools/sqltest run . --test-root ../../tests/pgtest \
  -j 10 --run-dir "$RUN" --seekdb "$NEW"
python3 tests/recovery/postgres_copy.py "$NEW"
python3 tests/recovery/row_keys.py "$NEW"
python3 tests/recovery/row_key_types.py "$NEW"
python3 tests/recovery/psql_metadata.py "$NEW" "$PSQL18"
python3 tests/recovery/catalog_isolation.py "$NEW" "$DISPOSABLE_PG19_DSN"
python3 tests/recovery/catalog_types.py "$NEW" "$DISPOSABLE_PG19_DSN" --indexes-only
python3 tests/recovery/catalog_crash.py "$NEW" --timed-only

# HOOKS 指向单独启用 catalog-test 特性的二进制
cargo build --release --locked --offline -p server --bin seekdb --features server/catalog-test
python3 tests/recovery/catalog_crash.py "$HOOKS"
python3 tests/recovery/catalog_crash.py "$HOOKS" --primary-keys-only --all-ddl
```

### 关键场景

| 目标 | 在 tests/pgtest/cases 中的用例及判据 |
| --- | --- |
| 主表顺序与唯一性 | `index.clustered_keys`、`index.primary_parameters` 和 `ddl.enum_primary_order` 验证主键顺序不同于列顺序、参数化读写、等值冲突与枚举插值 |
| 变长回表 | `index.variable_locators` 在 300 字节公共前缀上比较顺扫和索引结果，检查 INCLUDE、表达式、部分索引、改键、回滚、重启和不投影主键的视图 |
| 事务可见性 | `index.clustered_recheck` 检查级联、延期冲突及旧快照。`concurrency.composite_row_lock` 与 `concurrency.partition_lock_identity` 检查锁冲突和叶表身份 |
| 行身份 | `ddl.view_ctid`（后续更新为 `ddl.view_rowid`）验证聚簇表没有 ctid，以及移除主键后重启和普通更新沿用原位置。`recovery.hidden_identity` 检查改组、截断和中断写入 |
| 目录演进 | `ddl.primary_index_order`、`ddl.record_primary_rewrite`、`ddl.named_index_classes` 和 `ddl.builtin_index_classes` 检查排序、类型变更引起的碰撞和目录元数据 |
| 计划 | `dml.merge_inheritance`、`dml.self_membership_points`、`dml.partition_worker`、`dml.clustered_inheritance` 检查归并顺序、重复与不存在的点、分区和继承 |

### 运行结果

- 中间调试版第二次全量运行通过 1,783/1,792。九项失败分别为四项域数组、两项分区采样、两项空输入计划和一次端口占用。修正后原断言均通过，最后的两组定向回归合计 80/80。覆盖的改动包括 `720701a484`、`abb5badb96`、`b70780f1d3`、`a733e0fe71` 和 `7e340e1e1b`。覆盖路径原本可能抢先选择聚簇索引游标，保留紧凑点查后，重映射操作符的 SQL 单测也通过。
- 首次完整 release 验证运行所有 pgtest，**1,796/1,796 通过**，耗时 2 分 9.838 秒。跳过、中断、未跑、启动错误和重试均为零。分区及聚簇表的采样使用可重复的扫描位置，未新增 SQL 可见行号。
- 独立验证通过 COPY、行 WAL 重放、Sequence WAL 及 5 轮各 20 次启动中断。使用 PostgreSQL 18 客户端和对应 libpq，`psql_metadata.py` 在重启前后均通过，含主表、主键、二级索引和分区的目录描述。新旧版均通过对照 PostgreSQL 19beta2 的 `catalog_isolation.py`，覆盖重新绑定、依赖检查、保存点、阻塞及取消。
- `row_key_types.py` 对 18 种类型以未建索引的副本列建立独立排序参照，SIGKILL 后验证正序、逆序、文本值和整数二级索引回表。覆盖时间日期、网络地址、位串、点、范围、整数向量、UUID、INTERVAL、LSN、MONEY 和 JSONB。域数组另由 `ddl.domain_array_primary` 检查数值精度、约束及重启前后冲突。
- 两版各三轮 DML 和每种表 15 次 DELETE CPU 复测均通过结果校验，详见[最终数字与口径](rust-row-id-validation.md#整数定位符去重后复测)。另对同一行分别构建唯一及非唯一索引项，并按实际回表接口解码，见[微基准](rust-row-key-codec-validation.md#紧凑整数定位符去重)。

### 最终产品代码验证

最终 17 个 Rust 包的测试一次完成，615 项通过、无失败。默认忽略的取号微基准单独执行并通过，512 次单行和批量取号的 WAL 分别为 282 和 564 字节。此前共享构建输出的两次编译互相替换依赖，导致 binding 和 ddl 的文档测试找不到构建产物。最后一轮在构建完成后统一运行，包含这两组文档测试。早期并发环境下有一次事务超时用例未在一秒内完成准备，原二进制串行复跑 24/24 通过，最后一轮也通过。

在 `4308da15de` 上重复全量 release pgtest，**1,796 项全部通过**，耗时 2 分 52.66 秒，零跳过、零重试、零启动错误。再次通过 COPY、独立行 WAL 重放、18 类键值恢复、Sequence WAL、100 次启动中断、PostgreSQL 18 元数据、PostgreSQL 19beta2 并发对照，以及四张索引目录的 242 条记录对照。复查 18 项原生服务场景的结果与前一版一致。限制在 CPU 0–3 上将提交测试增至 15 轮，原版和最终版各 45 张表均通过重启校验。详见[最终测量和 TEXT 删除延迟分析](rust-row-id-validation.md#最终回填修复后扩大样本)。

### 回填校验和故障注入

`independent_index_builds_reach_backfill_before_either_commits` 在并发建索引完成后发现一个不一致。自定义回调丢掉了刻意生成的零长度值，存储层因而写入额外的主键副本。查询仍能正常回表，完整性校验则按重新计算的索引项发现差异。独立复跑三次均失败。`4308da15de` 让自定义投影返回整个 IndexRow，测试保留了原有逐字节校验并通过。普通 SQL 建索引一直走完整投影，故障注入与性能测试使用的路径没有变化。

带故障注入的构建基于 `7e340e1e1b`。原套件和 `e22c1747ea` 新增的主键专项测试均使用此构建。在 `catalog_crash.py` 中先完成干净提交以获取预期快照，再从独立目录逐一中断元数据操作、重写、持久化和发布。每次重启均核对新旧快照中的目录和数据，随后通过新建表读写验证服务仍可用。以下 192 次中断均通过。

| 变更 | 注入点数 | 额外检查 |
| --- | ---: | --- |
| 主键转隐藏键 | 30 | 两行各重写一次 |
| 隐藏键转主键 | 38 | 旧记录可读 |
| 单条 ALTER 替换主键 | 57 | 两行仅重写两次 |
| 已有二级索引，改用复合主键 | 67 | 优先使用索引查询，更新键后验证旧值消失及新值回表 |

通用 `catalog_crash.py` 也完整通过。此轮在增加专项入口前启动，用的是当时的 113 个 DDL 场景，共 1,175 次注入。另通过了 7 个启动中断点、建库和删库共 11 个中断点。最后以固定顺序连续执行建表、建唯一索引、改列类型、截断和删表，逐一中断直到每个动作的持久化边界，分别验证了 66、16、18、12、77 次崩溃。专项和通用测试有重叠，不将两者视作互不重复的覆盖点。

### 未通过的兼容性检查

- 原样运行 `native_server.py` 在登录时的时区断言停止。分别用独立实例执行 18 个场景，新版和原版各通过相同的十项，含行锁、并发客户端、目录争用、预备语句、扩展协议和重写。两版共同失败的八项为 `local_login`、`password_login` 的 +05:45 输出，`text_restart`、`streamed_lobs`、`utf8_collations` 的 bit 转 bytea，`c_ordering` 的 CONVERT 错误码，`catalog` 的 stavalues1 类型，以及 `error_fields` 的 TIME 24:00 断言。未放宽预期。
- PostgreSQL 13.22 客户端在权限查询 `\dp demo` 遇到字符串拼接重载歧义，19beta2 客户端在协议协商时停止。新旧版均如此。PostgreSQL 18 的成功结果仅适用于实测组合。
- `catalog_types.py` 对照 PostgreSQL 19beta2 时，两版在 pg_type 的 XML 分类首次出现差异，服务返回 N，参照为 U。为单独验证受影响的部分，按原脚本选择相同列并以 OID 对齐，比较 pg_am、pg_opfamily、pg_opclass、pg_amop。最终版分别有 7、58、72、105 项，所选字段均匹配参考实例，新增 10 项运算符族和 8 项运算符类。完整的类型目录兼容性测试仍未通过。

### 下游回归决定

检查了 `seekdb_test` 的 `a1474a517`，涉及 `singlejob/mysqltest/cases` 下的下列场景。

- `partition/t/no_primary_key_partition_table_lookup.test` 关注无主键分区表回表。
- `create_table/t/tc_column_primary_key_string.test` 和 `create_table/t/tc_column_primary_key_number.test` 关注不同类型的主键约束。
- `number/t/ix_index_decimals.test` 与 `storage/t/add_index_on_char_type_column.test` 关注数字与字符索引。

这些用例的 MySQL 协议、DDL 和产品断言保持原样。本次未改 C++ MySQL 服务或相应桥接层，现有下游作业无法直接选择本次 Rust PostgreSQL 独立服务的物理行键实现。申请由维护者确认跳过这批 MySQL 作业，依据是同一 Rust 服务上实际执行的 pgtest、WAL 恢复和 DML 对照。该申请尚未获批，没有下游流水线结果。上述验证没有覆盖 C++ 进程内的桥接集成、跨机复制、故障转主或全局索引。

## 追加决策与验证记录 · SQL `_rowid`

### 操作日志

| 操作与原因 | 验证与证据 |
| --- | --- |
| 从 `274461a9ae` 检查物理列 ID、查询绑定、事务和 PostgreSQL 兼容接口。先比较原来的 TID 映射与 SQL 直接使用物理键，再按确认的决策保留表列名 `_rowid` | 对照 `pg_attribute`、直接主键、可延期主键、临时表、分区和视图。普通列名 `ctid` 可用，类型 `tid` 仍可读写 |
| 移除 48 位转换、`currtid2`、更新后继记录、跳转 WAL 和临时表按版本重新取号的逻辑。采样复用聚簇表的可见记录顺序，SYSTEM 每 128 行作一次选择 | `6ae15566c6`、`33d0798e6d`。临时表页大小估计和游标缓冲区计数独立于键。回滚、重启及游标压力等首轮七项通过 |
| 审计星号展开、DML、权限、视图依赖和主键切换。同步目录与执行层的列 ID，区分真实物理列和视图自己定义的列号 | `catalog.system_attributes`、`ddl.view_rowid`、`ddl.partition_rowid`、`ddl.rowid_deps`、`dml.rowid_write`、`dml.rowid_partition_returning`。显式赋值、DEFAULT、MERGE 和 UPSERT 均受保护 |
| 让整数主键共用开区间、单边和参数化范围查找，检查溢出、NULL 以及残余谓词。更新 EXPLAIN 和采样预期 | `8d96017f87`、`40ce59aec0`。对照实际点查、范围扫描、JSON 计划和带锁查询。原有 `EXPLAIN (FORMAT JSON, COSTS OFF)` 组合仍不支持，单用 `FORMAT JSON` 可用 |
| 复现临时继承表 DELETE 的行宽错误，限制命令列的适用范围。用临时表强制两个分区同时有行号 1，发现直接写入无法绑定 tableoid，改用带叶表身份的写入计划 | `dml.cte_delete_family`、`concurrency.rowid_routing`。旧写入路径报 42703，修复后预备 UPDATE 和 DELETE 各自只命中目标分区，含缺失键。集成调试版 24 项均首次通过 |
| 并行核查目录、读写和计划，整理尚未推送的本地提交依赖，逐字节核对整理前后的 Git 树。全量回归首轮 1,794/1,800，核查六项差异 | 其中两项使用了尚无分区写入和联表只读诊断修正的早期二进制，另外四项是已删除的目录属性和无排序查询的默认输出顺序。保留值断言，显式排序。六项均已在新构建复测通过 |
| 独立验证恢复和下游适用范围。复查 `seekdb_test` 的 `a1474a517` 下 `t/hidden_pk.test`、`table_redefinition/t/heap_table_ddl_hidden_pk.test`、`partition/t/no_primary_key_partition_table_lookup.test` 和 `mysql8_t_1/t/rowid_order_innodb.test` | 涉及 C++ MySQL 服务、`__pk_increment` 和全局索引，无法覆盖 Rust PostgreSQL 服务的列绑定。保留其断言，沿用上述跳过申请，待维护者确认。调试版通过独立 WAL 重放、18 类键、COPY、PostgreSQL 18 psql 及 psycopg 重启前后元数据检查 |
| 隔离临时表联接测试，消除其他连接观察到未清理目录项的机会。把分配上界推进到最后一个 BIGINT，验证 SQL 投影和二级索引不会截断行号 | `d40e3a53e7`、`f13db24f2a`。在号码耗尽后仍可以更新原行、通过二级索引回表，重启后按边界条件查找并删除 |
| 复现 Rust 测试暴露的两个问题。单边主键范围曾挡住 `pg_index.indrelid` 等值索引，游标用例的过滤条件又被优化为直接定位 | `a7409dc461` 让主键点查优先，范围查找同时考虑二级等值探测。改用 `id + 0 > 3` 保留游标用例需要的逐行过滤，原读取次数断言不变。两项均复测通过 |

### 验证

- 最后一次产品代码提交为 `a7409dc4612d867db7a99830cc512c4607eff49c`。从 Git 归档逐字节对照 release 构建所用的 `rust/`、`Cargo.toml`、`Cargo.lock` 和 `rust-toolchain.toml`，共 1,344 个文件，零差异。Linux x86_64 构建的服务 SHA-256 为 `ebd7da13337102c81ed2796ffcc3c769c8d06b383411d7a8942fad037b27d936`。
- 用 `RUST_MIN_STACK=33554432` 和 10 个 worker 执行完整 pgtest，修正计划前后两轮均为 **1,801/1,801**，分别用时 2 分 36.347 秒和 1 分 40.82 秒。最终构建零跳过、零重试、零中断、零启动错误。该构建的 `row_keys.py`、`row_key_types.py`、`psql_metadata.py` 和 `postgres_copy.py` 也全部通过。
- 独立实例实跑[设计中的 SQL](rust-row-key-design.md#sql-可见行键)。两行相同的内容只删除一行。`pg_attribute` 返回列号 −1、类型 OID 20，星号展开只返回业务列。点查和范围分别显示 `Primary Key Lookup` 和 `Primary Key Range Scan`。使用 `EXPLAIN (COSTS OFF)` 或 `EXPLAIN (FORMAT JSON)`，普通全表查询和行键查询都还不支持裸 `EXPLAIN`。
- 用 psycopg 对 8,192 行无主键表执行 200 次预备查询。以全表读回的行作为独立参照，覆盖五种比较、BIGINT 两端、负数、零、首末键、NULL 和固定随机种子 117 抽取的 13 个键。各自再组合有二级索引的 `g = 4`，逐一核对排序后的行键和值，均一致。
- 单独运行默认忽略的 `benchmark_hidden_ids`。512 次单号和 512 次每批 256 个的请求分别增加 282 和 564 字节 WAL，按 Tablet 每次持久化的对照均增加 144,384 字节。此项测量只覆盖取号，不能推算端到端 DML 的耗时。
- Rust 复测在前述 17 个包上增加 `parser` 和 `query`，设置 `RUST_TEST_THREADS=6`、`RUST_MIN_STACK=33554432`。首轮除了两处 SQL 测试失败，并发构建共用输出导致 `binding`、`ddl`、`sql` 的文档测试找不到依赖。修正后分开运行，`sql`、`codegen`、`executor`、`parser` 四包的库测试 167 项，其余 15 包的单元和集成测试 474 项，19 包的文档测试 2 项，合计 **643 项通过，零失败**。另行执行的取号微基准通过，未计入 643 项。
- 复核旧文档中的临时表和可延迟主键说明，更新 SQL 示例和取号范围。对照远端分支基线 `274461a9ae` 运行 `git diff --check`，提交文档并推送同一功能分支。下游 MySQL 作业的跳过申请仍待确认，前述通用兼容性检查中的已知差异不计为通过。
