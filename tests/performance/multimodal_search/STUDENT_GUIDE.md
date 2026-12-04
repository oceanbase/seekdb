# 多模态检索赛题自测

在 seekdb 源码根目录执行以下命令，使用自己编译的 seekdb。

## 1. 功能测试：8 个 mysqltest 全部通过

用例目录为 `tools/deploy/mysql_test/test_suite/multimodal_search/t/`。

| 文件 | 测试内容 |
|---|---|
| `file_import_formats.test` | CSV、JSONL、Parquet 文件导入 |
| `typed_embedding_input.test` | 文本、图片输入的向量生成及缺失输入处理 |
| `ai_dependency_rollback.test` | AI 列依赖字段更新与事务回滚 |
| `vector_routes.test` | 文搜文、文搜图、图搜图 |
| `filter_boundaries.test` | 检索过滤条件及边界 |
| `vector_transaction.test` | 事务提交、回滚后的向量可见性 |
| `vector_ann.test` | 向量索引与近似最近邻检索 |
| `rrf_reference.test` | 多路检索的 RRF 融合排名 |

```bash
python3 tools/deploy/mysqltest.py run --suite multimodal_search \
  --base-dir "$PWD/build/mm-mysqltest-instance" \
  --work-dir "$PWD/build/mm-mysqltest-results" --port 2881
```

## 2. 性能自测：静态检索、持续更新各一轮

固定数据在本目录的 `data/`，压测驱动与 Mock AI 在 `benchmark/`。安装 Python 依赖 `PyMySQL`，编译好 `build/bin/src/observer/seekdb`，确认 2881、19130、18080 端口空闲，然后在仓库根目录运行：

```bash
python3 tests/performance/multimodal_search/run_throughput_stack.py
```

脚本启动并清理本次测试的服务。打开终端打印的输出目录中的 `benchmark/summary.json`，查看 `performance_passed` 以及静态、更新场景各自的 `query_qps`。两个场景都通过后，默认驱动将两项 QPS 之和写入 `score`。
