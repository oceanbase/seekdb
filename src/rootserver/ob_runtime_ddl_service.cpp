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

#include "rootserver/ob_ddl_sql_generator.h"
#include "rootserver/ob_ddl_service.h"
#include "rootserver/ob_local_management_service.h"
#include "rootserver/ob_table_creator.h"
#include "rootserver/freeze/ob_major_freeze_helper.h"
#include "rust/native_sql.h"
#include "share/ob_schema_status_proxy.h"
#include "share/ob_core_table_cells.h"
#include "storage/tx/ob_trans_service.h"
#include "sql/optimizer/stat/ob_dbms_stats_preferences.h"
#include "share/inner_table/ob_load_inner_table_schema.h"
#include "share/ob_share_util.h"
#include "share/schema/ob_database_sql_service.h"
#include "share/schema/ob_table_sql_service.h"
#include "share/schema/ob_multi_version_schema_service.h"
#include "share/schema/ob_schema_utils.h"
#include "share/schema/ob_priv_sql_service.h"
#include "share/schema/ob_sys_variable_sql_service.h"
#include "share/schema/ob_user_sql_service.h"
#include "share/ob_freeze_info_proxy.h"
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

#include "rust/table_access.h"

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
  } else if (OB_ISNULL(schema_service_)) {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

namespace
{
class RuntimeBootstrapCatalog
{
public:
  RuntimeBootstrapCatalog(const ObIArray<ObTableSchema> &schemas, transaction::ObTxDesc &tx,
      int64_t deadline) : schemas_(schemas), tx_(tx), deadline_(deadline)
  {
    for (int64_t i = 0; i < schemas.count(); ++i) {
      journal_.observe(schemas.at(i));
    }
  }

  int append_operation(const ObSchemaOperation &operation) const
  {
    if (!operation.is_valid() || !journal_.valid()) {
      return OB_INVALID_ARGUMENT;
    }
    const auto bytes = [](const ObString &value) -> rust::Slice<const uint8_t> {
      return {reinterpret_cast<const uint8_t *>(value.ptr()), static_cast<size_t>(value.length())};
    };
    table_access::JournalEntry entry{operation.schema_version_, operation.op_type_, static_cast<int64_t>(operation.user_id_),
        static_cast<int64_t>(operation.database_id_), bytes(operation.database_name_), static_cast<int64_t>(operation.column_id_),
        static_cast<int64_t>(operation.table_id_), bytes(operation.table_name_), bytes(operation.ddl_stmt_str_)};
    return with_catalog_statement(tx_, deadline_, [&](table_access::EngineStatement &statement) {
      return table_access::append_runtime_operation(statement, journal_.data, journal_.index, entry);
    });
  }

  int insert(uint64_t table_id, const ObArrayWrap<BootstrapCatalogRow> &rows,
      const ObIArray<int64_t> &indexes) const
  {
    for (int64_t i = 0; i < schemas_.count(); ++i) {
      const auto &schema = schemas_.at(i);
      if (schema.get_table_id() == table_id) {
        return insert_bootstrap_catalog_rows(tx_, deadline_, schemas_, schema, rows, indexes, indexes.count());
      }
    }
    return OB_ERR_UNEXPECTED;
  }

  int insert(uint64_t table_id, BootstrapCatalogFields &fields) const
  {
    int ret = OB_SUCCESS;
    BootstrapCatalogRow row{};
    ObSEArray<int64_t, 1> indexes;
    if (OB_FAIL(fields.copy_row(row))) {
    } else if (OB_FAIL(indexes.push_back(0))) {
    } else {
      const ObArrayWrap<BootstrapCatalogRow> rows(&row, 1);
      ret = insert(table_id, rows, indexes);
    }
    return ret;
  }

private:
  DdlJournalVersions journal_;
  const ObIArray<ObTableSchema> &schemas_;
  transaction::ObTxDesc &tx_;
  int64_t deadline_;
};

int insert_bootstrap_system_variables(ObSysVariableSchema &variables, int64_t schema_version,
    const RuntimeBootstrapCatalog &catalog)
{
  int ret = OB_SUCCESS;
  variables.set_schema_version(schema_version);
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
    } else if (OB_FAIL(catalog.insert(OB_ALL_SYS_VARIABLE_TID, current_rows, indexes))) {
    } else if (OB_FAIL(catalog.insert(OB_ALL_SYS_VARIABLE_HISTORY_TID, history_rows, indexes))) {
    }
  }
  return ret;
}
int insert_runtime_database(const RuntimeBootstrapCatalog &catalog, const ObDatabaseSchema &database,
    BootstrapCatalogFields &fields)
{
  int ret = OB_SUCCESS;
  const int64_t version = database.get_schema_version();
  ObSchemaOperation operation;
  operation.database_id_ = database.get_database_id();
  operation.table_id_ = 0;
  operation.op_type_ = OB_DDL_ADD_DATABASE;
  operation.schema_version_ = version;
  if (OB_FAIL(ObDatabaseSqlService::gen_bootstrap_fields(database, fields))) {
  } else if (OB_FAIL(catalog.insert(OB_ALL_DATABASE_TID, fields))) {
  } else if (OB_FAIL(fields.add_pk_column("schema_version", version))) {
  } else if (OB_FAIL(fields.add_column("is_deleted", 0))) {
  } else if (OB_FAIL(catalog.insert(OB_ALL_DATABASE_HISTORY_TID, fields))) {
  } else if (OB_FAIL(catalog.append_operation(operation))) {
  }
  return ret;
}

