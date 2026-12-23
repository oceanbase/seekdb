# RowKey 编码与索引维护验证

## 行键与回表

主表按声明顺序编码。在单列有符号整数路径，符号位翻转后按大端写入 8 字节。其他键由可独立解析的分量串联。每个分量先写 NULL 标志。降序反转值字节，NULLS FIRST 独立改变标志。变长字节的 NUL 转义为 `00 ff`，结束符为 `00 00`。因此一个完整分量不会成为另一个分量的真前缀。

变长主键的二级索引值以 4 字节小端字开头。低 31 位给出主键长度，最高位表示主键紧接在该字之后。若最高位为零，从索引键尾部借用等长的切片。非唯一项、允许重复的 NULL 项和延期检查项使用后缀。唯一项优先把主键放在值里。如果索引末尾的升序列已经包含主键开头的连续列，后缀复用这些字节。完整覆盖主键的唯一项也能直接从键尾回表。其他列顺序或 DESC 不做此合并。长度不参与排序。覆盖索引在定位信息之后存放原值恢复数据和 INCLUDE 投影。

对于紧凑整数回表，普通非唯一项在键尾保存 8 字节定位符。空值载荷表示直接读键尾，至少要有一个索引分量和完整的 8 字节后缀。唯一项在值开头保存定位符。需要保存原值恢复数据或 INCLUDE 列时，非唯一项仍付出额外的 8 字节值前缀，以便与唯一项共享覆盖读取的布局。这里的空值载荷是长度为零的存储值，删除仍由 MVCC 标记。

## 正确性

运行 `cargo test --locked --offline -p row-format -p sql-types -p storage-row -p values`。以下行为由内部 Rust 测试验证。

- [主表回读](../rust/row-format/src/codec.rs)覆盖主键声明顺序不同于表列顺序、前缀查找、NULL 拒绝、内嵌 NUL、截断输入、投影、增量合并和逻辑行宽估算。
- [索引维护](../rust/row-format/src/keys.rs)比较正常写入、回填、外键探测、唯一约束检查和覆盖读取，包含可空唯一键、非唯一项、重叠主键列、升降序与 NULL 位置。
- [分量比较](../rust/row-format/src/keys/component.rs)验证 NUMERIC 的大指数、负数和特殊值，CHAR 尾空格、浮点负零及 NaN 位模式，TIMETZ 的 UTC 时间和偏移量。数组、TSVECTOR、JSONB 使用 SQL 比较器逐对校验，并解码回原值。数组保留维数、下标和元素 NULL，浮点数组补回零符号。JSONB 逐层比较容器和元素，补回嵌套数字的小数位数。
- [枚举顺序](../rust/sql-types/src/sql_type/info.rs)按不可变的创建先后重放相邻位置插入。顺序字节不依赖枚举 OID 或浮点排名。连做 147 次插入、改名并使用乱序 OID 的测试校验旧键始终可解码。
- 在独立源码副本将 NUMERIC 保存的小数位数强制改成零。主表和覆盖索引原值恢复用例都失败。原始实现两个用例均通过。该变异以 `9fca519db5` 为准。
- `d7c0f2fb57` 的行格式、SQL 类型和存储行测试分别通过 18、25 和 4 项。第二轮在独立源码副本同时改变小数位数、TIMETZ 偏移符号和回表长度，5 项测试捕获这些变化，涉及主键、覆盖索引、变长定位、命名复合列和时区比较。
- [命名复合列](../rust/row-format/src/keys/component/record.rs)使用目录快照中解析出的字段类型，普通写入与索引回填共用同一份字段布局。逐列编码时保留 NULL 位置，按需保存 NUMERIC 显示精度等恢复信息。恢复时可从键中读取字段类型标记。

### 数组与复合值

[数组比较](../rust/values/src/array.rs)与[数组编码](../rust/row-format/src/keys/component/array.rs)共用非空元素的类型语义。元素 NULL 排在同位置的非 NULL 之后。若一侧先结束，较短的数组在前。元素相同后再比较维数、各维长度及各维下界。NUMERIC 和 JSONB 只额外保存各数字的小数位数，CHAR 保留尾空格数，INTERVAL 按 30 天折算一个月并额外保存月份和天数，从有序键减去这两项即可恢复时间部分。时间戳数组使用自 PostgreSQL 纪元起的微秒值，TIMESTAMPTZ 输入时已换算成 UTC。INET 和 CIDR 比较地址族、网络前缀、掩码长度和主机位。OIDVECTOR 和 INT2VECTOR 数组逐个比较其内部整数。

