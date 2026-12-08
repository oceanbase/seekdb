/*
 * Copyright (c) 2025 OceanBase.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

#define USING_LOG_PREFIX SQL_ENG
#include "sql/engine/cmd/ob_analyze_executor.h"
#include "sql/engine/ob_exec_context.h"
#include "sql/optimizer/stat/ob_dbms_stats_executor.h"
#include "sql/optimizer/stat/ob_dbms_stats_lock_unlock.h"
#include "sql/optimizer/stat/ob_dbms_stats_utils.h"
#include "sql/optimizer/stat/ob_opt_stat_monitor_manager.h"
#include "sql/pl/sys_package/ob_dbms_stats.h"
#include "sql/resolver/ddl/analyze_table.h"
#include "share/ob_share_util.h"

namespace oceanbase::sql
{
using namespace common;

namespace command
{
struct AnalyzeExecutionAdapter
{
  ObExecContext &execution;
  const AnalyzeTableStmt &statement;
  ObSEArray<ObTableStatParam, 1> params;
  ObOptStatTaskInfo task;
};

int32_t check_analyze_writable(const AnalyzeExecutionAdapter &ctx) noexcept
{
  int ret = OB_SUCCESS;
  bool write_enabled = false;
  if (OB_ISNULL(ctx.execution.get_my_session())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(ObShareUtil::is_server_write_enabled(write_enabled))) {
  } else if (!write_enabled) {
    ret = OB_NOT_SUPPORTED;
    LOG_USER_ERROR(OB_NOT_SUPPORTED, "analyze table on a read-only server");
  }
  return ret;
}

int32_t commit_before_analyze(AnalyzeExecutionAdapter &ctx) noexcept
{
  return ObDbmsStatsUtils::implicit_commit_before_gather_stats(ctx.execution);
}

int32_t cancel_automatic_analyze(AnalyzeExecutionAdapter &ctx) noexcept
{
  return ObDbmsStatsUtils::cancel_async_gather_stats(ctx.execution);
}

int32_t prepare_analyze_stats(AnalyzeExecutionAdapter &ctx, uint64_t degree, uint64_t rows) noexcept
{
  int ret = OB_SUCCESS;
  const auto &tables = ctx.statement.tables_;
  OZ(ctx.params.prepare_allocate(tables.count()));
  for (int64_t i = 0; OB_SUCC(ret) && i < tables.count(); ++i) {
    auto &param = ctx.params.at(i);
    param.degree_ = degree;
    if (rows > 0) {
      param.sample_info_.is_sample_ = true;
      param.sample_info_.sample_type_ = SampleType::RowSample;
      param.sample_info_.sample_value_ = rows;
    }
    OZ(tables.at(i).fill(ctx.execution, param));
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < ctx.params.count(); ++i) {
    OZ(pl::ObDbmsStats::process_not_size_manual_column(ctx.execution, ctx.params.at(i)));
  }
  return ret;
}

int32_t delete_analyze_histogram(AnalyzeExecutionAdapter &ctx) noexcept
{
  int ret = OB_SUCCESS;
  if (ctx.params.count() != 1) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    auto &param = ctx.params.at(0);
    ObArenaAllocator allocator("DeleteStats", OB_MALLOC_NORMAL_BLOCK_SIZE);
    param.allocator_ = &allocator;
    OZ(ObDbmsStatsLockUnlock::check_stat_locked(ctx.execution, param));
    OZ(ObDbmsStatsExecutor::delete_table_stats(ctx.execution, param, true));
    OZ(pl::ObDbmsStats::update_stat_cache(param));
    if (OB_SUCC(ret) && param.part_name_.empty()) {
      OZ(pl::ObDbmsStats::delete_table_index_stats(ctx.execution, param));
    }
  }
  return ret;
}

int32_t begin_analyze_gather(AnalyzeExecutionAdapter &ctx, size_t count) noexcept
{
  return pl::ObDbmsStats::init_gather_task_info(ctx.execution, ObOptStatGatherType::MANUAL_GATHER,
      ObTimeUtility::current_time(), count, ctx.task);
}

int32_t gather_analyze_stats(AnalyzeExecutionAdapter &ctx, size_t index) noexcept
{
  int ret = OB_SUCCESS;
  auto &param = ctx.params.at(index);
  ObArenaAllocator allocator("OptStatGather", OB_MALLOC_NORMAL_BLOCK_SIZE);
  param.allocator_ = &allocator;
  const int64_t started = ObTimeUtility::current_time();
  ObOptStatGatherStat gather_stat(ctx.task);
  ObOptStatGatherStatList::instance().push(gather_stat);
  ObOptStatGatherAudit audit(allocator);
  ObOptStatRunningMonitor monitor(ctx.execution.get_allocator(), started, allocator.used(), gather_stat, audit);
  OZ(monitor.add_monitor_info(ObOptStatRunningPhase::GATHER_PREPARE));
  OZ(monitor.add_table_info(param));
  OZ(ObDbmsStatsLockUnlock::check_stat_locked(ctx.execution, param));
  OZ(ObOptStatMonitorManager::flush_database_monitoring_info(ctx.execution, false, true));
  OZ(ObDbmsStatsExecutor::gather_table_stats(ctx.execution, param, monitor));
  OZ(pl::ObDbmsStats::update_stat_cache(param));
  if (ret == OB_SUCCESS || ret == OB_TIMEOUT) {
    const int audit_code = monitor.flush_gather_audit();
    if (audit_code != OB_SUCCESS) {
      ret = audit_code;
    }
  }
  monitor.set_monitor_result(ret, ObTimeUtility::current_time(), allocator.used());
  ObOptStatGatherStatList::instance().remove(gather_stat);
  ++ctx.task.completed_table_count_;
  return ret;
}

void finish_analyze_gather(AnalyzeExecutionAdapter &ctx, size_t failed, int32_t code) noexcept
{
  ctx.task.task_end_time_ = ObTimeUtility::current_time();
  ctx.task.ret_code_ = code;
  ctx.task.failed_count_ = failed;
}
} // namespace command

int AnalyzeTableExecutor::execute(ObExecContext &ctx, AnalyzeTableStmt &stmt)
{
  const auto *request = stmt.request();
  command::AnalyzeExecutionAdapter adapter{ctx, stmt, {}, {}};
  return request == nullptr ? OB_ERR_UNEXPECTED : request->execute_analyze(adapter);
}
} // namespace oceanbase::sql