int insert_runtime_db_grant(const RuntimeBootstrapCatalog &catalog, const ObOriginalDBKey &key,
    int64_t version, const ObString &statement, BootstrapCatalogFields &fields)
{
  int ret = OB_SUCCESS;
  ObSchemaOperation operation;
  operation.user_id_ = key.user_id_;
  operation.database_name_ = key.db_;
  operation.op_type_ = OB_DDL_GRANT_REVOKE_DB;
  operation.schema_version_ = version;
  operation.ddl_stmt_str_ = statement;
  fields.reset();
  if (OB_FAIL(ObPrivSqlService::gen_bootstrap_db_priv_fields(key, OB_PRIV_DB_ACC, fields))) {
  } else if (OB_FAIL(catalog.insert(OB_ALL_DATABASE_PRIVILEGE_TID, fields))) {
  } else if (OB_FAIL(fields.add_pk_column("schema_version", version))) {
  } else if (OB_FAIL(fields.add_column("is_deleted", 0))) {
  } else if (OB_FAIL(catalog.insert(OB_ALL_DATABASE_PRIVILEGE_HISTORY_TID, fields))) {
  } else if (OB_FAIL(catalog.append_operation(operation))) {
  }
  return ret;
}

int init_runtime_databases(const ObServerRuntimeSchema &runtime, ObMultiVersionSchemaService &versions,
    const RuntimeBootstrapCatalog &catalog)
{
  int ret = OB_SUCCESS;
  struct InitialDatabase { uint64_t id; const char *name; const char *comment; };
  const InitialDatabase databases[] = {
    {OB_SYS_DATABASE_ID, OB_SYS_DATABASE_NAME, "system database"},
    {OB_RECYCLEBIN_SCHEMA_ID, OB_RECYCLEBIN_SCHEMA_NAME, "recyclebin schema"},
    {OB_PUBLIC_SCHEMA_ID, OB_PUBLIC_SCHEMA_NAME, "public schema"},
    {OB_MYSQL_SCHEMA_ID, OB_MYSQL_SCHEMA_NAME, "MySql schema"},
    {OB_INFORMATION_SCHEMA_ID, OB_INFORMATION_SCHEMA_NAME, "information_schema"},
    {OB_INITIAL_TEST_DATABASE_ID, OB_TEST_SCHEMA_NAME, "test schema"},
  };
  for (int64_t i = 0; OB_SUCC(ret) && i < ARRAYSIZEOF(databases); ++i) {
    const auto &entry = databases[i];
    ObArenaAllocator arena("BootstrapDb");
    BootstrapCatalogFields fields(arena);
    ObDatabaseSchema database;
    database.set_database_id(entry.id);
    database.set_read_only(entry.id == OB_RECYCLEBIN_SCHEMA_ID || entry.id == OB_PUBLIC_SCHEMA_ID);
    ObOriginalDBKey key;
    key.user_id_ = OB_SYS_USER_ID;
    key.db_ = ObString(entry.name);
    ObNeedPriv privilege;
    privilege.db_ = key.db_;
    privilege.priv_set_ = OB_PRIV_DB_ACC;
    privilege.priv_level_ = OB_PRIV_DB_LEVEL;
    ObSqlString statement;
    int64_t version = OB_INVALID_VERSION;
    if (OB_FAIL(versions.gen_new_schema_version(version))) {
    } else if (FALSE_IT(database.set_schema_version(version))) {
    } else if (OB_FAIL(database.set_database_name(entry.name))) {
    } else if (OB_FAIL(database.set_comment(entry.comment))) {
    } else if (OB_FAIL(ObSchema::set_charset_and_collation_options(
                   runtime.get_charset_type(), runtime.get_collation_type(), database))) {
    } else if (OB_FAIL(insert_runtime_database(catalog, database, fields))) {
    } else if (OB_FAIL(ObDDLSqlGenerator::gen_db_priv_sql(
                   ObAccountArg(OB_SYS_USER_NAME, OB_SYS_HOST_NAME), privilege, true, statement))) {
    } else if (OB_FAIL(versions.gen_new_schema_version(version))) {
    } else if (OB_FAIL(insert_runtime_db_grant(catalog, key, version, statement.string(), fields))) {
    }
    if (OB_FAIL(ret)) {
      LOG_WARN("initial database catalog write failed", KR(ret), "database_id", entry.id);
    }
  }
  return ret;
}

