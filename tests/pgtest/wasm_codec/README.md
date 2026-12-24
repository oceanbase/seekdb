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

除预先构建列数组的对照项外，每次取相同的 ScalarValue 行，Host 编码，通过 WIT 的 list<u8> 发送，Guest 读取并返回 i64 校验结果。十种路径复用同一 Wasmtime 48.0.12 实例。先对照输入验证结果，轮换计时顺序，取十轮中位数，每个样本至少 5 ms。整数取值，NULL 计为 -1，字节串取长度和首字节。此校验只覆盖该访问模式。计时不含编译、实例化、SQL 求值、计划管理或完整 SPI 请求头。

- mp 使用产品的 wire::encode 和 wire::decode。单行走 Row，多行走 Batch。
- fb_owned 使用生成的 FlatBuffers 校验器，逐行重建 Vec<ScalarValue>。
- fb_view 运行同一校验器，直接访问所需字段。视图只能在收到的缓冲区存活期间使用。
- col_owned 和 col_view 使用按列组织的 FlatBuffers。已知每列逻辑类型，Host 将输入行转为列，计时包括转换。每列有 NULL 位图，整数用连续向量，变长数据用偏移表和字节区。Guest 对所有列校验长度与偏移，随后还原整行或只读取投影列。
- 每个样本均验证各布局可装入一批。省略两边相同的 SQL 列元数据。FlatBuffers 原型只覆盖 NULL、i64 和字节串，行式版本按行铺平，各单元格一张表。text 和 blob 分别是可解码及不可解码为 UTF-8 的字节串，未模拟 SQL 字符集校验。每第 17 个值为 NULL，其余混合行交替放整数和字节串。

## Arrow IPC 对照

IPC 在这里指 Apache Arrow 的流编码。仍由同一进程内的 Host 通过 WIT 传输字节，不使用套接字、共享内存或其他进程。Host 按已知列类型把 Row 转成 RecordBatch，通过 arrow-rs 60.2.0 的 StreamWriter 编码为 V5 格式，8 字节对齐，无压缩或字典。Guest 用 StreamDecoder 校验并解码。当前的列式 FlatBuffers 只实现本实验使用的整数与字节串布局，功能范围比 Arrow 小。

- `ipc` 每次调用都传完整的流，包含 Schema、RecordBatch 和结束标记。
- `reuse` 按结果集打开一条流，开始时发送一次 Schema，之后只发送批次，最后关闭。计时包含每批行转列、编码、WIT 传输和读取，排除开关流及预热。这里每个实例只允许一条活动流。
- `owned` 把完整批次还原成逐行拥有的 ScalarValue，`view` 只访问所需列。二者都解码整个批次，投影不会减少传输字节。
- `ready_view` 复用提前准备好的 RecordBatch，仍逐批编码、传输和读取。它用于估计行转列成本。现有 SPI 从 Row 起步，不能直接得到这档性能。

### 同组计时

固定单核，三个独立进程分别轮换测试十种模式。对各进程的十轮中位数再取中位数。单位为 μs 每批。仅比较同组数字，下面的历史结果来自另一轮实验。耗时包括调用和数据传输，不代表整条 SQL。

| 输入 | MP | 列式 FB 还原 | 列式 FB 直接读 | Arrow 完整流还原 | 完整流直接读 | Arrow 复用还原 | 复用直接读 | 已有 RecordBatch 直接读 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 行 2 整数 | 1.19 | 2.14 | 1.74 | 7.91 | 7.73 | 3.83 | 3.93 | 3.41 |
| 8 行 4 整数 | 8.49 | 3.62 | 3.36 | 13.29 | 12.50 | 7.45 | 6.51 | 5.71 |
| 64 行 4 整数 | 49.49 | 10.24 | 6.00 | 20.27 | 18.13 | 15.32 | 10.25 | 7.55 |
| 256 行 4 整数 | 189.16 | 33.04 | 16.45 | 45.95 | 26.56 | 39.55 | 21.24 | 16.49 |
| 64 行 100 列，读全部 | 1577.37 | 396.56 | 187.05 | 725.83 | 414.80 | 611.03 | 364.71 | 179.40 |
| 同一宽表，读前两列 | 1500.05 | 382.17 | 117.55 | 616.03 | 373.95 | 552.27 | 280.73 | 118.51 |
| 64 行 4 列，1 KiB UTF-8 字节串 | 171.85 | 46.35 | 34.95 | 62.42 | 43.69 | 53.50 | 37.48 | 22.14 |
| 64 行 4 列，1 KiB 非 UTF-8 字节串 | 144.35 | 48.05 | 34.91 | 63.12 | 44.52 | 53.96 | 40.47 | 23.49 |

