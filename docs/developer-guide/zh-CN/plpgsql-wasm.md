# 将 PL/pgSQL 作为 Wasm 语言扩展交付

设计提案 · 基线 `04a96956f61474ec1ae530515c76695b75efaeab` · 参考 PostgreSQL 19.0

## 1. 交付定义

**用内核提供的 LANGUAGE wasm 定义三个处理函数，再通过 CREATE LANGUAGE 注册 plpgsql。** 唯一的 PL/pgSQL 解释器随 `plpgsql.wasm` 交付。Rust 是实现语言，WIT 是组件接口。普通 Rust 标量插件继续走已有的导出调用路径。这里讨论服务端加载组件，与把整个数据库编译到浏览器是两件事。

验收从一个没有插件文件的干净环境开始。

1. 只构建 Server，依赖图没有 `plpgsql`。以最小安装方式新建库。SQL 正常执行，显式指定 plpgsql 报语言不存在，隐式 DO 给出安装提示。
2. 放入独立构建的包，运行 `CREATE EXTENSION plpgsql`。不重启，创建并执行包含 SQL、异常块和触发器的函数。重启后仍能执行。
3. 有用户函数依赖时，默认 DROP 被拒绝。回滚一次 CASCADE 后原函数仍可用。提交 CASCADE 后三个入口、语言和依赖对象消失，其他语言不受影响。重新安装取得新的对象身份。
4. 标准发行版初始化时自动执行同一条安装命令。额外用一个不同名字的最小语言组件跑通注册和调用，证明内核不依赖 plpgsql 的名字、OID 和导出名。

针对新部署。首版覆盖当前 SeekDB 已支持的 PL/pgSQL 行为，包括现有错误和执行计划断言。完整 PG 语言兼容、任意第三方操作系统访问、在线多版本升级和通用 SDK 发布另行立项。

## 2. 从 PostgreSQL 学什么

以下是本地 PostgreSQL 19.0 源码中的对照位置，路径相对于 `src/`。

| 环节 | PG 代码 | 在 SeekDB 中的决定 |
|---|---|---|
| 构建和安装 | `pl/plpgsql/src/{meson.build,plpgsql.control,plpgsql--1.0.sql}` | 用 Wasm Component 替换 shared_module，保留 control、SQL 和三入口 |
| 默认安装 | `bin/initdb/initdb.c:1994,3146` | 初始化调用标准扩展 DDL，已存在库重启不自动补装 |
| 注册 | `backend/commands/proclang.c:76–118` | 校验处理函数及其签名，将真实 OID 写入 pg_language |
| 分发 | `backend/utils/fmgr/fmgr.c:420–442` | 通过目标函数 prolang 解析处理器，保留目标函数的身份和参数 |
| 校验与 DO | `backend/catalog/pg_proc.c:768`、`backend/commands/functioncmds.c:2144–2190` | 独立入口，允许其他语言省略 INLINE 或 VALIDATOR |
| 编译与执行 | `pl/plpgsql/src/pl_handler.c:240–302`、`pl_comp.c:120,990` | 插件持有语法、程序和变量规则，宿主提供当前调用的数据库能力 |
| 嵌入式 SQL 和异常 | `pl/plpgsql/src/pl_exec.c:1828–1893,4239–4252,4418` | 保留计划、参数绑定、子事务语义。指针、解析器回调和非局部跳转不能直接跨组件传递 |

PG 的关键是区分**谁实现入口**与**当前执行谁的函数**。例如调用 `f(42)` 时，入口来自处理函数，源代码、参数、所有者、权限、返回契约和诊断中的名字均来自 f。不能把处理函数当成用户目标函数再次进行普通 SQL 调用。

## 3. 组件与依赖方向

```text
客户端 SQL
  └─ Session → Catalog 快照 → RoutineDispatcher
       ├─ SQL / internal / 普通 Wasm 标量
       └─ Procedural(language_oid)
            └─ pg_language → pg_proc(handler_oid) → Wasm 语言入口
                 └─ plpgsql.wasm 〔PL 语法、编译器、执行帧、异常匹配〕
                      └─ WIT imports → 当前 Session 的 SPI → 同一事务的 SQL 引擎
```