int insert_initial_stat_preferences(const RuntimeBootstrapCatalog &catalog,
    const ObIArray<InitialStatPreference> &preferences)
{
  int ret = OB_SUCCESS;
  ObArenaAllocator arena("BootstrapPrefs");
  BootstrapCatalogFields fields(arena);
  ObArrayWrap<BootstrapCatalogRow> rows;
  ObSEArray<int64_t, 32> indexes;
  const int64_t now = ObTimeUtility::current_time() / 1000000 * 1000000;
  if (OB_FAIL(rows.allocate_array(arena, preferences.count()))) {
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < preferences.count(); ++i) {
    const auto &preference = preferences.at(i);
    fields.reset();
    if (OB_FAIL(fields.add_column("sname", preference.name))) {
    } else if (OB_FAIL(preference.retention >= 0 ? fields.add_number_column("sval1", preference.retention)
                   : fields.add_column("sval1", static_cast<const char *>(nullptr)))) {
    } else if (OB_FAIL(fields.add_raw_time_column("sval2", now))) {
    } else if (OB_FAIL(fields.add_column("spare4", preference.value))) {
    } else if (OB_FAIL(fields.copy_row(rows.at(i)))) {
    } else if (OB_FAIL(indexes.push_back(i))) {
    }
  }
  if (FAILEDx(catalog.insert(OB_ALL_OPTSTAT_GLOBAL_PREFS_TID, rows, indexes))) {
  }
  return ret;
}

int init_runtime_optimizer_stats(const RuntimeBootstrapCatalog &catalog)
{
  int ret = OB_SUCCESS;
  ObSEArray<InitialStatPreference, 32> preferences;
  if (OB_FAIL(ObDbmsStatsPreferences::get_initial_global_preferences(preferences))) {
  } else if (OB_FAIL(insert_initial_stat_preferences(catalog, preferences))) {
  }
  return ret;
}

