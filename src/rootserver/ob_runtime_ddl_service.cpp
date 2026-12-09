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

#include "data_plane/ddl/ob_ddl_coordinator.h"
#include "rootserver/ob_ddl_sql_generator.h"
#include "rootserver/ob_ddl_service.h"
#include "rootserver/ob_table_creator.h"
#include "rootserver/freeze/ob_major_freeze_helper.h"
#include "rust/native_sql.h"
#include "share/ob_schema_status_proxy.h"
#include "share/ob_rpc_struct.h"
#include "share/ob_core_table_cells.h"
#include "storage/tx/ob_trans_service.h"
#include "storage/tx/ob_id_service.h"
#include "sql/optimizer/stat/ob_dbms_stats_preferences.h"
#include "share/inner_table/ob_load_inner_table_schema.h"
#include "share/ob_share_util.h"
#include "share/schema/ob_database_sql_service.h"
#include "share/schema/ob_table_sql_service.h"
#include "share/schema/ob_multi_version_schema_service.h"
#include "share/schema/ob_schema_utils.h"
#include "share/schema/ob_priv_sql_service.h"
#include "share/schema/ob_user_sql_service.h"
#include "share/ob_freeze_info_proxy.h"
#include "storage/tx/ob_ts_mgr.h"
#include "share/ob_sql_client_decorator.h"
#include "share/ob_merge_info.h"
#include "share/ob_global_merge_table_operator.h"
#include "rootserver/ob_load_inner_table_schema_executor.h"
#include "logservice/ob_log_service.h"
#include "storage/tx_storage/ob_ls_service.h"
#include "share/rc/ob_server_runtime.h"
#include "share/scn.h"
#include "share/ob_server_struct.h"
#include "share/ob_version_parser.h"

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

  int seed_initial_databases(ObMultiVersionSchemaService &versions, int64_t collation) const
  {
    int ret = OB_SUCCESS;
    ObSEArray<int64_t, 16> revisions;
    const size_t count = table_access::initial_database_revision_count();
    for (size_t i = 0; OB_SUCC(ret) && i < count; ++i) {
      int64_t revision = OB_INVALID_VERSION;
      if (OB_FAIL(versions.gen_new_schema_version(revision))) {
      } else if (OB_FAIL(revisions.push_back(revision))) {
      }
    }
    if (OB_SUCC(ret)) {
      ret = with_catalog_statement(tx_, deadline_, [&](table_access::EngineStatement &statement) {
        return table_access::seed_initial_databases(statement, collation,
            {revisions.get_data(), static_cast<size_t>(revisions.count())});
      });
    }
    return ret;
  }

  int seed_initial_administrator(ObMultiVersionSchemaService &versions) const
  {
    int64_t revision = OB_INVALID_VERSION;
    const int ret = versions.gen_new_schema_version(revision);
    return ret == OB_SUCCESS
        ? with_catalog_statement(tx_, deadline_, [&](table_access::EngineStatement &statement) {
            return table_access::seed_initial_administrator(statement, revision);
          })
        : ret;
  }

private:
  DdlJournalVersions journal_;
  const ObIArray<ObTableSchema> &schemas_;
  transaction::ObTxDesc &tx_;
  int64_t deadline_;
};

