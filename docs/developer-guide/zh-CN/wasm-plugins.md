# Wasm 插件开发与验证

PL/pgSQL 的解析、解释执行和报错定位随 `plpgsql.wasm` 交付。Server 可单独构建。语言扩展沿用 PostgreSQL 的处理器注册方式，用户函数在目录中保存源码，同一种语言的函数共用一个组件。内核保留 PostgreSQL 的默认语言名、预装规则和兼容设置。已有的 SQL 表达式投影由插件在校验时提供，出错后不会换用原生解释器重试。

## 从安装到执行

| 模块 | 职责 |
|---|---|
| [SQL 语言目录](../../../rust/sql/src/languages.rs) | 按数据库、目录快照和语言 OID 查包，核对文件身份与登记的 SHA-256 |
| [wasm-runtime](../../../rust/wasm-runtime/src) | 共享 Engine、加载和预链接、限制资源。标量用同步调用，过程语言用可挂起的异步调用 |
| [sql-spi](../../../rust/sql-spi/src) | 类型、语句、计划、游标、诊断、子事务和共享消息定义。SQL Session 提供实现 |
| [语言 SDK](../../../extensions/sdk/language/src) | 适配 WIT、序列化、SPI 回调和批量输出 |
| [PL/pgSQL](../../../extensions/plpgsql) | 实现 Language 和 PL/pgSQL 语义 |
| [标量 SDK](../../../extensions/sdk/scalar) | 固定绑定生成器版本，导出签名由插件自己的 WIT 声明，示例见 [math](../../../extensions/math) |

`CREATE EXTENSION` 校验 control、安装脚本、模块大小和入口签名。单文件最大 8 MiB。过程语言包安装时要求导入 `spi-v3`。预链接失败时不注册语言。普通标量函数限制为严格的 float8 参数，返回 float8 或 bool。

每个运行时按编译优化配置延迟创建 Engine。Release 下标量插件和过程语言共享同一个 Engine，Debug 下过程语言单独使用关闭编译优化的 Engine。每类按插件名持有一个当前版本，文件变化时重新检查摘要。编译只占用同名槽位。调用持有预链接对象的 Arc，卸载移除槽位，正在执行的调用仍有自己的引用。DDL 回滚或其他数据库继续使用该语言时可从有效目录重新加载。缺包、坏包、摘要不符都报错。更新插件时先处理依赖并卸载，再换包和重装，多个库共用文件时要一起安排。

重启清空内存中的引用。Wasmtime 管理 `<data_directory>/cache/wasmtime` 中的编译缓存，命中后仍需读包、验证、反序列化和预链接。目录由服务账号私有，Unix 新建权限为 0700。目录不可用或权限过宽时允许重新编译。不要从不可信来源复制缓存。卸载不会主动删除 Wasmtime 的磁盘文件。

## 新增过程语言

1. 在 `extensions/` 下新建独立 crate 并加入该目录的工作区，参考 [组件清单](../../../extensions/plpgsql/Cargo.toml)。使用 cdylib 和 wasm32-wasip2。实现 [sql_spi::Language](../../../rust/sql-spi/src/language.rs) 和 Default。校验只做静态检查，inline 执行匿名块，call 按 Invocation 区分函数和触发器。仅在需要投影或语言特有诊断时实现可选方法。
2. 使用下面的薄入口。SDK 生成 [WIT 3.0.0](../../../rust/sql-spi/wit/language.wit) 的 validator、inline-handler、call-handler 导出。需要数据库能力时通过 Host 请求，不跨调用保存 Session、计划、游标或回调引用。

   ```rust
   type Plugin = language_sdk::Component<interpreter::Handler>;
   language_sdk::abi::export!(Plugin with_types_in language_sdk::abi);
   ```

3. 仿照 [control](../../../extensions/plpgsql/plpgsql.control) 和 [安装脚本](../../../extensions/plpgsql/plpgsql--1.0.sql)，统一替换包名、语言名和处理函数前缀，保留三个导出名、函数签名和 MODULE_PATHNAME。安装脚本只允许这组声明。把组件、control 和版本 SQL 放入 `plugins/<name>/`，文件名分别为 `<name>.wasm`、`<name>.control`、`<name>--1.0.sql`。由管理员部署，经 `CREATE EXTENSION` 注册，在函数或 DO 中显式指定语言。
4. 现有接口可表达的语言不需要修改内核。新增语义若要求额外数据库能力，应先定义语言无关的 SPI 接口。加入标准发行包与默认预装是独立的产品决策。

