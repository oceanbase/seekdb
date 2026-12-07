# Rust SQL 解析器

使用 `peg 0.8.6`，输入为 SQL 原始字节，标识符按 UTF-8 校验。
支持 ANSI_QUOTES、NO_BACKSLASH_ESCAPES、PIPES_AS_CONCAT、HIGH_NOT_PRECEDENCE、REAL_AS_FLOAT。

`src/grammar.rs` 定义 SQL、PL、表达式和统计选项语法。Rust 拥有语法树、源码范围、
占位符编号、语句拆分、参数化规则和批量 SQL 改写。全文布尔查询由相邻的
`fulltext-query` crate 编译为检索评分程序。
`src/ast/` 定义原生 Rust 语法类型，`src/lib.rs` 导出解析接口。

Rust 调用方通过 `parse` 获取 `Result<Parsed, ParseFailure>`。成功时通过
`Parsed::root` 读取语法树，失败时通过 `ParseFailure::diagnostic` 读取源码范围和预期语法。

```sh
cargo test -p sql-parser
```

TODO：对照历史 Bison/Flex 规则审计语法覆盖，并补充组合差分验证。
