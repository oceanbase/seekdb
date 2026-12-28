# 原生 SQL 表达式如何编译、执行和复用

这份说明对应[统一执行目标](native-expression-goal.md)的 P0 至 P5、[后续简化](native-expression-simplification.md)、[语句内复用](native-expression-statement.md)、[嵌套调用](native-expression-calls.md)和[调用内的执行服务](native-expression-frames.md)。起点为 `c7d64e3b5c`。下面的过程调用跟踪使用隔离的原生实验入口，产品语言入口保持不变。两种构建分别[验证](native-expression-frames.md#验证)。

## 从三处调用同一个加法

1. `SELECT a + b FROM t WHERE a > $1` 的物理投影和过滤各自持有表达式。扫描节点提供当前行，执行时另传参数。过滤只接受真，投影把结果写到目标列。
2. `PREPARE p(int,int) AS SELECT $1 + $2` 从参数切片读取两个值。若两个实参连续，函数可以直接借用这段切片。
3. 过程中的 `s := s + i` 先由 SQL 解析并选择重载。SPI 把 SQL 参数号映射到调用方提供的绑定编号。每次求值才读取当前调用帧里的值。赋值目标的转换和约束仍然生效。

三处的加法都是 [PhysicalExprKind::Call](../../../rust/physical-expr/src/expression.rs)，使用绑定好的 [FunctionInfo](../../../rust/sql-function/src/call.rs)。例如整数重载由 [numeric.rs](../../../rust/sql-function/src/builtins/numeric.rs) 检查溢出。严格函数也要先求完所有实参才能执行 NULL 规则。SQL 中的短路由表达式控制流决定，未选中的分支不取参数。

[函数注册表](../../../rust/sql-function/src/registry.rs)决定调用约定。固定二元函数可以注册为 `binary`，让两处不相邻的输入直接借给函数。连续切片也会进入同一个处理函数，实参数量不对时报告 `InvalidProgram`。普通函数仍接收切片。若调用方提供两个独立的值，适配器按原顺序组成切片，沿用普通函数的严格性和变参规则。新增函数只需要实现一种约定。

| PostgreSQL 19 中的参照 | SeekDB 的位置 | 边界 |
|---|---|---|
| `execExpr.c` 的 `ExecInitExprRec` | [Program](../../../rust/physical-expr/src/program.rs) 和[指令编译器](../../../rust/physical-expr/src/program/steps/compile.rs) | 为根表达式确定取值位置、调用、结果槽和跳转。建树和编译时可以递归 |
| `execExprInterp.c` 的 `ExecReadyInterpretedExpr`、`ExecJust*` 和解释循环 | [指令执行](../../../rust/physical-expr/src/program/steps.rs)、[短调用组合](../../../rust/physical-expr/src/program/composition.rs) | 编译时可选直接取值、直接调用及其赋值检查。二元调用的子项若只读取叶子参数且不需要共享槽，可按原顺序直接传递子调用结果。其余表达式按步骤执行。没有按 SQL 文本匹配的入口 |
| `ExecBuildProjectionInfo`、`ExecInitQual` | [工作区](../../../rust/physical-expr/src/workspace.rs)、[投影](../../../rust/executor/src/operator/projection.rs) | 共享表达式只有到达时才计算。结果只存活一行。过滤保留第一个拒绝位置 |
| `ExecInitExprWithParams`、`plpgsql_param_compile` | [PreparedExpression](../../../rust/physical-expr/src/prepared.rs)、[SPI Plan](../../../rust/sql-spi/src/statement.rs) | 当前输入由调用方提供。连续参数、逐个借用和行访问器共用已绑定的函数 |
| `pl_exec.c` 的 `exec_eval_simple_expr`、`exec_run_select` | [简单标量准入](../../../rust/sql/src/select/scalar.rs)、[完整语句](../../../rust/sql/src/session/ddl/language/statement.rs) | 选择能否独立执行单个标量。读表、锁、目录、快照和副作用仍服从 SQL 语句的约束 |
| `nodeAgg.c` 和 `ExecBuildAggTrans` | [顺序输入](../../../rust/executor/src/operator/query/consume.rs)、[聚合](../../../rust/executor/src/operator/groups.rs) | 无分组键的普通聚合可以借用当前投影结果。上一行的转移结束后再读取下一行。可暂停的算子仍遵循拉取协议 |

普通[投影](../../../rust/executor/src/operator/projection.rs)按目标顺序将转发列和计算列写入结果。直接作为输出的标量子查询是输入列。[Apply](../../../rust/executor/src/operator/query/apply.rs) 在过滤通过后、计算目标列之前准备这些输入。只在条件表达式里出现的子查询仍按需读取。首次求值的结果由当前行的单次初始化槽保存。这一分工保留了[双重错误时的原有优先级](native-expression-validation.md#重要边界)。

对于能重复求值的单列标量计划，第一次读取通过 [Plan::read_scalar](../../../rust/sql-spi/src/statement.rs) 取得值。SQL 本地计划可以直接返回标量，代理的默认实现沿用行读取并核对行数和列数。一个值为 NULL 的单元格是有效结果。后续求值仍从当前调用帧取参。普通查询、游标和集合返回继续按各自的行协议执行。

### 存储函数怎样参与标量求值

以 `s := s + inc(i)` 为例，同一位置再次执行时，调用方给出这一次的 `s` 和 `i`。每轮仍按 SQL 顺序执行 `inc`。条件分支跳过它时，函数的副作用也被跳过。

1. [SPI 分析](../../../rust/sql/src/session/spi.rs)先核对原始查询的形态和易变性。只考虑没有关系、子查询、筛选、分组、窗口、锁及集合语义的单目标查询。常量判定单独用于错误上下文。
2. [物理投影](../../../rust/sql/src/select.rs)必须只从一个空输入行计算一个类型匹配的输出。[准入检查](../../../rust/sql/src/select/scalar.rs)查看整棵表达式。不可变的 SQL 函数经内联可能只剩内置运算。仍有存储调用时，即使声明了 `IMMUTABLE`，也要取得当前 SQL 服务。未获准的查询保留完整读计划。
3. [绑定](../../../rust/sql/src/session/ddl/language/statement/scalar.rs)时选好执行环境，两种环境都使用 `PreparedExpression`。纯运算绑定不可变上下文，执行代次变化就退回重绑。含存储调用的程序在首次读取时消耗规划快照，后续按调用方的可见性规则取快照，用 [ReadScope](../../../rust/sql/src/session/prepared/scope.rs) 校验目录、设置和角色。
4. 同一函数调用内，`StatementFrame` 最多保留一组 SPI 服务。留用内层快照的前提是外层已在保留同一段历史。使用前将留用的内层快照与本次的内层快照比较，检查[完整读视图](../../../rust/transaction/src/txn.rs)、执行身份和表绑定。条件不满足或递归重入时采用临时服务。两者都重新读取实参、检查中断，成功后移交本次的延迟检查。退出函数即释放。
5. 只有执行前失效才返回 `Ok(None)`。开始求值后，错误直接传给调用者。即使调用已经写表或推进序列，也不会因为报错重跑。SQL NULL 是一次成功的求值。

### 直接调用怎样交付结果

对于从操作数逐个取值的调用，根表达式、赋值、指令流的 `Step::Direct` 和[短组合](../../../rust/physical-expr/src/program/composition.rs)里的子调用都使用 [Call::invoke](../../../rust/physical-expr/src/program.rs)。函数成功后才把结果交给使用方。普通调用用 `Ok` 返回值，赋值执行目标检查，组合把值借给父调用。连续的参数切片仍可整体传给已绑定的函数。

例如 `lower(a) || upper(b)`。先取左值并执行 `lower`，在读取右调用的第一个参数前检查中断。左边出错时立即返回，左边返回 NULL 时还要算右边。两个临时值由当前调用持有，直到拼接完成。若子项需要共享槽，或有超过两个实参，编译器仍按步骤生成程序。优化只改变中间值的传递方式，新增 SQL 函数不用修改这里。

### 参数编号何时确定

调用方在 [prepare_projection](../../../rust/physical-expr/src/prepared.rs) 提供按 SQL 参数顺序排列的输入编号。例如 `$1 - $2` 的两个值来自外部编号 17 和 4。传入完整参数行时读取第 0 和第 1 个值。按需求值时依次向提供方请求 17 和 4。编号可以重复或不连续。参数数量、声明类型和结果槽在准备时校验。按需求值仅在真正读到参数时检查它的值，未进入的 CASE 分支不会触发取值。

[操作数](../../../rust/physical-expr/src/program.rs)同时记录 SQL 位置、外部编号和类型检查。编号表为空或按位置从零递增时可以共享根上的程序。其余情况只为这次绑定编译一份只读程序，由绑定的计划持有。重用这种计划前，调用方必须先确认同一编号仍代表同一输入。语言调用帧、当前值和共享槽中的计算结果都不进入程序。这个分工对应 PG 19 在 `plpgsql_param_compile` 选定取值方法、执行 `EEOP_PARAM_CALLBACK` 时才读当前变量的做法。

[ValueCheck::bind](../../../rust/physical-expr/src/program.rs) 为参数读取和同类型赋值预先选好检查规则。[SqlType::signed_bounds](../../../rust/sql-types/src/sql_type.rs) 提供实际值域。例如布尔值只接受 0 和 1，OID 接受整个无符号 32 位范围。绑定时只保存上下界，每次使用仍检查实际值。其他类型继续按声明检查，赋值时保留必要的转换。

### 比较操作何时取值

[比较指令](../../../rust/physical-expr/src/program/steps.rs)读到右操作数时，可直接借用常量或无需共享的输入。程序保留常量，在计划内存中计入其内容。行值和参数只借到本次比较结束。带计算或需要共享的右操作数仍按原顺序求值。借用不会改变进入分支的条件。例如，`IN` 命中后不再取后续项，`NULLIF` 即使左值为空也要计算右侧，右侧的错误仍须报告。

## 投影和聚合怎样接收结果

投影项重排后，[Projection::from_items](../../../rust/physical-plan/src/operator.rs) 按最终列号绑定[输出目标](../../../rust/physical-expr/src/expression/layout.rs)。向已有投影追加计算列也要调用 `bind_projection`。普通的参数列表和写入槽仍使用各自的输出规则。

例如，同一条乘法的结果可以同时送给 `bigint` 和 `smallint` 两个目标。两个目标共享只读程序，各自保留范围检查。SQL 类型族、排序规则能否共用一个值可以在绑定时决定。实际值是否越界要到求值后才能判断。类型不兼容时，NULL 仍可通过，非空值仍需显式转换。常量在绑定时完成同样的检查。计算列按投影顺序检查，保留错误顺序和上一行出错后的清理语义。

[逐行消费者](../../../rust/executor/src/operator/query/consume.rs)会在读取第一行之前选择输出方式。前缀投影借用输入切片。单列投影借用本次求出的一个值。多列投影复用输出向量。单列和多列都经过 [`project_item`](../../../rust/executor/src/operator/projection.rs)，按目标位置检查计算结果。行内共享值在调用消费者之前释放，投影值只借给消费者使用到这次回调结束。需要在下一行继续使用的值由消费者保存。`EXPLAIN ANALYZE` 仍由各物理算子收集统计。

[普通聚合的累加器](../../../rust/executor/src/operator/groups/call.rs) 从当前行借用参数，向 [SQL 转移函数](../../../rust/sql-function/src/builtins/aggregate.rs) 传入当前调用的函数上下文。零参数、缺少列、列值为 NULL 分别处理。累加器只在所属组内修改状态。初始状态包含堆内存时，第一次使用前就要记账，即使第一行是 NULL。每次转移后按保留内存的差额调整预算。转移报错或预算不足时丢弃未完成的状态，并释放原来的占用。

## 过程变量如何接收结果

[表达式绑定](../../../extensions/plpgsql/interpreter/src/exec/expressions.rs)把 SQL 标量值、实际结果类型和参数化标志一起交给解释器。IF、WHILE 和 ASSERT 可以直接读取布尔结果。NULL 不满足条件，其他类型仍走布尔转换。计划失效时先清除绑定，再按当前作用域准备。SQL 已经执行并返回错误时，解释器只补充位置，不能再求值一次。

`with_scalar` 让赋值语句直接接收已绑定的结果。外层的 `None` 表示尚未绑定或已失效，允许重新准备。`Some(Ok(...))` 包括正常返回 SQL NULL 的情况。`Some(Err(...))` 表示求值或赋值失败，必须原样向上传播。需要拿到完整标量的调用方通过 `try_scalar` 复用这个判定。

同一次编译里，同一词法作用域中完全相同的 SQL 可以共用一个绑定槽。每次调用仍有自己的槽表。直接取变量和构造行无需占用标量绑定槽。相同的赋值语句会分别执行，读取当时的变量值，使用各自的出错位置。进入有同名声明的内层块后，编译器会分配不同的槽。

[编译赋值语句](../../../extensions/plpgsql/interpreter/src/compile.rs)时，只有已知无额外声明约束的内置类型可以记录直接接收的类型。用户定义的参数类型可能在编译完函数体后才补齐。运行时，整变量赋值还要比对实际结果类型。字段、数组元素、域、长度和精度限制仍按原规则赋值。[Frame::store_scalar](../../../extensions/plpgsql/interpreter/src/exec.rs) 只在新值非 NULL、原槽是标量且无需跟踪触发器记录时直接替换槽内容。其他赋值经过 `Frame::store`，先检查 NOT NULL，再更新触发器状态和变量。转换或检查失败后，异常处理器仍能读到上一次成功赋的值。

## 生命周期和失效

- **计划**持有只读程序、声明类型、函数、常量和工作区宽度。只在实际执行的根上建立程序。参数、当前行、语言调用帧和会话服务由执行时提供。预留计划空间时需计入已保留的程序。
- **语句或算子**拥有 [ExpressionState 与工作区](../../../rust/physical-expr/src/state.rs)。外层在用的向量暂时从池中取走。重入求值拿到独立槽，所有同时存活的动态槽共同占用预算。成功、出错和提前退出都通过析构归还。小型步骤可以直接用固定栈槽。
- **行**拥有共享表达式的有效期。只有显式的共享槽会记值。第二次访问可复用 SQL NULL。没有被访问的分支不会产生值。新行遇到的第一个引用可以与上一行不同。
- **调用**绑定当前服务、检查点和执行代次。同一执行身份下，普通标量调用中的不可变表达式可以借用调用者的 SQL 服务。嵌套调用还要显式携带执行设置。每次进入语言处理器都独立建立调用帧，保留自己的执行控制和 SPI 状态。定义者权限、工作线程和修改过的执行环境单独处理。每个工作线程切换停止信号后立即检查。前端连接探测可以按间隔共享，详见[中断控制](../../../rust/physical-expr/src/control.rs)。
- **外层 SQL** 用 [StatementRoutines](../../../rust/sql/src/session/ddl/language.rs) 保存符合条件的函数定义。含存储调用的表达式、嵌套例程里的纯算式和转换计划共享按需创建的语句计划表，内存计入执行预算。可能改变可见性的操作会清空当前调用绑定的转换，并使旧的纯算式失效。重新绑定时，纯算式和内置赋值转换都只能查当前语句的计划表。语句结束时释放该表。单表读计划仍限顶层调用。
- **会话**首次需要时才创建有界的[顶层纯表达式和转换计划表](../../../rust/sql/src/session/ddl/language/statement/cache.rs)。跨调用必须检查目录代次、执行身份和环境。通过编译时的绑定标识或重放名称解析来核对变量来源和类型。查询缓存时先取计划引用，释放借用后才向语言取参。每次重新计算返回值。
- **预备语句**的[通用读模板](../../../rust/sql/src/session/prepared/template.rs)使用[共享校验](../../../rust/sql/src/session/prepared/scope.rs)。适用范围受计划模式、参数、串行读和实际表绑定限制。分区、继承、临时表及行级安全等情况不进入该单表模板。复用时重新获得关系、锁和访问权限。检查失效发生在取行之前。自定义计划仍按实际参数规划。

[过程语言处理器](../../../extensions/plpgsql/interpreter/src/lib.rs)另行保留至多 16 份已编译的程序，源码合计上限 64 KiB。无输出参数的 VOID 过程也可以复用。每次命中都要核对 OID、源文本、例程名、参数名、参数类型和返回类型。释放锁后再按本次调用的环境核对局部类型名。集合返回、带额外绑定或输出参数、超过 64 个参数及不能稳定解析类型的定义均不适用。处理器只共享程序，每次调用仍新建执行帧。

### 复用程序时如何保留报错位置

[语言编译器](../../../extensions/plpgsql/interpreter/src/compile.rs)把语句行号和操作名存入 [StatementLocation](../../../rust/sql-spi/src/lib.rs)。[调用帧](../../../extensions/plpgsql/interpreter/src/exec.rs)按源码偏移判断是否进入另一条语句，同一行的两条语句也能区分。进入新位置时，`begin_statement` 先检查中断，再登记位置。重复访问同一位置和执行空循环体时仍要调用 `check`。

原生调用的[诊断栈](../../../rust/sql/src/session/ddl/language/stack.rs)只需暂存最内层的最新位置。进入嵌套调用或读取诊断栈前，将位置写到当前帧。退出时清除本层待写的位置并弹栈。产品插件仍通过已有的行号和字符串接口上报位置。修改这些入口时，用 [routine_diagnostic_stack](../../../tests/pgtest/cases/ddl/t/routine_diagnostic_stack.test) 同时检查内层和调用者的行号与操作名。

### 名字能复用到哪一步

PG 19 在 `namespace.c` 中通过 `SearchSysCacheList1` 取得同名函数和运算符的候选项。SeekDB 的 [Reader::named](../../../rust/catalog/src/storage.rs) 用数据库内的索引标识和以零字节结尾的名字作为键，复用同名候选列表。相同名字可以对应不同 schema、参数类型和默认参数。每次解析仍须按当前角色、搜索路径和实参选择可见的重载，并在执行时检查权限。

列表和单条记录共用[目录缓存](../../../rust/catalog/src/cache.rs)的空间限制、快照代次和发布检查，空列表也能命中。超出单项限额时返回本次读取结果，跳过缓存。写入沿用完整索引键，并从新旧键分别提取名字前缀登记失效。即使签名不变，替换默认参数也会使列表失效。只有 `caches_overloads` 列出的两个签名索引使用这一规则。增加索引前要核对字段边界、完整键与前缀的区分、堆占用及修改时的失效范围。约束名查询继续直接读索引。

### 隐式读事务怎样接手计划

[Session::execute_read](../../../rust/sql/src/session.rs) 在打开隐式事务前可以先规划读语句。如果调用的函数需要事务，执行仍在事务内进行。只有无需重取关系锁、没有绑定表且没有临时命名空间时，首次执行才可能接手原计划。此时还要确认快照版本与目录代次都相同。任一条件不满足或执行需要重试时，在事务中重新规划。不能在第一次规划时预先执行函数或复用其返回值。

### 一条 SQL 多次调用同一函数

以 `SELECT sum(f(i)) FROM generate_series(1, 4000) AS g(i)` 为例，`f` 的函数体只有 `RETURN x + 1`。这里有三个不同的复用范围。

1. [语句内的函数定义](../../../rust/sql/src/session/ddl/language.rs)由首次解析时的 `block_function` 检查执行权限。再次调用须核对函数 OID、语言、快照中的目录代次、执行角色与[会话设置](../../../rust/variable-types/src/session.rs)的身份。设置采用写时复制，旧计划只记弱引用。相同身份下的嵌套调用也可以复用定义。能否直接执行表达式，另看第三项。临时对象、定义者权限、函数自己的设置、多态调用、集合返回及工作线程等情况单独解析。每条语句最多记 16 个定义，源码合计上限 64 KiB。正在执行的调用可以借用定义，空间不足时跳过新定义。
2. [标量计划表](../../../rust/sql/src/session/ddl/language/statement/cache.rs)记录实际解析的 SQL 和参数绑定。会话和语句各有一张表，每张表中的标量和转换计划合计最多计费 256 KiB。语句表和调用内私有转换还受[查询预算](../../../rust/executor/src/operator/memory.rs)约束。申请可选空间后，共享计数须在有效额度的四分之一以内。其他算子仍用完整额度。表满时随机替换，使用独立的可复现随机序列。退出时由最后一个持有者释放计费。上次返回的值不会保留。
3. **当前语句中的实参投影**可以用于顶层和嵌套调用。语言可通过 [Parameters::projects_arguments](../../../rust/sql-spi/src/statement.rs) 声明这次绑定只需函数实参即可完整求值。默认关闭。[解释器](../../../extensions/plpgsql/interpreter/src/compile.rs)排除局部变量、别名、先行语句、异常处理、输出参数及行返回。SQL 还要确认函数定义是单表达式，没有通知和断言，绑定过程中没改变执行环境，实参编号和声明类型逐一匹配，结果无需域检查或赋值转换。首个调用成功才会记录这次实际绑定的计划。建函数时的表达式不能代替本次绑定。

捕获时只保存计划的弱引用、目录代次和会话设置。[CapturedProjection::bind](../../../rust/sql/src/session/ddl/language/statement/cache.rs) 集中核对上述条件，通过后才发布可执行的投影。它不会延长原标量计划的生命期。

后续每次调用都按映射读取新实参，保留调用深度和中断检查。对于易变函数，[事务读视图](../../../rust/transaction/src/txn.rs)还要重新确认可见的目录版本。只有当前事务的读操作仍引用同一个有效快照时才直接读取其代次。其余情况按正常读快照的规则处理，私有目录更改不会借用旧计划。弱引用失效或校验不通过时仍由语言执行。求值已经开始后如遇错误，[Routine::return_error](../../../rust/sql/src/session/ddl/language.rs) 按语言提供的位置补充诊断并直接上报，禁止重试。

产品的 Wasm 参数代理使用默认声明。这次测到的逐行复用收益来自隔离的原生直连实验。完整 SPI 查询仍按隔离级别和函数易变性选择快照。

### 同一条语句怎样复用语言程序

[ProgramSlot](../../../rust/sql-spi/src/language.rs) 随已接纳的函数定义一起存在。只有函数定义、角色和类型解析环境仍有效时，宿主才能再次提供同一个槽。不能证明这些条件时，传入 `None`。槽只保存进程内的弱引用。语言取到的程序类型不匹配，或程序已被淘汰且最后一个使用者已退出时，按原有流程查找或重新编译。Wasm 消息不携带这个引用。

[PL/pgSQL 的 Handler](../../../extensions/plpgsql/interpreter/src/lib.rs) 只发布本来就能放进语言缓存的程序。跨语句仍要匹配定义、参数与局部类型名。每次调用独立建立[执行帧](../../../extensions/plpgsql/interpreter/src/exec.rs)，重新填入实参并初始化局部变量。递归时每层有自己的变量、错误状态和返回值。扩展其他语言时，只能共享不依赖某次调用的编译结果，不能把宿主、事务、快照、当前行或变量值放入程序。

[局部声明](../../../extensions/plpgsql/interpreter/src/compile/declarations.rs)在加上修饰符和数组维度前，记录查到的未限定内置类型名和 OID。例如 `int4[]` 记录 `int4`，跨语句核对的是元素类型名。函数源码相同且基础类型不变时，精度和维度由声明决定。名称被遮蔽时重新编译。引用其他对象的 `%TYPE`、`%ROWTYPE`、显式限定的命名类型、游标和用户定义的类型仍不能据此复用。复用期间每次赋值仍须检查精度、域和非空约束。

### 带局部变量的函数如何重新绑定

[ExpressionSite](../../../rust/sql-spi/src/statement.rs) 持有编译期 SQL。只有同一份编译结果中的同一绑定才能共享它。重新编译须创建新的标识，即使 SQL 字节完全相同。语言通过 `Parameters::scalar` 提供当前帧中编号和声明类型固定的标量。SQL NULL 也是可读取的值。成员编号或类型取决于当前记录时应返回 `None`。不提供该能力的代理沿用 `prepare`。

[bind_slots](../../../rust/sql/src/session/ddl/language/statement/cache.rs) 仅在可以借用调用者服务、无需捕获实参投影、计划只含不可变内置运算、环境与编译标识都匹配时读取这些槽。易变函数还要核对当前目录代次。其他调用重新取得正常的 SQL 环境，按原文重放简单名称查找，包括未命中的名字，并检查编号和完整声明类型。成功后可以记住新标识。不能验证时重新规划。两个入口都交给同一个标量执行器。具体对照见[局部变量实测](native-expression-locals.md)。

一次函数调用内，[语言编译器](../../../extensions/plpgsql/interpreter/src/compile.rs)把循环里的表达式、同一作用域中出现多次的相同 SQL 标为 `ExpressionUse::Repeated`。其他位置标为 `Once`。这是给 [Statements::start_expression](../../../rust/sql-spi/src/statement.rs) 的分配提示。任何宿主都可以返回普通计划，新语言不确定时可以始终传 `Repeated`。

- 对于 `Once`，命中以上条件后，[SQL 执行器](../../../rust/sql/src/session/ddl/language/statement/scalar.rs)先确认所有输入槽都可读，再从当前帧借用标量。单列内置类型的结果可以直接交给语言，无需复制参数行和保留本次绑定。检查可读性不执行表达式，分支和短路仍由原 SQL 程序决定。
- 对于 `Repeated`，[执行帧](../../../extensions/plpgsql/interpreter/src/exec/expressions.rs)可以保留可复用的绑定。每次重新读取当前变量。若绑定已失效，须在求值前丢弃。即使某个 `Once` 位置再次到达，也会重新求值。
- 准备失败与首次求值失败分开传递。SQL 标量计划首次求值共用 `Services::first`，语言在原位置补充诊断。开始求值后出现的错误直接上报，禁止再走其他路径重试。目标类型转换、域约束和赋值仍由原来的代码处理。

例如，`nextval` 可以出现在已编译的程序里，每次到达都必须执行。即使整个查询必须走完整执行计划，其中的标量仍可编译。能否共享某个中间结果、能否跳过完整查询、能否跨调用复用计划，分别有自己的条件。

## 表达式覆盖

在隔离副本中记录进入 `Program::compile`、`Operand::bind` 或步骤编译器的物理变体和当前测试名。以 `fcdf5c2c6e` 的 86 个表达式测试和 27 个执行器测试为输入，45 个变体均有记录。这里记录每组的代表行为。编译命中只说明该变体到过编译器，求值顺序、结果与错误另由断言验证。

| 物理变体 | 迁移提交 | 代表测试或行为 |
|---|---|---|
| `Input`、`OuterInput`、`Parameter`、`Constant` | `7d1224c493`、`01f01e04ed` | `mixed_row_outer_and_parameter_inputs_are_bound_only_when_reached`，只读取选中分支的输入 |
| `Call` | `7d1224c493`、`01f01e04ed` | `multiply_reports_first_overflow_and_keeps_nulls`，连续和非连续实参、错误后重新绑定 |
| `Convert`、`AssignFloating`、`AssignDecimal`、`CastInteger`、`AssignSqlValue` | `6997c95438` | 数值精度、目标宽度、溢出策略、嵌套 CASE 的赋值转换 |
| `AssignCharacter`、`AssignText`、`AssignBinary`、`ConvertCharset` | `6997c95438` | 定长补空格、字符和字节上限、原始二进制、非法编码告警 |
| `BinaryCast`、`Collate`、`ToBinary` | `6997c95438` | `bit_cast_binary_output_and_collation_have_distinct_meanings` |
| `NativeCompare`、`NullIf`、`Between`、`In` | `2787888cfb`、`b34428f55f` | 比较前转换、三值逻辑、比较次序、常量集合、可取消的查找 |
| `And`、`Or`、`Not`、`IsNull`、`IsNotNull`、`IsTruth` | `2787888cfb` | 决定性真值前的 NULL、逻辑否定及未执行分支 |
| `Xor`、`Truth`、`InvalidAttribute` | `2787888cfb`、`dcf502288f` | `invalid_attributes_are_reported_only_for_reached_operands`，检查 SQLSTATE 和属性号 |
| `FirstNonNull`、`Case`、`MinMax` | `2787888cfb`、`b34428f55f` | 宽条件、未进入分支、相同值的类型和忽略 NULL 时其余实参的求值 |
| `SqlCall`、`SessionCall`、`StatementTimestamp` | `dcf502288f` | SQL 函数体的独立输入、跨次切换会话服务和语句时间 |
| `Like`、`ArrayComparison` | `dcf502288f` | 每行改变模式和转义符，ANY 的未知、空数组和后续命中 |
| `Field`、`Record`、`RecordNull`、`Range` | `dcf502288f` | 引号与空字段、复合值判空、区间边界标志与错误后恢复 |
| `Array`、`ArrayAccess`、`Subscript` | `dcf502288f`、`614940d709` | 嵌套构造失败后清理、重新绑定、NULL 下标和求值顺序 |

具体断言见[基础行为](../../../rust/physical-expr/src/tests.rs)、[复合与会话操作](../../../rust/physical-expr/src/tests/operations.rs)、[预备表达式](../../../rust/physical-expr/src/prepared/tests.rs)和[状态隔离](../../../rust/physical-expr/src/state.rs)。其中 7 项补充测试也在 `c7d64e3b5c` 的旧执行器上通过。区间构造测试保留 SeekDB 现有边界表示，不推断其他数据库的输出格式。

## 调用方清单

| 入口 | 标量由谁执行 | 代表验证 |
|---|---|---|
| 实表、索引、位图复查、相关输入、过滤及投影 | `ExpressionGroup`、`ExpressionWorkspace` 和 `PhysicalExpr::execute` | `dml.expression_inputs`、`dml.predicate_inputs`、`dml.fixed_outer_expression` |
| VALUES、预备语句和独立值 | `evaluate_values`、`evaluate_without_row` 或绑定的参数程序 | `dml.values_parameters`、`dml.expression_rebind`、`settings.plan_cache_mode` |
| 连接、嵌套查询、递归、排序与分组键 | 计算列由投影或行求值入口产生。连接与排序仍由执行节点处理 | `dml.expression_self_join`、`dml.full_expression_keys`、`ddl.block_order_alias` |
| 聚合参数、FILTER、窗口、有序聚合 | 标量投影和普通过滤。聚合状态由分组与窗口节点持有 | `dml.aggregate_filter`、`dml.aggregate_expression_order`、`dml.physical_aggregate`、`dml.aggregate_parallel_combine` |
| 函数扫描、集合列及其参数 | [集合入口](../../../rust/physical-expr/src/evaluate.rs)准备当前标量实参，集合迭代由算子拉取 | `dml.generate_subscripts`、`dml.series_parameter_cache`、`dml.aggregate_unnest_view` |
| 写入、冲突处理、RETURNING 和触发器 | [写执行](../../../rust/sql/src/session/write/)、[触发条件](../../../rust/sql/src/session/trigger/condition.rs)传递输入与参数。更新、约束和可见性仍由 SQL 管理 | `dml.update_assignment_snapshot`、`dml.conflict_expression`、`dml.returning_parameters`、`ddl.conditional_trigger` |
| 默认值、域、分区键、目录表达式与独立行检查 | 便捷入口组装独立上下文或当前关系的服务，最终都执行标量程序 | `ddl.default_range`、`ddl.domain_branch`、`ddl.partition_list`、`dml.physical_sdefault` |
| 语言变量、赋值、条件、嵌套 SQL | [语言绑定](../../../extensions/plpgsql/interpreter/src/exec/expressions.rs)提供当前值，SQL 负责简单计划或完整查询 | `ddl.routine_nested_calls`、`ddl.block_assignment_cast`、`ddl.block_integer_for`、`ddl.block_exceptions`、`ddl.function_volatility` |

`f9af278773` 删除了 `EvaluationPlan::Tree`、`evaluate_tree` 和递归 `eval_kind`。保留的 `evaluate_*` 接口负责输入形态、结果和服务适配。`7716a74bf8` 移除逐调用编号和独立参数区。`9043aff9d2` 补齐重入时的共享槽和预算隔离。`a8c92d1af4` 让预备表达式和行投影都向当前执行上下文借空缓冲区。当前求值独占已写入的槽，重入另取存储，退出时先释放所有值再归还容量。嵌套 SQL 的函数体有自己的根程序和作用域。集合迭代和记录字段解码仍是独立职责。

### 数组表达式的复用边界

[SQL 准入检查](../../../rust/sql/src/select/scalar.rs)同时服务于简单表达式和普通预备查询。数组构造和下标节点可使用执行器已有的[编译步骤](../../../rust/physical-expr/src/program/steps/compile.rs)。判断不可变性时要检查所有子节点，包括每个元素、数组本身和下标中的表达式。含有易变调用的数组不能因为最外层是构造器就通过检查。

赋值左侧的[下标表达式](../../../extensions/plpgsql/interpreter/src/exec/arrays.rs)仍要先取得结果列类型，确认可以赋给整数，再读取值。因此这里按表达式准备计划，并保留[读前检查](../../../extensions/plpgsql/interpreter/src/lib.rs)。例如 `a[1/v > 0] := v` 的下标是布尔类型。即便 `v` 为零，也应先报类型错误 `42804`。修改这条路径时同时运行 [PL 局部类型](../../../tests/pgtest/cases/ddl/t/routine_local_types.test)和[普通 SQL 重绑定](../../../tests/pgtest/cases/dml/t/expression_rebind.test)。

## 如何修改

- **新增普通算子**。先接入 SQL 解析、目录和重载选择，在 `sql-function` 中实现绑定签名与语义。若能表示为 `Call`，不需要新增表达式种类。用行输入、预备参数、过程变量覆盖相同类型、NULL、溢出和诊断。
- **新增输入来源**。优先给既有槽提供当前值。确实需要新寻址方式时，补充物理变体、遍历、操作数绑定、求值入口和预备计划准入检查。计划只能记如何取值，不能保存某一行或某次调用的地址。
- **新增控制表达式**。在通用编译器中显式处理新变体。先决定从左到右的求值顺序、未命中分支的跳转点及结果槽，再处理错误、内存、共享和中断。用会报错或递增序列的子表达式证明跳过和执行次数。
- **扩大计划复用**。分别检查声明类型、权限、目录、名称、相关会话设置、快照及函数可变性。覆盖命中、失效、出错、回滚及下一次执行。不得在出现执行错误后改用另一条路径重放。
- **调整内联**。从起点以来新增的强制内联只保留六处。SQL 侧为 [ValueCheck::validate 和 Call::invoke](../../../rust/physical-expr/src/program.rs)、[行取值闭包](../../../rust/physical-expr/src/evaluate.rs)。解释器侧为 [try_scalar 和 with_scalar](../../../extensions/plpgsql/interpreter/src/exec/expressions.rs)、[assign_expression](../../../extensions/plpgsql/interpreter/src/exec.rs)。组合调用不再强制内联。调整这些边界后要同时复测行输入和参数输入，尤其注意带条件的循环。不同调用方的生成代码可能有相反的性能变化。

在仓库根目录运行 `cargo test --locked --lib -p physical-expr -p executor` 可复核上述内部测试。SQL 的验收用例位于 [pgtest](../../../tests/pgtest/cases/)。定向执行应区分带插件的产品构建与仅用于测试的原生直连构建。