## 消息和资源

[协议](../../../rust/sql-spi/src/wire.rs) 使用具名 MessagePack 字段，兼容 SQL 类型中省略默认字段的编码。行直接写入批次缓冲，按二进制字节串发送。每批最多 256 行、256 KiB。单行超过字节阈值时单独发送，仍受内存限制。只收集结果的流可以批量回调。循环体能执行其他 SQL 的流每行刷新，以维持取行和写入顺序。

编码单个值时，按整块字节串传递内联字节、二进制内容、带布局的值和带存储信息的值。编码期间借用原有数据，解码后的 ScalarValue 拥有自己的内容，可以在接收缓冲释放后使用。文本仍保留原有的 MessagePack 字符串标签。行式和列式 FlatBuffers 仅用于[独立对照实验](../../../tests/pgtest/wasm_codec/README.md)，不参与产品构建。

### 表达式与类型

过程语言通过 WIT 的 `list<u8>` 传递消息。普通 SQL 表达式由 Host 绑定并求值。函数签名、参数绑定或结果列提供 SQL 类型，行内的[值标签](../../../rust/values/src/scalar_value/wire.rs)说明如何读出数据。例如 int4 和 int8 都可以使用 Signed，NULL 也需要结合列类型理解。不能根据字节能否解码成 UTF-8 判断 SQL 类型。

新增 SQL 类型时，先检查能否复用已有值表示，再验证类型解析、赋值、返回和 NULL 往返。新值表示需要同步更新两端编解码。普通标量插件直接使用 WIT 签名，目前参数限 float8，结果限 float8 或 boolean。

验证新类型时可以先运行普通 SELECT，再分别用 LANGUAGE SQL 和 LANGUAGE plpgsql 的同签名函数返回输入值，最后验证表达式、赋值和 NULL。当前实测枚举、域和命名复合类型可以往返。直接 SELECT 可返回 tsvector，但两种函数声明使用 tsvector 时都返回 0A000。用匿名 record 作为入参则在创建时返回 42P16。排查时应先确认失败阶段。

### 复用参数化标量表达式

同一段 SQL 反复计算、只有参数值变化时，过程语言可以复用本次调用中的计划。SQL 引擎解析类型、选择函数并执行表达式。插件负责从自己的变量环境取值，无需实现算术、类型提升或 NULL 规则。

1. 第一次实际执行时调用 `Host::prepare(source, bind, Purpose::Expression)`。按原有的 `Plan::read` 接口获取初次结果，保留列类型和诊断信息。
2. 检查 `Plan::expression_parameters()`。返回 `Some(ids)` 才能复用。按给出的顺序把每个 ID 对应到本地变量。命名绑定的 ID 来自这次 `Parameters::resolve`，位置绑定从零开始。变量位置或声明类型不稳定时，释放计划并在下次重新准备。
3. 后续执行按同一顺序读取**当前值**，用 `Plan::evaluate(&values)` 获取一个 `ScalarValue`，按 `plan.columns()[0]` 的声明解释结果。每次都是一次带参数的 SPI 求值，请求不再携带 SQL 文本。失败时传播原 SQL 错误，禁止为重试而再执行原表达式。
4. 离开有效作用域就释放计划。禁止跨调用、跨会话、跨回滚或在解析环境可能变化后继续用同一份绑定。SDK 按原先的 `Release` 规则归还句柄。即使 Wasm 实例由同一条语句复用，计划表也仅属于一次调用。

[SQL 层](../../../rust/sql/src/session/spi.rs)先在优化前排除有关系、子查询或非 immutable 投影的表达式，再检查物理计划是否为单行单列投影。当前只接受参数化计划。标量层允许内建类型的参数、常量、不可变的标量函数和简单比较，表达式节点和参数个数各不超过 64。复杂表达式仍可由普通计划执行。每次求值检查参数、取消和超时。直接参数连续时借用参数切片，其余调用复用 SQL 求值器及当前执行的参数缓冲。

