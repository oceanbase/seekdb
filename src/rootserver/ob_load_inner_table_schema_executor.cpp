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

#define USING_LOG_PREFIX RS

#include "rust/config.h"
#include "ob_load_inner_table_schema_executor.h"

#include "share/inner_table/ob_load_inner_table_schema.h"
#include "lib/utility/utility.h"
#include "share/ob_server_struct.h"
#include "share/ob_global_stat_proxy.h"
#include "share/inner_table/ob_dump_inner_table_schema.h"

namespace oceanbase
{
namespace rootserver
{
ERRSIM_POINT_DEF(ERRSIM_LOAD_INNER_TABLE_SCHEMA);

int ObLoadInnerTableSchemaExecutor::load_inner_table_schema(
    const obcall::ObLoadRuntimeTableSchemaArg &arg)
{
  int ret = OB_SUCCESS;
  DEBUG_SYNC(LOAD_INNER_TABLE_SCHEMA);
  const int64_t start_ts = ObTimeUtility::current_time();
  if (!arg.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ERRSIM_LOAD_INNER_TABLE_SCHEMA)) {
  }
  bool find = false;
  const ObIArray<share::ObLoadInnerTableSchemaInfo> *infos = arg.get_infos();
  for (int64_t i = 0; !find && OB_SUCC(ret) && i < infos->count(); i++) {
    const share::ObLoadInnerTableSchemaInfo *info = &infos->at(i);
    OB_ASSERT(info != nullptr);
    if (arg.get_table_id() == info->get_inner_table_id()) {
      find = true;
      if (OB_FAIL(load_inner_table_schema(arg, *info))) {
      }
    }
  }
  if (OB_SUCC(ret) && OB_UNLIKELY(!find)) {
    ret = OB_ERR_UNEXPECTED;
  }
  LOG_INFO("finish load inner table schema", KR(ret),
      "cost", ObTimeUtility::current_time() - start_ts, K(arg));
  return ret;
}

int ObLoadInnerTableSchemaExecutor::load_inner_table_schema(
    const obcall::ObLoadRuntimeTableSchemaArg &arg,
    const share::ObLoadInnerTableSchemaInfo &info)
{
  int ret = OB_SUCCESS;
  ObMySQLTransaction trans;
  ObSqlString insert_header;
  if (!arg.is_valid() || arg.get_table_id() != info.get_inner_table_id()) {
    ret = OB_ERR_UNEXPECTED;
  } else if (share::OB_ALL_CORE_TABLE_TID == info.get_inner_table_id()) {
    ret = share::insert_core_table_bootstrap_rows(
        info.get_core_rows(), arg.get_insert_idx(), LOAD_ROWS_PER_INSERT);
  } else if (share::OB_ALL_DDL_OPERATION_TID == info.get_inner_table_id()) {
    const auto *schema = info.get_ddl_schema();
    if (OB_ISNULL(schema)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      ret = share::insert_bootstrap_ddl_operations(
          *schema, info.get_ddl_rows(), arg.get_insert_idx(), LOAD_ROWS_PER_INSERT);
    }
  } else if (OB_ISNULL(GCTX.sql_proxy_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(insert_header.append_fmt("INSERT INTO %s(%s) VALUES ", info.get_inner_table_name(),
              info.get_inner_table_column_names()))) {
  } else if (OB_FAIL(trans.start(GCTX.sql_proxy_))) {
  } else {
    ObSqlString sql;
    const ObIArray<int64_t> &insert_idx = arg.get_insert_idx();
    for (int64_t i = 0; OB_SUCC(ret) && i < insert_idx.count(); i += LOAD_ROWS_PER_INSERT) {
      int64_t affected_rows = 0;
      int64_t current_row_count = 0;
      const char *row = nullptr;
      sql.reuse();
      if (OB_FAIL(sql.append(insert_header.string()))) {
      }
      for (int64_t j = 0; OB_SUCC(ret) && j < LOAD_ROWS_PER_INSERT && i + j < insert_idx.count(); j++) {
        int64_t idx = insert_idx.at(i + j);
        if (idx >= info.get_row_count() || idx < 0) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(info.get_row(idx, row))) {
        } else if (OB_FAIL(sql.append_fmt("%s(%s)", j != 0 ? ", " : "", row))) {
        } else {
          current_row_count++;
        }
      }
      if (FAILEDx(trans.write(sql.ptr(), affected_rows))) {
      } else if (current_row_count != affected_rows) {
        ret = OB_ERR_UNEXPECTED;
      }
    }
  }
  if (trans.is_started()) {
    int temp_ret = OB_SUCCESS;
    if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
      LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
      ret = (OB_SUCC(ret)) ? temp_ret : ret;
    }
  }
  return ret;
}