| 位置 | 改造与边界 |
|---|---|
| [extensions](../../../extensions/Cargo.toml) | 增加 plpgsql 组件 crate、安装文件和版本化 wit 目录。沿用独立 workspace、wit-bindgen 与 wasm32-wasip2。现有 [解释器](../../../rust/plpgsql/src/lib.rs) 可作为纯 Rust 库保留，由组件单向依赖 |
| [sql-spi](../../../rust/sql-spi/src/lib.rs) | 保留原生 Rust 契约。Guest 适配器实现 Host 等 trait，宿主适配器调用 Session 的实现。WIT 只传可验证的数据和资源 |
| [wasm-runtime](../../../rust/wasm-runtime/src/lib.rs) | 持有 Engine、组件缓存、链接器、Store、限额和生成的绑定。对 SQL 暴露一次调用接口，不依赖 Session、Catalog 或 plpgsql |
| [sql](../../../rust/sql/src/languages.rs) | 按快照解析入口、构造 Invocation、提供 SPI 和清理作用域。可用 Rust trait 组织代码，移除按语言静态注册的最终分发路径 |
| [catalog](../../../rust/catalog/src/resolve/routine.rs) | 语言行、入口引用、成员关系、权限和依赖是持久化事实。运行时只缓存已校验的派生信息 |
| [server](../../../rust/server/src/instance.rs) | 删除直接注册和 Cargo 依赖。初始化配置决定预装包清单，标准配置包含 plpgsql |

保留 Guest 对 SQL 片段语法库的依赖，复用 [syntax.rs](../../../rust/plpgsql/src/syntax.rs) 的原始字节位置。SQL 语义绑定、优化、执行仍在 Host。若实测包体过大，先裁剪目标无关依赖并提取共享片段语法。不要在 Host 增加 PL 专用解析 RPC。依赖验收分两层，Server 的正常依赖树无解释器，且在不提供解释器源码的构建上下文中可解析 Cargo workspace。后者需要把解释器移出主 workspace 或独立打包，清除根 members、workspace.dependencies 和 SQL dev-dependency 对缺失路径的引用。

## 4. 安装与目录契约

使用 [已有包加载器](../../../rust/sql/src/extensions.rs) 和管理员维护的绝对路径。

```text
$SEEKDB_PLUGIN_DIR/plpgsql/
  plpgsql.control
  plpgsql--1.0.sql
  plpgsql.wasm
```

```ini
comment = 'PL/pgSQL procedural language'
default_version = '1.0'
module_pathname = '$libdir/plpgsql'
relocatable = false
schema = pg_catalog
```

`schema` 是拟新增的 control 选项。限制在批准的安装 schema，拒绝冲突的 WITH SCHEMA。固定解析路径，禁止从调用者的 search_path 劫持入口。安装脚本示例为目标语法。

```sql
CREATE FUNCTION plpgsql_call_handler() RETURNS language_handler
  LANGUAGE wasm AS 'MODULE_PATHNAME', 'call-handler';
CREATE FUNCTION plpgsql_inline_handler(internal) RETURNS void
  LANGUAGE wasm AS 'MODULE_PATHNAME', 'inline-handler';
CREATE FUNCTION plpgsql_validator(oid) RETURNS void
  LANGUAGE wasm AS 'MODULE_PATHNAME', 'validator';
CREATE TRUSTED LANGUAGE plpgsql
  HANDLER plpgsql_call_handler
  INLINE plpgsql_inline_handler
  VALIDATOR plpgsql_validator;
```

- [安装器](../../../rust/sql/src/session/ddl/extension.rs) 目前只接受函数。增加受限的 CREATE LANGUAGE 节点，沿用 DDL savepoint 和逐句刷新快照。拒绝事务控制、替换已有对象、脚本外模块路径和跨包引用。语言安装权限仍限管理员。普通角色使用已授权语言与安装插件的权限分开。
- 在一次安装中读取同一份组件字节并固定摘要。按 WIT world、入口角色和实际签名绑定。处理器经专门的语言 ABI 调用，禁止普通 SELECT、表达式和用户自行声明的伪类型函数调用特权入口。标量 ABI 仍限制 STRICT 和原有类型。无需为 validator 放开任意 oid 标量调用。
- `pg_proc` 的三行记录 wasm、包身份、摘要、导出和入口角色。语言行记录动态 OID、owner、trust、USAGE 和三个入口 OID。首版只接受本扩展内直接由 wasm 实现的处理器，避免分发环。用户函数存真实语言 OID、源码和签名。不能由函数体是否优化为表达式反推语言。
- 扩展拥有语言及三个入口。语言依赖入口，用户函数依赖语言，触发器等依赖用户函数。用 pg_depend 表达成员和普通依赖。禁止单独删除成员。RESTRICT/CASCADE、事务回滚和并发快照走同一套依赖遍历，按对象身份去重。安装任一步失败不得残留行、权限或缓存可见性。
- 标准安装在系统表可用后、对外就绪前执行。标准包缺失时初始化失败且可重试。最小发行版显式使用空预装清单。已安装库重启不覆盖 Catalog，缺包或摘要变化只让相关调用失败，诊断含包名和版本，允许管理员还原原包或卸载。已开始的调用固定组件引用，后续语句按快照重新解析。禁止无提示切换二进制。
- 首版升级采用保留原包、导出依赖 DDL、显式卸载和重装的维护流程。CASCADE 会删除依赖对象，不能在启动或升级中自动执行。在线 UPDATE 需要版本化不可变文件、事务切换和旧快照回收，另行实现。