| 每批字节数 | MP | 列式 FB | Arrow Schema | Arrow 完整流 | Arrow 后续批次 |
|---|---:|---:|---:|---:|---:|
| 两整数 | 23 | 120 | 176 | 392 | 208 |
| 8 行整数 | 371 | 432 | 272 | 832 | 552 |
| 64 行整数 | 2807 | 2240 | 272 | 2648 | 2368 |
| 256 行整数 | 11179 | 8480 | 272 | 8888 | 8608 |
| 64 行宽表 | 155703 | 139240 | 4488 | 146176 | 141680 |
| UTF-8 字节串 | 126471 | 125672 | 264 | 126080 | 125808 |
| 非 UTF-8 字节串 | 126592 | 125672 | 264 | 126080 | 125808 |

每个完整流都验证总大小等于 Schema 加批次加 8 字节结束标记。列名使用 c0、c1 等短名称。实际 SQL 的类型描述和列名会改变大小。

### 内存和类型边界

- Host 到 Guest 仍复制字节。独立检查在 Guest 内把收到的 Vec 交给 Buffer::from_vec，再对照各列数据和偏移缓冲区地址。三次运行的宽表均为 150/150 位于输入范围内。此结果不含 NULL 位图、元数据、嵌套子数组，也不保证其他对齐方式和编码的行为。
- 额外通过 WIT 验证 NULL、布尔、中文、Decimal128(38,9)、带 UTC 的微秒时间戳、含空元素的整数列表、非 UTF-8 字节串，以及自定义字段元数据 sql.oid。截断至一半的输入被拒绝。这些验证使用 Arrow 自身的数组，未实现 SQL 类型到 Arrow 的完整转换。计时中的文本按 Binary 传输。
- 字段元数据可以携带类型标识。数据库仍需定义域、枚举、复合值、超出固定精度的 numeric 如何转换，以及生命周期与错误语义。插件返回的类型标识不能直接当成可信目录信息。
- 当前 Rust Guest 在读取 Schema 时需要 wasi:random/insecure-seed。基准只为受控测试数据提供固定值。生产宿主仍拦截未提供的导入，接入前须确定哈希种子来源。没有开启完整 WASI。

### 部署与维护

用 [Wasmtime 探针](../wasm_instance.rs) 固定单核，轮换顺序各测三次，取中位数。单次进程内先编译，再预链接并采样 1000 次 Store 和实例创建。编译未使用磁盘缓存。两个版本使用相同的 Guest Release 编译参数。

| 基准组件 | 文件字节数 | Wasmtime 冷编译 | Store | 实例化 |
|---|---:|---:|---:|---:|
| dd8ac4922b 的 MP 与 FB | 513745 | 1.88 s | 1.10 μs | 31.68 μs |
| 另加 Arrow 模式与类型探针 | 2193529 | 8.03 s | 1.19 μs | 30.89 μs |

按 wasm32-wasip2 的 cargo tree 普通依赖按包名和版本去重，基准工作区从 69 个条目增加到 92 个。体积和冷编译增量属于实验组件，不能直接推算 PL/pgSQL 插件的变化。

当前保持产品协议。若需要多语言批量接口，Arrow 能复用标准流、类型、校验和客户端库。按本次结果，优先验证连续多批的场景，尤其是上游已持有列数据的路径。若上游只能提供行且下游仍需还原行，可直接对比表格中的两种还原模式。生产接入前还应处理并发和嵌套流、取消清理、内存预算及批次大小限制。