[PL/pgSQL](../../../extensions/plpgsql/interpreter/src/exec/expressions.rs) 用词法作用域和表达式源码偏移定位循环里的绑定。首次经过某个分支时才准备它，不会提前计算未进入的分支。记录字段、整行结果和不能保证变量布局稳定的情形不复用。普通 SQL、嵌套块和嵌套循环等边界会清理外层绑定。离开循环或出错时释放该循环的计划。不同函数调用间的过程编译和计划复用不在此范围。

[消息定义](../../../rust/sql-spi/src/wire.rs)增加 `PrepareExpression(sql, binding)` 和 `Evaluate(id, values)`。准备回复比 `Prepare` 多一个可选的参数 ID 列表，求值回复为单个值。WIT 导出和原有 `Prepare` 回复保持不变。使用新操作时请配套构建 Server 和 SDK。

### 将查询结果直接交给调用方

在返回集合的函数中，插件通过 [RowReceiver](../../../rust/sql-spi/src/language.rs) 选择输出方式。

- `emit(row)` 输出插件生成或修改的行。SDK 会缓冲这些行，达到批次阈值或函数正常结束时发送。
- `append_plan(plan)` 按查询的输出顺序追加整条结果流，返回实际追加的行数。调用之前插件要核对列数和类型，并确认每行无需额外转换。若要执行循环体、包装复合值或变换列，仍通过 `Plan::stream` 读取行。

[SDK](../../../extensions/sdk/language/src/lib.rs) 先发送此前缓冲的行，再发送 `Forward(id)`。[宿主](../../../rust/wasm-runtime/src/language/spi.rs) 在当前调用的计划表中查找已有句柄，将查询流直接接到当前集合的接收器。未绑定结果接收器、无效句柄或已释放的句柄都会报错。计划仍按已有的 Release 规则释放，无需额外的结果表或跨调用引用。

对 4096 个小整数，旧协议按 256 行分批，需要 16 批输入和 16 批输出。现在原样转发时只需一次转发请求及行数应答，仍有准备计划、校验列类型和释放计划等操作。SQL 端仍逐行收集结果、核算内存并执行外层聚合。插件只在需要数据时才接收行。

WIT 3.0.0 增加了转发操作并更新了准备查询的用途枚举。Server 和过程语言组件需要配套构建，先前使用 `spi-v2` 的组件会在安装时被拒绝。标量接口保持不变。

过程语言默认每次调用新建 Store 和 Instance。标量插件在一次表达式执行期间复用绑定的 Store。两类插件都不跨会话共享可变状态。语言驱动在挂起时检查取消，陷阱、超时和内存错误沿用 SQL 错误处理。

| 资源 | 边界 |
|---|---|
| 取消 | 关闭 fuel。每个 Engine 约每 10 ms 推进一次 epoch，标量调用在同步回调中检查 SQL 取消和超时。过程调用让出执行权，由驱动检查相同条件。没有设置超时且没有取消时，循环可一直执行。无会话的语言校验入口没有 SQL 取消探针，只部署审核过的组件 |
| 线性内存 | 同语句存活的 Store 合计 64 MiB，标量单 Store 16 MiB。每个 Store 前 2 MiB 为镜像与初始分配预留，只计入 Wasm 总额。之后新增部分还须通过 SQL 内存预留 |
| 栈和对象 | Wasm 栈 512 KiB，SQL 例程嵌套最多 16 层。每 Store 最多一个线性内存、16 个实例、4 张表，每表 16384 个元素 |

SQL 返回行仍按保留量计费。编译器、缓存和 Host 临时缓冲区不在这个线性内存总额内。校验与独立诊断使用各自的受限 Store。只部署管理员审核过的插件。

### 语句级实例复用

PL/pgSQL 已启用 `language-sdk` 的 `statement-reuse` feature。其他语言可以选择同一 feature，或直接实现 [WIT](../../../rust/sql-spi/wit/language.wit) 中的 `reusable-language` world。Host 只检查额外导出 `statement-reuse: func()` 的名称和签名，不调用它。

**只有每次调用都能独立执行的插件才可声明复用。** Wasmtime 不会在返回时清零线性内存或重置全局变量。Guest 应释放临时对象，允许分配器复用空间，不能让上一行的值、权限、错误或 SPI 句柄影响下一次执行。Host 无法通过检查导出验证这项承诺。需要逐次清空内存的插件应使用默认接口。