## 5. 语言解析与执行

1. **解析**。将 [grammar.rs](../../../rust/parser/src/grammar.rs) 和 [ddl.rs](../../../rust/parser/src/ddl.rs) 中过程语言布尔标识改为语言名与函数体形式。FUNCTION、PROCEDURE、DO 共用名字解析。SQL 标准体及 internal、C、wasm 各保留自身语义。无 LANGUAGE 的 DO 默认查找 plpgsql，缺失时返回 42704。保留仅供 Guest 解析片段的语法模式。
2. **建函数**。根据当前事务快照查语言，检查 USAGE、签名、参数模式和能力。分配目标 OID，为 validator 提供当前 DDL 内可见的候选定义。可以通过只读调用上下文传递定义，避免要求插件自行查询未发布目录。校验失败回滚候选对象及依赖。按现有设置控制函数体检查。
3. **执行**。按目标函数执行权限、STRICT、配置和安全上下文建立作用域。固定真实参数类型、排序规则、返回描述、调用种类和快照。用语言行选入口，核对摘要和 ABI，执行，校验返回形状后发布结果。异常与正常返回均恢复原角色及设置。对 SECURITY DEFINER 等未支持组合继续明确拒绝。
4. **DO、过程和触发器**。DO 走 inline，缺入口报不支持。CALL 保留 OUT/INOUT 和原有事务限制。触发器分发按语言 OID，传递 OLD/NEW、时机、事件、表、参数及过渡表访问能力。区分跳过该行与返回含 NULL 字段的行。校验触发器结果与目标表描述。
5. **优化路径**。当前 [函数 DDL](../../../rust/sql/src/session/ddl/routine.rs) 接收 validator 提供的 Projection，部分函数可内联。首个贯通用例强制走解释器。正式版保留可选的 scalar/row 投影、断言与通知，Host 重新解析绑定并验证权限、可变性、空值、类型、依赖和错误上下文。仅允许经管理员批准的实现提供优化提示。无法证明等价时走 Handler。EXPLAIN、并行限制和用户可见错误均需对照。优化结果也依赖语言和组件版本。
6. **清理硬编码**。覆盖 [bootstrap](../../../rust/catalog/src/bootstrap.rs) 中固定语言与 handler 行、resolve/edit 中 prolang 白名单、触发器与 opclass 检查、[执行上下文](../../../rust/sql/src/session/functions.rs) 中 plpgsql_source、[表达式降级](../../../rust/optimizer/src/physical_planner/lower/expression.rs) 和 [标量错误处理](../../../rust/scalar/src/lib.rs) 中的语言标识。保留 SQL 兼容所需的默认名、设置名和诊断文本。以第二语言测试验证分发，无需机械删除所有字符串。

## 6. WIT 语言契约 v1

一个包可提供多个能力。普通标量 world 没有 SPI。语言 world 由版本化 WIT 生成 Host 与 Guest 绑定，SQL 入口签名是目录契约，WIT 签名是组件契约。以下为接口轮廓，省略类型定义和 imports，不能直接当作完整 WIT 编译。

```wit
world procedural-language {
    import types;
    import statements;
    import cursors;
    import scopes;
    import diagnostics;
    export validator: func(definition: definition-id) -> result<validation, diagnostic>;
    export inline-handler: func(source: list<u8>) -> result<_, diagnostic>;
    export call-handler: func(input: invocation) -> result<returned, diagnostic>;
}
```

按语言声明的能力校验可选入口，完整 plpgsql 实现三者。导出和导入逐项检查包名、接口版本、角色和类型。ABI 大版本不匹配拒绝安装。未授权数据库导入直接拒绝。工具链生成的未使用环境导入仅容许显式清单并链接到 trap。实例初始化、校验和执行分别限制能力，初始化阶段禁止访问 Session，validator 只允许读取候选定义、类型、配置和发出诊断。Host 对每次调用强制检查，即使模块手写也不能绕过。