## 历史数据与 MessagePack 优化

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

## 真实查询输出到 Wasm 的实验

在 3e2799dfb7 上使用 Release 的 sql::Session::query 输出驱动同一实验组件。执行器的 QueryBatches::next_batch 返回 Vec<Vec<ScalarValue>>。存储层可能使用列编码，但查询输出已经是行，没有可以直接交给 Arrow 的连续列数组。rust/sql/src/session.rs 的 output_batch_size 根据扫描方式和估算行宽选批量，无法估算时可退到一行。以下为实测的非空批次。

| 输入 | 行数 | 每次查询的输出批次 | 合并后的数据调用数 |
|---|---:|---|---:|
| 扫表 4 整数列 | 4096 | 16 × 248 + 128 | 16 |
| generate_series 单整数 | 4096 | 4096 × 1 | 16 |
| generate_series 4 整数列 | 4096 | 4096 × 1 | 16 |
| 扫表整数和 128 字节文本 | 1024 | 1024 × 1 | 4 |
| 扫表 32 整数列 | 512 | 12 × 40 + 32 | 2 |

整数来自从 1 开始的 generate_series，投影为 i 到 i + 列数 − 1。扫描用 CREATE TABLE AS 预先建表，文本为 repeat('x',128)。Host 固定在 CPU 1，三个独立进程各预热一轮，再轮换十种路径各十次。下面取每个进程十个样本的中位数，再取三次中位数，单位 ms。样本记录精度为 0.01 ms。每次检查行数，传输路径同时检查全列校验和。包含 SQL 执行、转换和组件收发，复用实例和已知列类型，不含 PL 解释器、完整 SPI 回调和嵌套执行。机器负载有波动，接近的数字不足以判定优劣。

| 输入 | 仅 SQL 输出 | MessagePack 合批 | 列式 FB 视图 | IPC 跟随输入批次 | IPC 攒行再转列 | IPC 逐行填列 | IPC 填列后 Guest 还原行 |
|---|---:|---:|---:|---:|---:|---:|---:|
| 扫表 4 列 | 4.495 | 8.460 | 5.305 | 5.305 | 5.125 | 5.545 | 5.090 |
| 序列 1 列 | 1.960 | 3.195 | 2.105 | 16.370 | 2.400 | 2.300 | 2.245 |
| 序列 4 列 | 7.985 | 11.250 | 8.230 | 37.460 | 8.290 | 8.445 | 8.455 |
| 文本 | 1.520 | 2.280 | 1.735 | 7.525 | 1.785 | 1.720 | 1.680 |
| 宽表 | 1.715 | 4.390 | 2.050 | 2.260 | 1.925 | 2.160 | 2.325 |

合批最多 256 行，实测每帧均在 256 KiB 内。IPC 每次查询另有两次控制调用，计入耗时。除最后一列外 IPC 均在 Guest 直接读列。4 列序列按输入批次发送时共 1,311,000 字节，合批后降至 135,960 字节。逐行填充 Arrow builder 对比先攒行再转列没有稳定优势。产品的 Collect 路径已经合批，评估更换协议应与 MessagePack 合批对照。

### 必须逐行回调时

| 输入 | MessagePack 每行一个 Batch | MessagePack 直接传 Row | IPC 每行一帧 |
|---|---:|---:|---:|
| 扫表 4 列 | 15.055 | 12.405 | 30.375 |
| 序列 1 列 | 9.800 | 7.125 | 16.765 |
| 序列 4 列 | 20.110 | 16.790 | 38.435 |
| 文本 | 4.765 | 3.885 | 7.515 |
| 宽表 | 5.230 | 4.865 | 20.220 |

单整数序列的三种负载分别为 114,306、48,770 和 622,728 字节。直接传 Row 省掉内层单行编码后再封装为 Batch 的开销，仍调用 4096 次。此处省略产品 Callback 枚举，直接传 Row 是实验对照。

### Release Server 对照