int insert_bootstrap_system_variables(rust::Slice<const table_access::BootstrapVariableRow> variables,
    int64_t schema_version, const RuntimeBootstrapCatalog &catalog)
{
  int ret = OB_SUCCESS;
  ObArenaAllocator arena("BootstrapSysVar");
  BootstrapCatalogFields fields(arena);
  ObArrayWrap<BootstrapCatalogRow> current_rows;
  ObArrayWrap<BootstrapCatalogRow> history_rows;
  ObSEArray<int64_t, 128> indexes;
  const int64_t count = static_cast<int64_t>(variables.size());
  const auto as_text = [](const auto &bytes) {
    return bytes.empty() ? ObString("") : ObString(bytes.size(),
        reinterpret_cast<const char *>(bytes.data()));
  };
  if (count == 0) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(current_rows.allocate_array(arena, count))) {
  } else if (OB_FAIL(history_rows.allocate_array(arena, count))) {
  } else {
    for (const auto &row : variables) {
      const int64_t index = indexes.count();
      fields.reset();
      if (OB_FAIL(fields.add_pk_column("name", as_text(row.name))) ||
          OB_FAIL(fields.add_column("data_type", row.data_type)) ||
          OB_FAIL(fields.add_column("value", as_text(row.value))) ||
          OB_FAIL(fields.add_column("min_val", as_text(row.min_val))) ||
          OB_FAIL(fields.add_column("max_val", as_text(row.max_val))) ||
          OB_FAIL(fields.add_column("info", as_text(row.info))) ||
          OB_FAIL(fields.add_column("flags", row.flags)) ||
          OB_FAIL(fields.add_gmt_modified()) ||
          OB_FAIL(fields.copy_row(current_rows.at(index))) ||
          OB_FAIL(fields.add_pk_column("schema_version", schema_version)) ||
          OB_FAIL(fields.add_column("is_deleted", 0)) ||
          OB_FAIL(fields.copy_row(history_rows.at(index))) ||
          OB_FAIL(indexes.push_back(index))) {
        break;
      }
    }
    if (OB_FAIL(ret)) {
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

int insert_initial_merge()
{
  int ret = OB_SUCCESS;
  HEAP_VAR(ObGlobalMergeInfo, global_info) {
    ret = ObGlobalMergeTableOperator::insert_global_merge_info(global_info);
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

static int build_native_tablet_schema(const sql::binding::NativeCreateTable &request,
    uint64_t object_id, uint64_t tablet_id, int64_t version, const ObString &name,
    ObTableSchema &schema)
{
  using sql::binding::NativeColumnType;
  const bool index = request.index_base_id != 0;
  int ret = OB_SUCCESS;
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
  if (OB_FAIL(schema.set_table_name(name))) {
  } else if (OB_FAIL(schema.set_compress_func_name(ObString(OB_DEFAULT_COMPRESS_FUNC_NAME)))) {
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
    } else if (OB_FAIL(column.set_column_name(ObString(definition.name.size(),
        reinterpret_cast<const char *>(definition.name.data()))))) {
    } else {
      column.set_meta_type(type);
      if (definition.kind == sql::binding::NativeColumnType::Timestamp
          || definition.kind == sql::binding::NativeColumnType::MysqlDateTime) {
        column.set_data_length(0);
        column.set_data_precision(definition.precision);
        column.set_data_scale(definition.scale);
      }
      column.set_charset_type(ObCharset::charset_type_by_coll(type.get_collation_type()));
      ret = schema.add_column(column);
    }
  }
  if (OB_SUCC(ret) && OB_FAIL(schema.check_valid(true))) {
  }
  return ret;
}

static int create_native_relation_tablet(table_access::EngineStatement &statement,
    const sql::binding::NativeCreateTable &request, const ObTableSchema &schema, int64_t version)
{
  int ret = OB_SUCCESS;
  SCN frozen;
  if (OB_FAIL(ObMajorFreezeHelper::get_frozen_scn(frozen))) {
  } else {
    ObTableCreator creator(frozen);
    if (OB_FAIL(creator.init(true))) {
    } else if (request.index_base_id != 0) {
      ObTableSchema base;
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
      ret = creator.execute_native(statement, version);
    }
  }
  return ret;
}

int stage_native_create_table(table_access::EngineStatement &statement,
    const sql::binding::NativeCreateTable &request, uint64_t object_id, uint64_t tablet_id,
    int64_t &version)
{
  auto &versions = ObMultiVersionSchemaService::get_instance();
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
    ObString name = as_string(request.table);
    if (index && OB_FAIL(ObTableSchema::build_index_table_name(arena, request.index_base_id, name, name))) {
    } else if (OB_FAIL(build_native_tablet_schema(request, object_id, tablet_id, version, name, schema))) {
    }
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
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(catalog.append_operation(operation))) {
  } else if (OB_FAIL(fields.add_pk_column("table_id", object_id))) {
  } else if (OB_FAIL(fields.add_column("ori_schema_version", version))) {
  } else if (OB_FAIL(fields.add_gmt_create()) || OB_FAIL(fields.add_gmt_modified())) {
  } else if (OB_FAIL(catalog.insert(OB_ALL_ORI_SCHEMA_VERSION_TID, fields))) {
  } else if (OB_FAIL(create_native_relation_tablet(statement, request, schema, version))) {
  } else if (OB_FAIL(finish_runtime_catalog(catalog, versions, tx, deadline))) {
  }
  return ret;
}

int ObRuntimeDDLService::create_system_runtime(share::schema::ObServerRuntimeSchema &runtime_schema,
    const ObIArray<ObTableSchema> &table_schemas,
    rust::Slice<const table_access::BootstrapVariableRow> variables)
{
  int ret = OB_SUCCESS;
  ObSchemaStatusProxy *schema_status_proxy = GCTX.schema_status_proxy_;
  ObRefreshSchemaStatus runtime_status(OB_INVALID_TIMESTAMP, OB_INVALID_VERSION);
  if (OB_FAIL(check_inner_stat())) {
  } else if (OB_ISNULL(schema_status_proxy)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(schema_status_proxy->set_runtime_schema_status(runtime_status))) {
  } else {
    ret = write_system_runtime(runtime_schema, table_schemas, variables);
  }
  return ret;
}

int ObRuntimeDDLService::write_system_runtime(share::schema::ObServerRuntimeSchema &runtime_schema,
    const ObIArray<ObTableSchema> &table_schemas,
    rust::Slice<const table_access::BootstrapVariableRow> variables)
{
  const int status = check_inner_stat();
  return status == OB_SUCCESS
      ? write_bootstrap_runtime_catalog(*schema_service_, runtime_schema, table_schemas, variables)
      : status;
}

int write_bootstrap_runtime_catalog(ObMultiVersionSchemaService &schema_service,
    ObServerRuntimeSchema &runtime_schema, const ObIArray<ObTableSchema> &table_schemas,
    rust::Slice<const table_access::BootstrapVariableRow> variables)
{
  return with_catalog_write_transaction([&](transaction::ObTxDesc &tx, int64_t deadline) {
    int ret = OB_SUCCESS;
    RuntimeBootstrapCatalog catalog(table_schemas, tx, deadline);
    const table_access::RuntimeCatalogStorage storage(
        [&](int64_t &revision) { return schema_service.gen_new_schema_version(revision); },
        [&] { return insert_initial_freeze(catalog); },
        insert_initial_merge);
    int64_t schema_version = OB_INVALID_VERSION;
    if (OB_FAIL(with_catalog_statement(tx, deadline, [&](table_access::EngineStatement &statement) {
          return table_access::seed_runtime_catalog_in(
              statement, storage, runtime_schema.get_collation_type(), variables, schema_version);
        }))) {
    } else {
      runtime_schema.set_schema_version(schema_version);
      runtime_schema.set_status(SERVER_RUNTIME_STATUS_NORMAL);
    }
    LOG_INFO("finish runtime bootstrap transaction", "is_commit", OB_SUCC(ret), K(ret));
    return ret;
  });
}

int ObRuntimeDDLService::insert_global_merge_info_()
{
  return insert_initial_merge();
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


}
}

namespace oceanbase::sql::binding
{
int32_t stage_native_table(table_access::EngineStatement &statement, const NativeCreateTable &request,
    uint64_t id, uint64_t tablet, int64_t &version) noexcept
{
  return rootserver::stage_native_create_table(statement, request, id, tablet, version);
}

int32_t allocate_native_object_id(int64_t deadline, uint64_t &id) noexcept
{
  auto *allocator = share::server_service<transaction::CatalogObjectIdLog>();
  return allocator == nullptr ? common::OB_NOT_INIT : allocator->allocate(1, deadline, id);
}

int32_t allocate_native_schema_revision(int64_t &version) noexcept
{
  return share::schema::ObMultiVersionSchemaService::get_instance().gen_new_schema_version(version);
}

int32_t create_native_tablet(table_access::EngineStatement &statement, const NativeCreateTable &request,
    rust::Slice<const uint8_t> catalog_name, uint64_t id, uint64_t tablet, int64_t version) noexcept
{
  common::ObArenaAllocator arena("NativeCreate");
  share::schema::ObTableSchema schema(&arena);
  const common::ObString name(catalog_name.size(), reinterpret_cast<const char *>(catalog_name.data()));
  const int ret = rootserver::build_native_tablet_schema(request, id, tablet, version, name, schema);
  return ret == common::OB_SUCCESS
      ? rootserver::create_native_relation_tablet(statement, request, schema, version)
      : ret;
}
int32_t remove_native_tablets(table_access::EngineStatement &statement,
    rust::Slice<const uint64_t> tablets) noexcept
{
  using namespace common;
  auto *service = share::server_service<transaction::ObTransService>();
  if (service == nullptr) {
    return OB_NOT_INIT;
  }
  ObSEArray<ObTabletID, 8> ids;
  int ret = OB_SUCCESS;
  for (const auto tablet : tablets) {
    if (OB_FAIL(ids.push_back(ObTabletID(tablet)))) {
      return ret;
    }
  }
  obcall::ObBatchRemoveTabletArg arg;
  ObArenaAllocator arena("NativeTbtDrop");
  if (OB_FAIL(arg.init(ids))) {
  } else {
    const int64_t size = arg.get_serialize_size();
    char *buffer = static_cast<char *>(arena.alloc(size));
    int64_t position = 0;
    if (buffer == nullptr) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_FAIL(arg.serialize(buffer, size, position))) {
    } else {
      statement.mark_storage_written();
      ret = service->register_mds_into_tx(statement.descriptor(),
          transaction::ObTxDataSourceType::DELETE_TABLET_NEW_MDS, buffer, position);
    }
  }
  return ret;
}
} // namespace oceanbase::sql::binding

namespace oceanbase::data_plane
{
// These reports target the retired C++ DDL coordinator. Native DDL has no
// coordinator task to receive them and publishes storage changes synchronously.
int report_column_checksum_response(const obcall::ObCalcColumnChecksumResponseArg &)
{
  return common::OB_ERR_UNEXPECTED;
}

int report_ddl_single_replica_response(const obcall::ObDDLLocalBuildResponse &)
{
  return common::OB_ERR_UNEXPECTED;
}
} // namespace oceanbase::data_plane