| 数据 | 约定 |
|---|---|
| definition / invocation | 调用内定义句柄，目标 OID、原始源码字节、名称、实参类型、返回类型、OUT 绑定、集合标志、调用种类、触发器上下文。OID 用 u32 表示，不等价于授权 |
| value | 类型描述包含 OID、typmod、collation。独立 NULL 分支。布尔、整数、浮点、文本及 bytea 按值传输，保留原始字节和浮点位。numeric、时间、range 等使用明确的规范编码或宿主只读句柄，禁止复制 Rust 内存布局 |
| 结构值 | record 保留列次序、名称、类型和已删除槽。数组保留维度、下界和元素 NULL。Guest 运算要读取字段或元素时可批量解包，构造时由 Host 校验。domain 赋值经过 Host 约束检查。不能仅提供不透明句柄却要求解释器直接读内存 |
| returned | 区分 void、标量、行、集合结束、触发器跳过和替换行。SRF 通过受限批次提交，检查列数和类型，在调用成功后对外发布 |
| diagnostic | SQLSTATE、级别、message、detail、hint、对象名、内部查询、位置、PL 行号和语句标签。传输字节偏移，Host 转换用户位置并拼接调用栈。宿主判定可捕获性，Guest 不能伪造致命错误已恢复 |
| resource | 计划、流、复杂值和作用域使用分类型资源。按调用隔离并校验代次、所有权、生命周期、消费状态。释放、回滚或调用退出后旧引用失效，显式转交给 Session 的游标除外 |

### SPI 覆盖表

| 当前 Rust 契约 | 跨组件协议及行为 |
|---|---|
| [TypeCatalog / Types](../../../rust/sql-spi/src/types.rs) | 名字和类型解析、%TYPE/%ROWTYPE、复合槽、数组/domain/range、类型格式化、输入输出、赋值转换、记录构造。优先批量取描述，缓存限定本次调用 |
| [Parameters / Bind](../../../rust/sql-spi/src/statement.rs) | 位置参数单独传递。命名绑定提交可见作用域描述，包含遮蔽顺序、标签、标识符大小写、record 字段、冲突策略和 CURRENT OF 映射。Host 适配现有 Parameters，按 SQL Binder 的真实请求解析，返回引用槽及诊断。禁止文本替换 SQL |
| Statements / Plan | prepare、execute、read、stream、open，保留 Purpose、Demand、processed、首行、列描述和实际使用的参数。First/CheckMany 只控制返回需求，不能截断写入。open 消费 plan |
| Cursors | 可用性、生成名字、打开、按名字及代次查找、方向与位移、fetch/move、close。保留显式 refcursor 的事务生命期和隐式游标的自动关闭 |
| [Host / Diagnostics](../../../rust/sql-spi/src/lib.rs) | setting、check、nested、assign、assign-element、check-domain、notice、location、context、diagnostic 和受控异常块。预算、约束和回滚由宿主管理 |
| [Validation / Set](../../../rust/sql-spi/src/language.rs) | 候选定义、设置、源码跨度、通知、可选投影。集合分配先请求配额，超额直接终止。unresolved_argument 和 context 的语言文案由组件提供 |

绑定时只描述可见变量。不能提前求值所有变量，例如未赋值 record 在未引用时不应报错。首版以槽描述和可用值快照实现，未赋值和延迟异常显式编码，只有被解析到才触发。大值使用句柄。若原有解析依赖 Guest 动态逻辑，先由 Host 提供解析所需的候选路径，Guest 批量给出决定，Host 完成一次正式绑定。不得通过重试执行有副作用的 SQL 实现绑定。

## 7. 同步 SPI、递归和异常块

### 7.1 一次调用的生命周期

仓库锁定 Wasmtime 38.0.4。[当前 runtime](../../../rust/wasm-runtime/Cargo.toml) 没有开启 async。该版本 Store 数据要求 'static，[现有 Plan](../../../rust/sql-spi/src/statement.rs) 和 Session 均有借用生命周期。把借用强转为静态指针会在取消和嵌套时失去保护。另一个限制是执行 import 时不能假定可以任意回调同一活跃组件。

提议用 **Wasmtime 异步宿主函数挂起同步 Guest**，由原 SQL 线程在调用作用域内驱动。先验证此路径，再扩展协议。使用单独开启 async_support 的语言 Engine，避免影响同步标量 Engine。每个活动调用独立 Store 和实例，组件编译结果共享。