int insert_initial_user(const RuntimeBootstrapCatalog &catalog, ObMultiVersionSchemaService &versions)
{
  int ret = OB_SUCCESS;
  ObUserInfo user;
  user.set_user_id(OB_SYS_USER_ID);
  user.set_priv_set(OB_PRIV_ALL | OB_PRIV_GRANT);
  user.set_schema_version(OB_CORE_SCHEMA_VERSION);
  user.set_type(OB_USER);
  user.set_is_locked(false);
  ObSchemaOperation operation;
  operation.user_id_ = OB_SYS_USER_ID;
  operation.op_type_ = OB_DDL_CREATE_USER;
  ObSqlString statement;
  ObArenaAllocator arena("BootstrapUser");
  BootstrapCatalogFields fields(arena);
  if (OB_FAIL(user.set_user_name(OB_SYS_USER_NAME))) {
  } else if (OB_FAIL(user.set_host(OB_SYS_HOST_NAME))) {
  } else if (OB_FAIL(user.set_passwd(ObString("")))) {
  } else if (OB_FAIL(user.set_info("system administrator"))) {
  } else if (OB_FAIL(ObDDLSqlGenerator::gen_create_user_sql(
                 ObAccountArg(user.get_user_name_str(), user.get_host_name_str(), user.is_role()),
                 user.get_passwd_str(), statement))) {
  } else if (OB_FAIL(statement.append(" IDENTIFIED BY PASSWORD ''"))) {
  } else if (OB_FAIL(versions.gen_new_schema_version(operation.schema_version_))) {
  } else if (OB_FAIL(ObUserSqlService::gen_bootstrap_fields(user, fields))) {
  } else if (OB_FAIL(catalog.insert(OB_ALL_USER_TID, fields))) {
  } else if (OB_FAIL(fields.add_pk_column("schema_version", operation.schema_version_))) {
  } else if (OB_FAIL(fields.add_column("is_deleted", 0))) {
  } else if (OB_FAIL(catalog.insert(OB_ALL_USER_HISTORY_TID, fields))) {
  } else {
    operation.ddl_stmt_str_ = statement.string();
    ret = catalog.append_operation(operation);
  }
  return ret;
}

int insert_initial_freeze(const RuntimeBootstrapCatalog &catalog)
{
  int ret = OB_SUCCESS;
  ObFreezeInfo status;
  status.set_initial_value(DATA_CURRENT_VERSION);
  ObArenaAllocator arena("BootFreeze");
  BootstrapCatalogFields fields(arena);
  if (!status.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(fields.add_column("frozen_scn",
                 ObRealUInt64(status.frozen_scn_.get_val_for_inner_table_field())))) {
  } else if (OB_FAIL(fields.add_column("data_version", status.data_version_))) {
  } else if (OB_FAIL(fields.add_column("schema_version", status.schema_version_))) {
  } else if (OB_FAIL(catalog.insert(OB_ALL_FREEZE_INFO_TID, fields))) {
  }
  return ret;
}

int insert_initial_srs(const RuntimeBootstrapCatalog &catalog)
{
  int ret = OB_SUCCESS;
  ObArenaAllocator arena("BootstrapSRS");
  BootstrapCatalogFields fields(arena);
  if (OB_FAIL(fields.add_column("SRS_VERSION", 1))
      || OB_FAIL(fields.add_column("SRS_ID", 0))
      || OB_FAIL(fields.add_column("SRS_NAME", ""))
      || OB_FAIL(fields.add_column("ORGANIZATION", ObString()))
      || OB_FAIL(fields.add_column("ORGANIZATION_COORDSYS_ID", ObString()))
      || OB_FAIL(fields.add_column("DEFINITION", ""))
      || OB_FAIL(fields.add_number_column("minX", INT32_MIN))
      || OB_FAIL(fields.add_number_column("maxX", INT32_MAX))
      || OB_FAIL(fields.add_number_column("minY", INT32_MIN))
      || OB_FAIL(fields.add_number_column("maxY", INT32_MAX))
      || OB_FAIL(fields.add_column("proj4text", ""))
      || OB_FAIL(fields.add_column("DESCRIPTION", ObString()))) {
  } else if (OB_FAIL(catalog.insert(OB_ALL_SPATIAL_REFERENCE_SYSTEMS_TID, fields))) {
  }
  return ret;
}