另用现有插件执行下列函数。对每个 n 用 psql 分别查询 SELECT sum(i) FROM generate_series(1,n) t(i) 和两个函数的同等聚合。每组预热一次，校验 n × (n + 1) / 2，取七次中位数，单位 ms。

```sql
CREATE FUNCTION direct_rows(n int) RETURNS SETOF int LANGUAGE plpgsql AS $$
BEGIN RETURN QUERY SELECT i FROM generate_series(1,n) t(i); END $$;
CREATE FUNCTION loop_rows(n int) RETURNS SETOF int LANGUAGE plpgsql AS $$
DECLARE v int;
BEGIN
    FOR v IN SELECT i FROM generate_series(1,n) t(i) LOOP RETURN NEXT v; END LOOP;
END $$;
```

| n | SQL | direct_rows | loop_rows |
|---|---:|---:|---:|
| 64 | 0.336 | 1.359 | 1.915 |
| 1024 | 0.866 | 1.910 | 12.391 |
| 4096 | 4.263 | 8.010 | 43.024 |

direct_rows 通过 Forward 让 Host 执行计划并接收结果，不经过逐行 Wasm 编解码。loop_rows 通过 Reentrant 逐行回调，循环体可以提前退出或执行嵌套 SQL。两者差值包含解释器、回调和结果输出成本。下一步可针对通用 Reentrant 回调验证直接传 Row，保留逐行停止和错误传播语义。上表未使用实验协议，不能据此推算完整循环的提速比例。

## 单行和小批次

使用上面的 Release 构建，在 Guest 路径后追加 `--small`。沿用同一 Guest 和校验方式。单独测 1 列整数、4 列整数、整数加 128 字节二进制列，全部列参与求和。每种输入先校验八种路径的结果，再轮换十轮。固定 CPU 1，取三个进程各自中位数的中位数。下表单位为 μs/批，CSV 单位为 ns/批。

- mp 使用单行 Row 或多行 Batch，mp_batch 强制通过产品 Batch，包括只有一行的情况。未包含外层回调。
- full 每次发送完整 Arrow 流。stream 复用 Schema，每次取走输出 Vec。recycle 还复用 Vec，在调用结束后清空。owned 在 recycle 基础上由 Guest 还原行，其余 Arrow 路径直接读列。
- preencoded 和 mp_preencoded 重发已编码输入，只计 WIT 传输、Guest 读取及求和。仅作拆分成本的对照，不能直接复用不同数据的已编码消息。
- 除 full 外，Arrow 只计流内数据帧。每组开始时发送 Schema，结束时发送 EOS。不能将流内耗时套用到只传一次参数就结束的调用。

| 列 | 行 | MP | MP Batch | IPC 完整 | 复用 Schema | 再复用 Vec | 还原行 | IPC 预编码 | MP 预编码 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| int | 1 | 0.95 | 1.72 | 5.76 | 2.73 | 2.83 | 2.74 | 1.72 | 0.83 |
| int | 2 | 1.91 | 1.98 | 5.67 | 2.97 | 3.17 | 3.44 | 1.55 | 1.27 |
| int | 4 | 2.48 | 2.54 | 5.61 | 2.96 | 2.68 | 2.92 | 1.80 | 1.74 |
| int | 8 | 4.15 | 4.67 | 5.86 | 3.08 | 3.50 | 3.70 | 2.18 | 3.09 |
| int | 16 | 6.71 | 8.07 | 6.62 | 3.75 | 3.30 | 4.29 | 2.32 | 5.81 |
| int | 32 | 13.43 | 13.18 | 8.56 | 4.59 | 4.06 | 5.99 | 2.60 | 10.20 |
| four | 1 | 1.72 | 2.33 | 13.35 | 5.97 | 5.52 | 6.65 | 3.64 | 1.27 |
| four | 4 | 4.94 | 4.94 | 11.59 | 6.56 | 6.38 | 6.80 | 3.54 | 3.34 |
| four | 8 | 8.53 | 8.94 | 13.96 | 6.59 | 6.64 | 7.19 | 3.84 | 6.50 |
| four | 16 | 16.43 | 15.66 | 15.15 | 8.51 | 7.73 | 8.30 | 4.00 | 10.49 |
| four | 32 | 31.50 | 33.49 | 14.45 | 9.42 | 8.76 | 11.48 | 4.28 | 24.06 |
| binary | 1 | 1.88 | 2.67 | 9.68 | 5.58 | 5.13 | 5.36 | 2.84 | 1.28 |
| binary | 4 | 5.71 | 5.95 | 10.63 | 5.47 | 4.89 | 5.81 | 3.04 | 4.33 |
| binary | 16 | 15.84 | 14.74 | 12.04 | 7.07 | 6.13 | 8.34 | 2.88 | 11.26 |
| binary | 32 | 26.55 | 27.10 | 12.69 | 8.32 | 7.99 | 11.22 | 3.36 | 22.67 |