```text
Session 栈上 Driver<'call>  持有 &Host、Plan<'call>、作用域、资源表
          │ poll call_async
          ▼
Store<OwnedState>          只持有限额和一次请求/响应槽
          │ Guest 调用同步 WIT import
          ▼
func_wrap_async            放入拥有所有权的请求，等待响应
          │ Pending
          ▼
Driver                     用原 Session 同步执行 SPI，写响应并唤醒
          │ poll
          ▼
Guest 恢复                 返回或继续请求，成功后 post_return_async
```

每个 Store 最多一个在途请求。请求槽用共享所有权保存可 Send 的已复制数据和唤醒器，Driver 不借用正被 Future 占用的 Store。取走请求后先释放锁再执行 SQL。仅在收到请求或被唤醒后推进，区分其他 Pending，禁止忙轮询。没有后台 SQL 线程、独立连接或第二份事务。Driver 从创建到销毁固定在调用线程。取消时先停止推进并销毁 Future，确认没有活跃宿主操作，再销毁 Store 和借用资源。正常返回也检查 post-return 的错误。

递归例子为 A 的 SQL 调用 B，B 再次调用 A。每层得到独立调用帧和 Store，共享 Session、事务、取消信号、总资源预算和不可变 Component。不能跨层持有缓存锁、RefCell 可变借用或未释放的执行器锁。即使 A 和 B 来自同一模块也不复用活跃实例。

### 7.2 如何保留现有回调语义

**异常块**使用配对请求，Host 继续调用 [现有 subtransaction](../../../rust/sql/src/session/ddl/language/host.rs)。Guest 发出 enter，Driver 在 Host 的闭包内回复令牌并推进同一个已挂起的 Future，直到收到匹配的 leave 或失败。leave 成功请求令闭包返回 Ok，失败请求令闭包返回 Err。闭包完全退出后才回复 leave。SQL 错误将最内层作用域标为必须回滚，阻止后续写入或正常提交。Guest 在回滚确认后才运行 WHEN 分支。无异常块时错误传给外层 SQL。Host 维护严格的后进先出顺序，对错序、漏退、越权令牌和提前返回统一终止并回滚。Guest 不持有提交外层事务的权限。

```text
enter → 建立 savepoint → 执行块体
  ├─ 正常 leave → release → 回复成功
  ├─ SQL 错误 → rollback → 恢复配置、portal 和延迟检查 → 回复诊断 → WHEN
  └─ trap / 取消 / 协议错误 → 逐层回滚 → 丢弃实例 → 外层语句失败
```

声明变量按 PL 语义保留，数据库写入按保存点回滚。回滚本身失败优先报告事务失败。Guest 抛出的 RAISE 与宿主返回的可捕获错误都走同一退出路径。取消、内存超限、燃料耗尽、传输错误及事务致命错误绕过 WHEN OTHERS。不得把全部错误压成 WASM 字符串。

**行流**沿用 [Plan::stream](../../../rust/sql/src/session/ddl/language/statement.rs) 的执行器作用域。Guest 以 next / stop 消费。Driver 在 receive 闭包中响应 next，并继续服务循环体发起的嵌套 SQL，直到下一次 next 或 stop 才让 receive 返回。提前退出必须停止拉取。Reentrant 保留已有的写入发布时机，Collect 可按限额批量返回。首轮不做跨可观察副作用的预取。流、异常块和 nested 均在同一受深度限制的 Driver 栈上展开。验证任意嵌套时的借用、释放和错误顺序是实施前置条件。

### 7.3 一条必须先跑通的链路

```sql
CREATE TABLE audit_wasm(k int PRIMARY KEY);
CREATE FUNCTION nested_write(v int) RETURNS int LANGUAGE plpgsql AS $$
BEGIN
  INSERT INTO audit_wasm VALUES (v);
  RETURN v;
END $$;
CREATE FUNCTION guarded(v int) RETURNS int LANGUAGE plpgsql AS $$
BEGIN
  PERFORM nested_write(v);
  RAISE EXCEPTION 'undo';
EXCEPTION WHEN raise_exception THEN
  RETURN (SELECT count(*)::int FROM audit_wasm WHERE k = v);
END $$;
SELECT guarded(7);
SELECT count(*) FROM audit_wasm;
```

两次结果均应为 0。再把内层改为正常返回、唯一键冲突、强制 trap 和取消，分别验证写入可见、SQLSTATE、不可捕获失败及资源清理。独立连接看不到未提交写入。断言两层均进入 Wasm，避免投影优化绕过验证目标。

## 8. 资源、权限和性能