- 每条 SQL 最多保留一个空闲实例。只有同一组件、函数 OID、执行角色和语句预算全部匹配时才能取用。调用前取走实例，成功解码且通信已结束后才能放回。语句成功或报错返回时释放。
- 校验、匿名块、触发器、集合返回、嵌套调用、`SECURITY DEFINER` 和带函数级 `SET` 的调用均使用独立实例。
- 每次重新绑定 SQL 执行上下文、计划表、取消检查和内存预留。空闲实例仍计入语句 Wasm 总额。线性内存超过 2 MiB 后，本次调用可在预算内继续，返回时销毁实例。发生错误、取消、超时或 trap 时也丢弃实例。

## 构建与定向验证

```bash
python3 build.py build --minimal --release
python3 extensions/build_plpgsql.py --with-math target/minimal/release/plugins
python3 tests/pgtest/language_package.py target/minimal/release/seekdb target/minimal/release/plugins/plpgsql
python3 build.py build --release
bash tests/pgtest/wasm_spi.sh target/release/seekdb
cargo test --locked --manifest-path extensions/Cargo.toml -p plpgsql --lib
python3 tests/pgtest/wasm_bench.py target/release/seekdb
```

上面使用默认输出目录。需安装 wasm32-wasip2 和 psql。标准构建只附带 plpgsql。测试脚本额外构建 math。最小部署的无插件场景使用独立空插件目录启动，随后动态补包。显式设置 SEEKDB_PLUGIN_DIR 时它优先于可执行文件旁的 plugins。

## 语句级实例复用的 Release 对照

2026-12-25，代码 `06bbd2957a`。两个目录使用同一份 Release Server 和 PL/pgSQL 包。仅在对照副本中把 Wasm 文件里的 `statement-reuse` 等长替换为 `statement-other`，使 Host 忽略声明。用下列命令预热、交替执行六轮并校验每次 SQL 结果。表中为整条 SQL 的中位耗时，单位 ms。

```bash
taskset -c 1-4 python3 tests/pgtest/wasm_bench.py "$ON/seekdb" --previous "$OFF/seekdb" --calls --rounds 6
```

| SQL 场景 | 关闭复用 | 启用复用 | 关闭时 CPU | 启用时 CPU |
|---|---:|---:|---:|---:|
| 1000 行逐行调用 plus1 后求和 | 600.06 | 356.45 | 540 | 340 |
| 调用一次 sum_scalar，过程内循环 1000 次 | 193.70 | 162.28 | 175 | 160 |
| 调用一次 sum_n，过程内循环 10000 次 | 1751.69 | 1765.90 | 1570 | 1605 |

`SELECT sum(plus1(i)) FROM generate_series(1,1000) t(i)` 得到 501500。每行进入一次 PL/pgSQL，函数体执行 `RETURN v+1`。整条 SQL 耗时下降 40.6%，吞吐从约 1666 行/秒升至 2805 行/秒。六轮范围分别为 554–943 ms 和 315–468 ms。前一次开发构建同场景为 651.59 → 411.27 ms。两种循环各只进入一次插件，无法命中复用，测量波动不能归因于该优化。每行的 PL 解析执行和 SPI 准备路径仍然存在。

另用独立测试组件在全局变量中记录调用次数。同一连接连续执行两条四行查询，每条都得到 1、2、3、4。关闭声明后各行均为 1。交替调用两个不同函数时计数始终为 1。开启复用后让第二行临时分配 3 MiB，四行得到 1、2、1、2。触发 trap 后同一连接的下一条查询从 1 开始。计数器仅用于观察实例生命周期，生产插件不得依赖这种状态。

进一步的[逐行调用分段计时与计划复用实验](wasm-call-profile.md)覆盖真实表扫描、相同表达式的过程循环及插件入口开销。

## 逐行调用和过程循环的 Release 对照

构建脚本对 Rust Guest 使用 `opt-level=3`、`lto=fat`、`codegen-units=1` 并移除调试符号。对照时为每个 Server 分别准备相邻的 `plugins/plpgsql` 目录。可以只指定当前版本，也可以加入原生版本和先前的 Wasm 版本。

```bash
python3 tests/pgtest/wasm_bench.py target/release/seekdb --calls --rounds 6 \
  --native "$NATIVE_SERVER" --previous "$PREVIOUS_WASM_SERVER"
```

每个版本使用独立数据目录，先安装、预热和校验结果，再轮换执行顺序。脚本输出每轮的 psql 查询耗时和 Linux 服务进程 CPU 时间，以及两者的中位数。CPU 时间含后台任务，精度受系统时钟节拍限制。共享机器上的调度等待会影响查询耗时。

