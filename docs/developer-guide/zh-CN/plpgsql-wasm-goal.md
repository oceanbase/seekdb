# PL/pgSQL Wasm 落地目标

> 当前架构、SDK、缓存和 Release 数据见 [Wasm 插件开发与验证](wasm-plugins.md)。

完成条件是从最小 Server 安装独立的 plpgsql 包后，已有 PL/pgSQL 函数、过程、匿名块与触发器均由 Wasm 组件校验和执行。Server 构建和运行不依赖原生解释器，错误不能触发原生重试。以 [设计](plpgsql-wasm.md) 为背景，按以下交付顺序验收。

- [x] 用真实 Session 证明嵌套 SPI、保存点、递归、陷阱和超时。
- [x] 在共享接口上支持 SQL 类型和值、原始位置、诊断、设置、类型目录、变量解析、计划、游标、流和集合。
- [x] 实现 validator、inline 和 call 三个 Wasm 入口，移除整数实验和原生校验。
- [x] 独立构建、打包、标准部署预装和最小部署按需安装，按目录快照解析语言与组件，验证卸载、回滚、重装和缺包。
- [x] 生产及测试切换到组件，删除原生依赖和临时注册，核对 Server 构建图。
- [x] 验证受影响的 PL/pgSQL 场景、故障恢复和性能。记录执行环境与未覆盖项，禁止静默降级。

每项通过实际验证后再勾选。测试限定在语言执行、扩展生命周期和直接相关构建路径。

## 构建和安装

使用仓库固定的 Rust 1.100.0。首次构建运行 `python3 build.py init`，已有工具链也可单独执行 `rustup target add wasm32-wasip2`。

| 目的 | 命令 | 默认产物 |
|---|---|---|
| 标准部署 | `python3 build.py build --release` | `target/release/seekdb` 和同级的 `plugins/plpgsql/` |
| 最小部署 | `python3 build.py build --minimal --release` | `target/minimal/release/seekdb` |
| 给最小部署补包 | `python3 extensions/build_plpgsql.py "$PWD/target/minimal/release/plugins"` | `plpgsql.control`、`plpgsql--1.0.sql` 和 `plpgsql.wasm` |

设置了 `CARGO_TARGET_DIR` 或 `--target-dir` 时按构建目录调整路径。服务端默认从可执行文件旁的 `plugins` 读取，也可在启动前设置绝对路径 `SEEKDB_PLUGIN_DIR`。目录由管理员维护。新库发现完整包时自动预装。已有库放入包后直接执行以下 SQL，不需要重启。

```sql
CREATE EXTENSION plpgsql;
CREATE FUNCTION plus_one(n int) RETURNS int LANGUAGE plpgsql
AS $$ BEGIN RETURN n + 1; END $$;
SELECT plus_one(41);
DROP FUNCTION plus_one(int);
DROP EXTENSION plpgsql;
```

卸载只修改当前库的目录。存在依赖时默认拒绝。显式 `CASCADE` 会删除依赖对象。重启不会重新预装已卸载的语言。已安装包的摘要记录在处理函数上，文件丢失或内容不一致时调用失败。恢复相同字节后可以继续执行。不要直接用新组件覆盖已有库依赖的版本。

## 维护边界

- [解释器](../../../extensions/plpgsql/interpreter) 负责 PL 语义、编译、执行和诊断定位。[组件入口](../../../extensions/plpgsql/src/lib.rs) 负责转换参数。一次构建生成一个语言组件，各 SQL 函数仍在目录中保存源码。
- [安装语法](../../../rust/parser/src/grammar.rs) 限定三个 Wasm 处理函数和一条绑定它们的 `CREATE TRUSTED LANGUAGE`，校验签名、符号和引用，拒绝多余语句。[目录写入](../../../rust/catalog/src/edit/language.rs) 由预装和显式安装共用。当前支持这套固定声明，未开放任意语言安装 SQL。
- [WIT](../../../rust/sql-spi/wit/language.wit) 定义三个导出和 SPI 导入。[共享消息](../../../rust/sql-spi/src/wire.rs) 使用 Serde MessagePack 编解码，WIT 承载字节。更改消息时须同时验证宿主和组件。预链接要求 spi-v3。
- [宿主](../../../rust/wasm-runtime/src/language/mod.rs) 复用预链接组件，每次调用新建 Store。Session 持有事务、角色、查询计划、游标及子事务。可原样输出的查询通过计划句柄交给宿主。需要插件处理的行分批传输，两种方式都由宿主逐行计费。允许既有的 SQL 表达式投影优化，投影由组件在校验时提供。Server 没有第二份解释器。
- 单组件文件最多 8 MiB，每个 Store 的线性内存最多 64 MiB。每次调用分配 fuel，集合返回使用较大额度。取消检查由 Wasmtime 定期让出执行权及 SPI 检查驱动。嵌套调用共享语句级 fuel 和线性内存上限。当前仅部署管理员审核过的包。

## 验证和操作记录

1. 对照本地 PostgreSQL 19 的语言处理函数、扩展脚本和 SPI 子事务实现，先用真实 Session 固定嵌套调用与异常回滚行为。
2. 提取共享消息，移动解释器并替换临时入口。检查 `cargo tree --locked -p server --edges normal`，确认 Server 依赖 `wasm-runtime` 和 `sql-spi`，不含 `plpgsql`。
3. 接入动态目录、依赖删除和安装事务。宽行返回最初触发组件陷阱，改用宿主逐行核算，保留 `53200` 断言。过程调用最初报 `0A000`，将 `CALL` 接到当前事务并验证参数实际更新数据。
4. 运行 `bash tests/pgtest/wasm_spi.sh` 以及 `cargo test --locked --manifest-path extensions/Cargo.toml -p plpgsql --lib`。覆盖嵌套调用、可见性、回滚、陷阱、超时、函数、过程、匿名块、触发器、游标、集合、诊断和解释器语法。
5. 运行标准构建与架构检查。通过 `python3 tests/pgtest/language_package.py target/debug/seekdb target/debug/plugins/plpgsql` 启动独立服务进程，用 psql 验证最小部署、无效脚本、坏包、缺包、换包、恢复、改名安装、标准预装和跨库隔离。改名测试使用相同组件字节。
6. 用 Linux 调试版 Server 和 release 组件验证二进制归档写入、解包、三个包文件逐字节比对及 214 个依赖的声明收集。未构建正式 dist 发行包。测试仅覆盖语言链路，未运行全库回归。

## 首轮迁移的历史结果

Linux x86_64，Rust 1.100.0，Wasmtime 38.0.4，Server 为 dev 构建，组件以 release 和 opt-level=s 构建。组件大小 1,775,757 字节。定向 SQL 测试通过 14 项，解释器语法测试通过 3 项。标准构建与架构检查通过。

在无预装的进程内，首次有效安装耗时 43.213 秒。通过 psql 在单条查询内对 20 行调用同一函数，五轮耗时中位数 70 毫秒，包含客户端启动和连接。该测量只用于识别开发环境的冷编译开销。尚无 release Server 与迁移前版本的同机对照，不能据此判断生产性能达标。
