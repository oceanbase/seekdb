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
#include "storage/ls/ob_id_service.h"
#include "data_plane/transaction/ob_tx_control.h"
#include "storage/multi_data_source/ob_transaction_data_source.h"
#include "share/inner_table/ob_load_inner_table_schema.h"
#include "share/ob_share_util.h"
#include "share/schema/ob_table_sql_service.h"
#include "share/schema/ob_multi_version_schema_service.h"
#include "share/schema/ob_schema_utils.h"
#include "share/ob_freeze_info_proxy.h"
#include "storage/ls/ob_ts_mgr.h"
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
  RuntimeBootstrapCatalog(const ObIArray<ObTableSchema> &schemas, table_access::EngineStatement &statement)
      : schemas_(schemas), statement_(statement)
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
    return table_access::append_runtime_operation(statement_, journal_.data, journal_.index, entry);
  }

  int insert(uint64_t table_id, const ObArrayWrap<BootstrapCatalogRow> &rows,
      const ObIArray<int64_t> &indexes) const
  {
    for (int64_t i = 0; i < schemas_.count(); ++i) {
      const auto &schema = schemas_.at(i);
      if (schema.get_table_id() == table_id) {
        return insert_bootstrap_catalog_rows(statement_, schemas_, schema, rows, indexes, indexes.count());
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
  table_access::EngineStatement &statement_;
};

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

int finish_runtime_catalog(const RuntimeBootstrapCatalog &catalog, ObMultiVersionSchemaService &versions,
    table_access::EngineStatement &statement)
{
  int ret = OB_SUCCESS;
  ObSchemaOperation end;
  end.op_type_ = OB_DDL_END_SIGN;
  if (OB_FAIL(versions.gen_new_schema_version(end.schema_version_))) {
  } else if (OB_FAIL(catalog.append_operation(end))) {
  } else if (OB_FAIL(statement.register_catalog_change(end.schema_version_))) {
  } else if (OB_FAIL(table_access::advance_integer_cell(
                 statement, "__all_global_stat", 1, "normal_schema_version", end.schema_version_))) {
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
  const RuntimeBootstrapCatalog catalog(catalog_schemas, statement);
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
  } else if (OB_FAIL(finish_runtime_catalog(catalog, versions, statement))) {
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
  int64_t schema_version = OB_INVALID_VERSION;
  const int ret = with_catalog_write_transaction([&](data_plane::ILocalTransaction &tx, int64_t deadline) {
    return with_catalog_statement(tx, deadline, [&](table_access::EngineStatement &statement) {
      const table_access::RuntimeCatalogStorage storage(
          [&](int64_t &revision) { return schema_service.gen_new_schema_version(revision); },
          [&](table_access::EngineStatement &active_statement) {
            return insert_initial_freeze(RuntimeBootstrapCatalog(table_schemas, active_statement));
          },
          insert_initial_merge);
      return table_access::seed_runtime_catalog_in(
          statement, storage, runtime_schema.get_collation_type(), variables, schema_version);
    });
  });
  if (ret == OB_SUCCESS) {
    runtime_schema.set_schema_version(schema_version);
    runtime_schema.set_status(SERVER_RUNTIME_STATUS_NORMAL);
  }
  LOG_INFO("finish runtime bootstrap transaction", "is_commit", OB_SUCCESS == ret, K(ret));
  return ret;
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
  auto *writable = statement.descriptor().writable();
  if (writable == nullptr) {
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
      ret = writable->stage_ddl_effect(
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
