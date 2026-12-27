# 原生表达式验证记录

> 本页记录 P0 至 P6 的验证。后续简化的受测提交、变异检查、两种构建和下游回归决定见[新一轮验证](native-expression-simplification.md#验证)。

这份记录区分[统一表达式执行](native-expression-execution.md)的产品行为、隔离实验和下游回归。性能达标条件见[验收目标](native-expression-goal.md#性能)。将同一套 SQL 分别交给两个构建，检查输出和诊断。产品构建通过已安装的语言组件执行过程，原生直连仅用于隔离实验。

## 验证

### 最终代码

受测源码为 `25dc5eb7a3c032ea8eaad71843edee314bc3394f`。在同一台 Linux x86-64 机器上从提交归档构建，使用 Rust 1.100.0、仓库的锁文件和 Release 配置。产品 Server 使用原始依赖清单，独立构建并安装同一提交的插件。只在隔离副本中将例程调用接到同一份解释器源码。匿名块仍走插件。

| 入口 | 结果 | 覆盖范围 |
|---|---:|---|
| 执行相关库测试 | 168/168 | physical-expr 93、executor 31、physical-plan 2、sql-function 40、sql-spi 2 |
| SQL 定向库测试 | 41/41 | 准入、可见性、重入、点读、计划复用和异常恢复 |
| 目录缓存与并发 | 13/13 | 缓存失效、发布与快照竞争 |
| 事务集成测试 | 26/26 | 事务可见性、保存点、冲突和回滚 |
| 产品 Release 与独立插件 | 192/192 | 2 个 worker，跳过、重试、启动失败均为 0 |
| 隔离原生 Release | 192/192 | 同一清单、相同并发度，跳过、重试、启动失败均为 0 |

[定向 pgtest 清单](native-expression-data/pgtest.txt)包括 3 个 basic、4 个 catalog、65 个 ddl、110 个 dml、5 个 settings 和 5 个 transaction 用例。按用例名逐项核对首轮通过记录。各次运行的用例有重叠。

在独立副本的 `Program::compile`、`Operand::bind` 和步骤编译器的 `emit` 记录物理表达式变体和当前测试名。串行重跑 physical-expr 和 executor，45 种变体都有记录，与[覆盖清单](native-expression-execution.md#表达式覆盖)逐项一致。该计数证明编译入口有覆盖。执行结果、求值顺序和错误由行为断言验证。撤掉插桩后按文件核对提交归档，计时程序不含这些探针。

在这次原生构建上另做三组核对。

- 通过 libpq 对照 PG 19 的 18 个操作，逐项比较结果、列名、类型 OID、长度、类型修饰符和选取的错误字段，全部一致。覆盖实表投影、预备语句、实参重绑、过程返回、非 ASCII 字符前后的错误位置和报错后恢复。
- 与复用策略调整前的隔离构建对照。输入与诊断两组分别记录 58、102 个操作，设置和局部类型重绑两组分别记录 39、36 个操作，均逐项相同。这里比较的是同一数据库不同版本。
- 分别对空循环、带条件的循环和长聚合发起 3 次取消并触发语句超时，均收到 `57014`，原连接可继续使用。在未提交写入后执行同样的长语句，确认工作线程已经消耗至少 50 ms CPU 再断开连接。三次从断开到观察到线程退出分别为 4.189、4.179、4.190 ms，未提交写入均回滚。另用正式产品验证事务超时和命名时区。

### 迁移阶段

在 Linux x86-64 上检查 `e6ca6defc21f893c84b2591aaf2dfaa97a3eca4a`。产物使用仓库指定的 Rust 工具链和锁文件。产品版按提交内容重新构建 Server 与语言插件，核对修改过的 Rust 文件与构建输入相同，Server 的依赖清单没有直连解释器。两个构建的用例通过数分别统计，不相加。

| 入口 | 结果 | 验证内容 |
|---|---:|---|
| Rust 库测试 | 159 通过 | physical-expr 88、executor 27、physical-plan 2、sql-function 40、sql-spi 2 |
| SQL 定向库测试 | 39 通过 | 过程作用域、重入与异常恢复、SQL 准入、预备语句模板和点查 |
| 产品 Release 与独立插件 | 115/115 | 3 个 worker，跳过、重试和启动错误均为 0 |
| 隔离原生 Release | 115/115 | 同一组用例、相同并发度，一次全部通过 |

### 后续改动的定向验证

下表按实际受测版本记录。各行范围有交集，不能把用例数相加。原生直连仅用于隔离 SQL 与解释器的执行成本。

| 受测版本 | 范围 | 结果 |
|---|---|---|
| `01c8780f1e`、`deb3169942` | 首行 NULL、浮点统计初始状态、数值状态增长、窗口和并行聚合 | 初始状态漏记账的测试先在改前失败。修复后 159 项库测试通过，原生 Release 的 25 个聚合相关 pgtest 通过。故意跳过增长记账或错误后的释放，测试均失败，恢复后通过 |
| `33b514ec4e` | 角色和路径、授权与撤销、定义者权限、保存点后的设置、触发器和嵌套调用 | 原生 Release 38/38 通过，包括 [plpgsql_attempt_settings](../../../tests/pgtest/cases/ddl/t/plpgsql_attempt_settings.test)、[guarded_definer](../../../tests/pgtest/cases/ddl/t/guarded_definer.test)、[expression_rebind](../../../tests/pgtest/cases/dml/t/expression_rebind.test) |
| `9da0e46914`、`b314a81aaa` | 两个不同宽度的输出、转发列、跨类型 NULL、常量的声明兼容性和错误后复用 | 7 个投影用例改前改后均通过。用源列范围替代目标范围、取消类型兼容检查、拒绝跨类型 NULL 均触发断言。恢复后通过。正式实现通过 physical-expr 88、executor 31、physical-plan 2、sql-function 40 项库测试及 `cargo check -p sql` |
| `d8a467e956` | 同一表达式取参时重入，内外各保留一个共享值 | 6 项测试通过。总预算刚好能容纳两个槽时，内层能报告除零并在下一次返回 15。少一个字节时报告内存不足。漏计外层、错误拒绝预算相等、失败后不释放这三个变异都被检出 |
| `1b87d74e49`、`c1e7526f7e` | 单列投影交给聚合器。核对空集、NULL、重复引用、表达式与转移函数的错误顺序 | 161 项内部测试和 60 项定向 pgtest 通过。扩展后的 [aggregate_expression_order](../../../tests/pgtest/cases/dml/t/aggregate_expression_order.test) 在改前、改后均通过。另将两次构建分别与 PG 19 对照，各 56 个返回值一致 |
| `a51bda1b53`、`ef1f344454` | 比较指令借用输入，保留的二进制常量按实际大小计费 | 162 项执行相关库测试与 60 项 pgtest 通过。省略常量计费、左侧为 NULL 时跳过 `NULLIF` 右侧这两个变异均被检出 |
| `3c621181e7` | [连续调用](../../../rust/sql/src/session/tests/plpgsql.rs)先成功两行，再触发表达式除零或返回值转为 smallint 越界 | 产品版加载打包插件，通过 28 项定向测试。校验 `22012`、`22003`、各自的 PL 报错位置和后续查询。提前套用建函数时的返回转换曾改变错误位置，已舍弃该实验 |
| `5dbbe0b203` | [连续赋值](../../../tests/pgtest/cases/ddl/t/block_repeated_assignment.test)触发 NOT NULL、域和 varchar 长度限制，IF 遇到 NULL | PG 19 和改动前的原生、产品构建都得到相同结果。第 3 次和第 4 次赋值失败后验证最后一次成功的值 |
| `fe5e833384` | 同步传递投影结果、集合行和行读取器 | 162 项执行相关库测试通过。去除冗余转发闭包之前通过 67 项投影与聚合 pgtest。按相邻两次聚合转移统计，每行指令从 773 减至 696 |
| `31ded9c287` | 共享解析器检查 WITH 引用时按字节比较名字 | `ddl.block_diagnostics` 在改动前的两个构建均因缺少随机种子导入失败。解析器检查通过，重打包后同一产品构建通过该项和连续赋值。隔离构建 43 项均通过。匿名 DO 在这两个构建中都经过打包插件 |
| `3c297d9125` | 连续赋值和布尔条件。通过产品入口加载重新构建的插件 | 43 项通过。分别取消目标宽度限制、绕开 NOT NULL 检查、将 NULL 当真，[连续赋值](../../../tests/pgtest/cases/ddl/t/block_repeated_assignment.test)均报告结果差异。恢复后该项和 `ddl.block_diagnostics` 均通过 |
| `57515bf8c8` | [函数权限与定义的有效范围](../../../tests/pgtest/cases/ddl/t/routine_execution_scope.test)。强制通用计划，多行中含 NULL | PG 19、原生直连和产品入口的六次总和均为 11、6、11、16、11、6，两次撤权均报 `42501`。验证了回滚到保存点恢复执行权限，回滚事务恢复原函数定义。该提交在另一台机器上独立构建，54 项定向 pgtest 通过 |
| `5eb5df5441`、`528e4e2dcb`、`8a604a3983` | [事务快照与目录校验](../../../rust/transaction/tests/transactions.rs) | 26 项通过。覆盖当前或过期的读版本、其他引擎、事务私有目录、只改行、读已提交、可重复读及结束后的事务。删除所有者检查、跳过读版本有效性或漏掉已提交的目录变化均被检出 |
| `732bf30327`、`fdb3c4d35c`、`f506009941` | [按实际参数绑定标量函数](../../../tests/pgtest/cases/ddl/t/routine_expression_inputs.test) | 6.13.153.80 上的正式 Release 和原生直连各通过 55 项 pgtest，无跳过或重试。正式构建输入与 `f506009941` 归档一致。直连版另与引入此优化前的行为和诊断做 58 + 102 项比较 |
| `d02cf1a2c4` | 保留定义、角色和目录校验，内联小型访问器 | SQL 库测试 40 项，表达式、执行器和 SPI 库测试 165 项通过 |
| `63c683535a` | [语句内多次调用](../../../tests/pgtest/cases/ddl/t/routine_expression_inputs.test)，包括同一行内改变设置及同名类型重新解析 | 167 项执行相关库测试、40 项 SQL 测试、61 项 pgtest 和 160 项跨版本比较通过。忽略搜索路径变更的实验漏报域约束错误 `23514` |
| `81c1766307`、`9e75f4bc10` | [隐式事务读函数](../../../rust/sql/src/session/tests/plpgsql.rs)的写入、异常回滚及读取表列作为参数 | 去掉表绑定限制被新用例检出。在首次规划和接手计划之间由另一连接发起 DDL、更新或撤权。跳过快照校验会出现旧结果或 `XX000` |
| `8ff76be39d` | [只读事务和语言权限](../../../tests/pgtest/cases/ddl/t/language_privileges.test) | 起点的 `ddl.nested_read_only` 在只读事务执行 DO 时误报 `25006`。修复后产品和原生直连各 21 项通过。省略 USAGE 校验会漏报 `42501`。PG 19 撤权和重新授权分别报错、成功 |
| `05d775d912` | 参数读取在消费指令处转换错误，行读取仍能传递完整诊断 | 167 项库、41 项 SQL 测试通过。缺参、类型不符及跳过检查的三个变异分别触发 9、3、4 个失败，恢复后 31 项预备表达式测试通过 |
| `d01aa9009f`、`f9d896831c` | [同名重载的目录可见性](../../../tests/pgtest/cases/catalog/t/cache_invalidation.test)，含两个数据库、写入者和并发读者 | 13 项目录测试、167 项执行相关库测试、41 项 SQL 测试及 12 项原生 pgtest 通过。漏掉签名前缀失效时，新用例误报 `42883`，`ddl.function_defaults` 漏报 `42725`。PG 19 复核了带默认参数的重载、替换和保存点回滚 |
| `f393d96372`、`2248a52e2a`、`29c97512bc` | [两个独立参数和连续切片](../../../rust/sql-function/src/tests.rs)按各自预期值校验 | 167 项执行相关库测试和 41 项 SQL 测试通过。二元函数反转参数、普通函数反转参数、严格函数只检查双 NULL、错误接受实参数量均被检出。恢复后通过 |
| `af76593a3a`、`cfb1caeba3` | [绑定结果的赋值与异常恢复](../../../tests/pgtest/cases/ddl/t/block_repeated_assignment.test) | 原生直连和正式插件各 51 项通过。故意把表达式错误改成 NULL 时，原来的 7 项未能检出。补充同一表达式第一轮和第三轮除零后，两个入口均与 PG 19 一致，依次保留初值 999 和上次结果 -12，SQLSTATE 均为 `22012`，下一次调用成功。吞掉求值错误、忽略赋值错误、拒绝失效重绑三个变异都被检出 |
| `231d4d8b7e`、`8e001a1926` | [嵌套调用返回值和赋值](../../../rust/physical-expr/src/prepared/tests.rs) | 167 项执行相关库测试和 41 项 SQL 测试通过。分别改错赋值路径、直接返回路径和右操作数的取值时机，三处变异均被检出 |
| `3cae6092f5`、`f7eece3d3d` | [VOID 过程替换、搜索路径与保存点](../../../tests/pgtest/cases/ddl/t/procedure_rebind.test) | 原生直连和正式插件各 53 项通过。跳过定义核对时，替换后错误写入 14，预期为 140。跳过局部类型核对时漏掉 `23514`。回滚后写入 15。PG 19 同样观察到替换和回滚，但该场景继续使用首次编译的局部类型。SeekDB 沿用改动前的规则，搜索路径改变后重新解析局部类型，命中新域的约束 |
| `83be4819ab` | [外部输入编号与 SQL 参数位置](../../../rust/physical-expr/src/prepared/tests.rs) | 执行相关库测试 168 项、SQL 测试 41 项通过。故意忽略外部编号、截短编号、跳过值校验、用外部编号下标访问有序行、接受过短的映射、共享子表达式仍读 SQL 位置，六个变异全部被检出。恢复后通过 |
| `8d211bb52b`、`25dc5eb7a3` | [嵌套调用的诊断栈](../../../tests/pgtest/cases/ddl/t/routine_diagnostic_stack.test) | 在隔离构建中取消位置登记，内层与调用者的行号均变为 0。把行号加一，则从 7、5 变为 8、6。两处变异均被检出，恢复后首次运行通过 |

按 `b314a81aaa` 的 Rust 源码构建隔离原生 Release，复测了输出列绑定后的行为。3 个 worker 共运行 60 项 pgtest，全部通过，没有跳过、重试或启动失败。用同一个 libpq 客户端分别连接该构建与 PG 19。18 个操作的列名、类型 OID、长度、类型修饰符、返回值和选取的诊断字段全部一致。

单列结果对照使用 `generate_series(1, n)`，行数取 0、1、2、3、64、65、12000。每个规模测重复引用与 NULL、整数加法、长文本最大值、非空计数、宽整数求和、数值精度转换、过滤聚合及三列输出。测试连接关闭并行。65 行时，`sum(NULLIF(i%3, 0) + i%3 + 1)` 应为 176。最后的加一使错把 NULL 当作零的实现得到 197，能区分这两种行为。

### 重要边界

- 39 个设置与重绑操作中有两个与 PG 19 不同。函数体使用 `'03/04/2024'::date + x`，首次在 MDY 下调用。改成 DMY 后，同一条语句中再调用或在 `SET LOCAL` 后调用，SeekDB 都重新解析，`x = 1` 得 4 月 4 日。PG 19 沿用首次绑定的常量，得到 3 月 5 日。改动前后的 SeekDB 行为一致。局部类型解析的另一项差异见上表的 `procedure_rebind`。

- [参数编号和返回约束](../../../tests/pgtest/cases/ddl/t/routine_expression_inputs.test)同时覆盖参数换序、同一函数的多个调用位置、跨行 NULL、`FOUND`、窄类型溢出和域检查。原生直连上故意按表达式出现顺序取参，第二个调用结果从 2 变为 0。故意跳过返回类型校验，使 `22003` 变为 `XX000`。这两个错误都被检出。放宽参数上界检查的单个变异仍通过，跟踪确认 `FOUND` 在函数定义阶段已被排除。仅撤掉这层分类也通过，同时撤掉两道保护会触发 `XX000`。恢复后通过。

- [输入与错误](../../../tests/pgtest/cases/dml/t/expression_inputs.test)覆盖实表、绑定参数和过程表达式。过程参数 `(a, unused, b)` 含未使用的文本槽，循环按 `b, a, i, b` 的顺序读取。预期先得 33 和 −12，随后得到 NULL 和 33，分别约束重复取值、重绑和 NULL 恢复。
- [结果元数据](../../../tests/pgtest/cases/dml/t/expression_metadata.test)覆盖混合宽度的加法、字符截断、数值精度、排序规则、NULL 和赋值溢出。实表和绑定参数的 `varchar(3)` 与 `numeric(6,2)` 分别返回修饰符 7、393222。通过声明无修饰符的过程返回时，两列都返回 −1。
- 使用同一 libpq 客户端对照 PG 19 和原生直连，18 个操作的列名、类型 OID、长度、修饰符、值和所选诊断字段逐项一致。未定义列的 `42703` 在普通查询、参数查询、多字节前缀中分别指向字符 10、35、22。过程内部查询指向字符 3。另核对了整数和数值溢出 `22003` 及恢复。
- [标量子查询](../../../tests/pgtest/cases/dml/t/scalar_apply.test)保留 [SeekDB 原有的报错优先顺序](../../../tests/pgtest/cases/dml/t/expression_evaluation.test)。若除零列在前、直接输出的子查询返回多行，SeekDB 先报 `21000`，PG 19 先报 `22012`。交换目标列后两者都先报 `21000`。相关与非相关子查询都复现了这一差异。子查询只有一行时，两者均保留除零错误。
- [计划失效](../../../tests/pgtest/cases/dml/t/expression_rebind.test)和 [SQL 会话测试](../../../rust/sql/src/session/tests/plpgsql.rs)覆盖同名变量、记录字段、重新定义函数、跨循环使用局部变量和回滚。语句开始时可以重新绑定，求值已产生错误时不会重试。
- [求值次序](../../../tests/pgtest/cases/dml/t/aggregate_expression_order.test)检查聚合输入的报错与可观察副作用。固定工作区不代表一次提前取完整批输入。带 LIMIT 的读保留拉取边界。
- [参数求值](../../../rust/physical-expr/src/prepared/tests.rs)覆盖空值、未选中分支、短调用从左到右执行、中断和异常后重用。[工作区](../../../rust/physical-expr/src/state.rs)的活动槽费用在重入时累加，退出当前求值后释放。

在独立源码副本执行变异。第一组分别改变短路、条件判断、共享值、异或、模式匹配、数组、记录字段、中断时钟、内存预算和 worker 停止行为，10 个变异均被测试发现。随后分别改变登录环境的匹配与优先顺序、相邻子调用的顺序与中断检查，4 个变异均被发现。另将 SPI 取参用的绑定 ID 错换为 SQL 参数下标。重建语言组件后，`dml.expression_inputs` 连续两次在稀疏绑定处报错，恢复组件后通过。再将单标量读取到的 SQL NULL 改为错误，`dml.expression_inputs` 和 `dml.expression_metadata` 都连续两次失败，恢复组件后通过。16 个变异全部被检出，各组恢复代码后重跑对应测试。变异覆盖的是这些具体错误，不表示所有错误均能由单测检出。

### 隔离和恢复

在上述版本上追加独立进程检查。每个用例先验证触发条件，再校验返回值或 SQLSTATE。

- 将 NULL、−1、0 和 2 组合为 64 组输入。每组检查 `BETWEEN`、`IN`、`NULLIF`、`CASE`、`COALESCE` 和真值判断等 10 个输出，640 个结果符合预期。另测未选分支跳过除零、已选分支返回 `22012`，以及异常后再次求值。
- 原生直连构建分别执行普通聚合、直接返回表达式的过程函数和先赋值再返回的过程函数。三个场景各取消 7 次并触发一次语句超时。调用两次各等待 160 ms 的函数时，225 ms 的语句超时连续 4 次在第二次调用完成前触发 `57014`。恢复默认超时后得到函数抛出的 `P0001`。
- 补测空的整数 FOR 循环、带 CASE 的累加循环和普通聚合。每项主动取消 3 次、触发一次语句超时，错误均为 `57014`，原连接可继续查询。另在未提交的 UPDATE 后发起这些长查询。待执行线程消耗至少 50 ms CPU 且查询仍在执行时关闭网络连接，三个执行线程在 34 ms 内退出。另一连接能立即写入同一行，并读到按回滚前原值计算的结果。退出时间只描述本次观察。
- [表达式测试](../../../rust/physical-expr/src/tests.rs)在操作数读取期间注入中断和断连。[并行执行器](../../../rust/executor/src/operator/gather.rs)另有一个分区出错后取消同组任务并等待退出的测试。检查前端连接的限频不应延迟显式的 worker 停止请求。
- 切换日期格式、变量与列冲突策略、搜索路径和执行权限。检查嵌套事务及另一连接提交后的可见性。产品构建另用 [恢复测试](../../../tests/recovery/native_server.py) 的独立进程检查命名时区和事务超时。
- `a8c92d1af4` 在执行上下文内复用清空的共享槽缓冲区。新增用例在外层取参过程中用同一表达式执行内层除零和正常调用，检查外层继续读取原值，之后再绑定 NULL 和非 NULL。改动前后该用例均通过。

### 复现定向检查

在仓库根目录使用 Bash 执行。下列命令复现产品入口的定向验证。若只检查一个失败用例，可把最后的数组替换成该用例名。

```sh
work=$(mktemp -d)
cargo build --locked --release -p server --bin seekdb
python3 extensions/build_plpgsql.py "$work/plugins"
export SEEKDB_PLUGIN_DIR="$work/plugins"
cargo test --locked --lib -p catalog -- cache races::
cargo test --locked -p transaction --test transactions
cargo test --locked --lib -p physical-expr -p executor -p physical-plan -p sql-function -p sql-spi
cargo test --locked --lib -p sql -- tests::execution:: session::tests::plpgsql:: \
  select::scalar:: session::prepared::template:: session::point_reads::
(cd tools/sqltest && go build -o "$work/sqltest" .)
mapfile -t cases < docs/developer-guide/zh-CN/native-expression-data/pgtest.txt
"$work/sqltest" --seekdb "$PWD/target/release/seekdb" --run-dir "$work/run" -j 2 "${cases[@]}"
```

### 下游回归决定

**申请跳过本次下游 MySQL 作业，待维护者确认。** 核对 `seekdb_test` 的 `a1474a517d6fce90f9875b2ea19c79d9f0d3e01c`。没有运行该仓库的流水线。已有断言继续适用，未修改下游预期。[本次实测](#最终代码)覆盖 Rust Server 的 PostgreSQL 入口及共享执行器。下表单独列出 MySQL 作业仍需确认的部分。

| 核对的场景或用例 | 决定与缺口 |
|---|---|
| `pl_case_when_mysql`、`pl_support_case_when_in_decl_default_mysql`、`datatype/t/arith`、`expr/t/expr_arith` | 覆盖 MySQL 的条件和算术规则，未找到 PL/pgSQL 入口或 `SET DateStyle` 的等价路径。用 pgtest 验证 PostgreSQL 参数、错误码和过程重绑 |
| `dcl/t/column_privs`、`mysql_column_priv_sqlqa/t/mysql_column_priv` | 权限撤销后不能继续读受限列的预期仍有效。MySQL 作业无法证明 PostgreSQL 通用计划的授权复查 |
| `t/query_timeout`、`trx/t/trans_lock_wait_timeout` | 前者设置 `ob_query_timeout`，后者测事务锁等待，均不能替代前端断连、表达式中断和工作线程停止检查 |
| `aggregate_case_1_mysql`、`aggregate_pushdown/t/sum_pushdown`、`alloc_op/t/group_by_basic` | 并行聚合、NULL 与空集、分组的断言保持有效。本地只核对共享 Rust 执行器与 PostgreSQL 入口，MySQL 下推、锁等待和其他平台尚无本次流水线结果 |
| `trx/t/trans_savepoint`、`trx/t/repeatable_read_transaction`、`trx/t/trans_isolation_change` | 已核对保存点回滚及释放、事务内可见性和隔离级别生效时点，现有断言继续适用。MySQL 用例无法直接触发 Rust 过程语言标量计划的目录代次复查。[事务测试](../../../rust/transaction/tests/transactions.rs)和[函数权限及回滚用例](../../../tests/pgtest/cases/ddl/t/routine_execution_scope.test)覆盖上述 Rust 路径。MySQL 并发事务作业仍待确认 |
