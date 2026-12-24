# Wasm 行编码实验

独立工作区，仅用于对比。Server、SDK 和发行插件不依赖 flatc。需要 Rust 的 wasm32-wasip2 target 和 PATH 中的 flatc 25.2.10。在本目录运行以下命令，输出为 CSV，每次调用耗时单位为 ns。

```bash
export CARGO_TARGET_DIR="$PWD/target"
CARGO_PROFILE_RELEASE_LTO=fat CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1 \
  cargo build --locked --release --lib --target wasm32-wasip2
cargo build --locked --release --bin wasm-codec
"$CARGO_TARGET_DIR/release/wasm-codec" \
  "$CARGO_TARGET_DIR/wasm32-wasip2/release/wasm_codec.wasm"
```

每次取相同的 ScalarValue 行，Host 编码，通过 WIT 的 list<u8> 发送，Guest 读取并返回 i64 校验结果。三种路径复用同一 Wasmtime 48.0.12 实例。先对照输入验证结果，轮换计时顺序，取九轮中位数，每个样本至少 5 ms。整数取值，NULL 计为 -1，字节串取长度和首字节。此校验只覆盖该访问模式。计时不含编译、实例化、SQL 求值、计划管理或完整 SPI 请求头。

- mp 使用产品的 wire::encode 和 wire::decode。单行走 Row，多行走 Batch。
- fb_owned 使用生成的 FlatBuffers 校验器，逐行重建 Vec<ScalarValue>。
- fb_view 运行同一校验器，直接访问所需字段。视图只能在收到的缓冲区存活期间使用。
- 每个样本均验证两种格式可装入一批。省略两边相同的 SQL 列元数据。FlatBuffers 原型只覆盖 NULL、i64 和字节串，按行铺平，各单元格一张表。text 和 blob 分别是可解码及不可解码为 UTF-8 的字节串，未模拟 SQL 字符集校验。每第 17 个值为 NULL，其余混合行交替放整数和字节串。

## 实测结果

在 Linux x86_64、Rust 1.100.0、flatc 25.2.10 上固定到同一 CPU。运行三次，对各次报告的中位数再取中位数，单位为 μs。字节数按 MessagePack 与 FlatBuffers 顺序列出。共享机器有调度波动，不把小幅差异当作稳定加速比。

| 输入与访问方式 | 字节数 | MessagePack | FlatBuffers 还原行 | FlatBuffers 直接读 |
|---|---:|---:|---:|---:|
| 1 行 2 整数 | 23 / 80 | 1.52 | 1.93 | 1.88 |
| 256 行 4 整数 | 11179 / 20048 | 231.17 | 205.51 | 188.53 |
| 64 行 100 列，32 B 字节串，读全部 | 155703 / 221448 | 1853.40 | 1719.15 | 1479.53 |
| 同一宽表，读前两列 | 155703 / 221448 | 1949.71 | 1698.95 | 1384.30 |
| 64 行 4 列，1 KiB UTF-8 字节串 | 126471 / 128968 | 192.39 | 90.53 | 76.38 |
| 64 行 4 列，1 KiB 非 UTF-8 字节串 | 126592 / 128968 | 1092.54 | 92.03 | 71.61 |

## 协议维护

- 当前 MessagePack 用共享 Rust 类型定义消息。新增可复用已有值表示的 SQL 类型通常无需改动协议。
- 本实验的 FlatBuffers 模式由 flatc 生成 417 行 Rust 代码，仅写入 OUT_DIR。在临时模式中追加 Double 枚举和 ieee_bits:ulong 字段，生成代码变为 438 行，flatc --conform 通过。将已有 signed:long 改为 int 会被拒绝。该检查能发现部分布局冲突，仍需验证两端的类型语义和未知标签处理。
- 要替换完整协议，还需要覆盖小数、浮点位模式、枚举、带布局或存储信息的值，以及 SPI 请求、回调和诊断。本实验的字段访问依赖已知的测试输入，不能直接用来转换任意 ScalarValue。生成代码无法代替 SQL 类型映射。
- 直接读取能减少行对象分配，但校验器仍需遍历表结构。现有接口接收拥有数据的 Row。若引入借用视图，必须定义回调结束、嵌套 SPI、变量留存时的所有权和复制时机。更大的编码也可能让生产批次提前达到 256 KiB，增加跨界次数。

## 对照字节串编解码

在临时副本中只改变 values 的 Payload::Bytes 分支，用同一组非 UTF-8 输入重测。先在 values 增加 serde_bytes 0.11.19，令该变体字段通过 serde_bytes::ByteBuf::deserialize 读取，再用 into_vec().into() 构造 Arc<[u8]>。第二步在 Host 令同一字段调用 Serializer::serialize_bytes。只改 Guest 后为 470.24 μs，两端都改后为 175.81 μs，编码长度保持 126592 字节。该对照采用不同进程运行，未验证所有 SQL 类型。实验没有改动产品代码。

优先验证现有协议的字节串优化。若以后有跨语言 SDK 需求，或确认大批次在实际负载中占主导，再评估引入独立模式和借用接口。小消息没有显示迁移收益。