int insert_initial_sys_stats(const RuntimeBootstrapCatalog &catalog)
{
  int ret = OB_SUCCESS;
  ObSysStat sys_stat;
  ObArenaAllocator arena("BootSysStat");
  BootstrapCatalogFields fields(arena);
  ObArrayWrap<BootstrapCatalogRow> rows;
  ObSEArray<int64_t, 8> indexes;
  const int64_t now = ObTimeUtility::current_time();
  if (OB_FAIL(sys_stat.set_initial_values())) {
  } else if (sys_stat.item_list_.is_empty()) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(rows.allocate_array(arena, sys_stat.item_list_.get_size()))) {
  } else {
    DLIST_FOREACH_X(item, sys_stat.item_list_, OB_SUCC(ret)) {
      int64_t value = 0;
      ObSqlString text;
      const int64_t index = indexes.count();
      fields.reset();
      if (OB_FAIL(item->value_.get_int(value))) {
      } else if (OB_FAIL(text.assign_fmt("%" PRId64,
                     static_cast<int64_t>(ObSchemaUtils::get_extract_schema_id(value))))) {
      } else if (OB_FAIL(fields.add_column("name", item->name_))
                 || OB_FAIL(fields.add_column("data_type", item->value_.get_type()))
                 || OB_FAIL(fields.add_column("value", text.string()))
                 || OB_FAIL(fields.add_column("info", item->info_))
                 || OB_FAIL(fields.add_gmt_create(now))
                 || OB_FAIL(fields.add_gmt_modified(now / 1000000 * 1000000))) {
      } else if (OB_FAIL(fields.copy_row(rows.at(index)))) {
      } else if (OB_FAIL(indexes.push_back(index))) {
      }
    }
    if (OB_SUCC(ret)) {
      ret = catalog.insert(OB_ALL_SYS_STAT_TID, rows, indexes);
    }
  }
  return ret;
}

int finish_runtime_catalog(const RuntimeBootstrapCatalog &catalog, ObMultiVersionSchemaService &versions,
    transaction::ObTxDesc &tx, int64_t deadline)
{
  int ret = OB_SUCCESS;
  auto *transactions = share::server_service<transaction::ObTransService>();
  ObSchemaOperation end;
  end.op_type_ = OB_DDL_END_SIGN;
  const char signal = '\0';
  if (OB_ISNULL(transactions)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(versions.gen_new_schema_version(end.schema_version_))) {
  } else if (OB_FAIL(catalog.append_operation(end))) {
  } else if (OB_FAIL(transactions->register_mds_into_tx(tx,
                 transaction::ObTxDataSourceType::DDL_TRANS, &signal, sizeof(signal)))) {
  } else if (OB_FAIL(publish_runtime_schema_version(tx, deadline, end.schema_version_))) {
  }
  return ret;
}

}