| 场景 | 计算内容 | 校验结果 |
|---|---|---:|
| rows1000 | 对 1 至 1000 逐行调用加一函数后求和 | 501500 |
| loop1000 | 一次标量调用，FOR 循环累加 1 至 1000 | 500500 |
| loop10000 | 一次集合函数调用，FOR 循环累加 1 至 10000，最后仅返回一行 | 50005000 |

### 关闭 fuel 后的对照

使用相同的 Release 插件，对比 `75ae2dc085` 与 `b643c09b53` 对应的宿主，分别预热并交替执行。下表为中位数，单位为毫秒。PL 场景各 5 轮。math 使用 `SELECT sum(wasm_add(i::float8,1::float8)) FROM generate_series(1,100000) t(i)`，共 10 轮，结果为 5000150000。共享机器的样本存在波动，小幅差异仅供参考。

| 场景 | 开启 fuel 查询耗时 | 关闭后查询耗时 | 开启 fuel CPU | 关闭后 CPU |
|---|---:|---:|---:|---:|
| rows1000 | 524.32 | 504.30 | 510 | 500 |
| loop1000 | 155.90 | 148.26 | 150 | 140 |
| loop10000 | 1526.01 | 1495.62 | 1500 | 1440 |
| math 加法 10 万次 | 447.28 | 411.11 | 375 | 345 |

另测普通 PL 标量累加 10000 次，返回 50005000。纯 Wasm 自旋在设置 statement_timeout 后返回 57014，后续调用成功。连续 25 次 PL 写入后超时均返回 57014，表内没有遗留行。

### 历史构建参数对照

下表记录启用 fuel 时的历史数据。当时普通标量累加 10000 次会耗尽额度，因此长循环使用集合函数。关闭 fuel 后仍保留这个基准签名用于对比。

在 Linux x86_64、Rust 1.100.0、Wasmtime 48.0.12 下，固定 `18a96df7e1` 的 Release Server，只换用不同编译参数的插件。下表为六轮中位数，单位为毫秒。

| 场景 | 原构建 CPU | 速度优先 CPU | 原构建查询耗时 | 速度优先查询耗时 |
|---|---:|---:|---:|---:|
| rows1000 | 690 | 630 | 1032 | 983 |
| loop1000 | 240 | 210 | 304 | 363 |
| loop10000 | 2395 | 2020 | 4107 | 2480 |

插件从 2,264,414 增至 2,809,581 字节。三项 CPU 中位数均下降，短循环查询耗时中位数上升。另一次低争用逐行对照中，16 次查询的耗时中位数从 570.45 降至 507.46 毫秒。编译参数不改变 SPI、调用隔离或函数执行语义。

## 批传输版本的 Release 测量方法

Linux x86_64，Rust 1.100.0，Wasmtime 38.0.4，Server 使用 release，组件使用 release、opt-level=s 和 strip。先在 `40697f55e8` 保存二进制和插件，再修改运行时。复测时使用同一台机器、同一脚本、各自的独立新数据目录。脚本用 psql 计时并断言结果。安装和重启各取一次，其余 SQL 每组在同一连接执行五次取中位数。首次安装包含编译、校验和目录写入。重启指标从 Server 就绪后发出第一条函数调用算起，不包含进程启动。RSS 取整个 Server 进程的 VmHWM。

[微测量](../../../tests/pgtest/wasm_instance.rs) 使用同一个探针加载两版插件，编译一次并预链接，将未调用的导入设成陷阱。忽略第一次实例化，再取 1000 次中位数。它不执行导出、不走 SQL，也不包含实际调用中的内存预留和回调。下列命令适用于仓库默认的 Linux 构建目录，若有多份 Wasmtime 产物，应选取被测 Server 对应的 rlib。

```bash
rustc --edition 2024 -C opt-level=3 -C panic=abort \
  --extern wasmtime="$(ls -t target/release/build/wasmtime/*/out/libwasmtime-*.rlib | head -1)" \
  $(printf -- '-L dependency=%s ' target/release/build/*/*/out) \
  tests/pgtest/wasm_instance.rs -o target/wasm-instance
target/wasm-instance target/release/plugins/plpgsql/plpgsql.wasm
```