命名复合类型数组使用目录中的元素布局，复用普通复合列、记录表达式索引和倒排元素的字段编码。SQL 写入时只对普通复合列执行单条记录转换。数组外层自己的转义和 NULL 标记必须保留。组合测试同时比较正常写入、回填和覆盖回读。

- 在加入类型化数组比较前，实测 `numeric[]` 的 `{2.00,NULL}` 和 `{2,NULL}` 可各插入一次，含 NUMERIC 字段的复合类型数组也有同样问题。分别由 `575958aad5` 和 `5d9ecb37c3` 修复。联调发现把数组传给单记录转换的错误，`cf41d156c8` 修正后重新验证。
- `f316189c55` 通过行格式 21 项、SQL 类型 25 项、存储行 4 项、值 21 项和文档 2 项。逐对验证数组顺序与原值回读，包含带 BC 年份、五位年份、无穷、IPv6 零长度前缀、跨字节掩码和 XID 最大值。
- 第三轮变异在独立源码副本省去 INET 主机位，并把复合字段退回原始字符串比较。4 项测试捕获这些变化，覆盖网络地址回读、复合列、复合数组和倒排元素去重。
- 早期含命名复合列的构建通过 10 项 pgtest，覆盖 `ddl.record_primary_key`、`ddl.structured_primary_key`、`ddl.record_index_rebuild`、`ddl.record_index_conflict`、`ddl.record_layout`、`ddl.record_evolution`、`ddl.index_record_array`、`ddl.record_index_layout`、`ddl.enum_primary_order` 和 `index.ordered_components`。
- 数组改造后复测 `dml.array_btree_order`、`dml.ordered_array`、`dml.array_sort`、`ddl.index_record_array` 和 `ddl.record_postings`，5 项通过。新增 `ddl.array_primary_key` 验证回填后的唯一覆盖索引可拒绝 `2.0` 和 `2.00` 的等值冲突，关闭索引扫描与关闭顺序扫描时都读回 `2.00`。
- 合入上述数组代码与 `cf41d156c8` 的目录修正后，在同一份 debug 服务端并发运行 [ddl.array_primary_key](../tests/pgtest/cases/ddl/t/array_primary_key.test)、[ddl.array_order_key](../tests/pgtest/cases/ddl/t/array_order_key.test) 和 [ddl.record_array_primary_key](../tests/pgtest/cases/ddl/t/record_array_primary_key.test)，3 项首次均通过。重启后核对了掩码前缀顺序、五位年份、跨时区等值、复合数组主键与二级索引在 REINDEX 后的唯一性和回读。额外 SQL 验证 `{1.00}` 与 `{1.0}` 在 NUMERIC 数组上的分组、去重及等值查询。HashAggregate 仅对三种整数数组启用。

## 微基准

[基准程序](../rust/row-format/benches/row-key.rs)单线程运行。每种输入先预热 1,000 次，采样 7 轮，每轮 50,000 次，以中位数表示一次操作。Linux 使用 `/proc/thread-self/schedstat` 中线程调度执行时间。没有该文件的平台退回墙钟计时。每个进程输出计时来源。复现命令如下。

```sh
CARGO_PROFILE_RELEASE_DEBUG=0 CARGO_INCREMENTAL=0 taskset -c 10 cargo bench --locked --offline -p row-format --bench row-key
```

2026-12-22 的测试环境为 Linux x86_64、Xeon Platinum 8369B、Rust 1.100.0。编译后将三个版本的程序轮流绑定到逻辑 CPU 10，各运行三次，取三个进程中位数的中位数。宿主机同时有其他编译任务，小差异不足以说明稳定收益。

下表仅计 `IndexTarget::entries` 生成一个唯一二级索引项的 CPU 时间和逻辑字节数。输入采用单列 BIGINT 主键及一列索引字段。每格为 ns / B。对照组从对应提交提取 `rust/row-format/src`，复用工作区依赖，单独以 release 编译，运行相同的 `secondary()`，对基线适配其旧版 `KeyPart::Column` 构造函数。当前版通过工作区 bench 构建。

| 索引字段 | 基线 `a9b36e9500` | 保存完整投影 `8e22220442` | 精简恢复信息 `f316189c55` |
|---|---:|---:|---:|
| BIGINT | 94 / 16 | 94 / 16 | 80 / 16 |
| TEXT | 142 / 21 | 146 / 21 | 137 / 21 |
| NUMERIC | 339 / 16 | 932 / 51 | 340 / 20 |
| CHAR | 112 / 13 | 604 / 45 | 248 / 17 |
| FLOAT8 | 136 / 17 | 562 / 53 | 124 / 17 |
| UUID | 230 / 27 | 219 / 27 | 222 / 27 |