int stage_native_create_table(table_access::EngineStatement &statement,
    const sql::binding::NativeCreateTable &request, uint64_t object_id, uint64_t tablet_id,
    int64_t &version, ObLocalManagementService &management)
{
  using sql::binding::NativeColumnType;
  auto &versions = management.get_schema_service();
  int ret = OB_SUCCESS;
  const bool index = request.index_base_id != 0;
  ObArenaAllocator arena("NativeCreate");
  ObTableSchema schema(&arena);
  ObSchemaGetterGuard guard;
  const auto as_string = [](const rust::Vec<uint8_t> &bytes) {
    return ObString(bytes.size(), reinterpret_cast<const char *>(bytes.data()));
  };
  // Rust checked this database inside the same catalog version revalidated
  // under the outer serialization lock before reaching the physical writer.
  if (OB_FAIL(versions.get_runtime_schema_guard(guard))) {
  } else if (OB_FAIL(versions.gen_new_schema_version(version))) {
  } else {
    schema.set_table_id(object_id);
    schema.set_tablet_id(ObTabletID(tablet_id));
    schema.set_schema_version(version);
    schema.set_database_id(request.database_id);
    schema.set_define_user_id(request.user_id);
    schema.set_name_case_mode(static_cast<ObNameCaseMode>(request.case_mode));
    schema.set_table_type(index ? USER_INDEX : USER_TABLE);
    schema.set_table_organization_mode(TOM_INDEX_ORGANIZED);
    schema.set_rowkey_column_num(index ? 2 : 1);
    if (index) {
      schema.set_data_table_id(request.index_base_id);
      schema.set_index_type(INDEX_TYPE_NORMAL_LOCAL);
      schema.set_index_status(INDEX_STATUS_AVAILABLE);
      schema.set_index_column_num(1);
    }
    schema.set_charset_type(CHARSET_UTF8MB4);
    schema.set_collation_type(CS_TYPE_UTF8MB4_GENERAL_CI);
    schema.set_store_format(ObStoreFormat::STORE_FORMAT_MYSQL_DEFAULT);
    schema.set_row_store_type(ObStoreFormat::get_row_store_type(ObStoreFormat::STORE_FORMAT_MYSQL_DEFAULT));
    schema.set_block_size(OB_DEFAULT_SSTABLE_BLOCK_SIZE);
    schema.set_tablet_size(OB_DEFAULT_TABLET_SIZE);
    schema.set_pctfree(OB_DEFAULT_PCTFREE);
    schema.set_progressive_merge_round(1);
    ObString name = as_string(request.table);
    if (index && OB_FAIL(ObTableSchema::build_index_table_name(arena, request.index_base_id, name, name))) {
    } else if (OB_FAIL(schema.set_table_name(name))) {
    } else if (OB_FAIL(schema.set_compress_func_name(ObString(OB_DEFAULT_COMPRESS_FUNC_NAME)))) {
    }
  }
  for (size_t i = 0; OB_SUCC(ret) && i < request.columns.size(); ++i) {
    const auto &definition = request.columns[i];
    ObColumnSchemaV2 column;
    ObObjMeta type;
    column.set_table_id(object_id);
    column.set_schema_version(version);
    column.set_column_id(index ? definition.id : OB_APP_MIN_COLUMN_ID + i);
    column.set_rowkey_position(index ? i + 1 : (definition.key ? 1 : 0));
    column.set_index_position(index && i == 0 ? 1 : 0);
    column.set_order_in_rowkey(ASC);
    column.set_nullable(definition.nullable);
    column.set_data_length(static_cast<int32_t>(definition.size));
    if (OB_FAIL(sql::binding::native_storage_meta(definition.kind, type))) {
    } else if (OB_FAIL(column.set_column_name(as_string(definition.name)))) {
    } else {
      column.set_meta_type(type);
      column.set_charset_type(definition.kind == NativeColumnType::Utf8mb4GeneralCi
          ? CHARSET_UTF8MB4 : CHARSET_BINARY);
      ret = schema.add_column(column);
    }
  }
  if (OB_SUCC(ret) && OB_FAIL(schema.check_valid(true))) {
  }
  ObSEArray<ObTableSchema, 16> catalog_schemas;
  const uint64_t ids[] = {
    OB_ALL_TABLE_TID,
    OB_ALL_TABLE_IDX_DATA_TABLE_ID_TID, OB_ALL_TABLE_IDX_DB_TB_NAME_TID, OB_ALL_TABLE_IDX_TB_NAME_TID,
    OB_ALL_TABLE_HISTORY_TID, OB_ALL_TABLE_HISTORY_IDX_DATA_TABLE_ID_TID,
    OB_ALL_COLUMN_TID, OB_ALL_COLUMN_IDX_TB_COLUMN_NAME_TID, OB_ALL_COLUMN_IDX_COLUMN_NAME_TID,
    OB_ALL_COLUMN_HISTORY_TID,
    OB_ALL_ORI_SCHEMA_VERSION_TID, OB_ALL_DDL_OPERATION_TID, OB_ALL_DDL_OPERATION_IDX_DDL_TYPE_TID,
  };
  for (uint64_t id : ids) {
    if (OB_FAIL(ret)) {
      break;
    }
    const ObTableSchema *definition = nullptr;
    if (OB_FAIL(guard.get_table_schema(id, definition))) {
    } else if (definition == nullptr) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      ret = catalog_schemas.push_back(*definition);
    }
  }
  if (OB_FAIL(ret)) {
    return ret;
  }
  statement.mark_storage_written();
  auto &tx = statement.descriptor();
  const int64_t deadline = statement.deadline_micros();
  const RuntimeBootstrapCatalog catalog(catalog_schemas, tx, deadline);
  BootstrapCatalogFields fields(arena);
  if (OB_FAIL(ObTableSqlService::gen_bootstrap_table_fields(schema, fields))) {
  } else if (OB_FAIL(catalog.insert(OB_ALL_TABLE_TID, fields))) {
  } else if (OB_FAIL(fields.add_column("is_deleted", 0))) {
  } else if (OB_FAIL(catalog.insert(OB_ALL_TABLE_HISTORY_TID, fields))) {
  }
  for (auto column = schema.column_begin(); OB_SUCC(ret) && column != schema.column_end(); ++column) {
    fields.reset();
    if (OB_FAIL(ObTableSqlService::gen_bootstrap_column_fields(**column, fields))) {
    } else if (OB_FAIL(catalog.insert(OB_ALL_COLUMN_TID, fields))) {
    } else if (OB_FAIL(fields.add_column("is_deleted", 0))) {
    } else if (OB_FAIL(catalog.insert(OB_ALL_COLUMN_HISTORY_TID, fields))) {
    }
  }
  ObSchemaOperation operation;
  operation.user_id_ = request.user_id;
  operation.database_id_ = request.database_id;
  operation.table_id_ = object_id;
  operation.table_name_ = schema.get_table_name_str();
  operation.ddl_stmt_str_ = as_string(request.sql);
  operation.op_type_ = index ? OB_DDL_CREATE_INDEX : OB_DDL_CREATE_TABLE;
  operation.schema_version_ = version;
  fields.reset();
  SCN frozen;
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(catalog.append_operation(operation))) {
  } else if (OB_FAIL(fields.add_pk_column("table_id", object_id))) {
  } else if (OB_FAIL(fields.add_column("ori_schema_version", version))) {
  } else if (OB_FAIL(fields.add_gmt_create()) || OB_FAIL(fields.add_gmt_modified())) {
  } else if (OB_FAIL(catalog.insert(OB_ALL_ORI_SCHEMA_VERSION_TID, fields))) {
  } else if (OB_FAIL(ObMajorFreezeHelper::get_frozen_scn(frozen))) {
  } else {
    ObTableCreator creator(frozen);
    if (OB_FAIL(creator.init(true))) {
    } else if (index) {
      ObTableSchema base(&arena);
      base.set_table_id(request.index_base_id);
      base.set_table_type(USER_TABLE);
      base.set_tablet_id(ObTabletID(request.index_base_tablet));
      ObSEArray<const ObTableSchema *, 1> schemas;
      ObSEArray<bool, 1> empty_majors;
      if (OB_FAIL(schemas.push_back(&schema))) {
      } else if (OB_FAIL(empty_majors.push_back(true))) {
      } else if (OB_FAIL(creator.add_create_tablets_of_local_aux_tables_arg(schemas, &base, DATA_CURRENT_VERSION, empty_majors))) {
      }
    } else {
      ret = creator.add_create_tablets_of_table_arg(schema, DATA_CURRENT_VERSION, true);
    }
    if (OB_SUCC(ret)) {
      if (OB_FAIL(creator.execute_native(statement, version))) {
      } else if (OB_FAIL(finish_runtime_catalog(catalog, versions, tx, deadline))) {
      }
    }
  }
  return ret;
}

