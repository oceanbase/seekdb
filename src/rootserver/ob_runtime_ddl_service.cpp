#include "rust/config.h"
#include "share/ob_ex_rpc.h"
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
#include <inttypes.h>
#include "rootserver/ob_runtime_ddl_service.h"

#include "rootserver/ob_ddl_service.h"
#include "rootserver/ob_table_creator.h"
#include "share/ob_global_stat_proxy.h"
#include "share/ob_schema_status_proxy.h"
#include "data_plane/transaction/ob_tx_desc_access.h"
#include "query/session/ob_inner_sql_connection_access.h"
#include "share/inner_table/ob_load_inner_table_schema.h"
#include "share/ob_share_util.h"
#include "share/schema/ob_sys_variable_sql_service.h"
#include "storage/tx/ob_ts_mgr.h"
#include "share/ob_sql_client_decorator.h"
#include "share/ob_merge_info.h"
#include "share/ob_global_merge_table_operator.h"
#include "rootserver/ob_load_inner_table_schema_executor.h"
#include "logservice/ob_log_service.h"
#include "logservice/replayservice/ob_log_replay_service.h"
#include "storage/tx_storage/ob_ls_service.h"
#include "share/rc/ob_server_runtime.h"
#include "share/scn.h"
#include "share/ob_server_struct.h"
#include "share/ob_cpu_share_calculator.h"
#include "share/ob_version_parser.h"

// The input of value must be a string
#define SET_RUNTIME_VARIABLE(sysvar_id, value) \
        if (OB_SUCC(ret)) {\
          int64_t store_idx = OB_INVALID_INDEX; \
          if (OB_FAIL(share::ObSysVarMeta::calc_sys_var_store_idx(sysvar_id, store_idx))) { \
            LOG_WARN("failed to calc sys var store idx", KR(ret), K(sysvar_id)); \
          } else if (OB_UNLIKELY(store_idx < 0 \
                     || store_idx >= share::ObSysVarMeta::ALL_SYS_VARS_COUNT)) { \
            ret = OB_ERR_UNEXPECTED; \
            LOG_WARN("got store_idx is invalid", K(ret), K(store_idx)); \
          } else if (OB_FAIL(sys_params[store_idx].init( \
                     ObSysVariables::get_name(store_idx),\
                     ObSysVariables::get_type(store_idx),\
                     value,\
                     ObSysVariables::get_min(store_idx),\
                     ObSysVariables::get_max(store_idx),\
                     ObSysVariables::get_info(store_idx),\
                     ObSysVariables::get_flags(store_idx)))) {\
            LOG_WARN("failed to set runtime variable", \
                     KR(ret), K(value), K(sysvar_id), K(store_idx));\
          }\
        }
// Convert macro integer to string for setting into system variable
#define VAR_INT_TO_STRING(buf, value) \
        if (OB_SUCC(ret)) {\
          if (OB_FAIL(databuff_printf(buf, OB_MAX_SYS_PARAM_VALUE_LENGTH, "%d", static_cast<int>(value)))) {\
            LOG_WARN("failed to print value in buf", K(value), K(ret));\
          }\
        }

