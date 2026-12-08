// Copyright (c) 2026 OceanBase.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

#define USING_LOG_PREFIX SQL_ENG
#include "share/schema/legacy_ddl.h"
#include "sql/sql_text.h"
#include "sql/engine/ob_exec_context.h"
#include "share/ob_local_ddl_serial_call.h"
#include "share/ob_rpc_struct.h"
#include "share/ob_server_struct.h"
#include "share/ob_structured_event_logger.h"
#include "query/command/ob_root_command_service.h"

namespace oceanbase::sql::command
{
using namespace common;

int32_t restore_recycled_table(const ObExecContext &ctx, TableNameInput source,
    TableNameInput destination, rust::Slice<const uint8_t> ddl_sql) noexcept
{
  obcall::ObRecyclebinRestoreTableArg arg;
  arg.origin_db_name_ = syntax_text(source.database);
  arg.origin_table_name_ = syntax_text(source.table);
  arg.new_db_name_ = syntax_text(destination.database);
  arg.new_table_name_ = syntax_text(destination.table);
  arg.ddl_stmt_str_ = syntax_text(ddl_sql);
  return share::local_ddl_serial_call([&] {
    return ctx.root_command_service().restore_table_from_recyclebin(arg);
  });
}

int32_t purge_recycled_table(const ObExecContext &ctx, rust::Slice<const uint8_t> name,
    uint64_t database_id, rust::Slice<const uint8_t> ddl_sql) noexcept
{
  obcall::ObPurgeTableArg arg;
  arg.database_id_ = database_id;
  arg.table_name_ = syntax_text(name);
  arg.ddl_stmt_str_ = syntax_text(ddl_sql);
  return share::local_ddl_serial_call([&] { return ctx.root_command_service().purge_table(arg); });
}

int32_t purge_recycled_index(const ObExecContext &ctx, rust::Slice<const uint8_t> name,
    uint64_t database_id, uint64_t index_id, rust::Slice<const uint8_t> ddl_sql) noexcept
{
  obcall::ObPurgeIndexArg arg;
  arg.database_id_ = database_id;
  arg.table_id_ = index_id;
  arg.table_name_ = syntax_text(name);
  arg.ddl_stmt_str_ = syntax_text(ddl_sql);
  const int ret = share::local_ddl_serial_call([&] { return ctx.root_command_service().purge_index(arg); });
  SERVER_EVENT_ADD("ddl", "purge index execute finish",
      "ret", ret,
      "trace_id", *ObCurTraceId::get_trace_id(),
      "rpc_dst", GCTX.self_addr(),
      "table_id", arg.table_id_,
      "database_id", arg.database_id_,
      "info", arg.table_name_);
  return ret;
}

RecyclePurgeWork has_recycle_purge_work(RecyclePurgeBatch batch) noexcept
{
  obcall::ObPurgeRecycleBinArg arg;
  arg.expire_time_ = batch.cutoff_us;
  arg.purge_num_ = batch.size;
  int64_t timeout = 0;
  const int ret = GSCHEMASERVICE.cal_purge_need_timeout(arg, timeout);
  return {ret, timeout != 0};
}

RecyclePurgeCount purge_recycle_batch(const ObExecContext &ctx, RecyclePurgeBatch batch,
    rust::Slice<const uint8_t> ddl_sql) noexcept
{
  obcall::ObPurgeRecycleBinArg arg;
  arg.expire_time_ = batch.cutoff_us;
  arg.purge_num_ = batch.size;
  arg.ddl_stmt_str_ = syntax_text(ddl_sql);
  obcall::Int64 affected_rows = 0;
  const int ret = share::local_ddl_serial_call([&] {
    return ctx.root_command_service().purge_expire_recycle_objects(arg, affected_rows);
  });
  LOG_INFO("purge recyclebin batch", KR(ret), K(arg), K(affected_rows));
  return {ret, affected_rows};
}
} // namespace oceanbase::sql::command