int ObRuntimeDDLService::create_system_runtime(share::schema::ObServerRuntimeSchema &runtime_schema,
    const ObIArray<ObTableSchema> &table_schemas)
{
  int ret = OB_SUCCESS;
  ObSchemaStatusProxy *schema_status_proxy = GCTX.schema_status_proxy_;
  ObRefreshSchemaStatus runtime_status(OB_INVALID_TIMESTAMP, OB_INVALID_VERSION);
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_ISNULL(schema_status_proxy)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(schema_status_proxy->set_runtime_schema_status(runtime_status))) {
  } else {
    ret = with_catalog_write_transaction([&](transaction::ObTxDesc &tx, int64_t deadline) {
      int ret = OB_SUCCESS;
      RuntimeBootstrapCatalog catalog(table_schemas, tx, deadline);
      ObSysVariableSchema sys_variable;
      int64_t schema_version = OB_INVALID_VERSION;
      if (OB_FAIL(schema_service_->gen_new_schema_version(schema_version))) {
      } else {
        runtime_schema.set_schema_version(schema_version);
        runtime_schema.set_status(SERVER_RUNTIME_STATUS_NORMAL);
        if (OB_FAIL(init_system_variables(runtime_schema, sys_variable))) {
        } else if (OB_FAIL(insert_bootstrap_system_variables(sys_variable, schema_version, catalog))) {
        } else if (OB_FAIL(init_runtime_databases(runtime_schema, *schema_service_, catalog))) {
        } else if (OB_FAIL(init_runtime_optimizer_stats(catalog))) {
        } else if (OB_FAIL(insert_initial_user(catalog, *schema_service_))) {
        } else if (OB_FAIL(insert_initial_freeze(catalog))) {
        } else if (OB_FAIL(insert_initial_srs(catalog))) {
        } else if (OB_FAIL(insert_initial_sys_stats(catalog))) {
        } else if (OB_FAIL(insert_global_merge_info_())) {
        } else if (OB_FAIL(finish_runtime_catalog(catalog, *schema_service_, tx, deadline))) {
        }
      }
      LOG_INFO("finish runtime bootstrap transaction", "is_commit", OB_SUCC(ret), K(ret));
      return ret;
    });
  }
  return ret;
}

int ObRuntimeDDLService::insert_global_merge_info_()
{
  int ret = OB_SUCCESS;
  HEAP_VAR(ObGlobalMergeInfo, global_info) {
    if (OB_FAIL(ObGlobalMergeTableOperator::insert_global_merge_info(global_info))) {
    }
  }

  return ret;
}

int ObRuntimeDDLService::init(
    share::schema::ObMultiVersionSchemaService &schema_service)
{
  int ret = OB_SUCCESS;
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
  if (OB_ISNULL(schema_service_)) {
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

namespace oceanbase::sql::binding
{
int32_t stage_native_table(table_access::EngineStatement &statement, const NativeCreateTable &request,
    uint64_t id, uint64_t tablet, int64_t &version) noexcept
{
  auto *management = share::server_service<rootserver::ObLocalManagementService>();
  return management == nullptr ? common::OB_NOT_INIT
      : rootserver::stage_native_create_table(statement, request, id, tablet, version, *management);
}
} // namespace oceanbase::sql::binding