namespace oceanbase
{
using namespace obcall;
using namespace share;
namespace rootserver
{

int ObRuntimeDDLService::check_inner_stat()
{
  int ret = OB_SUCCESS;
  if (!inited_) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(ddl_service_)
      || OB_ISNULL(sql_proxy_) || OB_ISNULL(schema_service_)) {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

#define USE_DDL_FUNCTION(function_name, ...) \
  int ret = OB_SUCCESS; \
  if (OB_ISNULL(ddl_service_)) { \
    ret = OB_NOT_INIT; \
    LOG_WARN("ddl_service_ is null", KR(ret), KP(ddl_service_)); \
  } else if (OB_FAIL(ddl_service_->function_name(__VA_ARGS__))) { \
    LOG_WARN("failed to call " #function_name , KR(ret)); \
  } \
  return ret;

int ObRuntimeDDLService::get_runtime_schema_guard_with_version_in_inner_table(
    share::schema::ObSchemaGetterGuard &schema_guard)
{
  USE_DDL_FUNCTION(get_runtime_schema_guard_with_version_in_inner_table, schema_guard);
}

int ObRuntimeDDLService::publish_schema()
{
  USE_DDL_FUNCTION(publish_schema, );
}

#undef USE_DDL_FUNCTION

int ObRuntimeDDLService::init_runtime_sys_stats_(ObMySQLTransaction &trans)
{
  int ret = OB_SUCCESS;
  int64_t start = ObTimeUtility::current_time();
  ObSysStat sys_stat;
  if (OB_FAIL(sys_stat.set_initial_values())) {
  } else if (sys_stat.item_list_.is_empty()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(replace_sys_stat(sys_stat, trans))) {
  }
  LOG_INFO("init sys stat", K(ret),
           "cost", ObTimeUtility::current_time() - start);
  return ret;
}

int ObRuntimeDDLService::replace_sys_stat(ObSysStat &sys_stat,
                                    ObISQLClient &trans)
{
  int ret = OB_SUCCESS;
  ObSqlString sql;

  if (sys_stat.item_list_.is_empty()) {
    // skip
  } else if (OB_FAIL(sql.assign_fmt("INSERT INTO %s "
      "(NAME, DATA_TYPE, VALUE, INFO, gmt_modified) VALUES ",
      OB_ALL_SYS_STAT_TNAME))) {
  } else {
    DLIST_FOREACH_X(it, sys_stat.item_list_, OB_SUCC(ret)) {
      if (OB_ISNULL(it)) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        char buf[2L<<10] = "";
        int64_t pos = 0;
        if (OB_FAIL(it->value_.print_sql_literal(
                      buf, sizeof(buf), pos))) {
        } else {
          ObString value(pos, buf);
          uint64_t schema_id = OB_INVALID_ID;
          if (OB_FAIL(ObMaxIdFetcher::str_to_uint(value, schema_id))) {
          } else if (FALSE_IT(schema_id = ObSchemaUtils::get_extract_schema_id(schema_id))) {
          } else if (OB_FAIL(sql.append_fmt("%s('%s', %d, '%" PRId64 "', '%s', now())",
              (it == sys_stat.item_list_.get_first()) ? "" : ", ",
              it->name_, it->value_.get_type(),
              static_cast<int64_t>(schema_id),
              it->info_))) {
          }
        }
      }
    }
    if (OB_SUCC(ret)) {
      LOG_INFO("create system stat sql", K(sql));
      int64_t affected_rows = 0;
      if (OB_FAIL(trans.write(sql.ptr(), affected_rows))) {
      } else if (sys_stat.item_list_.get_size() != affected_rows
          && sys_stat.item_list_.get_size() != affected_rows / 2) {
        ret = OB_ERR_UNEXPECTED;
        LOG_WARN("unexpected affected_rows", K(affected_rows),
            "expected", sys_stat.item_list_.get_size());
      }
    }
  }
  return ret;
}

namespace
{
const ObTableSchema *find_bootstrap_schema(const ObIArray<ObTableSchema> &schemas, uint64_t table_id)
{
  const ObTableSchema *schema = nullptr;
  for (int64_t i = 0; nullptr == schema && i < schemas.count(); ++i) {
    if (schemas.at(i).get_table_id() == table_id) {
      schema = &schemas.at(i);
    }
  }
  return schema;
}

int insert_bootstrap_system_variables(ObSysVariableSchema &variables, int64_t schema_version,
    const ObIArray<ObTableSchema> &schemas, ObDDLSQLTransaction &transaction)
{
  int ret = OB_SUCCESS;
  variables.set_schema_version(schema_version);
  auto *tx = query::ObInnerSQLConnectionAccess::get_active_transaction(transaction.get_connection());
  const auto *current_schema = find_bootstrap_schema(schemas, OB_ALL_SYS_VARIABLE_TID);
  const auto *history_schema = find_bootstrap_schema(schemas, OB_ALL_SYS_VARIABLE_HISTORY_TID);
  int64_t deadline = 0;
  ObArenaAllocator arena("BootstrapSysVar");
  BootstrapCatalogFields fields(arena);
  ObArrayWrap<BootstrapCatalogRow> current_rows;
  ObArrayWrap<BootstrapCatalogRow> history_rows;
  ObSEArray<int64_t, 128> indexes;
  const int64_t count = variables.get_real_sysvar_count();
  if (!variables.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (count == 0) {
    // There are no catalog rows to insert.
  } else if (!data_plane::tx_desc_is_in_tx(tx) || OB_ISNULL(current_schema) || OB_ISNULL(history_schema)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(ObShareUtil::get_abs_timeout(config::internal_sql_execute_timeout(), deadline))) {
  } else if (OB_FAIL(current_rows.allocate_array(arena, count))) {
  } else if (OB_FAIL(history_rows.allocate_array(arena, count))) {
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < variables.get_sysvar_count(); ++i) {
      auto *variable = variables.get_sysvar_schema(i);
      if (nullptr == variable) {
        continue;
      }
      const int64_t index = indexes.count();
      variable->set_schema_version(schema_version);
      fields.reset();
      if (index >= count) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(ObSysVariableSqlService::gen_bootstrap_fields(fields, *variable, false))) {
      } else if (OB_FAIL(fields.copy_row(current_rows.at(index)))) {
      } else {
        fields.reset();
        if (OB_FAIL(ObSysVariableSqlService::gen_bootstrap_fields(fields, *variable, true))) {
        } else if (OB_FAIL(fields.copy_row(history_rows.at(index)))) {
        } else if (OB_FAIL(indexes.push_back(index))) {
        }
      }
    }
    if (OB_FAIL(ret)) {
    } else if (indexes.count() != count) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(insert_bootstrap_catalog_rows(*tx, deadline, *current_schema, current_rows, indexes, count))) {
    } else if (OB_FAIL(insert_bootstrap_catalog_rows(*tx, deadline, *history_schema, history_rows, indexes, count))) {
    }
  }
  return ret;
}
}

int ObRuntimeDDLService::create_system_runtime(share::schema::ObServerRuntimeSchema &runtime_schema,
    const ObIArray<ObTableSchema> &table_schemas)
{
  int ret = OB_SUCCESS;
  ObDDLSQLTransaction trans(schema_service_, true, false, false);
  ObSchemaService *schema_service = NULL;
  if (OB_FAIL(check_inner_stat())) {
  } else {
    ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
    schema_service = schema_service_->get_schema_service();
    if (OB_ISNULL(schema_service)) {
      ret = OB_ERR_SYS;
      LOG_ERROR("schema_service must not null", K(ret));
    } else {
      ObSchemaStatusProxy *schema_status_proxy = GCTX.schema_status_proxy_;
      ObRefreshSchemaStatus runtime_status(OB_INVALID_TIMESTAMP, OB_INVALID_VERSION);
      ObSysVariableSchema sys_variable;

      // Bootstrap writes the initial system-variable state in the same transaction.
      // The update of __all_core_table must be a single-partition transaction.
      int64_t refreshed_schema_version = 0; // won't lock
      if (OB_ISNULL(schema_status_proxy)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(schema_status_proxy->set_runtime_schema_status(runtime_status))) {
      } else if (OB_FAIL(trans.start(sql_proxy_, refreshed_schema_version))) {
      } else if (OB_FAIL(ddl_operator.initialize_runtime_schema(runtime_schema))) {
      } else if (OB_FAIL(init_system_variables(runtime_schema, sys_variable))) {
      } else if (OB_FAIL(insert_bootstrap_system_variables(
              sys_variable, runtime_schema.get_schema_version(), table_schemas, trans))) {
      } else if (OB_FAIL(ddl_operator.init_runtime_schemas(runtime_schema, sys_variable, trans))) {
      } else if (OB_FAIL(init_runtime_sys_stats_(trans))) {
      } else if (OB_FAIL(insert_global_merge_info_(trans))) {
      }
      if (trans.is_started()) {
        int temp_ret = OB_SUCCESS;
        LOG_INFO("finish runtime bootstrap transaction", "is_commit", OB_SUCCESS == ret, K(ret));
        if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
          ret = (OB_SUCC(ret)) ? temp_ret : ret;
          LOG_ERROR("trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
        }
      }
    }
  }
  return ret;
}

int ObRuntimeDDLService::insert_global_merge_info_(ObMySQLTransaction &trans)
{
  int ret = OB_SUCCESS;
  HEAP_VAR(ObGlobalMergeInfo, global_info) {
    if (OB_FAIL(ObGlobalMergeTableOperator::insert_global_merge_info(trans, global_info))) {
    }
  }

  return ret;
}

int ObRuntimeDDLService::init(
    ObDDLService &ddl_service,
    common::ObMySQLProxy &sql_proxy,
    share::schema::ObMultiVersionSchemaService &schema_service)
{
  int ret = OB_SUCCESS;
  ddl_service_ = &ddl_service;
  sql_proxy_ = &sql_proxy;
  schema_service_ = &schema_service;
  inited_ = true;
  stopped_ = false;
  return ret;
}

int ObRuntimeDDLService::init_system_variables(
    const ObServerRuntimeSchema &runtime_schema,
    ObSysVariableSchema &sys_variable_schema)
{
  int ret = OB_SUCCESS;
  const int64_t params_capacity = share::ObSysVarMeta::ALL_SYS_VARS_COUNT;
  int64_t var_amount = ObSysVariables::get_amount();

  ObMalloc alloc(ObModIds::OB_TEMP_VARIABLES);
  ObPtrGuard<ObSysParam, share::ObSysVarMeta::ALL_SYS_VARS_COUNT> sys_params_guard(alloc);
  sys_variable_schema.reset();

  ObSysParam *sys_params = NULL;
  if (OB_ISNULL(schema_service_)
             || OB_ISNULL(sql_proxy_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(sys_params_guard.init())) {
  } else if (FALSE_IT(sys_params = sys_params_guard.ptr())) {
  } else if (OB_ISNULL(sys_params) || OB_UNLIKELY(var_amount > params_capacity)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    HEAP_VAR(char[OB_MAX_SYS_PARAM_VALUE_LENGTH], val_buf) {
      sys_variable_schema.set_name_case_mode(OB_LOWERCASE_AND_INSENSITIVE);

      // init default values
      for (int64_t i = 0; OB_SUCC(ret) && i < var_amount; ++i) {
        if (OB_FAIL(sys_params[i].init(ObSysVariables::get_name(i),
                                       ObSysVariables::get_type(i),
                                       ObSysVariables::get_value(i),
                                       ObSysVariables::get_min(i),
                                       ObSysVariables::get_max(i),
                                       ObSysVariables::get_info(i),
                                       ObSysVariables::get_flags(i)))) {
        }
      }

      if (OB_SUCC(ret)) {
        ObString read_only_value = "0";
        SET_RUNTIME_VARIABLE(SYS_VAR_READ_ONLY, read_only_value);
      }

      if (OB_SUCC(ret)) {
        // target cannot be less than 3, otherwise any px query will not come in
        const int64_t default_px_servers_target =
            common::ObCpuShareCalculator::resolve_parallel_servers_target(
                0,
                static_cast<int64_t>(::oceanbase::common::get_server_default_min_cpu()),
                config::px_workers_per_cpu_quota());
        VAR_INT_TO_STRING(val_buf, default_px_servers_target);
        SET_RUNTIME_VARIABLE(SYS_VAR_PARALLEL_SERVERS_TARGET, val_buf);
      }

      if (FAILEDx(update_mysql_runtime_sys_var(
          runtime_schema, sys_params, params_capacity))) {
      } else if (OB_FAIL(update_special_runtime_sys_var(
                 sys_variable_schema, sys_params, params_capacity))) {
      }

      // set sys_variable
      if (OB_SUCC(ret)) {
        ObSysVarSchema sysvar_schema;
        for (int64_t i = 0; OB_SUCC(ret) && i < var_amount; i++) {
          sysvar_schema.reset();
          if (OB_FAIL(ObSchemaUtils::convert_sys_param_to_sysvar_schema(sys_params[i], sysvar_schema))) {
          } else if (OB_FAIL(sys_variable_schema.add_sysvar_schema(sysvar_schema))) {
          }
        } //end for
      }
    } // end HEAP_VAR
  }
  return ret;
}

int ObRuntimeDDLService::update_mysql_runtime_sys_var(
    const ObServerRuntimeSchema &runtime_schema,
    ObSysParam *sys_params,
    int64_t params_capacity)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(sys_params) || OB_UNLIKELY(params_capacity < share::ObSysVarMeta::ALL_SYS_VARS_COUNT)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    // seekdb is MySQL-only: initialize the server charset and collation.
    HEAP_VAR(char[OB_MAX_SYS_PARAM_VALUE_LENGTH], val_buf) {
      VAR_INT_TO_STRING(val_buf, runtime_schema.get_collation_type());
      // set collation and char set
      SET_RUNTIME_VARIABLE(SYS_VAR_COLLATION_DATABASE, val_buf);
      SET_RUNTIME_VARIABLE(SYS_VAR_COLLATION_SERVER, val_buf);
      SET_RUNTIME_VARIABLE(SYS_VAR_CHARACTER_SET_DATABASE, val_buf);
      SET_RUNTIME_VARIABLE(SYS_VAR_CHARACTER_SET_SERVER, val_buf);
    } // end HEAP_VAR
  }
  return ret;
}

// Initialize server-wide system variables.
int ObRuntimeDDLService::update_special_runtime_sys_var(
    const ObSysVariableSchema &sys_variable_schema,
    ObSysParam *sys_params,
    int64_t params_capacity)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(sys_params) || OB_UNLIKELY(params_capacity < share::ObSysVarMeta::ALL_SYS_VARS_COUNT)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    HEAP_VAR(char[OB_MAX_SYS_PARAM_VALUE_LENGTH], val_buf) {
      {
        VAR_INT_TO_STRING(val_buf, sys_variable_schema.get_name_case_mode());
        SET_RUNTIME_VARIABLE(SYS_VAR_LOWER_CASE_TABLE_NAMES, val_buf);

        OZ(databuff_printf(val_buf, OB_MAX_SYS_PARAM_VALUE_LENGTH, "%s", OB_SYS_HOST_NAME));
        SET_RUNTIME_VARIABLE(SYS_VAR_OB_TCP_INVITED_NODES, val_buf);
      }
    } // end HEAP_VAR
  }
  return ret;
}

}
}
