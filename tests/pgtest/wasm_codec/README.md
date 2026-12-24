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

每次取相同的 ScalarValue 行，Host 编码，通过 WIT 的 list<u8> 发送，Guest 读取并返回 i64 校验结果。五种路径复用同一 Wasmtime 48.0.12 实例。先对照输入验证结果，轮换计时顺序，取十轮中位数，每个样本至少 5 ms。整数取值，NULL 计为 -1，字节串取长度和首字节。此校验只覆盖该访问模式。计时不含编译、实例化、SQL 求值、计划管理或完整 SPI 请求头。

- mp 使用产品的 wire::encode 和 wire::decode。单行走 Row，多行走 Batch。
- fb_owned 使用生成的 FlatBuffers 校验器，逐行重建 Vec<ScalarValue>。
- fb_view 运行同一校验器，直接访问所需字段。视图只能在收到的缓冲区存活期间使用。
- col_owned 和 col_view 使用按列组织的 FlatBuffers。已知每列逻辑类型，Host 将输入行转为列，计时包括转换。每列有 NULL 位图，整数用连续向量，变长数据用偏移表和字节区。Guest 对所有列校验长度与偏移，随后还原整行或只读取投影列。
- 每个样本均验证三种布局可装入一批。省略两边相同的 SQL 列元数据。FlatBuffers 原型只覆盖 NULL、i64 和字节串，行式版本按行铺平，各单元格一张表。text 和 blob 分别是可解码及不可解码为 UTF-8 的字节串，未模拟 SQL 字符集校验。每第 17 个值为 NULL，其余混合行交替放整数和字节串。

## 实测结果

Linux x86_64，Rust 1.100.0，flatc 25.2.10。用同一份基准源码分别链接 `885502e44e` 与 `cd3aeca836` 的产品依赖。固定到同一 CPU，交替执行六组，每版各有三次先执行。每组取十轮中位数，再对六组取中位数。耗时单位为 μs。两种 FlatBuffers 布局均取新版本同组的读数。编译和调度负载会影响共享机器的绝对耗时。

| 输入 | 原 MessagePack | 新 MessagePack | 行式还原 | 行式直接读 | 列式还原 | 列式直接读 |
|---|---:|---:|---:|---:|---:|---:|
| 1 行 2 整数 | 1.62 | 1.68 | 2.26 | 2.12 | 2.92 | 2.86 |
| 256 行 4 整数 | 280.64 | 329.12 | 268.48 | 219.53 | 50.00 | 24.25 |
| 64 行 100 列，32 B 字节串，读全部 | 2333.23 | 2239.16 | 2141.58 | 1743.91 | 556.23 | 237.14 |
| 同一宽表，读前两列 | 2229.36 | 2213.19 | 2007.34 | 1565.65 | 528.85 | 178.07 |
| 64 行 4 列，1 KiB UTF-8 字节串 | 220.36 | 225.97 | 103.98 | 84.03 | 58.14 | 40.62 |
| 64 行 4 列，1 KiB 非 UTF-8 字节串 | 1191.21 | 184.53 | 104.46 | 86.65 | 59.20 | 40.50 |

| 每批字节数 | MessagePack 两版 | 行式 FlatBuffers | 列式 FlatBuffers |
|---|---:|---:|---:|
| 2 整数 | 23 | 80 | 120 |
| 256 行整数 | 11179 | 20048 | 8480 |
| 64 行宽表 | 155703 | 221448 | 139240 |
| UTF-8 字节串 | 126471 | 128968 | 125672 |
| 非 UTF-8 字节串 | 126592 | 128968 | 125672 |

纯整数批次在不同进程中测得新 MessagePack 耗时增加约 17%，同组不涉及 MessagePack 的行式还原路径也增加约 17%。额外固定已编码输入，在同一进程交替调用两个 Guest，预热后取 30 轮中位数。256 行整数为 229.04 和 230.55 μs，两整数为 1.51 和 1.54 μs。这个对照排除了 Host 编码，无法据此断言整个整数路径没有回退。

### Release SQL 对照

新旧 Server 分别加载各自的 PL/pgSQL 插件。测试表 codec_data 包含 64 行，i 取 1 至 64，b 为重复 4096 次 ff00 的 8192 字节 bytea。预热后交替执行七轮，校验结果 524288。

```sql
CREATE FUNCTION echo_checked(x bytea, k int) RETURNS bytea LANGUAGE plpgsql AS $$
BEGIN
    IF k < 0 THEN RETURN NULL; END IF;
    RETURN x;
END $$;
SELECT sum(octet_length(echo_checked(b, i))) FROM codec_data;
```

psql 查询耗时中位数从 66.16 ms 降至 54.02 ms。这个场景实际使用优化后的 MessagePack。列式布局未接入 SQL，不能把组件测试的倍数直接套到 SQL 上。

## 协议维护

- 当前 MessagePack 用共享 Rust 类型定义消息。新增可复用已有值表示的 SQL 类型通常无需改动协议。
- 原行式模式由 flatc 生成 417 行 Rust 代码，加入列式结构后为 698 行，仅写入 OUT_DIR。在原行式模式的临时副本中追加 Double 枚举和 ieee_bits:ulong 字段，生成代码变为 438 行，flatc --conform 通过。将已有 signed:long 改为 int 会被拒绝。该检查能发现部分布局冲突，仍需验证两端的类型语义和未知标签处理。
- 要替换完整协议，还需要覆盖小数、浮点位模式、枚举、带布局或存储信息的值，以及 SPI 请求、回调和诊断。本实验的字段访问依赖已知的测试输入，不能直接用来转换任意 ScalarValue。生成代码无法代替 SQL 类型映射。
- 直接读取能减少行对象分配，但校验器仍需遍历表结构。现有接口接收拥有数据的 Row。若引入借用视图，必须定义回调结束、嵌套 SPI、变量留存时的所有权和复制时机。更大的编码也可能让生产批次提前达到 256 KiB，增加跨界次数。

### 采用范围

产品使用共享 MessagePack 协议，字节字段通过 serde_bytes 按块处理，编码借用输入，解码还原拥有数据的值。保留单行消息路径。若推进批次协议，优先验证列式还原行，沿用现有 Row 接口。需要覆盖所有值布局、按编码后大小切批、跨批顺序、错误和取消，以及反向传输时 Host 对不可信输入的检查。当前原型使用固定测试输入和断言，只适用于基准测试。
