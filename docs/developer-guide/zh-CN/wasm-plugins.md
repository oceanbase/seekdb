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

`CREATE EXTENSION` 校验 control、安装脚本、模块大小和入口签名。单文件最大 8 MiB。过程语言包安装时要求导入 `spi-v2`。预链接失败时不注册语言。普通标量函数限制为严格的 float8 参数，返回 float8 或 bool。

每个运行时按同步和异步配置各延迟创建一个 Engine。每类按插件名持有一个当前版本，文件变化时重新检查摘要。编译只占用同名槽位。调用持有预链接对象的 Arc，卸载移除槽位，正在执行的调用仍有自己的引用。DDL 回滚或其他数据库继续使用该语言时可从有效目录重新加载。缺包、坏包、摘要不符都报错。更新插件时先处理依赖并卸载，再换包和重装，多个库共用文件时要一起安排。

重启清空内存中的引用。Wasmtime 管理 `<data_directory>/cache/wasmtime` 中的编译缓存，命中后仍需读包、验证、反序列化和预链接。目录由服务账号私有，Unix 新建权限为 0700。目录不可用或权限过宽时允许重新编译。不要从不可信来源复制缓存。卸载不会主动删除 Wasmtime 的磁盘文件。

## 新增过程语言

1. 在 `extensions/` 下新建独立 crate 并加入该目录的工作区，参考 [组件清单](../../../extensions/plpgsql/Cargo.toml)。使用 cdylib 和 wasm32-wasip2。实现 [sql_spi::Language](../../../rust/sql-spi/src/language.rs) 和 Default。校验只做静态检查，inline 执行匿名块，call 按 Invocation 区分函数和触发器。仅在需要投影或语言特有诊断时实现可选方法。
2. 使用下面的薄入口。SDK 生成 [WIT 2.0.0](../../../rust/sql-spi/wit/language.wit) 的 validator、inline-handler、call-handler 导出。需要数据库能力时通过 Host 请求，不跨调用保存 Session、计划、游标或回调引用。

   ```rust
   type Plugin = language_sdk::Component<interpreter::Handler>;
   language_sdk::abi::export!(Plugin with_types_in language_sdk::abi);
   ```

3. 仿照 [control](../../../extensions/plpgsql/plpgsql.control) 和 [安装脚本](../../../extensions/plpgsql/plpgsql--1.0.sql)，统一替换包名、语言名和处理函数前缀，保留三个导出名、函数签名和 MODULE_PATHNAME。安装脚本只允许这组声明。把组件、control 和版本 SQL 放入 `plugins/<name>/`，文件名分别为 `<name>.wasm`、`<name>.control`、`<name>--1.0.sql`。由管理员部署，经 `CREATE EXTENSION` 注册，在函数或 DO 中显式指定语言。
4. 现有接口可表达的语言不需要修改内核。新增语义若要求额外数据库能力，应先定义语言无关的 SPI 接口。加入标准发行包与默认预装是独立的产品决策。

## 消息和资源

[协议](../../../rust/sql-spi/src/wire.rs) 使用具名 MessagePack 字段，兼容 SQL 类型中省略默认字段的编码。行直接写入批次缓冲，按二进制字节串发送。每批最多 256 行、256 KiB。单行超过字节阈值时单独发送，仍受内存限制。只收集结果的流可以批量回调。循环体能执行其他 SQL 的流每行刷新，以维持取行和写入顺序。对 4096 个小整数，按上限计算，收集与输出各 16 批，原先各 4096 次。这个计算不含准备、应答和诊断。SPI 不认识 RETURN QUERY。

过程语言每次调用新建 Store 和 Instance。Store 持有本次内存、计量和消息状态。标量调用在一次表达式执行期间复用绑定的 Store。两类都不跨会话复用可变状态。语言驱动在挂起时检查取消，陷阱、超时和内存错误沿用 SQL 错误处理。离开调用时释放计划、Store 和内存预留。

| 资源 | 边界 |
|---|---|
| fuel | 每条语句共 200 亿，普通过程调用上限 5 亿，集合调用 200 亿，标量每次 100 万。进入 Host 前扣减，返回 Guest 时按剩余额度收紧 |
| 线性内存 | 同语句存活的 Store 合计 64 MiB，标量单 Store 16 MiB。每个 Store 前 2 MiB 为镜像与初始分配预留，只计入 Wasm 总额。之后新增部分还须通过 SQL 内存预留 |
| 栈和对象 | Wasm 栈 512 KiB，SQL 例程嵌套最多 16 层。每 Store 最多一个线性内存、16 个实例、4 张表，每表 16384 个元素 |

SQL 返回行仍按保留量计费。编译器、缓存和 Host 临时缓冲区不在这个线性内存总额内。校验与独立诊断使用各自的受限 Store。只部署管理员审核过的插件。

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

## Release 测量方法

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

单独实例化的耗时远小于这组简单函数的 SQL 端到端耗时。暂不引入 Store 池。首次编译和组件体积仍有成本，原生磁盘缓存主要帮助再次加载。只改 MessagePack 且仍逐行传输的中间版本，4096 行耗时约 49 ms。分批已显著减少往返，本轮不再为结果传递引入额外句柄和接收器。若以后实测表明宽行复制成为瓶颈，再评估通用接口。

## SQL 端到端结果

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

## 4096 行与原生解释器对照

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

## 验证与操作记录

| 操作 | 原因与验证结果 |
|---|---|
| 固定基线和 SQL 断言 | 首轮优化前保存 Release Server 和组件，之后重跑相同脚本，避免只看 Debug 编译耗时 |
| 拆 SDK、合并 Host、移除内核旧块语法 | `cargo tree --locked --offline -p server --edges normal` 只含 wasm-runtime 和 sql-spi 这两个相关宿主模块，无 Guest SDK、wasm-language 或 plpgsql。最小 Release 和架构检查通过 |
| 切换二进制协议和批量传输 | 1 个协议测试验证阈值、超大单行和坏消息。实际进程拒绝旧版 SPI，随后能安装新版。SQL 测试覆盖 515 行混合输出的顺序和 NULL |
| 统一资源管理 | 2 个资源测试通过。用临时副本把共享内存上限放宽一倍，测试捕获了变异。曾观察到参数绑定超时丢失 SQLSTATE，修复后同一会话连续 10 次超时通过，另用 Release 进程验证 25 次均返回 57014 且写入表为空 |
| 定向验收 | 15 个 SQL 测试、3 个解释器语法测试通过。覆盖嵌套 SPI、保存点、触发器、游标、诊断、递归、取消和内存。独立进程验证空插件目录启动、安装、卸载、重装、改名、缺包、坏包、错误接口、摘要变化、恢复、跨库隔离与 math 标量函数 |
| 构建与归档 | 标准构建和最小构建均通过。本地执行 CI 的离线构建、架构和依赖检查，独立构建的三个语言插件文件与标准包逐字节一致。Linux 调试版归档往返校验了 235 个依赖声明和三个插件文件。没有构建正式 dist 发行包。验证范围不含远程 seekdb_test 或全库回归 |

目前验证了同一组件改名后以新 OID 注册和执行，尚未实现第二种语言。上述数据没有验证压测下的并发尾延迟，也未对所有消息做逐条跨界计数。
