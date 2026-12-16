# 浏览器版 SeekDB

每个浏览器页面在一个 Web Worker 中启动一个 SeekDB 实例。Rust SQL 会话直接使用本项目的 SQL、事务、存储、KV 和 WAL 模块。静态服务器只分发页面、脚本和 WebAssembly 文件。加载完成后，断网也能执行 SQL。

在页面中输入 SQL，用 Ctrl+Enter 执行选中内容或整个脚本。默认连接 test 库，预置 books 和 orders 两张表。不同浏览器页面的数据库彼此隔离，同一页面内的编辑器标签共享一个会话和事务。WAL 和数据文件都放在 Emscripten 内存文件系统中，刷新、关闭页面或重置都会丢失更改。需要保留的查询结果可以先导出 CSV。

## 构建与运行

在仓库根目录执行。需要项目锁定的 Rust 工具链、可通过 PATH 调用的 emcc、Node.js 和 gzip。已使用 Emscripten 7.0.5 验证。

```sh
rustup target add wasm32-unknown-emscripten
rust/browser/build.sh
dist="${CARGO_TARGET_DIR:-target}/browser-site"
node rust/browser/tests/smoke.cjs "$dist/browser.js"
python3 -m http.server --bind 127.0.0.1 --directory "$dist" 8080
```

访问 <http://127.0.0.1:8080/>。部署时只需发布生成的 browser-site 目录。将 .wasm 的 MIME 类型设为 application/wasm。使用 Nginx 时可启用 gzip_static 来分发预压缩文件。

## 实验版本的限制

- 一个页面只有一个执行线程。WAL 追加和事务发布同步完成，无后台维护和超时线程。停止长查询需要重置实例。
- 每条语句最多显示 1000 行，累计单元格文本达到约 4 MiB 后停止收集更多行。CSV 导出范围与显示结果一致。该限制不约束查询本身的内存开销。
- 支持范围取决于当前 SQL 引擎。页面不支持 psql 反斜杠命令和 COPY 流式传输。此版本实测 EXPLAIN SELECT 和 RANK 窗口查询会返回 0A000。