基线未保存完整原值信息。相对完整投影，NUMERIC、CHAR 和 FLOAT8 每项分别减少 31、28、36 字节。相对基线，NUMERIC 增加了两字节指数范围和两字节显示精度，CHAR 增加四字节尾空格计数，且保留了额外分配成本。普通 FLOAT8 不需要恢复字节。将短索引值内联到 16 字节的对照实验中，NUMERIC 从 367 降至 341 ns，CHAR 从 245 升至 266 ns，没有一致收益，已撤销该实验。

下表测量主表键的构造与回读，代码版本为 `f316189c55`。行内仅有主键字段。构造只计 `row_key`，不含值编码。回读计 `RowCodec::decode`，包含行分配、键解码和原值恢复。行值字节含写入事务及模式版本字段。

| 主键 | 构造 ns | 回读 ns | 键 B | 行值 B |
|---|---:|---:|---:|---:|
| BIGINT | 30 | 129 | 8 | 32 |
| TEXT | 142 | 288 | 13 | 32 |
| NUMERIC | 235 | 550 | 10 | 42 |
| CHAR | 128 | 500 | 5 | 44 |
| FLOAT8 | 101 | 252 | 9 | 40 |
| UUID | 194 | 319 | 19 | 32 |
| BIGINT、TEXT 复合键 | 194 | 328 | 22 | 32 |

微基准不含 SQL 解析、锁、MVCC、日志、压缩或磁盘 I/O。宽主键会扩大未共享的二级索引后缀，单个样本不能推断其全库写放大。NUMERIC 的回读包含十进制构造和精度恢复，开销明显高于整数。

针对 NUMERIC 回读，`bde7638a3a` 让 38 位以内的常见值直接恢复 i128 系数，超出范围仍走任意精度路径。以同一份 release 依赖分别构建改动前后的独立程序，交替测量三轮 `12.50`。回读中位数由 893 ns 降至 518 ns，键仍为 10 B，行值仍为 42 B。构造由 186 ns 变为 193 ns。独立构建与工作区构建的绝对耗时不同，因此对比采用成对实验。另用 37、38、39 位输入校验分支边界。

## 边界

`KeyFormat::supports_order` 只放行已匹配 SQL 比较器的类型。SQL 当前使用 C 排序规则。没有针对其他语言排序规则的验证。命名复合类型及其数组、自定义范围和没有专门 SQL 数组比较器的数组不承诺能消除排序。普通 JSON 数组和 ACLITEM 数组沿用现有 SQL 的文本比较。枚举数组的元素顺序已在 Rust 逐项验证，当前 SQL 对枚举数组列及其 ARRAY 表达式索引返回 0A000，不计作通过的 SQL 场景。独立的记录表达式、排斥和倒排索引按各自的操作符类投影。多列复合主键与单列命名复合类型是两种不同的情况。命名复合列会对整型、NUMERIC、浮点、CHAR、JSONB、INTERVAL、TIMETZ、全文向量和支持排序的数组使用对应比较器。其他成员使用规范化文本的字节顺序。嵌套命名复合成员或枚举成员没有递归解析各层的比较规则，仍按规范化文本比较。若将来允许用户自定义运算符改变字段比较语义，需要扩充字段描述并重新验证索引与顺序扫描等价。

### 紧凑整数定位符去重

在 `cargo bench --locked --offline -p row-format --bench row-key` 中，对同一行的唯一和非唯一项分别运行 7 组，每组 50,000 次。计时只覆盖内存中的条目生成，每种情况单独断言能正确取回主键。以下每格为 CPU 时间中位数（纳秒）和键值合计字节。共享主机上运行，时间只用于定位成本。

| 二级列 | 唯一项 ns / B | 非唯一项 ns / B |
| --- | ---: | ---: |
| BIGINT | 96 / 16 | 93 / 16 |
| TEXT | 131 / 21 | 138 / 21 |
| NUMERIC | 306 / 20 | 344 / 28 |
| CHAR | 247 / 17 | 270 / 25 |
| FLOAT8 | 121 / 17 | 118 / 17 |
| UUID | 220 / 27 | 237 / 27 |

BIGINT 的非唯一项原先在 16 字节键后还存储 8 字节定位值。当前这种项只需 16 字节。NUMERIC、CHAR 样本需要保存恢复信息，因此非唯一项较唯一项多 8 字节。实际 WAL 和 SSTable 还包含版本及存储元数据，不能从这张表直接推算。