| 探针指标 | 初始版本 | 本次组件 |
|---|---:|---:|
| 文件字节 | 1,775,757 | 2,240,107 |
| 单独编译 | 6.500 s | 7.066 s |
| 创建 Store | 928 ns | 629 ns |
| 创建 Instance | 33.002 µs | 22.592 µs |

单独实例化的耗时远小于这组简单函数的 SQL 端到端耗时。暂不引入 Store 池。首次编译和组件体积仍有成本，原生磁盘缓存主要帮助再次加载。只改 MessagePack 且仍逐行传输的中间版本，4096 行耗时约 49 ms。分批减少了往返次数，仍要为每一行做两次编码和两次解码。下文单独对照使用原生解释器及计划转发的结果。

## 批传输版本的 SQL 端到端结果

最后一组使用相同的基准脚本，等本次构建和定向测试结束后依次启动两版 Server。优化后的二进制在提交 a7e2e0b1a0 前以该提交的源码构建，内嵌版本号为 08b44650ff。

| 场景 | 初始版本 | 优化后 |
|---|---:|---:|
| 空目录首次安装 | 6939.935 ms | 8405.407 ms |
| 重启后首次调用 | 5668.872 ms | 65.396 ms |
| 已加载函数调用 | 1.787 ms | 1.004 ms |
| 100 次逐行调用 | 57.897 ms | 70.033 ms |
| PL 循环 100 次 | 1.583 ms | 2.227 ms |
| 函数内执行一条查询 | 1.067 ms | 1.094 ms |
| 4096 行结果求和 | 46.250 ms | 14.587 ms |
| 递归求和，5 层 | 4.864 ms | 4.947 ms |
| 嵌套后抛错并捕获 | 3.477 ms | 3.528 ms |
| 安装及查询进程峰值 RSS | 99.0 MiB | 120.6 MiB |
| 重启进程峰值 RSS | 98.4 MiB | 77.8 MiB |

按整条语句折算，逐行调用从 579.0 到 700.3 µs/行，约 1727 到 1428 行/秒。集合吞吐从 88.6 到 280.8 千行/秒。两者都包含 SQL 执行和客户端往返。

同机还有其他作业，短查询受调度影响。另一次与架构检查重叠的复测中，100 次逐行调用为 66.525 ms、递归为 6.987 ms、4096 行为 16.870 ms、重启首次调用为 114.997 ms。不能据此承诺单行调用、循环或递归的稳定提速。缓存目录观测到约 4.8 MB 的文件。

## 批传输版本与原生解释器对照

此前的 14.587 ms 来自 Wasm 优化前后对照。这里单独用迁移前的 SeekDB 原生 Rust PL/pgSQL 作为基准，重新测量两版，并在每个版本内执行纯 SQL。两版均为 Release，使用独立的新数据目录。原生版来自 `04a96956f6`，当前版使用上表的 Wasm 二进制。计时不含启动、插件安装和创建函数。

```sql
CREATE FUNCTION seq1() RETURNS SETOF int LANGUAGE plpgsql AS $$
BEGIN RETURN QUERY SELECT i FROM generate_series(1,4096) t(i); END $$;
SELECT sum(i) FROM generate_series(1,4096) t(i);
SELECT sum(v) FROM seq1() t(v);
```

用 psql 从同一台机器串行发起查询。两个 Server 采用 ABBA 顺序轮换两轮，每个连接内也按 ABBA 交替执行纯 SQL 和函数。每种查询每连接预热 6 次、计时 10 次。下表每格取 40 次中位数，每次都验证只返回一个值 8390656。

| SeekDB 版本 | 纯 SQL | 通过 seq1() | 两个中位数之差 |
|---|---:|---:|---:|
| 原生 PL/pgSQL | 2.1630 ms | 4.1175 ms | 1.9545 ms |
| Wasm PL/pgSQL | 2.3785 ms | 11.8115 ms | 9.4330 ms |

同一函数在 Wasm 版耗时为原生版的 **2.87 倍**，多 7.694 ms，按 4096 行均摊约 1.88 µs/行。相对当前版直接执行 SQL，函数耗时为 4.97 倍。这个差值包含解释执行、结果处理和两个版本的其他变化，无法单独归因于 Wasm 跨界。

复现时先从对应的历史源码构建原生 Server，再运行以下命令。原生二进制只用于离线测试。