**权限边界**。包由管理员部署，复用现有文件名、普通文件、路径及大小检查。以一次读取的字节同时做摘要和编译，摘要只用于匹配安装版本。禁止默认 WASI、文件、网络、进程和任意内存访问。仅经批准的语言实现可标为 TRUSTED。语言可以执行用户定义的代码，沙箱不能替代 SQL 权限。每次 SPI 使用宿主确定的有效角色、事务、快照和 search_path。对只读、并行、触发器和验证阶段的限制在 Host 再次执行。不能从 Guest 参数切换身份。仅在调用成功且协议完整时发布结果。

**限额**。当前标量路径限制模块 8 MiB、线性内存 16 MiB、每次调用一百万 fuel。语言路径单独配置并实测，首轮以相同限制探测。语句统一核算所有嵌套调用的 fuel、总内存、Wasm 栈、Host 栈、实例数、句柄数、行和字节数、诊断大小及 SPI 次数。给子调用划拨剩余配额，退出归还未用部分，禁止递归重置额度。限制解码前的长度和分配量，宿主侧复制与 SQL 工作也要计费。纯计算循环通过 Wasmtime epoch 中断和 fuel 终止，SPI 使用原有取消机制。超时后关闭全部活动帧，验证下一条语句仍能工作。[parser 的 Wasm 栈检查](../../../rust/parser/src/budget.rs) 无法通过栈指针估算剩余空间，[循环](../../../rust/plpgsql/src/exec/loops.rs) 使用 stacker。需要显式语法和解释器深度预算、深嵌套及栈耗尽测试。

**缓存策略**。

| 层 | 首版 | 失效与后续优化 |
|---|---|---|
| 编译后的 Wasm Component | 实例级按摘要、ABI 和 Engine 配置分区，限制总字节和条目，编译时不持锁 | 旧调用持有引用直到结束，版本变更重新绑定，不用缓存绕过权限和包校验 |
| 入口解析 | 同一语句内按目录快照和对象身份复用 | DDL、回滚、重装或包变化后重新解析，禁止只用函数 OID 做跨语句缓存 |
| PL 程序 | 首先按调用编译，记录成本 | 若超过门槛，优先缓存不可变编译产物。键包含组件摘要、函数版本、实参类型、依赖版本和影响解析的设置。调用帧永不共享 |
| SQL 计划 | 沿用 sql-spi 当前调用内所有权 | 先复用现有 SQL 缓存机制。不得跨调用保留借用 Plan、游标或 Session。跨次复用需另证快照、角色及 DDL 失效正确 |

首版禁止跨调用共享可变 Guest 内存。若实例化成本突出，先验证预链接和分配器复用。避免带着上次调用的线性内存、全局变量和权限进入下次执行。

**对照测量**。同机同数据、同参数和相同优化级别，对照迁移前 Native 与 Wasm。各测冷启动、首次编译、热调用，至少五轮，记录耗时分布、吞吐、峰值 RSS、组件大小、实例数、编译次数、每次跨界调用和拷贝字节。负载覆盖空函数、逐行算术、循环一万次、单行查询、批量 FOR、异常回滚、触发器写入、递归和并发多 Session。单独报告有无投影优化。建议发布门槛为普通 SQL 和 math 吞吐下降不超过 3%，以 SQL 为主的 PL 场景 p95 增幅不超过 15%，小函数单独报告绝对微秒差与倍数，取得基线后在切换前冻结其预算。这些是拟议目标，尚无性能结论。超标时先定位实例化、编译、跨界或 SQL 成本，禁止通过跳过规则或减少工作量达标。

日志关联扩展版本、语言和函数 OID、调用深度、阶段及错误种类。指标记录缓存命中、编译耗时、SPI 等待、fuel、trap 和未释放资源。默认不记录函数体、参数和行值。

## 9. 分阶段交付

每一阶段均保持可构建，迁移期可以分别构建原生基线和候选版本做差分。生产请求不得在 Wasm 出错后自动重跑原生函数，否则有重复写入风险。