单整数的流内帧为 152 字节，直接编码 Row 为 12 字节。复用输出 Vec 的收益不稳定。即使跳过 Host 编码，三个单行场景的 IPC 耗时仍超过直接传 Row 的完整路径。两种整数输入在已测的 4 行时仍偏慢，到 8 行时复用 Schema 的 IPC 已领先。这个交叉区间取决于列类型、投影、所有权和机器负载，不建议据此硬编码协议分支。

[Arrow IPC 流](https://arrow.apache.org/docs/format/Columnar.html#ipc-streaming-format)允许多批共享 Schema，每批仍有元数据。[C Data Interface](https://arrow.apache.org/docs/format/CDataInterface.html)依赖可访问的指针及释放回调，现有 WIT 字节接口无法直接传递 Host 地址。[Dissociated IPC](https://arrow.apache.org/docs/format/DissociatedIPC.html)仍属实验方案，分开传输元数据与数据也没有消除每批的描述开销。当前实验保持标准 IPC，未添加私有单行格式。

## Guest 直接读取 IPC 帧

### 其他实现的取舍

- [RisingWave 的 Wasm UDF](https://risingwave.com/blog/user-defined-functions-rust-x-webassembly/) 按 RecordBatch 处理输入。[arrow-udf-wasm 源码](https://docs.rs/arrow-udf-wasm/latest/src/arrow_udf_wasm/lib.rs.html)用 IPC FileWriter 和 FileReader 交换批次。批量函数可以分摊每次编解码的成本，过程语言的可重入回调需要另测。
- [DuckDB-Wasm](https://duckdb.org/2021/10/29/duckdb-wasm) 提供整表和按批流式消费两种接口。可以将消费方式与数据类型映射分开。对 SeekDB 来说，能否提前取下一行仍由 SPI 语义决定。
- [DataFusion DFT](https://github.com/datafusion-contrib/datafusion-dft/blob/main/docs/features.md) 允许选择原生数值行接口或 Arrow IPC。这样做会把输入接口选择暴露给调用方。本实验只改变同一 IPC 帧在 Guest 内部的读取方式。
- [arrow-js-ffi](https://github.com/kylebarron/arrow-js-ffi) 允许 JS 对 Wasm 内存建立视图，默认复制。这里 WIT 仍传 list<u8>，Guest 只在本次调用中借用输入。保存到过程变量或跨调用留存的数据需要明确所有权。
- [nanoarrow IPC](https://arrow.apache.org/nanoarrow/latest/reference/ipc.html) 分开提供帧头校验、帧头解码和 ArrayView 读取。本实验借鉴其按视图读取的思路，使用 Rust 和 arrow-ipc 自带的 FlatBuffers 访问器。未编译或计时 nanoarrow。

### 对照方法

复用上面的 `--small` 命令，重新构建 Host 和 Guest。相同的 StreamWriter、Schema、输出缓冲区和 WIT 调用，比较 StreamDecoder 构造 RecordBatch 与直接借用 IPC 帧。两者均在 Guest 内部访问数据。标准解码器也可借用数据缓冲区，差异还包括对象构造、类型分派和校验范围。

- view_ns 与 recycle_ns 都直接对列求和。view_owned_ns 与 owned_ns 都还原 Row 后求和。view_preencoded_ns 与 preencoded_ns 重发相同的已编码帧。
- 每次调用只收一个完整的无压缩 V5 数据帧。原型限于基准生成的 Int64、Binary 和 NULL，检查消息头、长度、列数、缓冲区范围和读取时的偏移。每个用例额外发送四个截断输入并检查拒绝结果。缺少完整语义校验、字典和嵌套类型支持，不能用于解析不可信插件输出。
- 固定 CPU 1，三个独立进程，每进程每种路径十轮，取中位数的中位数。下表为同轮对照，单位 μs/批。MP 单行直接编码 Row，MP Batch 在单行时也有批次包装。

| 输入 | 行数 | MP | MP Batch | 标准读列 | 视图读列 | 标准还原 | 视图还原 | 标准预编码 | 视图预编码 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| int | 1 | 1.03 | 1.56 | 2.92 | 2.18 | 3.07 | 2.27 | 1.71 | 1.12 |
| int | 4 | 3.19 | 3.26 | 3.58 | 2.55 | 3.62 | 2.87 | 2.29 | 1.28 |
| int | 32 | 14.28 | 13.75 | 4.40 | 3.49 | 5.66 | 5.48 | 2.26 | 1.72 |
| four | 1 | 1.69 | 2.18 | 5.80 | 4.15 | 5.81 | 4.17 | 3.14 | 1.35 |
| four | 4 | 5.39 | 5.58 | 6.29 | 4.48 | 7.30 | 4.72 | 3.79 | 1.48 |
| four | 32 | 30.36 | 29.75 | 9.04 | 6.52 | 10.69 | 8.23 | 4.41 | 2.21 |
| binary | 1 | 1.44 | 2.24 | 4.62 | 3.31 | 4.84 | 3.40 | 2.55 | 1.12 |
| binary | 4 | 5.76 | 5.84 | 5.32 | 4.19 | 6.05 | 4.76 | 3.15 | 1.34 |
| binary | 32 | 29.99 | 26.15 | 7.06 | 6.08 | 11.85 | 10.95 | 3.75 | 2.29 |

### 查询输出复测

沿用前文的五种 Session 查询。固定 CPU 2，三个进程各轮换十轮。单位 ms/查询，包含查询、IPC 写入和 Guest 还原行。此处使用查询探针原来的 Host 编码方式，单行用一行构造 RecordBatch，合批用列构建器。所有成对的 IPC 路径传输字节数和调用次数一致。未包含实际 PL 解释器和嵌套 SPI 执行。

| 输入 | MP 逐行 Row | MP 逐行 Batch | IPC 逐行 | 视图逐行 | MP 合批 | IPC 合批 | 视图合批 |
|---|---:|---:|---:|---:|---:|---:|---:|
| scan | 13.39 | 17.18 | 37.47 | 26.69 | 9.66 | 7.13 | 7.51 |
| one | 6.87 | 9.21 | 18.48 | 14.00 | 3.06 | 2.50 | 2.23 |
| series | 18.09 | 21.56 | 43.55 | 31.45 | 11.61 | 9.04 | 9.00 |
| text | 4.25 | 5.29 | 8.49 | 6.35 | 2.79 | 2.42 | 2.35 |
| wide | 5.57 | 5.49 | 22.79 | 15.66 | 4.61 | 2.35 | 2.41 |

scan 为 4 整数列扫表，one 和 series 分别为 1 列和 4 列整数序列，text 为整数和文本，wide 为 32 列宽表。逐行用视图还原比标准解码减少约 24%～31% 的查询耗时，但仍慢于两种 MP 逐行对照。合批后两种 IPC 解码方式没有稳定的性能差异。鉴于原型只支持两种物理类型且校验不完整，不建议在产品维护这套手写读取器。若继续统一 IPC，优先验证成熟的视图库，并单独评估 Host 组帧的固定成本。

## 双向 SQL 值往返

使用文首的 Release 构建命令重新生成 Host 和 Guest。运行以下独立探针。

```bash
"$CARGO_TARGET_DIR/release/wasm-codec" \
  "$CARGO_TARGET_DIR/wasm32-wasip2/release/wasm_codec.wasm" --types
```

探针从真实 ScalarValue 构造固定六列 RecordBatch，经 IPC 和 WIT 送入 Wasm。Guest 使用同一份 Rust 适配代码解码为 ScalarValue，重新构建 RecordBatch 并编码回传。Host 对比 SQL 值、浮点位模式和额外属性。每个方向各发一个完整 IPC 流，V5、8 字节对齐。输入来自基准构造器，未接入 Server 或 PL 解释器。

| SQL 值 | 试验中的 Arrow 表示 | 核对内容 |
|---|---|---|
| BOOL | Boolean | true、false、NULL |
| INT8 | Int64 | 最小值、最大值、NULL |
| FLOAT8 | Float64 | 正负零、自定义 NaN 位模式、正负无穷、最小正正规数、最小正次正规数 |
| NUMERIC | Utf8 | 用 Decimal::to_sql_text 和 postgres_input 往返，保留 1.2300、负数、100 位整数、小数点后第 100 位、NaN、正负无穷 |
| BYTEA | Struct 包含 Binary、UInt64、Boolean | 空串、非 UTF-8、嵌入零、存储大小和 PGLZ 标记。仅构造标记，不执行压缩 |
| RECORD | Struct 包含 Binary 和 UInt32 | 同一列内相同的 (1) 字节，字段 v 交替为 INT4 和 TEXT。逐值携带字段 OID，比较还原后的记录描述和字节 |

每列都保留 sql.oid，覆盖零行、全 NULL 单行、单个非空行和混合八行。零行仍有六列，未测试零列的无参调用。此探针的 RECORD 固定只有一个名为 v 的字段，不能据此声称支持任意嵌套记录。字段名、列数和修饰符都可能变化，顶层 RECORD OID 无法单独确定布局。

| 输入 | 每个方向的完整 IPC 字节数 |
|---|---:|
| 零行 | 1576 |
| 一行全 NULL | 1720 |
| 一行非空，首个样本 | 1664 |
| 八行混合 | 2432 |

这里的完整流含 Schema、数据帧和 EOS。全 NULL 样本包含额外的有效性位图，因此比首个非空样本大。不能用这些字节数估计已经协商 Schema 的连续数据帧。

### 协议边界

- [ADBC PostgreSQL 驱动](https://arrow.apache.org/adbc/25/driver/postgresql.html)读取 NUMERIC 时也用字符串避免丢失信息。当前 arrow-rs 的 [Decimal256 精度上限](https://docs.rs/arrow-schema/latest/arrow_schema/constant.DECIMAL256_MAX_PRECISION.html)为 76 位。即使某个批次中的数都能容纳，后续批次的精度、scale 和特殊值仍可能变化。建议按 SQL 声明统一决定映射，避免用首行猜测。
- 空向量与空数组在本地 ScalarValue 中可能同为字节串 `{}`，但含义不同。探针仅验证这对歧义，未跨 Wasm 往返数组。动态记录数组、数组维度及下界、枚举、域、原生非 UTF-8 文本、FLOAT4 位模式和日期时间仍需专门验证。标准 [arrow.opaque](https://arrow.apache.org/docs/format/CanonicalExtensions.html#opaque) 可以标记不可解释的数据，不能代替 SQL 语义约定。
- 固定类型信息取自 Routine、Plan::columns 或绑定参数的 SqlType。列级元数据承载声明，逐值变化的布局必须另行表示。此处的 sql.oid 与 Struct 字段只是实验约定，其他语言只能自动理解 Arrow 物理类型。
- 接入范围还包括 Invoke 的参数和触发器行、Callback::Value 与 Fetch、Read 的响应、Stream 的 Rows、Emit，以及 Assign、Record、CheckDomain 等携带 SQL 值的请求。仅替换 Batch 会遗漏这些入口。应由双方共享的适配器负责类型映射和边界校验，控制消息继续传递操作、句柄和错误。