```bash
python3 tests/pgtest/wasm_bench.py target/release/seekdb --native "$NATIVE_SERVER"
```

## 计划转发的 Release 对照

使用上面的 seq1 函数和纯 SQL，新增一组批传输版本对照。三个独立 Server 依次交替执行，顺序为原生、转发、批传输，再反向执行，重复两轮。每项取 40 次预热后计时的中位数。每次仍校验 SUM 为 8390656。

| 实现 | 纯 SQL | seq1 返回 4096 行，外层求和 |
|---|---:|---:|
| 原生 Rust PL/pgSQL | 2.562 ms | 5.008 ms |
| SPI v2 分批往返 | 2.991 ms | 14.179 ms |
| SPI v3 计划转发 | 2.740 ms | 5.924 ms |

转发版耗时较批传输版降低 58.2%，为本轮原生版的 1.18 倍。对照的是整个 SQL 的延迟，包含集合收集和聚合。此结果只适用于这里的单列整数、原样输出场景。运行时仍需实例化组件，执行解释器，并向 SQL 结果集追加行。转发版还在 Guest 本地解析内置函数签名类型，省掉了对应的 SPI 查询。

原生基准版本为 `04a96956f6`，批传输沿用前文的 v2 二进制。转发版使用 `7e41ad513c` 的源码，构建时内嵌版本号为 `27d66ee5ac`。复现时要为两个 Wasm 版本分别提供匹配的同级插件目录。

```bash
python3 tests/pgtest/wasm_bench.py target/release/seekdb \
  --native "$NATIVE_SERVER" --previous "$BATCH_SERVER"
```

### 本轮操作与验证

- 复用调用内计划表，增加通用转发请求。保留复合值包装和可重入循环的逐行处理。旧版 SPI 安装被拒绝，换回新组件后可注册。
- 复现旧版多列函数在创建时发生的 22000 错误。SPI 单独表示未绑定列结构的 RECORD，保留持久化类型的校验规则。内置签名类型通过共享的 SQL 类型定义解析。
- Release Server 上执行了 plpgsql_sets.test 的混合输出、匿名输出列、动态列、展开行和复合值用例。验证顺序、ROW_COUNT、FOUND、空结果、列类型错误、内存不足、异常及回滚。定向 SQL 17 项、SPI 和运行时 3 项、解释器 3 项通过。构建、架构检查、安装重装和标量插件验证通过。

## 批传输版本的验证与操作记录

| 操作 | 原因与验证结果 |
|---|---|
| 固定基线和 SQL 断言 | 首轮优化前保存 Release Server 和组件，之后重跑相同脚本，避免只看 Debug 编译耗时 |
| 拆 SDK、合并 Host、移除内核旧块语法 | `cargo tree --locked --offline -p server --edges normal` 只含 wasm-runtime 和 sql-spi 这两个相关宿主模块，无 Guest SDK、wasm-language 或 plpgsql。最小 Release 和架构检查通过 |
| 切换二进制协议和批量传输 | 1 个协议测试验证阈值、超大单行和坏消息。实际进程拒绝旧版 SPI，随后能安装新版。SQL 测试覆盖 515 行混合输出的顺序和 NULL |
| 统一资源管理 | 2 个资源测试通过。用临时副本把共享内存上限放宽一倍，测试捕获了变异。曾观察到参数绑定超时丢失 SQLSTATE，修复后同一会话连续 10 次超时通过，另用 Release 进程验证 25 次均返回 57014 且写入表为空 |
| 定向验收 | 15 个 SQL 测试、3 个解释器语法测试通过。覆盖嵌套 SPI、保存点、触发器、游标、诊断、递归、取消和内存。独立进程验证空插件目录启动、安装、卸载、重装、改名、缺包、坏包、错误接口、摘要变化、恢复、跨库隔离与 math 标量函数 |
| 构建与归档 | 标准构建和最小构建均通过。本地执行 CI 的离线构建、架构和依赖检查，独立构建的三个语言插件文件与标准包逐字节一致。Linux 调试版归档往返校验了 235 个依赖声明和三个插件文件。没有构建正式 dist 发行包。验证范围不含远程 seekdb_test 或全库回归 |

目前验证了同一组件改名后以新 OID 注册和执行，尚未实现第二种语言。上述数据没有验证压测下的并发尾延迟，也未对所有消息做逐条跨界计数。