| 阶段 | 交付物 | 退出条件 |
|---|---|---|
| P0 固化行为 | 采集现有 pgtest、pg_regress、执行计划、错误、性能和依赖基线。最小 Guest 验证目标平台 | 解析实验可重复，列出依赖、平台及未覆盖行为 |
| P1 验证执行边界 | 版本化 WIT 最小子集、语言 Engine、Driver、一次 SQL、嵌套和异常作用域。用临时集成入口调用真实解释器 | 第 7.3 节及流内嵌套、trap、取消跑通。禁止伪造 Session 生命周期。若驱动不可行，先评估显式可恢复解释器，不进入大规模迁移 |
| P2 注册与安装 | 扩展脚本、语言 DDL、Catalog、依赖和权限，接入 wasm 三入口 | 从无插件到 CREATE EXTENSION、CREATE FUNCTION、DO、SELECT、DROP、回滚及重启，第二种语言无需内核专用注册 |
| P3 完整语义 | 补齐类型、变量、动态 SQL、游标、集合、过程、触发器、诊断和优化路径 | 完整差分矩阵通过，真实导出调用计数可查，没有功能走临时原生分支 |
| P4 发布与切换 | 打包、初始化、资源限制、平台和性能对照、故障演练 | 满足性能预算与回归要求。删除静态注册、固定 OID、临时入口和主 workspace 源码依赖。最小构建和默认安装均通过 |
| P5 对外复用 | 从已验证的 WIT、构建和打包流程提取 Rust SDK、示例和接口兼容检查 | 独立 Rust 仓库可以只依赖公开契约构建扩展 |

切换前失败时继续发布上一个已验证构建。切换后优先恢复与 Catalog 摘要一致的组件。若需回退 Server 和目录格式，恢复配套版本及切换前快照，在隔离环境复验后恢复服务。不要让旧 Server 直接读新目录，也不要把 DROP CASCADE 用作故障恢复。

## 10. 验证矩阵

| 场景 | 现有用例或新增集成断言 |
|---|---|
| 安装与对象依赖 | 对照 [native_extension.test](../../../tests/pgtest/cases/ddl/t/native_extension.test)。新增安装中途失败、重复安装、脚本越权、假入口、错误 ABI、缺文件、摘要变化、直接 DROP 成员、RESTRICT/CASCADE、并发重装和回滚 |
| 调用与异常 | [plpgsql_language.test](../../../tests/pgtest/cases/ddl/t/plpgsql_language.test)、plpgsql_attempt_settings、plpgsql_scope、plpgsql_write_diagnostics。比较 SQLSTATE、位置、调用栈、写入、设置和延迟约束 |
| 游标、循环、集合 | plpgsql_cursor_lifetime、plpgsql_cursor_motion、plpgsql_current_of、plpgsql_portal_resume、plpgsql_query_loops、plpgsql_sets、plpgsql_write_fetch。覆盖提前退出、嵌套写入、流消费和关闭后重开 |
| 类型、触发器与计划 | plpgsql_type_refs、plpgsql_point_array、plpgsql_polymorphic_edges、plpgsql_range_types、plpgsql_row_trigger、plpgsql_transition、plpgsql_function_explain、plpgsql_parallel_access |
| 完整基线 | 跑 [DDL 用例目录](../../../tests/pgtest/cases/ddl/t) 全部 plpgsql_*、[pg_regress 核心脚本](../../../tests/pg_regress/core/sql/plpgsql.sql) 和现有 Rust SQL 会话场景。上游未支持项以基线差分报告 |
| 隔离和故障 | 恶意测试组件尝试越权 SQL、过期资源、错序 leave、跨调用读值、超大返回、死循环、主动 trap。确认外层事务、连接复用和资源计数。故障注入删除一次回滚或摘要校验，确认测试失败 |
| 非 PL 路径 | 无插件初始化、标准初始化、重启、关闭、普通 SQL、SQL 函数、internal 及 [math](../../../extensions/math/math--1.0.sql) 标量扩展保持可用。至少检查 Linux x86_64 和 aarch64，其他目标单列 Wasmtime async 支持与构建状态 |

**下游决定**。本次只交付设计文档，不改变行为。对本地 seekdb_test 版本 a1474a517 按跟踪路径查找 plpgsql、Wasm、pg_regress 和 PG 协议，未找到可直接替代上述扩展用例的专用套件。实现阶段仍须检查实例初始化、安装布局、就绪、事务回滚、并发、内存限制与关闭场景。按实际修改在 PR 验证中附测试 SHA、平台和流水线结果，不能覆盖时提交有等价证据的跳过申请。当前未运行下游任务。

## 附录 A. 已完成的最小实验

在基线源码上使用 Rust 1.100.0，`cargo build --locked --offline --target wasm32-wasip2 -p plpgsql` 成功，有一处 parser/budget.rs 在 Wasm 上未使用参数的警告。库构建通过并不意味着已有语言组件。进一步在独立临时 workspace 中创建一个 cdylib，导出真实的触发器语法校验。以下为从仓库根目录复现实验的脚本，需预装目标、依赖缓存和 Wasmtime CLI。