int ObLoadInnerTableSchemaExecutor::append_arg(const ObIArray<int64_t> &insert_idx,
    const share::ObLoadInnerTableSchemaInfo &info)
{
  int ret = OB_SUCCESS;
  obcall::ObLoadRuntimeTableSchemaArg arg;
  if (insert_idx.count() == 0) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(arg.init(info.get_inner_table_id(), &infos_, insert_idx, DATA_CURRENT_VERSION))) {
  } else if (OB_FAIL(args_.push_back(arg))) {
  }
  return ret;
}

int ObLoadInnerTableSchemaExecutor::init_args_(ObIArray<share::schema::ObTableSchema> &table_schemas)
{
  int ret = OB_SUCCESS;
  int tmp_ret = OB_SUCCESS;
  hash::ObHashSet<uint64_t> all_table_ids;
  ObArray<int64_t> insert_idx;

  // generate inner table schema info
  share::ObInnerTableSchemaDumper dumper(table_schemas, allocator_);
  if (OB_FAIL(dumper.get_inner_table_schema_info(infos_))) {
  }

  if (OB_SUCC(ret)) {
    if (OB_FAIL(all_table_ids.create(hash::cal_next_prime(table_schemas.count())))) {
    } else if (OB_FAIL(insert_idx.reserve(LOAD_ROWS_PER_BATCH))) {
    }
  }
  FOREACH_CNT_X(table, table_schemas, OB_SUCC(ret)) {
    if (OB_ISNULL(table)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(all_table_ids.set_refactored(table->get_table_id()))) {
    }
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < infos_.count(); i++) {
    const share::ObLoadInnerTableSchemaInfo *info = &infos_.at(i);
    insert_idx.reuse();
    {
      OB_ASSERT(info != nullptr);
      for (int64_t j = 0; OB_SUCC(ret) && j < info->get_row_count(); j++) {
        const uint64_t table_id = info->get_source_table_id(j);
        tmp_ret = all_table_ids.exist_refactored(table_id);
        if (OB_HASH_EXIST == tmp_ret || share::OB_ALL_CORE_TABLE_TID == table_id) {
          if (OB_FAIL(insert_idx.push_back(j))) {
          } else if (insert_idx.count() == LOAD_ROWS_PER_BATCH) {
            if (OB_FAIL(append_arg(insert_idx, *info))) {
            }
            insert_idx.reuse();
          }
        } else if (OB_HASH_NOT_EXIST == tmp_ret) {
        } else {
          ret = tmp_ret;
        }
      }
      if (OB_FAIL(ret)) {
      } else if (insert_idx.count() > 0 && OB_FAIL(append_arg(insert_idx, *info))) {
      }
    }
  }
  return ret;
}

int ObLoadInnerTableSchemaExecutor::init(
    ObIArray<share::schema::ObTableSchema> &table_schemas,
    const int64_t max_cpu)
{
  int ret = OB_SUCCESS;
  
  if (max_cpu <= 0) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    parallel_count_ = common::max(THREAD_PER_CPU * max_cpu, 1);
    load_rpc_timeout_ = parallel_count_ * config::internal_sql_execute_timeout();
  }
  if (FAILEDx(init_args_(table_schemas))) {
  } else {
    inited_ = true;
  }
  FLOG_INFO("ObLoadInnerTableSchemaExecutor inited", KR(ret),
      K(parallel_count_), K(load_rpc_timeout_));
  return ret;
}


int ObLoadInnerTableSchemaExecutor::load_schema_version(common::ObISQLClient &client,
    const int64_t core_schema_version,
    const int64_t sys_schema_version)
{
  int ret = OB_SUCCESS;
  share::ObGlobalStatProxy proxy(client);
  if (OB_FAIL(proxy.set_core_schema_version(core_schema_version))) {
  } else if (OB_FAIL(proxy.set_sys_schema_version(sys_schema_version))) {
  } else if (OB_FAIL(proxy.set_normal_schema_version(sys_schema_version))) {
  }
  return ret;
}

int ObLoadInnerTableSchemaExecutor::execute()
{
  int ret = OB_SUCCESS;
  const int64_t start_ts = ObTimeUtility::current_time();
  FLOG_INFO("start to load inner table schema", KR(ret));
  if (!inited_) {
    ret = OB_NOT_INIT;
  } else {
    // seekdb: all local, sequential direct calls.
    for (next_arg_index_ = 0; OB_SUCC(ret) && next_arg_index_ < args_.count(); ++next_arg_index_) {
      if (OB_FAIL(load_inner_table_schema(args_[next_arg_index_]))) {
      }
    }
  }
  FLOG_INFO("finish load all inner table schema", KR(ret),
      "cost", ObTimeUtility::current_time() - start_ts);
  return ret;
}

}
}
