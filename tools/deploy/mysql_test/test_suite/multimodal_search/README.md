# 多模态检索 mysqltest

SQL 用例在 `t/`，手工预期结果在 `r/mysql/`，使用仓库现有 runner，无需额外注册：

```bash
python3 tools/deploy/mysqltest.py list --suite multimodal_search
python3 tools/deploy/mysqltest.py run \
  --base-dir "$PWD/build/mm-mysqltest-instance" \
  --work-dir "$PWD/build/mm-mysqltest-results" \
  --port 2881 --suite multimodal_search
```

8 组用例覆盖向量通路、过滤边界、事务、ANN、RRF 参考计算、AI 列依赖/回滚、typed 图片输入及 CSV/JSONL/Parquet 导入。AI 用例自行启动和停止端口 19129 的仓库 mock；文件用例在 `$OBSERVER_DIR/data_for_mysqltest_multimodal_search` 创建并清理输入。使用隔离实例，不能并行运行同一套件。

`run.py` 保留针对已有本机隔离实例的运行方式及裁判 `summary.json` 格式，可运行 `python3 tools/deploy/mysql_test/test_suite/multimodal_search/run.py --help` 查看参数。

召回率、吞吐量、故障工作流与详细覆盖边界见 [评测说明](../../../../../tests/performance/multimodal_search/README.md)。当前仅验证目录发现和脚本入口，SQL 用例尚未完成数据库实测。

导出到比赛仓库后，使用源码目录的 `run.py` 或显式传入 `--source`，避免运行快照中的旧用例。`--defaults-file` 必须存在，且对应的独立实例须事先启动；该 runner 不负责启动被测数据库。数据库集成驱动的 `MULTIMODAL_TEST_DSN` 应指向同一实例。