```bash
set -eu
mkdir -p target
probe=$(mktemp -d "$PWD/target/pl-probe.XXXXXX")
cp Cargo.lock "$probe/"
mkdir "$probe/src"
cat > "$probe/Cargo.toml" <<TOML
[workspace]
[package]
name = "probe"
version = "0.1.0"
edition = "2024"
[lib]
crate-type = ["cdylib"]
[dependencies]
wit-bindgen = "=0.46.0"
plpgsql = { path = "$PWD/rust/plpgsql" }
sql-spi = { path = "$PWD/rust/sql-spi" }
[profile.release]
opt-level = "s"
strip = true
TOML
head -14 rust/plpgsql/src/lib.rs > "$probe/src/lib.rs"
cat >> "$probe/src/lib.rs" <<'RS'
use sql_spi::{Language, Validation};
wit_bindgen::generate!({
    world: "probe",
    inline: "package local:probe; world probe { export validate: func(body: string) -> bool; }",
});
struct Probe;
impl Guest for Probe {
    fn validate(body: String) -> bool {
        plpgsql::Handler.validate(Validation::Trigger(body.as_bytes())).is_ok()
    }
}
export!(Probe);
RS
export TMPDIR="$probe" CARGO_TARGET_DIR="$probe/target" RUSTC_WRAPPER=''
cargo build --offline --release --target wasm32-wasip2 --manifest-path "$probe/Cargo.toml"
file="$CARGO_TARGET_DIR/wasm32-wasip2/release/probe.wasm"
for body in 'BEGIN RETURN NEW; END' 'BEGIN IF ; END'; do
  wasmtime run -S cli=n -W unknown-imports-trap=y -W fuel=1000000 \
    --invoke "validate(\"$body\")" "$file"
done
```

实测文件 1,141,341 字节，Wasmtime CLI 46.0.0 依次返回 true、false。使用根锁文件作为独立 workspace 的解析起点，避免重新挑选被撤回的精确依赖。正式构建应提交扩展 workspace 自己的锁文件并使用 --locked。此实验会被链接器裁掉未引用的执行逻辑，不能推断完整模块大小、性能、Server 所用 Wasmtime 38.0.4 的执行结果或 SPI 可用性。

## 附录 B. P1 嵌套调用实验

运行 [tests/pgtest/wasm_spi.sh](../../../tests/pgtest/wasm_spi.sh)。需要仓库工具链和 wasm32-wasip2 目标。脚本从源码构建 [plpgsql.wasm](../../../extensions/plpgsql/src/lib.rs)，再显式运行需要该产物的 [SQL Session 测试](../../../rust/sql/src/session/tests/wasm_spi.rs)。默认产物在 `extensions/target/wasm32-wasip2/release/plpgsql.wasm`。可通过 WASM_GUEST_TARGET_DIR 指定其他 Guest 构建目录。

```text
Session A → LanguageRegistry 中的实验入口 → Store A → PL/pgSQL 解释器
    → execute 导入挂起 A → Session A 执行 PERFORM nested_write(v)
        → Store B → 同一个组件的独立实例 → execute 导入挂起 B
            → Session A 插入记录 → B 恢复并返回
    → A 恢复 → RAISE → Host 回滚保存点 → WHEN 中再次读表
```

[宿主](../../../rust/wasm-language/src/lib.rs) 使用 Wasmtime 38.0.4 的异步 fiber。当前线程只驱动这一次调用，挂起原因限定为同步 SPI 请求和固定燃料间隔。后者让纯计算循环也能周期性检查 Session 取消状态。每次调用使用独立 Store，限制 16 MiB 线性内存和五千万 fuel。异常块在已有 Host::subtransaction 闭包内继续推进同一 Future。只有该闭包返回后才允许 Guest 继续执行异常处理。SPI 的可捕获失败强制当前块回滚，trap 直接退出宿主驱动。

**范围**。这是开发依赖中的实验入口，生产 Server 继续使用原生 Handler。DDL 校验仍用原生解释器，测试丢弃可内联投影，执行阶段只走 Wasm。当前 [WIT](../../../extensions/plpgsql/wit/language.wit) 限制为一个具名 int4 参数、可空 int4 返回、丢弃结果的语句和单列整数表达式。支持 SQLSTATE 和主消息。未实现完整诊断、配置、局部变量作用域绑定、流与游标、触发器、集合、跨调用总预算、组件安装和生产权限模型。只在测试中加载自行构建的可信组件。该实验不满足完整 P1 或生产切换条件。
