# 原生表达式验证记录

这份记录区分[统一表达式执行](native-expression-execution.md)的产品行为、隔离实验和下游回归。性能达标条件见[验收目标](native-expression-goal.md#性能)。将同一套 SQL 分别交给两个构建，检查输出和诊断。产品构建通过已安装的语言组件执行过程，原生直连仅用于隔离实验。

## 验证

在 Linux x86-64 上检查 `4c73d114f88d94c82ea3f746f3f84614eda5fc92`。产物使用仓库指定的 Rust 工具链和锁文件。产品版按提交内容重新构建 Server 与语言插件，核对修改过的 Rust 文件与构建输入相同，Server 的依赖清单没有直连解释器。两个构建的用例通过数分别统计，不相加。

| 入口 | 结果 | 验证内容 |
|---|---:|---|
| Rust 库测试 | 158 通过 | physical-expr 87、executor 27、physical-plan 2、sql-function 40、sql-spi 2 |
| SQL 定向库测试 | 39 通过 | 过程作用域、重入与异常恢复、SQL 准入、预备语句模板和点查 |
| 产品 Release 与独立插件 | 99/99 | 3 个 worker，跳过、重试和启动错误均为 0 |
| 隔离原生 Release | 99/99 | 同一组用例、相同并发度，一次全部通过 |

### 重要边界

- [输入与错误](../../../tests/pgtest/cases/dml/t/expression_inputs.test)覆盖实表、绑定参数和过程表达式。过程参数 `(a, unused, b)` 含未使用的文本槽，循环按 `b, a, i, b` 的顺序读取。预期先得 33 和 −12，随后得到 NULL 和 33，分别约束重复取值、重绑和 NULL 恢复。
- [计划失效](../../../tests/pgtest/cases/dml/t/expression_rebind.test)和 [SQL 会话测试](../../../rust/sql/src/session/tests/plpgsql.rs)覆盖同名变量、记录字段、重新定义函数、跨循环使用局部变量和回滚。语句开始时可以重新绑定，求值已产生错误时不会重试。
- [求值次序](../../../tests/pgtest/cases/dml/t/aggregate_expression_order.test)检查聚合输入的报错与可观察副作用。固定工作区不代表一次提前取完整批输入。带 LIMIT 的读保留拉取边界。
- [参数求值](../../../rust/physical-expr/src/prepared/tests.rs)覆盖空值、未选中分支、短调用从左到右执行、中断和异常后重用。[工作区](../../../rust/physical-expr/src/state.rs)的活动槽费用在重入时累加，退出当前求值后释放。

在独立源码副本执行变异。第一组分别改变短路、条件判断、共享值、异或、模式匹配、数组、记录字段、中断时钟、内存预算和 worker 停止行为，10 个变异均被测试发现。随后分别改变登录环境的匹配与优先顺序、相邻子调用的顺序与中断检查，4 个变异均被发现。各组恢复代码后重跑对应测试。变异覆盖的是这些具体错误，不表示所有错误均能由单测检出。

### 复现定向检查

在仓库根目录执行。以下命令选取核心用例，适合定位失败。完整测试组还包含数组、类型转换、子查询、并行聚合、集合函数与语言诊断。

```sh
work=$(mktemp -d)
cargo build --locked --release -p server --bin seekdb
python3 extensions/build_plpgsql.py "$work/plugins"
export SEEKDB_PLUGIN_DIR="$work/plugins"
cargo test --locked --lib -p physical-expr -p executor -p physical-plan -p sql-function -p sql-spi
cargo test --locked --lib -p sql -- tests::execution:: session::tests::plpgsql:: \
  select::scalar:: session::prepared::template:: session::point_reads::
(cd tools/sqltest && go build -o "$work/sqltest" .)
"$work/sqltest" --seekdb "$PWD/target/release/seekdb" --run-dir "$work/run" -j 3 \
  dml.expression_inputs dml.expression_rebind dml.aggregate_expression_order \
  dml.coalesced_parameter dml.predicate_inputs dml.values_parameters \
  ddl.function_volatility ddl.block_exceptions settings.plan_cache_mode settings.pg_sleep
```

### 下游回归决定

**申请跳过本次下游 MySQL 作业，待维护者确认。** 核对 `seekdb_test` 的 `a1474a517d6fce90f9875b2ea19c79d9f0d3e01c`。没有运行该仓库的流水线。已有断言继续适用，未修改下游预期。

| 核对的场景或用例 | 决定与缺口 |
|---|---|
| `pl_case_when_mysql`、`pl_support_case_when_in_decl_default_mysql`、`datatype/t/arith`、`expr/t/expr_arith` | 覆盖 MySQL 的条件和算术规则，未找到 PL/pgSQL 入口或 `SET DateStyle` 的等价路径。用 pgtest 验证 PostgreSQL 参数、错误码和过程重绑 |
| `dcl/t/column_privs`、`mysql_column_priv_sqlqa/t/mysql_column_priv` | 权限撤销后不能继续读受限列的预期仍有效。MySQL 作业无法证明 PostgreSQL 通用计划的授权复查 |
| `t/query_timeout`、`trx/t/trans_lock_wait_timeout` | 前者设置 `ob_query_timeout`，后者测事务锁等待，均不能替代前端断连、表达式中断和工作线程停止检查 |
| `aggregate_case_1_mysql`、`aggregate_pushdown/t/sum_pushdown`、`alloc_op/t/group_by_basic` | 并行聚合、NULL 与空集、分组的断言保持有效。本地只核对共享 Rust 执行器与 PostgreSQL 入口，MySQL 下推、锁等待和其他平台尚无本次流水线结果 |
