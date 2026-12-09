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
#include "storage/tablelock/ob_table_lock_owner_id.h"
#include "ob_constraint_task.h"
#include "share/schema/legacy_ddl.h"
#include "sql/sql_text.h"
#include <array>
#include "data_plane/transaction/ob_tx_control.h"
#include <inttypes.h>
#include <optional>
#include "share/rc/ob_server_runtime.h"
#include "share/ob_local_ddl_serial_call.h"
#include "share/ob_ddl_error_message_table_operator.h"
#include "storage/ddl/ob_ddl_lock.h"
#include "rootserver/ddl_task/ob_sys_ddl_util.h" // for ObSysDDLSchedulerUtil
#include "rootserver/ob_ddl_service_launcher.h" // for ObDDLServiceLauncher
#include "rootserver/ob_local_management_service.h"
#include "common/ob_timeout_ctx.h"

using namespace oceanbase::common;
using namespace oceanbase::share;
using namespace oceanbase::share::schema;
using namespace oceanbase::rootserver;

ObCheckConstraintValidationTask::ObCheckConstraintValidationTask(
    const int64_t data_table_id,
    const int64_t constraint_id,
    const int64_t target_object_id,
    const int64_t schema_version,
    const common::ObCurTraceId::TraceId &trace_id,
    const int64_t task_id,
    const bool check_table_empty,
    const obcall::ObAlterTableArg::AlterConstraintType alter_constraint_type)
    : data_table_id_(data_table_id), constraint_id_(constraint_id),
      target_object_id_(target_object_id), schema_version_(schema_version), trace_id_(trace_id), task_id_(task_id),
      check_table_empty_(check_table_empty), alter_constraint_type_(alter_constraint_type)
{
  set_retry_times(0); // do not retry
}

namespace oceanbase::sql::command
{
struct CheckValidationReader
{
  const ObTableSchema &schema;
  const ObString &database;
  ObSessionParam &session;
  ObTimeoutCtx &timeout;
  ObSqlString &sql;
  ObMySQLProxy::MySQLResult &response;
};

int32_t prepare_check_validation(CheckValidationReader &reader, rust::Slice<const uint8_t> predicate) noexcept
{
  int ret = OB_SUCCESS;
  const auto &table = reader.schema.get_table_name_str();
  const int64_t timeout = ObDDLUtil::calc_inner_sql_execute_timeout();
  ObSqlString hint;
  if (OB_FAIL(reader.timeout.set_trx_timeout_us(timeout))) {
  } else if (OB_FAIL(reader.timeout.set_timeout(timeout))) {
  } else if (OB_FAIL(ObDDLUtil::generate_ddl_schema_hint_str(table, reader.schema.get_schema_version(), hint))) {
  } else if (OB_FAIL(hint.append_fmt(" INDEX(`%.*s`.`%.*s` PRIMARY)",
                 static_cast<int>(reader.database.length()), reader.database.ptr(),
                 static_cast<int>(table.length()), table.ptr()))) {
  } else if (OB_FAIL(reader.sql.assign_fmt("SELECT /*+ %.*s */ 1 FROM `%.*s`.`%.*s` WHERE NOT (%.*s) LIMIT 1",
                 static_cast<int>(hint.length()), hint.ptr(),
                 static_cast<int>(reader.database.length()), reader.database.ptr(),
                 static_cast<int>(table.length()), table.ptr(),
                 static_cast<int>(predicate.size()), reinterpret_cast<const char *>(predicate.data())))) {
  }
  return ret;
}

void before_check_validation_query(CheckValidationReader &) noexcept
{
  DEBUG_SYNC(BEFORE_CHECK_CONSTRAINT_VALID_SEND_SQL);
}

CheckValidationRow query_check_validation(CheckValidationReader &reader) noexcept
{
  int ret = OB_SUCCESS;
  bool found = false;
  common::sqlclient::ObMySQLResult *result = nullptr;
  if (OB_FAIL(GCTX.ddl_sql_proxy_->read(reader.response, reader.sql.ptr(), &reader.session))) {
  } else if (OB_ISNULL(result = reader.response.get_result())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(result->next())) {
    if (OB_ITER_END == ret) {
      ret = OB_SUCCESS;
    }
  } else {
    found = true;
  }
  return {ret, found};
}
} // namespace oceanbase::sql::command

int ObCheckConstraintValidationTask::process()
{
  int ret = OB_SUCCESS;
  ObTraceIdGuard trace_id_guard(trace_id_);
  const ObConstraint *constraint = nullptr;
  ObSchemaGetterGuard schema_guard;
  const ObTableSchema *table_schema = nullptr;
  const ObDatabaseSchema *database_schema = nullptr;
  int tmp_ret = OB_SUCCESS;
  ObTabletID unused_tablet_id;
  ObDDLTaskKey task_key(target_object_id_, schema_version_);
  if (OB_FAIL(ObMultiVersionSchemaService::get_instance().get_runtime_schema_guard(schema_guard))) {
  } else if (OB_FAIL(schema_guard.get_table_schema( data_table_id_, table_schema))) {
  } else if (OB_ISNULL(table_schema)) {
    ret = OB_TABLE_NOT_EXIST;
  } else if (!check_table_empty_ && OB_ISNULL(constraint = table_schema->get_constraint(constraint_id_))) {
    ret = OB_ERR_CONTRAINT_NOT_FOUND;
  } else if (OB_FAIL(schema_guard.get_database_schema( table_schema->get_database_id(), database_schema))) {
  } else if (OB_ISNULL(database_schema)) {
    ret = OB_ERR_SYS;
  } else {
    const ObString predicate = constraint == nullptr ? ObString() : constraint->get_check_expr_str();
    ObSqlString sql;
    ObSessionParam session_param;
    session_param.sql_mode_ = nullptr;
    session_param.tz_info_wrap_ = nullptr;
    session_param.ddl_info_.set_is_ddl(true);
    session_param.ddl_info_.set_source_table_hidden(table_schema->is_user_hidden_table());
    session_param.ddl_info_.set_dest_table_hidden(false);
    ObTimeoutCtx timeout;
    SMART_VAR(ObMySQLProxy::MySQLResult, response) {
      using namespace oceanbase::sql::command;
      CheckValidationReader reader{*table_schema, database_schema->get_database_name_str(), session_param,
          timeout, sql, response};
      const auto validation = validate_check_scan(reader, oceanbase::sql::sql_bytes(predicate), check_table_empty_,
          constraint != nullptr && CONSTRAINT_TYPE_CHECK == constraint->get_constraint_type(),
          obcall::ObAlterTableArg::ALTER_CONSTRAINT_STATE == alter_constraint_type_);
      switch (validation.status) {
        case CheckValidationStatus::Valid:
          break;
        case CheckValidationStatus::EngineError:
          ret = validation.code;
          break;
        case CheckValidationStatus::MissingPredicate:
          ret = OB_ERR_UNEXPECTED;
          break;
        case CheckValidationStatus::TableNotEmpty:
          ret = OB_ERR_TABLE_ADD_NOT_NULL_COLUMN_NOT_EMPTY;
          break;
        case CheckValidationStatus::CheckViolated:
          ret = OB_ERR_CHECK_CONSTRAINT_VIOLATED;
          break;
        case CheckValidationStatus::InvalidNull:
          ret = OB_ER_INVALID_USE_OF_NULL;
          break;
      }
    }
  }
  ObDDLTaskInfo info;
  if (OB_TMP_FAIL(ObSysDDLSchedulerUtil::on_sstable_complement_job_reply(
                      unused_tablet_id, task_key, 1L/*unused snapshot version*/,
                      1L/*unused execution id*/, ret, info))) {
  }
  char table_id_buffer[256];
  snprintf(table_id_buffer, sizeof(table_id_buffer), "data_table_id:%" PRIu64 ", target_object_id:%" PRIu64,
            data_table_id_, target_object_id_);
  MANAGEMENT_EVENT_ADD("ddl scheduler", "check constraint validation task process finish",
    "ret", ret,
    K_(trace_id),
    K_(task_id),
    K_(constraint_id),
    K_(schema_version),
    "info", table_id_buffer);
  LOG_INFO("process check constraint validation task", "ddl_event_info", ObDDLEventInfo(GCTX.self_addr()), K(task_id_), K(constraint_id_));
  return ret;
}

ObAsyncTask *ObCheckConstraintValidationTask::deep_copy(char *buf, const int64_t buf_size) const
{
  int ret = OB_SUCCESS;
  ObCheckConstraintValidationTask *new_task = nullptr;
  if (OB_ISNULL(buf) || buf_size < get_deep_copy_size()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    new_task = new (buf) ObCheckConstraintValidationTask(data_table_id_, constraint_id_, target_object_id_,
      schema_version_, trace_id_, task_id_, check_table_empty_, alter_constraint_type_);
  }
  return new_task;
}

ObForeignKeyConstraintValidationTask::ObForeignKeyConstraintValidationTask(
    const int64_t data_table_id,
    const int64_t foregin_key_id,
    const int64_t schema_version,
    const common::ObCurTraceId::TraceId &trace_id,
    const int64_t task_id)
    : data_table_id_(data_table_id), foregin_key_id_(foregin_key_id), schema_version_(schema_version), trace_id_(trace_id), task_id_(task_id)
{
  set_retry_times(0); // do not retry
}

int ObForeignKeyConstraintValidationTask::process()
{
  int ret = OB_SUCCESS;
  {
    ObTabletID unused_tablet_id;
    ObDDLTaskKey task_key(foregin_key_id_, schema_version_);
    ObDDLTaskInfo info;
    int tmp_ret = OB_SUCCESS;
    if (OB_FAIL(check_fk_by_send_sql())) {
    }
    if (OB_TMP_FAIL(ObSysDDLSchedulerUtil::on_sstable_complement_job_reply(
                        unused_tablet_id, task_key, 1L/*unused snapshot version*/,
                        1L/*unused execution id*/, ret, info))) {
    }
    LOG_INFO("execute check foreign key task finish", K(ret), "ddl_event_info", ObDDLEventInfo(GCTX.self_addr()), K(task_key), K(data_table_id_), K(foregin_key_id_));
  }
  MANAGEMENT_EVENT_ADD("ddl scheduler", "foreign key constraint validation task process finish",
    "ret", ret,
    K_(trace_id),
    K_(task_id),
    K_(foregin_key_id),
    K_(schema_version),
    "info", data_table_id_);
  return ret;
}

namespace oceanbase::sql::command
{
struct ForeignKeyValidationCatalog
{
  ObSchemaGetterGuard &guard;
  // The guard keeps these catalog objects alive through the validation scan.
  std::array<const ObTableSchema *, 3> tables{};
  std::array<const ObDatabaseSchema *, 3> databases{};
  const ObForeignKeyInfo *foreign_key{};
};

ForeignKeyValidationObject read_foreign_key_validation_table(
    ForeignKeyValidationCatalog &catalog, ForeignKeyValidationSide side, uint64_t id) noexcept
{
  auto &table = catalog.tables[static_cast<size_t>(side)];
  const int ret = catalog.guard.get_table_schema(id, table);
  const bool found = ret == OB_SUCCESS && table != nullptr;
  return {ret, found, found && table->is_in_recyclebin(), found ? table->get_database_id() : 0};
}

ForeignKeyValidationObject read_foreign_key_validation_database(
    ForeignKeyValidationCatalog &catalog, ForeignKeyValidationSide side, uint64_t id) noexcept
{
  auto &database = catalog.databases[static_cast<size_t>(side)];
  const int ret = catalog.guard.get_database_schema(id, database);
  const bool found = ret == OB_SUCCESS && database != nullptr;
  return {ret, found, found && database->is_in_recyclebin(), 0};
}

ForeignKeyValidationKey read_foreign_key_validation_key(ForeignKeyValidationCatalog &catalog, int64_t id) noexcept
{
  const auto *source = catalog.tables[static_cast<size_t>(ForeignKeyValidationSide::Source)];
  const auto &keys = source->get_foreign_key_infos();
  for (int64_t index = 0; index < keys.count(); ++index) {
    const auto &key = keys.at(index);
    if (id == key.foreign_key_id_) {
      catalog.foreign_key = &key;
      return {true, key.parent_table_id_, key.child_table_id_};
    }
  }
  return {false, 0, 0};
}
} // namespace oceanbase::sql::command

int ObForeignKeyConstraintValidationTask::check_fk_by_send_sql() const
{
  using namespace oceanbase::sql::command;
  ObTraceIdGuard trace_id_guard(trace_id_);
  ObSchemaGetterGuard guard;
  const int ret = ObMultiVersionSchemaService::get_instance().get_runtime_schema_guard(guard);
  if (ret != OB_SUCCESS) {
    return ret;
  }

  // The task source can be either endpoint of the foreign key.
  ForeignKeyValidationCatalog catalog{guard};
  const auto binding = bind_foreign_key_validation_catalog(catalog, data_table_id_, foregin_key_id_);
  switch (binding.status) {
    case ForeignKeyValidationCatalogStatus::Ready: {
      const auto child = static_cast<size_t>(ForeignKeyValidationSide::Child);
      const auto parent = static_cast<size_t>(ForeignKeyValidationSide::Parent);
      return check_fk_constraint_data_valid(*catalog.tables[child], *catalog.databases[child],
          *catalog.tables[parent], *catalog.databases[parent], *catalog.foreign_key);
    }
    case ForeignKeyValidationCatalogStatus::CatalogError:
      return binding.code;
    case ForeignKeyValidationCatalogStatus::TableUnavailable:
      return OB_TABLE_NOT_EXIST;
    case ForeignKeyValidationCatalogStatus::ForeignKeyMissing:
      return OB_ENTRY_NOT_EXIST;
    case ForeignKeyValidationCatalogStatus::DatabaseMissing:
      return OB_ERR_SYS;
  }
  return OB_ERR_UNEXPECTED;
}

namespace
{
int read_foreign_key_validation_columns(
    const ObTableSchema &schema, const ObIArray<uint64_t> &column_ids,
    ObIArray<oceanbase::sql::command::IndexColumnName> &columns)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!schema.is_valid() || column_ids.empty())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < column_ids.count(); ++i) {
      const auto *column = schema.get_column_schema(column_ids.at(i));
      if (OB_ISNULL(column)) {
        ret = OB_ERR_SYS;
      } else if (OB_FAIL(columns.push_back({oceanbase::sql::sql_bytes(column->get_column_name_str())}))) {
      }
    }
  }
  return ret;
}
} // namespace

int ObForeignKeyConstraintValidationTask::check_fk_constraint_data_valid(
    const ObTableSchema &child_table_schema,
    const ObDatabaseSchema &child_database_schema,
    const ObTableSchema &parent_table_schema,
    const ObDatabaseSchema &parent_database_schema,
    const ObForeignKeyInfo &fk_info) const
{
  int ret = OB_SUCCESS;
  using namespace oceanbase::sql;
  ObSEArray<command::IndexColumnName, 4> child_column_names;
  ObSEArray<command::IndexColumnName, 4> parent_column_names;
  ObSqlString sql_string;
  if (OB_UNLIKELY(!child_table_schema.is_valid() || !child_database_schema.is_valid() || !parent_table_schema.is_valid() || !parent_database_schema.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(read_foreign_key_validation_columns(child_table_schema, fk_info.child_column_ids_, child_column_names))) {
  } else if (OB_FAIL(read_foreign_key_validation_columns(parent_table_schema, fk_info.parent_column_ids_, parent_column_names))) {
  } else {
    ObTabletID unused_tablet_id;
    int tmp_ret = OB_SUCCESS;
    ObSessionParam session_param;
    ObTimeoutCtx timeout_ctx;
    session_param.sql_mode_ = nullptr;
    session_param.tz_info_wrap_ = nullptr;
    session_param.ddl_info_.set_is_ddl(true);
    session_param.ddl_info_.set_source_table_hidden(child_table_schema.is_user_hidden_table());
    session_param.ddl_info_.set_dest_table_hidden(parent_table_schema.is_user_hidden_table());
    SMART_VAR(ObMySQLProxy::MySQLResult, res) {
      common::sqlclient::ObMySQLResult *result = NULL;
      ObSqlString child_ddl_schema_hint_str;
      ObSqlString parent_ddl_schema_hint_str;
      const int64_t DDL_INNER_SQL_EXECUTE_TIMEOUT = ObDDLUtil::calc_inner_sql_execute_timeout();
      // print str like "select c1, c2 from db.t2 where c1 is not null and c2 is not null minus select c3, c4 from db.t1"
      if (OB_FAIL(timeout_ctx.set_trx_timeout_us(DDL_INNER_SQL_EXECUTE_TIMEOUT))) {
      } else if (OB_FAIL(timeout_ctx.set_timeout(DDL_INNER_SQL_EXECUTE_TIMEOUT))) {
      } else if (OB_FAIL(ObDDLUtil::generate_ddl_schema_hint_str(child_table_schema.get_table_name_str(), child_table_schema.get_schema_version(), child_ddl_schema_hint_str))) {
      } else if (OB_FAIL(ObDDLUtil::generate_ddl_schema_hint_str(parent_table_schema.get_table_name_str(), parent_table_schema.get_schema_version(), parent_ddl_schema_hint_str))) {
      } else if (OB_FAIL(child_ddl_schema_hint_str.append_fmt(" INDEX(`%.*s`.`%.*s` PRIMARY)",
            static_cast<int>(child_database_schema.get_database_name_str().length()),
            child_database_schema.get_database_name_str().ptr(),
            static_cast<int>(child_table_schema.get_table_name_str().length()),
            child_table_schema.get_table_name_str().ptr()))) {
      } else if (OB_FAIL(parent_ddl_schema_hint_str.append_fmt(" INDEX(`%.*s`.`%.*s` PRIMARY)",
            static_cast<int>(parent_database_schema.get_database_name_str().length()),
            parent_database_schema.get_database_name_str().ptr(),
            static_cast<int>(parent_table_schema.get_table_name_str().length()),
            parent_table_schema.get_table_name_str().ptr()))) {
      }
      if (OB_SUCC(ret)) {
        const command::ForeignKeyValidationSource child{sql_bytes(child_database_schema.get_database_name_str()),
            sql_bytes(child_table_schema.get_table_name_str()), sql_bytes(child_ddl_schema_hint_str.string())};
        const command::ForeignKeyValidationSource parent{sql_bytes(parent_database_schema.get_database_name_str()),
            sql_bytes(parent_table_schema.get_table_name_str()), sql_bytes(parent_ddl_schema_hint_str.string())};
        const auto query = command::build_foreign_key_validation_query(
            child, {&child_column_names.at(0), static_cast<size_t>(child_column_names.count())},
            parent, {&parent_column_names.at(0), static_cast<size_t>(parent_column_names.count())});
        switch (query.status) {
          case command::ForeignKeyValidationStatus::Ready:
            ret = sql_string.assign(reinterpret_cast<const char *>(query.sql.data()),
                static_cast<int64_t>(query.sql.size()));
            break;
          case command::ForeignKeyValidationStatus::EmptyProjection:
            ret = OB_INVALID_ARGUMENT;
            break;
          case command::ForeignKeyValidationStatus::Allocation:
            ret = OB_ALLOCATE_MEMORY_FAILED;
            break;
        }
      }
      // check data valid
      if (OB_SUCC(ret)) {
        ObCommonSqlProxy *sql_proxy = nullptr;
        sql_proxy = GCTX.sql_proxy_;

        DEBUG_SYNC(BEFORE_CHECK_FK_DATA_VALID_SEND_SQL);

        if (OB_ISNULL(sql_proxy)) {
          ret = OB_INVALID_ARGUMENT;
        } else if (OB_FAIL(sql_proxy->read(res, sql_string.ptr(), &session_param))) {
        } else if (OB_ISNULL(result = res.get_result())) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(result->next())) {
          if (OB_ITER_END == ret) {
            ret = OB_SUCCESS;
          } else {
          }
        } else {
          ret = OB_ERR_ORPHANED_CHILD_RECORD_EXISTS;
        }
      }
    }
  }
  return ret;
}

ObAsyncTask *ObForeignKeyConstraintValidationTask::deep_copy(char *buf, const int64_t buf_size) const
{
  int ret = OB_SUCCESS;
  ObForeignKeyConstraintValidationTask *new_task = nullptr;
  if (nullptr == buf || buf_size < get_deep_copy_size()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    new_task = new (buf) ObForeignKeyConstraintValidationTask(data_table_id_, foregin_key_id_, schema_version_, trace_id_, task_id_);
  }
  return new_task;
}

ObConstraintTask::ObConstraintTask()
  : ObDDLTask(ObDDLType::DDL_INVALID), lock_(),
    alter_table_arg_(), local_management_service_(nullptr), check_job_ret_code_(INT64_MAX), check_replica_request_time_(0)
{
}

int ObConstraintTask::init(
    const int64_t task_id,
    const share::schema::ObTableSchema *table_schema,
    const int64_t object_id,
    const ObDDLType type,
    const int64_t schema_version,
    const ObAlterTableArg &alter_table_arg,
    const int32_t sub_task_trace_id,
    const int64_t parent_task_id,
    const int64_t status,
    const int64_t snapshot_version)
{
  int ret = OB_SUCCESS;
  ObLocalManagementService *local_management_service = ::oceanbase::share::server_service<::oceanbase::rootserver::ObLocalManagementService>();

  if (OB_UNLIKELY(is_inited_)) {
    ret = OB_INIT_TWICE;
  } else if (OB_UNLIKELY(task_id <= 0 || nullptr == table_schema || OB_INVALID_ID == object_id
        || (ObDDLType::DDL_CHECK_CONSTRAINT != type && ObDDLType::DDL_FOREIGN_KEY_CONSTRAINT != type
            && ObDDLType::DDL_ADD_NOT_NULL_COLUMN != type)
        || schema_version < 0 || !alter_table_arg.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(deep_copy_table_arg(allocator_, alter_table_arg, alter_table_arg_))) {
  } else if (OB_ISNULL(local_management_service)) {
    ret = OB_ERR_SYS;
  } else {
    set_gmt_create(ObTimeUtility::current_time());
    object_id_ = table_schema->get_table_id();
    target_object_id_ = object_id;

    task_status_ = static_cast<ObDDLTaskStatus>(status);
    task_type_ = type;
    snapshot_version_ = snapshot_version;
    schema_version_ = schema_version;
    local_management_service_ = local_management_service;
    task_id_ = task_id;
    parent_task_id_ = parent_task_id;
    sub_task_trace_id_ = sub_task_trace_id;
    task_version_ = OB_CONSTRAINT_TASK_VERSION;
    is_table_hidden_ = table_schema->is_user_hidden_table();

    dst_schema_version_ = schema_version_;
    is_inited_ = true;
  }
  return ret;
}

int ObConstraintTask::init(const ObDDLTaskRecord &task_record)
{
  int ret = OB_SUCCESS;
  const uint64_t table_id = task_record.object_id_;
  const uint64_t target_object_id = task_record.target_object_id_;
  const int64_t schema_version = task_record.schema_version_;
  task_type_ = task_record.ddl_type_;
  ObSchemaGetterGuard schema_guard;
  ObLocalManagementService *local_management_service = ::oceanbase::share::server_service<::oceanbase::rootserver::ObLocalManagementService>();
  const ObTableSchema *table_schema = nullptr;
  int64_t pos = 0;
  if (OB_UNLIKELY(is_inited_)) {
    ret = OB_INIT_TWICE;
  } else if (OB_UNLIKELY(!task_record.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ObMultiVersionSchemaService::get_instance().get_runtime_schema_guard(schema_guard, schema_version))) {
  } else if (OB_FAIL(schema_guard.get_table_schema( table_id, table_schema))) {
  } else if (nullptr == table_schema) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(local_management_service)) {
    ret = OB_ERR_SYS;
  } else if (OB_FAIL(deserialize_params_from_message(task_record.message_.ptr(), task_record.message_.length(), pos))) {
  } else {
    object_id_ = table_id;
    target_object_id_ = target_object_id;

    task_status_ = static_cast<ObDDLTaskStatus>(task_record.task_status_);
    snapshot_version_ = task_record.snapshot_version_;
    schema_version_ = task_record.schema_version_;
    local_management_service_ = local_management_service;
    task_id_ = task_record.task_id_;
    parent_task_id_ = task_record.parent_task_id_;
    is_table_hidden_ = table_schema->is_user_hidden_table();
    ret_code_ = task_record.ret_code_;

    dst_schema_version_ = schema_version_;
    is_inited_ = true;
  }
  return ret;
}

namespace oceanbase::sql::command
{
struct ConstraintSnapshot
{
  ObConstraintTask &task;
  ObMySQLTransaction *trans;
  ObLocalManagementService *service;
  int64_t schema_version;
  ObSEArray<ObTabletID, 1> tablets{};
  SCN scn{};
  ObSchemaGetterGuard guard{};
};

int32_t open_constraint_snapshot_catalog(ConstraintSnapshot &snapshot) noexcept
{
  return ObMultiVersionSchemaService::get_instance().get_runtime_schema_guard(snapshot.guard);
}

ConstraintSnapshotTable read_constraint_snapshot_table(ConstraintSnapshot &snapshot, uint64_t table_id) noexcept
{
  const ObTableSchema *table = nullptr;
  const int ret = snapshot.guard.get_table_schema(table_id, table);
  if (ret != OB_SUCCESS || table == nullptr) {
    if (ret == OB_SUCCESS && snapshot.trans == nullptr) {
      LOG_INFO("table not exist", K(ret), K(table_id), "target_object_id", snapshot.task.get_target_object_id());
    }
    return {ret, false, false, 0, false, 0};
  }
  const auto metadata = table->get_aux_lob_meta_tid();
  const auto pieces = table->get_aux_lob_piece_tid();
  return {OB_SUCCESS, true, metadata != OB_INVALID_ID, metadata, pieces != OB_INVALID_ID, pieces};
}

int32_t append_constraint_snapshot_tablets(ConstraintSnapshot &snapshot, uint64_t table_id) noexcept
{
  return ObDDLUtil::get_tablets(*GCTX.schema_service_, table_id, snapshot.tablets);
}

int32_t convert_constraint_snapshot_version(ConstraintSnapshot &snapshot, int64_t version) noexcept
{
  return snapshot.scn.convert_for_tx(version);
}

bool constraint_snapshot_service_ready(const ConstraintSnapshot &snapshot) noexcept
{
  return snapshot.service->get_ddl_service().is_inited();
}

int32_t acquire_constraint_snapshot(ConstraintSnapshot &snapshot) noexcept
{
  return snapshot.service->get_ddl_service().get_snapshot_mgr().batch_acquire_snapshot(
      *snapshot.trans, SNAPSHOT_FOR_DDL, snapshot.schema_version, snapshot.scn, nullptr, snapshot.tablets);
}

int32_t release_constraint_snapshot_tablets(ConstraintSnapshot &snapshot, int64_t version) noexcept
{
  return snapshot.task.batch_release_snapshot(version, snapshot.tablets);
}

static int snapshot_result(const ConstraintSnapshotResult &result)
{
  switch (result.status) {
    case ConstraintSnapshotStatus::Done:
    case ConstraintSnapshotStatus::Engine:
      return result.code;
    case ConstraintSnapshotStatus::NotInitialized:
      return OB_NOT_INIT;
    case ConstraintSnapshotStatus::InvalidArgument:
      return OB_INVALID_ARGUMENT;
  }
  return OB_ERR_UNEXPECTED;
}
} // namespace oceanbase::sql::command

int ObConstraintTask::hold_snapshot(ObMySQLTransaction &trans, int64_t snapshot_version)
{
  using namespace oceanbase::sql::command;
  auto *service = ::oceanbase::share::server_service<ObLocalManagementService>();
  ConstraintSnapshot snapshot{*this, &trans, service, schema_version_};
  const ConstraintSnapshotCodes codes{OB_TABLE_NOT_EXIST, OB_RUNTIME_SCHEMA_NOT_READY};
  return snapshot_result(execute_constraint_snapshot(snapshot, ConstraintSnapshotAction::Hold,
      object_id_, snapshot_version, is_inited_, service != nullptr, codes));
}

int ObConstraintTask::release_snapshot(int64_t snapshot_version)
{
  using namespace oceanbase::sql::command;
  ConstraintSnapshot snapshot{*this, nullptr, nullptr, schema_version_};
  const ConstraintSnapshotCodes codes{OB_TABLE_NOT_EXIST, OB_RUNTIME_SCHEMA_NOT_READY};
  return snapshot_result(execute_constraint_snapshot(snapshot, ConstraintSnapshotAction::Release,
      object_id_, snapshot_version, is_inited_, false, codes));
}

namespace oceanbase::sql::command
{
struct ConstraintSnapshotWait
{
  ObConstraintTask &task;
  std::optional<ObMySQLTransaction> trans{};

  bool ready() const
  {
    return task.wait_trans_ctx_.is_inited();
  }

  int init()
  {
    return task.wait_trans_ctx_.init(task.task_id_, task.task_status_, task.object_id_,
        ObDDLWaitTransEndCtx::WaitTransType::WAIT_SCHEMA_TRANS, task.schema_version_);
  }

  ConstraintSnapshotVersion poll()
  {
    bool is_trans_end = false;
    int64_t version = 0;
    const int ret = task.wait_trans_ctx_.try_wait(is_trans_end, version);
    return {ret, version};
  }

  int begin()
  {
    auto *proxy = GCTX.sql_proxy_;
    if (proxy == nullptr) {
      return OB_INVALID_ARGUMENT;
    }
    const int ret = trans.emplace().start(proxy);
    if (ret != OB_SUCCESS) {
      trans.reset();
    }
    return ret;
  }

  ConstraintSnapshotVersion persist(int64_t version)
  {
    int64_t persisted = 0;
    const int ret = ObDDLTaskRecordOperator::update_snapshot_version_if_not_exist(
        *trans, task.task_id_, version, persisted);
    if (ret == OB_SUCCESS && persisted > 0) {
      FLOG_INFO("found a persisted snapshot in inner table", "task_id", task.task_id_,
          "persisted_snapshot", persisted, "new_fetched_snapshot", version);
    }
    return {ret, persisted};
  }

  int hold(int64_t version)
  {
    return task.hold_snapshot(*trans, version);
  }

  void reset()
  {
    task.wait_trans_ctx_.reset();
  }

  void record(int64_t version)
  {
    task.snapshot_version_ = version;
  }

  int finish(bool commit)
  {
    const int ret = trans->end(commit);
    trans.reset();
    return ret;
  }

  int transition(bool validate, int32_t code)
  {
    return task.switch_status(validate ? CHECK_CONSTRAINT_VALID : WAIT_TRANS_END, true, code);
  }
};

bool constraint_snapshot_wait_ready(const ConstraintSnapshotWait &wait) noexcept
{
  return wait.ready();
}

int32_t init_constraint_snapshot_wait(ConstraintSnapshotWait &wait) noexcept
{
  return wait.init();
}

ConstraintSnapshotVersion poll_constraint_snapshot(ConstraintSnapshotWait &wait) noexcept
{
  return wait.poll();
}

void after_constraint_snapshot_wait(const ConstraintSnapshotWait &) noexcept
{
  DEBUG_SYNC(CONSTRAINT_WAIT_TRANS_END);
}

int32_t begin_constraint_snapshot_wait(ConstraintSnapshotWait &wait) noexcept
{
  return wait.begin();
}

ConstraintSnapshotVersion persist_constraint_snapshot(ConstraintSnapshotWait &wait, int64_t version) noexcept
{
  return wait.persist(version);
}

int32_t hold_waited_constraint_snapshot(ConstraintSnapshotWait &wait, int64_t version) noexcept
{
  return wait.hold(version);
}

void reset_constraint_snapshot_wait(ConstraintSnapshotWait &wait) noexcept
{
  wait.reset();
}

int32_t finish_constraint_snapshot_wait(ConstraintSnapshotWait &wait, bool commit) noexcept
{
  return wait.finish(commit);
}

void record_waited_constraint_snapshot(ConstraintSnapshotWait &wait, int64_t version) noexcept
{
  wait.record(version);
}

int32_t transition_constraint_snapshot_wait(ConstraintSnapshotWait &wait, bool validate, int32_t code) noexcept
{
  return wait.transition(validate, code);
}
} // namespace oceanbase::sql::command

int ObConstraintTask::wait_trans_end()
{
  using namespace oceanbase::sql::command;
  ConstraintSnapshotWait wait{*this};
  return wait_for_constraint_snapshot(wait, is_inited_, snapshot_version_, OB_NOT_INIT, OB_SNAPSHOT_DISCARDED);
}

namespace oceanbase::sql::command
{
struct ConstraintValidationProgress
{
  ObConstraintTask &task;

  ConstraintValidationReply reply() const
  {
    const int64_t code = task.check_job_ret_code_;
    return {code == INT64_MAX, code == INT64_MAX ? OB_SUCCESS : static_cast<int32_t>(code)};
  }

  void record_result(int32_t code)
  {
    task.ret_code_ = code;
  }

  bool may_retry(int32_t code)
  {
    const int ret = code;
    LOG_WARN("complete sstable job failed", "ret_code", code, "object_id", task.object_id_,
        "target_object_id", task.target_object_id_);
    return task.is_local_build_need_retry(code);
  }

  void reset_retry()
  {
    task.check_replica_request_time_ = 0;
    task.check_job_ret_code_ = INT64_MAX;
    task.ret_code_ = OB_SUCCESS;
    LOG_INFO("ddl need retry", K(task));
  }

  ConstraintValidationTiming timing() const
  {
    return {task.check_replica_request_time_, ObDDLUtil::calc_inner_sql_execute_timeout(),
        ObTimeUtility::current_time()};
  }

  void clear_request()
  {
    task.check_replica_request_time_ = 0;
  }

  int submit(ConstraintValidationRequest request)
  {
    switch (request) {
      case ConstraintValidationRequest::Check:
        return task.send_check_constraint_request(false);
      case ConstraintValidationRequest::NotNull:
        return task.send_check_constraint_request(true);
      case ConstraintValidationRequest::ForeignKey:
        return task.send_fk_constraint_request();
      default:
        return OB_ERR_UNEXPECTED;
    }
  }

  int persist(ConstraintValidationTransition transition, int32_t code)
  {
    switch (transition) {
      case ConstraintValidationTransition::Publish:
        return task.switch_status(SET_CONSTRAINT_VALIDATE, true, OB_SUCCESS);
      case ConstraintValidationTransition::NotInitialized:
        return task.switch_status(CHECK_CONSTRAINT_VALID, true, OB_NOT_INIT);
      case ConstraintValidationTransition::NoSnapshot:
        return task.switch_status(CHECK_CONSTRAINT_VALID, true, OB_ERR_UNEXPECTED);
      case ConstraintValidationTransition::Failed:
        return task.switch_status(CHECK_CONSTRAINT_VALID, true, code);
    }
    return OB_ERR_UNEXPECTED;
  }
};

ConstraintValidationReply read_constraint_validation_reply(const ConstraintValidationProgress &progress) noexcept
{
  return progress.reply();
}

void record_constraint_validation_result(ConstraintValidationProgress &progress, int32_t code) noexcept
{
  progress.record_result(code);
}

bool may_retry_constraint_validation(ConstraintValidationProgress &progress, int32_t code) noexcept
{
  return progress.may_retry(code);
}

void reset_constraint_validation_retry(ConstraintValidationProgress &progress) noexcept
{
  progress.reset_retry();
}

ConstraintValidationTiming read_constraint_validation_timing(const ConstraintValidationProgress &progress) noexcept
{
  return progress.timing();
}

void clear_constraint_validation_request(ConstraintValidationProgress &progress) noexcept
{
  progress.clear_request();
}

int32_t submit_constraint_validation_request(
    ConstraintValidationProgress &progress, ConstraintValidationRequest request) noexcept
{
  return progress.submit(request);
}

void after_constraint_validation_submit(const ConstraintValidationProgress &) noexcept
{
  DEBUG_SYNC(CONSTRAINT_VALIDATE);
}

int32_t persist_constraint_validation_transition(
    ConstraintValidationProgress &progress, ConstraintValidationTransition transition, int32_t code) noexcept
{
  return progress.persist(transition, code);
}

static ConstraintValidationRequest validation_request(ObDDLType type)
{
  switch (type) {
    case ObDDLType::DDL_CHECK_CONSTRAINT: return ConstraintValidationRequest::Check;
    case ObDDLType::DDL_ADD_NOT_NULL_COLUMN: return ConstraintValidationRequest::NotNull;
    case ObDDLType::DDL_FOREIGN_KEY_CONSTRAINT: return ConstraintValidationRequest::ForeignKey;
    default: return ConstraintValidationRequest::None;
  }
}
} // namespace oceanbase::sql::command

int ObConstraintTask::validate_constraint_valid()
{
  using namespace oceanbase::sql::command;
  ConstraintValidationProgress progress{*this};
  return advance_constraint_validation(progress, validation_request(task_type_), is_inited_, snapshot_version_);
}

int ObConstraintTask::send_check_constraint_request(bool check_table_empty)
{
  int ret = OB_SUCCESS;
  ObCheckConstraintValidationTask task(object_id_, target_object_id_, target_object_id_, schema_version_,
                                      trace_id_, task_id_, check_table_empty, alter_table_arg_.alter_constraint_type_);
  if (OB_ISNULL(local_management_service_)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(local_management_service_->submit_ddl_local_build_task(task))) {
  } else {
    check_replica_request_time_ = ObTimeUtility::current_time();
    LOG_INFO("send check constraint request", K(object_id_), K(target_object_id_), K(schema_version_));
  }
  return ret;
}

int ObConstraintTask::send_fk_constraint_request()
{
  int ret = OB_SUCCESS;
  ObForeignKeyConstraintValidationTask task(object_id_, target_object_id_, schema_version_, trace_id_, task_id_);
  if (OB_ISNULL(local_management_service_)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(local_management_service_->submit_ddl_local_build_task(task))) {
  } else {
    check_replica_request_time_ = ObTimeUtility::current_time();
    LOG_INFO("send foreign key request", K(object_id_), K(target_object_id_), K(schema_version_));
  }
  return ret;
}

namespace oceanbase::sql::command
{
struct ConstraintLockRelease
{
  const ObIArray<ObBasedSchemaObjectInfo> &dependencies;
  int64_t task_id;
  ObSchemaGetterGuard guard{};
  std::array<const ObTableSchema *, 2> tables{};
  std::optional<ObTimeoutCtx> timeout{};
  ObMySQLTransaction trans{};
  transaction::tablelock::ObTableLockOwnerID owner_id{};
};

int32_t open_constraint_lock_catalog(ConstraintLockRelease &release) noexcept
{
  return ObMultiVersionSchemaService::get_instance().get_runtime_schema_guard(release.guard);
}

ConstraintLockTable read_constraint_lock_table(ConstraintLockRelease &release, ConstraintLockTarget target, uint64_t id) noexcept
{
  auto &table = release.tables[static_cast<size_t>(target)];
  const int ret = release.guard.get_table_schema(id, table);
  if (ret != OB_SUCCESS) {
    return {ret, 0};
  }
  return table == nullptr ? ConstraintLockTable{OB_TABLE_NOT_EXIST, 0}
                          : ConstraintLockTable{OB_SUCCESS, table->get_all_part_num()};
}

size_t count_constraint_lock_dependencies(const ConstraintLockRelease &release) noexcept
{
  return release.dependencies.count();
}

ConstraintLockDependency read_constraint_lock_dependency(const ConstraintLockRelease &release, size_t slot) noexcept
{
  const auto &dependency = release.dependencies.at(slot);
  return {dependency.schema_type_ == TABLE_SCHEMA, dependency.schema_id_};
}

int32_t prepare_constraint_lock_timeout(ConstraintLockRelease &release, int64_t partition_count) noexcept
{
  auto &timeout = release.timeout.emplace();
  int64_t duration = 0;
  int ret = OB_SUCCESS;
  if (OB_FAIL(ObDDLUtil::get_ddl_tx_timeout(partition_count, duration))) {
  } else if (OB_FAIL(timeout.set_trx_timeout_us(duration))) {
  } else if (OB_FAIL(timeout.set_timeout(duration))) {
  }
  return ret;
}

int32_t begin_constraint_lock_release(ConstraintLockRelease &release) noexcept
{
  return GCTX.sql_proxy_ == nullptr ? OB_INVALID_ARGUMENT : release.trans.start(GCTX.sql_proxy_);
}

int32_t prepare_constraint_lock_owner(ConstraintLockRelease &release) noexcept
{
  return release.owner_id.convert_from_value(transaction::tablelock::ObLockOwnerType::DEFAULT_OWNER_TYPE, release.task_id);
}

int32_t unlock_constraint_table(ConstraintLockRelease &release, ConstraintLockTarget target) noexcept
{
  return ObDDLLock::unlock_for_common_ddl(*release.tables[static_cast<size_t>(target)], release.owner_id, release.trans);
}

int32_t end_constraint_lock_release(ConstraintLockRelease &release, bool commit) noexcept
{
  if (!release.timeout) {
    release.timeout.emplace();
  }
  return release.trans.end(commit);
}
} // namespace oceanbase::sql::command

int ObConstraintTask::release_ddl_locks()
{
  using namespace oceanbase::sql::command;
  ConstraintLockRelease release{alter_table_arg_.based_schema_object_infos_, task_id_};
  return release_constraint_locks(release, object_id_, task_type_ == ObDDLType::DDL_FOREIGN_KEY_CONSTRAINT, OB_TABLE_NOT_EXIST);
}

namespace oceanbase::sql::command
{
struct ConstraintTerminal
{
  ObConstraintTask &task;

  int run(ConstraintTerminalStage stage)
  {
    return finish_constraint_task(*this, stage, task.is_inited_ ? OB_SUCCESS : OB_NOT_INIT,
        task.snapshot_version_, OB_ERR_UNEXPECTED);
  }

  int rollback() { return task.rollback_failed_schema(); }
  int cleanup() { return task.cleanup(); }
  int release_snapshot(int64_t version) { return task.release_snapshot(version); }
  int release_locks() { return task.release_ddl_locks(); }
  int report() { return task.report_error_code(); }
  int remove_record() { return task.remove_task_record(); }
  void stop_retrying() { task.need_retry_ = false; }
  void notify_parent() { task.notify_parent_task_on_finish(); }
};

int32_t rollback_terminal_constraint(ConstraintTerminal &task) noexcept
{
  return task.rollback();
}

void after_terminal_constraint_rollback(ConstraintTerminal &) noexcept
{
  DEBUG_SYNC(CONSTRAINT_FAIL);
}

int32_t cleanup_terminal_constraint(ConstraintTerminal &task) noexcept
{
  return task.cleanup();
}

int32_t release_terminal_constraint_snapshot(ConstraintTerminal &task, int64_t version) noexcept
{
  return task.release_snapshot(version);
}

int32_t release_terminal_constraint_locks(ConstraintTerminal &task) noexcept
{
  return task.release_locks();
}

int32_t report_terminal_constraint(ConstraintTerminal &task) noexcept
{
  return task.report();
}

void after_terminal_constraint_report(ConstraintTerminal &) noexcept
{
  DEBUG_SYNC(CONSTRAINT_SUCCESS);
}

int32_t remove_terminal_constraint_record(ConstraintTerminal &task) noexcept
{
  return task.remove_record();
}

void stop_terminal_constraint_retry(ConstraintTerminal &task) noexcept
{
  task.stop_retrying();
}

void notify_terminal_constraint_parent(ConstraintTerminal &task) noexcept
{
  task.notify_parent();
}
} // namespace oceanbase::sql::command

int ObConstraintTask::cleanup_impl()
{
  using namespace oceanbase::sql::command;
  return ConstraintTerminal{*this}.run(ConstraintTerminalStage::Cleanup);
}

int ObConstraintTask::fail()
{
  using namespace oceanbase::sql::command;
  return ConstraintTerminal{*this}.run(ConstraintTerminalStage::Failed);
}

int ObConstraintTask::succ()
{
  using namespace oceanbase::sql::command;
  return ConstraintTerminal{*this}.run(ConstraintTerminalStage::Succeeded);
}

namespace oceanbase::sql::command
{
struct ConstraintDiagnosticWriter
{
  ObConstraintTask &task;
  const ObAlterTableArg &argument;
  int64_t schema_version;
  ObDDLErrorMessageTableOperator::ObBuildDDLErrorMessage message{};
};

static ConstraintDiagnosticTask diagnostic_task(ObDDLType type)
{
  switch (type) {
    case ObDDLType::DDL_CHECK_CONSTRAINT:
    case ObDDLType::DDL_ADD_NOT_NULL_COLUMN:
      return ConstraintDiagnosticTask::CheckOrNotNull;
    case ObDDLType::DDL_FOREIGN_KEY_CONSTRAINT:
      return ConstraintDiagnosticTask::ForeignKey;
    default:
      return ConstraintDiagnosticTask::Other;
  }
}

static ConstraintDiagnosticOutcome diagnostic_outcome(int64_t code)
{
  switch (code) {
    case OB_SUCCESS:
      return ConstraintDiagnosticOutcome::Success;
    case OB_ERR_ADD_CHECK_CONSTRAINT_VIOLATED:
      return ConstraintDiagnosticOutcome::CheckViolation;
    case OB_ERR_NOT_NULL_CONSTRAINT_VIOLATED:
      return ConstraintDiagnosticOutcome::NotNullViolation;
    case OB_ERR_ORPHANED_CHILD_RECORD_EXISTS:
      return ConstraintDiagnosticOutcome::OrphanedChild;
    default:
      return ConstraintDiagnosticOutcome::EngineError;
  }
}

int32_t prepare_constraint_diagnostic(ConstraintDiagnosticWriter &writer, ConstraintDiagnosticTask task) noexcept
{
  writer.message.ret_code_ = writer.task.get_ret_code();
  writer.message.ddl_type_ = writer.task.get_task_type();
  if (task == ConstraintDiagnosticTask::CheckOrNotNull) {
    LOG_INFO("report error code", "ret_code", writer.task.get_ret_code());
  }
  return writer.message.prepare_user_message_buf(OB_MAX_ERROR_MSG_LEN);
}

int32_t write_constraint_admin_diagnostic(ConstraintDiagnosticWriter &writer, bool success) noexcept
{
  char *buffer = writer.message.dba_message_;
  if (success) {
    return databuff_printf(buffer, OB_MAX_ERROR_MSG_LEN, "%s", "Successful ddl");
  }
  const char *ddl_type = nullptr;
  const int ret = writer.task.get_ddl_type_str(writer.message.ddl_type_, ddl_type);
  return ret == OB_SUCCESS ? databuff_printf(buffer, OB_MAX_ERROR_MSG_LEN, "ddl_type:%s", ddl_type) : ret;
}

int32_t write_constraint_client_diagnostic(ConstraintDiagnosticWriter &writer, ConstraintDiagnosticMessage message) noexcept
{
  char *buffer = writer.message.user_message_;
  const int code = writer.message.ret_code_;
  ObString name;
  switch (message) {
    case ConstraintDiagnosticMessage::Success:
      return databuff_printf(buffer, OB_MAX_ERROR_MSG_LEN, "%s", "Successful ddl");
    case ConstraintDiagnosticMessage::EngineError:
      return databuff_printf(buffer, OB_MAX_ERROR_MSG_LEN, "%s", ob_errpkt_strerror(code));
    case ConstraintDiagnosticMessage::CheckName: {
      const auto &schema = writer.argument.alter_table_schema_;
      const auto constraint = schema.constraint_begin();
      if (constraint == schema.constraint_end() || *constraint == nullptr) {
        return OB_ERR_UNEXPECTED;
      }
      name = (*constraint)->get_constraint_name_str();
      break;
    }
    case ConstraintDiagnosticMessage::ForeignKeyName: {
      const auto &keys = writer.argument.foreign_key_arg_list_;
      if (keys.empty()) {
        return OB_ERR_UNEXPECTED;
      }
      name = keys.at(keys.count() - 1).foreign_key_name_;
      break;
    }
    default:
      return OB_ERR_UNEXPECTED;
  }
  const ObString &database = writer.argument.alter_table_schema_.get_origin_database_name();
  return databuff_printf(buffer, OB_MAX_ERROR_MSG_LEN, ob_errpkt_str_user_error(code),
      database.length(), database.ptr(), name.length(), name.ptr());
}

int32_t submit_constraint_diagnostic(const ConstraintDiagnosticWriter &writer) noexcept
{
  return ObDDLErrorMessageTableOperator::report_ddl_error_message(
      writer.message, writer.task.get_trace_id(), writer.task.get_task_id(), writer.task.get_parent_task_id(),
      writer.task.get_object_id(), writer.schema_version, -1, GCTX.self_addr(), *GCTX.sql_proxy_);
}
} // namespace oceanbase::sql::command

int ObConstraintTask::report_error_code()
{
  using namespace oceanbase::sql::command;
  ConstraintDiagnosticWriter writer{*this, alter_table_arg_, schema_version_};
  const auto result = report_constraint_diagnostic(writer, diagnostic_task(task_type_), diagnostic_outcome(ret_code_),
      is_inited_, GCTX.sql_proxy_ != nullptr);
  switch (result.status) {
    case ConstraintDiagnosticStatus::Reported:
    case ConstraintDiagnosticStatus::WriteFailed:
      return result.code;
    case ConstraintDiagnosticStatus::NotInitialized:
      return OB_NOT_INIT;
    case ConstraintDiagnosticStatus::SqlProxyUnavailable:
      return OB_INVALID_ARGUMENT;
  }
  return OB_ERR_UNEXPECTED;
}

namespace oceanbase::sql::command
{
struct ForeignKeyValidationPublisher
{
  const ObAlterTableArg &source;
  ObAlterTableArg &argument;
  ObIAllocator &allocator;
  uint64_t object_id;
  uint64_t foreign_key_id;
};

ForeignKeyPublicationPreparation prepare_foreign_key_publication(ForeignKeyValidationPublisher &publisher) noexcept
{
  const int ret = ObConstraintTask::deep_copy_table_arg(publisher.allocator, publisher.source, publisher.argument);
  return {ret, ret == OB_SUCCESS ? static_cast<size_t>(publisher.argument.foreign_key_arg_list_.count()) : 0};
}

int32_t prepare_foreign_key_publication_timeout(const ForeignKeyValidationPublisher &publisher) noexcept
{
  int64_t timeout = 0;
  return ObDDLUtil::get_ddl_rpc_timeout_by_table(*GCTX.schema_service_, publisher.object_id, timeout);
}

void before_foreign_key_publication(const ForeignKeyValidationPublisher &) noexcept
{
  DEBUG_SYNC(CONSTRAINT_BEFORE_SET_FK_VALIDATED_BEFORE_ALTER_TABLE);
}

void mark_foreign_key_validated(ForeignKeyValidationPublisher &publisher) noexcept
{
  auto &argument = publisher.argument;
  auto &key = argument.foreign_key_arg_list_.at(0);
  key.is_modify_fk_state_ = true;
  key.is_modify_validate_flag_ = true;
  key.validate_flag_ = CST_FK_VALIDATED;
  key.need_validate_data_ = false;
  argument.based_schema_object_infos_.reset();
}

int32_t refresh_foreign_key_publication_name(ForeignKeyValidationPublisher &publisher) noexcept
{
  return ObDDLUtil::refresh_alter_table_arg(
      *GCTX.schema_service_, publisher.object_id, publisher.foreign_key_id, publisher.argument);
}

int32_t publish_named_foreign_key_validation(ForeignKeyValidationPublisher &publisher) noexcept
{
  obcall::ObAlterTableRes result;
  return share::local_ddl_serial_call([&] {
    return ::oceanbase::share::server_service<ObLocalManagementService>()->alter_table(publisher.argument, result);
  });
}

int32_t publish_hidden_foreign_key_validation(ForeignKeyValidationPublisher &publisher) noexcept
{
  ObSArray<uint64_t> unused_ids;
  publisher.argument.ddl_task_type_ = share::MODIFY_FOREIGN_KEY_STATE_TASK;
  publisher.argument.hidden_table_id_ = publisher.object_id;
  return share::local_ddl_serial_call([&] {
    return ::oceanbase::share::server_service<ObLocalManagementService>()->execute_ddl_task(publisher.argument, unused_ids);
  });
}
} // namespace oceanbase::sql::command

int ObConstraintTask::set_foreign_key_constraint_validated()
{
  using namespace oceanbase::sql::command;
  int ret = OB_SUCCESS;
  ObArenaAllocator allocator(lib::ObLabel("ConstraiTask"));
  SMART_VAR(ObAlterTableArg, alter_table_arg) {
    ForeignKeyValidationPublisher publisher{alter_table_arg_, alter_table_arg, allocator, object_id_, target_object_id_};
    const auto result = publish_foreign_key_validation(publisher, is_table_hidden_);
    ret = result.invalid_key_count ? OB_INVALID_ARGUMENT : result.code;
  }
  return ret;
}

namespace oceanbase::sql::command
{
struct CheckValidationPublisher
{
  const ObAlterTableArg &source;
  ObAlterTableArg &argument;
  ObIAllocator &allocator;
  uint64_t object_id;
  uint64_t constraint_id;
  const ObConstraint *selected{};
};

CheckPublicationPreparation copy_check_validation_publication(
    CheckValidationPublisher &publisher, bool assign_id, uint64_t id) noexcept
{
  auto &argument = publisher.argument;
  const int ret = ObConstraintTask::deep_copy_table_arg(publisher.allocator, publisher.source, argument);
  if (ret != OB_SUCCESS) {
    return {ret, 0};
  }
  const auto count = argument.alter_table_schema_.get_constraint_count();
  if (assign_id) {
    const auto first = argument.alter_table_schema_.constraint_begin();
    if (count == 0 || first == nullptr || *first == nullptr) {
      return {OB_ERR_UNEXPECTED, 0};
    }
    (*first)->set_constraint_id(id);
  }
  argument.based_schema_object_infos_.reset();
  argument.index_arg_list_.reset();
  argument.foreign_key_arg_list_.reset();
  return {OB_SUCCESS, static_cast<size_t>(count)};
}

CheckPublicationConstraint select_check_publication_constraint(CheckValidationPublisher &publisher, size_t slot) noexcept
{
  const auto &schema = publisher.argument.alter_table_schema_;
  const auto first = schema.constraint_begin();
  publisher.selected = first == nullptr ? nullptr : first[slot];
  if (publisher.selected == nullptr) {
    return {};
  }
  const auto &constraint = *publisher.selected;
  return {true, constraint.get_constraint_id(), constraint.get_constraint_type() == CONSTRAINT_TYPE_NOT_NULL,
      constraint.is_validated(), constraint.get_is_modify_validate_flag()};
}

int32_t prepare_check_publication_timeout(const CheckValidationPublisher &publisher) noexcept
{
  int64_t timeout = 0;
  return ObDDLUtil::get_ddl_rpc_timeout_by_table(*GCTX.schema_service_, publisher.object_id, timeout);
}

CheckPublicationObject publish_hidden_check_validation(CheckValidationPublisher &publisher) noexcept
{
  ObSArray<uint64_t> unused_ids;
  publisher.argument.ddl_task_type_ = share::MODIFY_NOT_NULL_COLUMN_STATE_TASK;
  publisher.argument.hidden_table_id_ = publisher.object_id;
  const int ret = share::local_ddl_serial_call([&] {
    return ::oceanbase::share::server_service<ObLocalManagementService>()->execute_ddl_task(publisher.argument, unused_ids);
  });
  return ret == OB_TABLE_NOT_EXIST ? CheckPublicationObject{OB_SUCCESS, false}
                                    : CheckPublicationObject{ret, ret == OB_SUCCESS};
}

CheckPublicationColumn prepare_named_check_publication(CheckValidationPublisher &publisher) noexcept
{
  publisher.argument.alter_constraint_type_ = obcall::ObAlterTableArg::DROP_CONSTRAINT;
  const auto first = publisher.selected->cst_col_begin();
  return first == nullptr || *first == OB_INVALID_ID ? CheckPublicationColumn{} : CheckPublicationColumn{true, *first};
}

int32_t mark_check_publication_column_not_null(CheckValidationPublisher &publisher, uint64_t id) noexcept
{
  auto &schema = publisher.argument.alter_table_schema_;
  ObColumnSchemaV2 *column = nullptr;
  for (int64_t i = 0; i < schema.get_column_count(); ++i) {
    auto *candidate = schema.get_column_schema_by_idx(i);
    if (candidate == nullptr) {
      return OB_ERR_UNEXPECTED;
    }
    if (candidate->get_column_id() == id) {
      column = candidate;
    }
  }
  if (column == nullptr) {
    return OB_ERR_UNEXPECTED;
  }
  column->set_nullable(false);
  column->drop_not_null_cst();
  return OB_SUCCESS;
}

CheckPublicationObject refresh_named_check_publication(CheckValidationPublisher &publisher) noexcept
{
  const int ret = ObDDLUtil::refresh_alter_table_arg(*GCTX.schema_service_, publisher.object_id, OB_INVALID_ID, publisher.argument);
  if (ret == OB_ERR_CONTRAINT_NOT_FOUND) {
    return {OB_SUCCESS, false};
  }
  if (ret != OB_SUCCESS) {
    LOG_ERROR("failed to refresh name for alter table schema", K(ret));
  }
  return {ret, ret == OB_SUCCESS};
}

CheckPublicationNullability read_check_publication_nullability(
    const CheckValidationPublisher &publisher, uint64_t id) noexcept
{
  int ret = OB_SUCCESS;
  bool nullable = false;
  ObSchemaGetterGuard schema_guard;
  const ObTableSchema *table = nullptr;
  const ObColumnSchemaV2 *column = nullptr;
  if (OB_FAIL(ObMultiVersionSchemaService::get_instance().get_runtime_schema_guard(schema_guard))) {
  } else if (OB_FAIL(schema_guard.get_table_schema(publisher.object_id, table))) {
  } else if (table == nullptr) {
    ret = OB_TABLE_NOT_EXIST;
  } else if ((column = table->get_column_schema(id)) == nullptr) {
    ret = OB_ERR_COLUMN_NOT_FOUND;
  } else {
    nullable = column->is_nullable();
    if (!nullable) {
      LOG_INFO("already not null, maybe on retry", "constraint_id", publisher.constraint_id, "column_id", id);
    }
  }
  return {ret, nullable};
}

void before_named_check_publication(const CheckValidationPublisher &) noexcept
{
  DEBUG_SYNC(CONSTRAINT_BEFORE_SET_CHECK_CONSTRAINT_VALIDATED_BEFORE_ALTER_TABLE);
}

int32_t publish_named_check_validation(CheckValidationPublisher &publisher) noexcept
{
  obcall::ObAlterTableRes result;
  return share::local_ddl_serial_call([&] {
    return ::oceanbase::share::server_service<ObLocalManagementService>()->alter_table(publisher.argument, result);
  });
}
} // namespace oceanbase::sql::command

int ObConstraintTask::set_check_constraint_validated()
{
  using namespace oceanbase::sql::command;
  int ret = OB_SUCCESS;
  auto operation = CheckPublicationOperation::Other;
  if (alter_table_arg_.alter_constraint_type_ == obcall::ObAlterTableArg::ADD_CONSTRAINT) {
    operation = CheckPublicationOperation::Add;
  } else if (alter_table_arg_.alter_constraint_type_ == obcall::ObAlterTableArg::ALTER_CONSTRAINT_STATE) {
    operation = CheckPublicationOperation::ChangeState;
  }
  ObArenaAllocator allocator(lib::ObLabel("ConstraiTask"));
  SMART_VAR(ObAlterTableArg, alter_table_arg) {
    CheckValidationPublisher publisher{alter_table_arg_, alter_table_arg, allocator, object_id_, target_object_id_};
    const auto result = publish_check_validation(publisher, operation, target_object_id_, is_table_hidden_);
    switch (result.status) {
      case CheckPublicationStatus::Ready: ret = OB_SUCCESS; break;
      case CheckPublicationStatus::Engine: ret = result.code; break;
      case CheckPublicationStatus::Named: ret = result.code == OB_NO_NEED_UPDATE ? OB_SUCCESS : result.code; break;
      case CheckPublicationStatus::HiddenTableMissing: ret = OB_NO_NEED_UPDATE; break;
      case CheckPublicationStatus::ConstraintMissing: ret = OB_ERR_CONTRAINT_NOT_FOUND; break;
      case CheckPublicationStatus::InvalidConstraint:
      default: ret = OB_ERR_UNEXPECTED; break;
    }
  }
  return ret;
}

int ObConstraintTask::set_new_not_null_column_validate()
{
  int ret = OB_SUCCESS;
  int64_t rpc_timeout = 0;
  int64_t tablet_count = 0;
  obcall::ObAlterTableRes res;
  ObArenaAllocator allocator(lib::ObLabel("ConstraiTask"));
  SMART_VAR(ObAlterTableArg, alter_table_arg) {
    if (OB_FAIL(deep_copy_table_arg(allocator, alter_table_arg_, alter_table_arg))) {
    } else {
      ObSEArray<AlterColumnSchema *, 16> new_columns;
      alter_table_arg.based_schema_object_infos_.reset();

      alter_table_arg.alter_constraint_type_ = obcall::ObAlterTableArg::CONSTRAINT_NO_OPERATION;
      alter_table_arg.alter_table_schema_.clear_constraint();
      alter_table_arg.index_arg_list_.reset();
      alter_table_arg.foreign_key_arg_list_.reset();
      for (int64_t i = 0; i < alter_table_arg.alter_table_schema_.get_column_count() && OB_SUCC(ret);
          i++) {
        AlterColumnSchema *col_schema = NULL;
        if (OB_ISNULL(col_schema =static_cast<AlterColumnSchema *>
              (alter_table_arg.alter_table_schema_.get_column_schema_by_idx(i)))) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_DDL_ADD_COLUMN == col_schema->alter_type_) {
          col_schema->alter_type_ = OB_DDL_MODIFY_COLUMN;
          col_schema->set_origin_column_name(col_schema->get_column_name_str());
          col_schema->set_is_hidden(false);
          if (OB_FAIL(new_columns.push_back(col_schema))) {
          }
        }
      }
      if (OB_SUCC(ret)) {
        alter_table_arg.alter_table_schema_.reset_column_count();
        for (int64_t i = 0; i < new_columns.count() && OB_SUCC(ret); i++) {
          if (OB_FAIL(alter_table_arg.alter_table_schema_.add_alter_column(
                  *new_columns.at(i), false))) {
          }
        }
      }
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(ObDDLUtil::get_ddl_rpc_timeout_by_table(
                     *GCTX.schema_service_, object_id_, rpc_timeout))) {
      } else if (OB_FAIL(share::local_ddl_serial_call([&]{ return ::oceanbase::share::server_service<::oceanbase::rootserver::ObLocalManagementService>()->alter_table(alter_table_arg, res); }))) {
      } else {
      }
    }
  }
  return ret;
}

int ObConstraintTask::rollback_failed_schema()
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else {
    if (ObDDLType::DDL_CHECK_CONSTRAINT == task_type_) {
      if (OB_FAIL(rollback_failed_check_constraint())) {
      }
    } else if (ObDDLType::DDL_FOREIGN_KEY_CONSTRAINT == task_type_) {
      if (OB_FAIL(rollback_failed_foreign_key())) {
      }
    } else if (ObDDLType::DDL_ADD_NOT_NULL_COLUMN == task_type_) {
      if (OB_FAIL(rollback_failed_add_not_null_columns())) {
      }
    }
  }
  return ret;
}

namespace oceanbase::sql::command
{
struct CheckRollbackWriter
{
  ObConstraintTask &task;
  ObAlterTableArg &argument;
  ObIAllocator &allocator;

  int prepare(bool added)
  {
    int ret = OB_SUCCESS;
    if (OB_FAIL(task.deep_copy_table_arg(allocator, task.alter_table_arg_, argument))) {
    } else {
      argument.based_schema_object_infos_.reset();
      if (added) {
        (*argument.alter_table_schema_.constraint_begin())->set_constraint_id(task.target_object_id_);
      }
    }
    return ret;
  }

  CheckRollbackRefresh refresh()
  {
    int ret = OB_SUCCESS;
    if (OB_FAIL(ObDDLUtil::refresh_alter_table_arg(
            *GCTX.schema_service_, task.object_id_, OB_INVALID_ID, argument))) {
      if (OB_TABLE_NOT_EXIST == ret || OB_ERR_CONTRAINT_NOT_FOUND == ret) {
        return {};
      }
      LOG_ERROR("failed to refresh name for alter table schema", K(ret));
      CheckRollbackRefresh result{};
      result.code = ret;
      return result;
    }
    const auto &constraint = **argument.alter_table_schema_.constraint_begin();
    return {OB_SUCCESS, true, {
        {constraint.get_is_modify_enable_flag(), constraint.get_enable_flag()},
        {constraint.get_is_modify_rely_flag(), constraint.get_rely_flag()},
        {constraint.get_is_modify_validate_flag(), constraint.is_validated()}}};
  }

  int drop_added()
  {
    int ret = OB_SUCCESS;
    if (OB_FAIL(task.set_drop_constraint_ddl_stmt_str(argument, allocator))) {
    } else {
      argument.alter_constraint_type_ = ObAlterTableArg::DROP_CONSTRAINT;
    }
    return ret;
  }

  int restore(ConstraintRollbackFlag enabled, ConstraintRollbackFlag relied, ConstraintRollbackFlag validated)
  {
    auto &constraint = **argument.alter_table_schema_.constraint_begin();
    if (enabled.modified) {
      constraint.set_enable_flag(enabled.value);
    }
    if (relied.modified) {
      constraint.set_rely_flag(relied.value);
    }
    if (validated.modified) {
      constraint.set_validate_flag(validated.value ? CST_FK_VALIDATED : CST_FK_NO_VALIDATE);
    }
    constraint.set_need_validate_data(false);
    argument.alter_constraint_type_ = ObAlterTableArg::ALTER_CONSTRAINT_STATE;
    return task.set_alter_constraint_ddl_stmt_str_for_check(argument, allocator);
  }

  int submit()
  {
    int ret = OB_SUCCESS;
    int64_t timeout = 0;
    obcall::ObAlterTableRes result;
    argument.is_inner_ = true;
    argument.is_alter_columns_ = false;
    argument.index_arg_list_.reset();
    argument.foreign_key_arg_list_.reset();
    if (OB_FAIL(ObDDLUtil::get_ddl_rpc_timeout_by_table(
            *GCTX.schema_service_, task.object_id_, timeout))) {
      ret = OB_INVALID_ARGUMENT;
    } else if (OB_FAIL(share::local_ddl_serial_call([&] {
        return ::oceanbase::share::server_service<ObLocalManagementService>()->alter_table(argument, result);
      }))) {
      if (OB_TABLE_NOT_EXIST == ret || OB_ERR_CANT_DROP_FIELD_OR_KEY == ret || OB_ERR_CONTRAINT_NOT_FOUND == ret) {
        ret = OB_SUCCESS;
      }
    }
    return ret;
  }
};

int32_t prepare_check_rollback(CheckRollbackWriter &writer, bool added) noexcept
{
  return writer.prepare(added);
}

CheckRollbackRefresh refresh_check_rollback(CheckRollbackWriter &writer) noexcept
{
  return writer.refresh();
}

int32_t drop_added_check_rollback(CheckRollbackWriter &writer) noexcept
{
  return writer.drop_added();
}

int32_t restore_check_rollback(
    CheckRollbackWriter &writer, ConstraintRollbackFlag enabled, ConstraintRollbackFlag relied, ConstraintRollbackFlag validated) noexcept
{
  return writer.restore(enabled, relied, validated);
}

void before_submit_check_rollback(CheckRollbackWriter &) noexcept
{
  DEBUG_SYNC(CONSTRAINT_ROLLBACK_FAILED_CHECK_CONSTRAINT_BEFORE_ALTER_TABLE);
}

int32_t submit_check_rollback(CheckRollbackWriter &writer) noexcept
{
  return writer.submit();
}
} // namespace oceanbase::sql::command

int ObConstraintTask::rollback_failed_check_constraint()
{
  int ret = OB_SUCCESS;
  ObArenaAllocator allocator(lib::ObLabel("ConstraiTask"));
  SMART_VAR(ObAlterTableArg, alter_table_arg) {
    oceanbase::sql::command::CheckRollbackWriter writer{*this, alter_table_arg, allocator};
    ret = oceanbase::sql::command::execute_check_rollback(writer,
        ObAlterTableArg::ADD_CONSTRAINT == alter_table_arg_.alter_constraint_type_, is_table_hidden_);
    if (OB_NO_NEED_UPDATE == ret) {
      ret = OB_SUCCESS;
    }
    if (OB_SUCC(ret)) {
      LOG_INFO("rollback failed check constraint successfully", K(alter_table_arg));
    }
  }
  return ret;
}

namespace oceanbase::sql::command
{
struct ForeignKeyValidationRollback
{
  ForeignKeyValidationPublisher update;
  obcall::ObDropForeignKeyArg &drop_argument;
};

static int render_foreign_key_rollback(
    obcall::ObAlterTableArg &alter_table_arg,
    common::ObIAllocator &allocator)
{
  int ret = OB_SUCCESS;
  AlterTableSchema &alter_table_schema = alter_table_arg.alter_table_schema_;
  ObString cst_name;
  char *buf = NULL;
  int64_t buf_len = OB_MAX_SQL_LENGTH;
  int64_t pos = 0;
  obcall::ObCreateForeignKeyArg fk_arg = alter_table_arg.foreign_key_arg_list_.at(0);
  cst_name = fk_arg.foreign_key_name_;
  if (OB_FAIL(ret)) {
  } else if (cst_name.empty()) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(buf = static_cast<char *>(allocator.alloc(buf_len)))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos,
                     "ALTER TABLE \"%.*s\".\"%.*s\" MODIFY CONSTRAINT %.*s ",
                     alter_table_schema.get_origin_database_name().length(),
                     alter_table_schema.get_origin_database_name().ptr(),
                     alter_table_schema.get_origin_table_name().length(),
                     alter_table_schema.get_origin_table_name().ptr(),
                     cst_name.length(), cst_name.ptr()))) {
  } else if (fk_arg.is_modify_rely_flag_
             && OB_FAIL(databuff_printf(buf, buf_len, pos,
                 fk_arg.rely_flag_ ? "RELY ":"NORELY "))) {
    LOG_WARN("fail to print rely flag for rollback", K(ret));
  } else if (fk_arg.is_modify_enable_flag_
             && OB_FAIL(databuff_printf(buf, buf_len, pos,
                 fk_arg.enable_flag_ ? "ENABLE ":"DISABLE "))) {
    LOG_WARN("fail to print enable flag for rollback", K(ret));
  } else if (fk_arg.is_modify_validate_flag_
             && OB_FAIL(databuff_printf(buf, buf_len, pos,
                 CST_FK_VALIDATED == fk_arg.validate_flag_ ? "VALIDATE ":"NOVALIDATE "))) {
    LOG_WARN("fail to print enable flag for rollback", K(ret));
  } else {
    alter_table_arg.ddl_stmt_str_.assign_ptr(buf, static_cast<int32_t>(pos));
  }

  return ret;
}

int32_t copy_foreign_key_validation_rollback(ForeignKeyValidationRollback &rollback) noexcept
{
  const auto copy = prepare_foreign_key_publication(rollback.update);
  if (copy.code == OB_SUCCESS) {
    rollback.update.argument.based_schema_object_infos_.reset();
  }
  return copy.code;
}

ForeignKeyRollbackRefresh refresh_foreign_key_rollback_name(ForeignKeyValidationRollback &rollback) noexcept
{
  const int ret = refresh_foreign_key_publication_name(rollback.update);
  if (ret == OB_TABLE_NOT_EXIST || ret == OB_ERR_CONTRAINT_NOT_FOUND) {
    return {OB_SUCCESS, false};
  }
  if (ret != OB_SUCCESS) {
    LOG_ERROR("failed to refresh name for alter table schema", K(ret));
  }
  return {ret, ret == OB_SUCCESS};
}

ConstraintRollbackState read_foreign_key_rollback_state(const ForeignKeyValidationRollback &rollback) noexcept
{
  const auto &original = rollback.update.source.foreign_key_arg_list_.at(0);
  const auto &argument = rollback.update.argument.foreign_key_arg_list_.at(0);
  return {{argument.is_modify_enable_flag_, original.enable_flag_},
      {argument.is_modify_rely_flag_, original.rely_flag_},
      {argument.is_modify_validate_flag_, original.validate_flag_ == CST_FK_VALIDATED}};
}

int32_t prepare_foreign_key_rollback_drop(ForeignKeyValidationRollback &rollback) noexcept
{
  auto &argument = rollback.update.argument;
  auto &drop = rollback.drop_argument;
  drop.index_action_type_ = obcall::ObIndexArg::DROP_FOREIGN_KEY;
  drop.foreign_key_name_ = argument.foreign_key_arg_list_.at(0).foreign_key_name_;
  argument.index_arg_list_.reset();
  const int ret = argument.index_arg_list_.push_back(&drop);
  if (ret == OB_SUCCESS) {
    argument.ddl_stmt_str_.reset();
    argument.foreign_key_arg_list_.reset();
  }
  return ret;
}

int32_t restore_foreign_key_rollback_flags(
    ForeignKeyValidationRollback &rollback, ConstraintRollbackFlag enabled,
    ConstraintRollbackFlag relied, ConstraintRollbackFlag validated) noexcept
{
  auto &argument = rollback.update.argument;
  auto &key = argument.foreign_key_arg_list_.at(0);
  if (enabled.modified) {
    key.enable_flag_ = enabled.value;
  }
  if (relied.modified) {
    key.rely_flag_ = relied.value;
  }
  if (validated.modified) {
    key.validate_flag_ = validated.value ? CST_FK_VALIDATED : CST_FK_NO_VALIDATE;
  }
  argument.index_arg_list_.reset();
  return render_foreign_key_rollback(argument, rollback.update.allocator);
}

void before_foreign_key_rollback_timeout(const ForeignKeyValidationRollback &) noexcept
{
  DEBUG_SYNC(CONSTRAINT_ROLLBACK_FAILED_FK_BEFORE_ALTER_TABLE);
}

int32_t prepare_foreign_key_rollback_timeout(const ForeignKeyValidationRollback &rollback) noexcept
{
  return prepare_foreign_key_publication_timeout(rollback.update);
}

void mark_foreign_key_rollback_internal(ForeignKeyValidationRollback &rollback) noexcept
{
  rollback.update.argument.is_inner_ = true;
}
} // namespace oceanbase::sql::command

int ObConstraintTask::rollback_failed_foreign_key()
{
  using namespace oceanbase::sql::command;
  int ret = OB_SUCCESS;
  const bool added = !alter_table_arg_.foreign_key_arg_list_.at(0).is_modify_fk_state_;
  ObArenaAllocator allocator(lib::ObLabel("ConstraiTask"));
  obcall::ObDropForeignKeyArg drop_foreign_key_arg;
  SMART_VAR(ObAlterTableArg, alter_table_arg) {
    ForeignKeyValidationRollback rollback{
        {alter_table_arg_, alter_table_arg, allocator, object_id_, target_object_id_}, drop_foreign_key_arg};
    ret = prepare_foreign_key_validation_rollback(rollback, added, is_table_hidden_);
    if (OB_NO_NEED_UPDATE == ret) {
      ret = OB_SUCCESS;
    }
    if (OB_SUCC(ret)) {
      LOG_INFO("prepared failed foreign key rollback", K(alter_table_arg));
    }
  }
  return ret;
}

int ObConstraintTask::rollback_failed_add_not_null_columns()
{
  int ret = OB_SUCCESS;
  ObString cst_name;
  char *buf = NULL;
  int64_t buf_len = OB_MAX_SQL_LENGTH;
  int64_t pos = 0;
  bool first_alter_clause = true;
  ObArenaAllocator allocator(lib::ObLabel("ConstraiTask"));
  SMART_VAR(ObAlterTableArg, alter_table_arg) {
    if (OB_FAIL(deep_copy_table_arg(allocator, alter_table_arg_, alter_table_arg))) {
    } else if (OB_ISNULL(buf = static_cast<char *>(allocator.alloc(buf_len)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_FAIL(databuff_printf(buf, buf_len, pos,
            "ALTER TABLE \"%.*s\".\"%.*s\" ",
            alter_table_arg.alter_table_schema_.get_origin_database_name().length(),
            alter_table_arg.alter_table_schema_.get_origin_database_name().ptr(),
            alter_table_arg.alter_table_schema_.get_origin_table_name().length(),
            alter_table_arg.alter_table_schema_.get_origin_table_name().ptr()))) {
    }
    for (ObTableSchema::const_column_iterator col_iter = alter_table_arg.alter_table_schema_.column_begin();
        OB_SUCC(ret) && col_iter != alter_table_arg.alter_table_schema_.column_end(); col_iter++) {
      AlterColumnSchema *alter_col_schema = static_cast<AlterColumnSchema *>(*col_iter);
      if (OB_DDL_ADD_COLUMN == alter_col_schema->alter_type_) {
        const ObString col_name = alter_col_schema->get_column_name();
        if (OB_UNLIKELY(col_name.empty())) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(databuff_printf(buf, buf_len, pos,
                first_alter_clause ? "DROP COLUMN \"%.*s\"" : ", DROP COLUMN \"%.*s\"",
                col_name.length(), col_name.ptr()))) {
        } else {
          first_alter_clause = false;
        }
      } else {
        LOG_ERROR("unexpected alter column type", KPC(alter_col_schema));
      }
    }
    if (OB_SUCC(ret)) {
      int64_t rpc_timeout = 0;
      int64_t tablet_count = 0;
      obcall::ObAlterTableRes tmp_res;
      ObSArray<uint64_t> objs;
      alter_table_arg.ddl_stmt_str_.assign_ptr(buf, static_cast<int32_t>(pos));
      alter_table_arg.alter_table_schema_.alter_type_ = OB_DDL_DROP_COLUMN;
      alter_table_arg.alter_constraint_type_ = obcall::ObAlterTableArg::DROP_CONSTRAINT;
      alter_table_arg.ddl_task_type_ = share::DELETE_COLUMN_FROM_SCHEMA;
      alter_table_arg.index_arg_list_.reset();
      alter_table_arg.foreign_key_arg_list_.reset();
      alter_table_arg.based_schema_object_infos_.reset();

      AlterColumnSchema *col_schema = NULL;
      for (int64_t i = 0; i < alter_table_arg.alter_table_schema_.get_column_count() && OB_SUCC(ret); i++) {
        if (OB_ISNULL(col_schema = static_cast<AlterColumnSchema *>(
                alter_table_arg.alter_table_schema_.get_column_schema_by_idx(i)))) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          col_schema->alter_type_ = OB_DDL_DROP_COLUMN;
          col_schema->origin_column_name_.assign_ptr(col_schema->get_column_name(),
              col_schema->get_column_name_str().length());
        }
      }
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(ObDDLUtil::get_ddl_rpc_timeout_by_table(
                     *GCTX.schema_service_, object_id_, rpc_timeout))) {
        ret = OB_INVALID_ARGUMENT;
      } else if (OB_FAIL(share::local_ddl_serial_call([&]{ return ::oceanbase::share::server_service<::oceanbase::rootserver::ObLocalManagementService>()->            execute_ddl_task(alter_table_arg, objs); }))) {
        if (OB_TABLE_NOT_EXIST == ret || OB_ERR_CANT_DROP_FIELD_OR_KEY == ret) {
          ret = OB_SUCCESS;
        }
      }
    }
  }
  return ret;
}

int ObConstraintTask::set_drop_constraint_ddl_stmt_str(
    obcall::ObAlterTableArg &alter_table_arg,
    common::ObIAllocator &allocator)
{
  int ret = OB_SUCCESS;
  AlterTableSchema &alter_table_schema = alter_table_arg.alter_table_schema_;
  ObString cst_name;
  char *buf = NULL;
  int64_t buf_len = OB_MAX_SQL_LENGTH;
  int64_t pos = 0;
  bool is_check_constraint = false;

  if (obcall::ObAlterTableArg::ADD_CONSTRAINT == alter_table_arg.alter_constraint_type_) {
    ObTableSchema::const_constraint_iterator iter = alter_table_arg.alter_table_schema_.constraint_begin();
    cst_name = (*iter)->get_constraint_name_str();
    is_check_constraint = true;
  } else if (1 == alter_table_arg.foreign_key_arg_list_.count()) {
    obcall::ObCreateForeignKeyArg fk_arg = alter_table_arg.foreign_key_arg_list_.at(0);
    cst_name = fk_arg.foreign_key_name_;
    is_check_constraint = false;
  }
  if (OB_FAIL(ret)) {
  } else if (cst_name.empty()) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(buf = static_cast<char *>(allocator.alloc(buf_len)))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    if (is_check_constraint) {
      if (OB_FAIL(databuff_printf(buf, buf_len, pos,
              "ALTER TABLE `%.*s`.`%.*s` DROP CHECK (`%.*s`)",
              alter_table_schema.get_origin_database_name().length(),
              alter_table_schema.get_origin_database_name().ptr(),
              alter_table_schema.get_origin_table_name().length(),
              alter_table_schema.get_origin_table_name().ptr(),
              cst_name.length(), cst_name.ptr()))) {
      }
    } else {
      if (OB_FAIL(databuff_printf(buf, buf_len, pos,
              "ALTER TABLE `%.*s`.`%.*s` DROP FOREIGN KEY `%.*s`",
              alter_table_schema.get_origin_database_name().length(),
              alter_table_schema.get_origin_database_name().ptr(),
              alter_table_schema.get_origin_table_name().length(),
              alter_table_schema.get_origin_table_name().ptr(),
              cst_name.length(), cst_name.ptr()))) {
      }
    }
    if (OB_SUCC(ret)) {
      alter_table_arg.ddl_stmt_str_.assign_ptr(buf, static_cast<int32_t>(pos));
    }
  }

  return ret;
}

int ObConstraintTask::set_alter_constraint_ddl_stmt_str_for_check(
    obcall::ObAlterTableArg &alter_table_arg,
    common::ObIAllocator &allocator)
{
  int ret = OB_SUCCESS;
  AlterTableSchema &alter_table_schema = alter_table_arg.alter_table_schema_;
  ObString cst_name;
  char *buf = NULL;
  int64_t buf_len = OB_MAX_SQL_LENGTH;
  int64_t pos = 0;
  ObTableSchema::const_constraint_iterator iter = alter_table_arg.alter_table_schema_.constraint_begin();
  cst_name = (*iter)->get_constraint_name_str();
  if (OB_FAIL(ret)) {
  } else if (cst_name.empty()) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(buf = static_cast<char *>(allocator.alloc(buf_len)))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos,
                     "ALTER TABLE \"%.*s\".\"%.*s\" MODIFY CONSTRAINT %.*s ",
                     alter_table_schema.get_origin_database_name().length(),
                     alter_table_schema.get_origin_database_name().ptr(),
                     alter_table_schema.get_origin_table_name().length(),
                     alter_table_schema.get_origin_table_name().ptr(),
                     cst_name.length(), cst_name.ptr()))) {
  } else if ((*iter)->get_is_modify_rely_flag()
             && OB_FAIL(databuff_printf(buf, buf_len, pos,
                (*iter)->get_rely_flag() ? "RELY ":"NORELY "))) {
    LOG_WARN("fail to print rely flag for rollback", K(ret));
  } else if ((*iter)->get_is_modify_enable_flag()
             && OB_FAIL(databuff_printf(buf, buf_len, pos,
                (*iter)->get_enable_flag() ? "ENABLE ":"DISABLE "))) {
    LOG_WARN("fail to print enable flag for rollback", K(ret));
  } else if ((*iter)->get_is_modify_validate_flag()
             && OB_FAIL(databuff_printf(buf, buf_len, pos,
                (*iter)->get_validate_flag() ? "VALIDATE ":"NOVALIDATE "))) {
    LOG_WARN("fail to print enable flag for rollback", K(ret));
  } else {
    alter_table_arg.ddl_stmt_str_.assign_ptr(buf, static_cast<int32_t>(pos));
  }
  return ret;
}

namespace oceanbase::sql::command
{
struct ConstraintLifecycle
{
  ObConstraintTask &task;

  int refresh_status() { return task.refresh_status(); }
  int refresh_schema() { return task.refresh_schema_version(); }
  void stop_retrying() { task.need_retry_ = false; }
  int wait() { return task.wait_trans_end(); }
  int validate() { return task.validate_constraint_valid(); }
  int fail() { return task.fail(); }
  int succeed() { return task.succ(); }

  ConstraintSourceTable source() const
  {
    ObSchemaGetterGuard guard;
    bool exists = false;
    int ret = GCTX.schema_service_->get_runtime_schema_guard(guard);
    if (ret == OB_SUCCESS) {
      ret = guard.check_table_exist(task.object_id_, exists);
    }
    return {ret, exists};
  }

  void mark_catalog_failure(int ret)
  {
    const auto old_status = static_cast<ObDDLTaskStatus>(task.task_status_);
    const auto new_status = ObDDLTaskStatus::FAIL;
    task.switch_status(new_status, false, ret);
    LOG_WARN("switch status to build_failed", K(ret), K(old_status), K(new_status));
  }

  ConstraintLifecycleStage stage() const
  {
    switch (task.task_status_) {
      case WAIT_TRANS_END: return ConstraintLifecycleStage::Wait;
      case CHECK_CONSTRAINT_VALID: return ConstraintLifecycleStage::Validate;
      case SET_CONSTRAINT_VALIDATE: return ConstraintLifecycleStage::Publish;
      case FAIL: return ConstraintLifecycleStage::Failed;
      case SUCCESS: return ConstraintLifecycleStage::Succeeded;
      default: return ConstraintLifecycleStage::Unknown;
    }
  }

  ConstraintValidationRequest publication_kind() const
  {
    return validation_request(task.task_type_);
  }

  int publish(ConstraintValidationRequest kind)
  {
    switch (kind) {
      case ConstraintValidationRequest::Check: return task.set_check_constraint_validated();
      case ConstraintValidationRequest::NotNull: return task.set_new_not_null_column_validate();
      case ConstraintValidationRequest::ForeignKey: return task.set_foreign_key_constraint_validated();
      default: return OB_ERR_UNEXPECTED;
    }
  }

  int finish_publication(int code)
  {
    return task.switch_status(ObDDLTaskStatus::SUCCESS, true, code);
  }
};

bool constraint_schema_service_available(const ConstraintLifecycle &) noexcept
{
  return GCTX.schema_service_ != nullptr;
}

bool constraint_ddl_service_started(const ConstraintLifecycle &) noexcept
{
  return ObDDLServiceLauncher::is_ddl_service_started();
}

void stop_constraint_lifecycle_retry(ConstraintLifecycle &task) noexcept
{
  task.stop_retrying();
}

int32_t refresh_constraint_lifecycle_status(ConstraintLifecycle &task) noexcept
{
  return task.refresh_status();
}

int32_t refresh_constraint_lifecycle_schema(ConstraintLifecycle &task) noexcept
{
  return task.refresh_schema();
}

ConstraintSourceTable read_constraint_source_table(const ConstraintLifecycle &task) noexcept
{
  return task.source();
}

bool may_retry_constraint_catalog(const ConstraintLifecycle &, int32_t code) noexcept
{
  return ObIDDLTask::in_ddl_retry_white_list(code);
}

void mark_constraint_catalog_failure(ConstraintLifecycle &task, int32_t code) noexcept
{
  task.mark_catalog_failure(code);
}

ConstraintLifecycleStage read_constraint_lifecycle_stage(const ConstraintLifecycle &task) noexcept
{
  return task.stage();
}

int32_t run_constraint_wait_stage(ConstraintLifecycle &task) noexcept
{
  return task.wait();
}

int32_t run_constraint_validation_stage(ConstraintLifecycle &task) noexcept
{
  return task.validate();
}

ConstraintValidationRequest read_constraint_publication_kind(const ConstraintLifecycle &task) noexcept
{
  return task.publication_kind();
}

int32_t publish_constraint_stage(ConstraintLifecycle &task, ConstraintValidationRequest kind) noexcept
{
  return task.publish(kind);
}

void after_constraint_publication(const ConstraintLifecycle &) noexcept
{
  DEBUG_SYNC(CONSTRAINT_SET_VALID);
}

int32_t finish_constraint_publication(ConstraintLifecycle &task, int32_t code) noexcept
{
  return task.finish_publication(code);
}

int32_t run_constraint_failure_stage(ConstraintLifecycle &task) noexcept
{
  return task.fail();
}

int32_t run_constraint_success_stage(ConstraintLifecycle &task) noexcept
{
  return task.succeed();
}
} // namespace oceanbase::sql::command

int ObConstraintTask::process()
{
  using namespace oceanbase::sql::command;
  ConstraintLifecycle task{*this};
  const ConstraintLifecycleCodes codes{OB_NOT_INIT, OB_INVALID_ARGUMENT, OB_STATE_NOT_MATCH,
      OB_TABLE_NOT_EXIST, OB_ERR_UNEXPECTED};
  const int ret = advance_constraint_lifecycle(task, is_inited_, codes);
  if (ret != OB_SUCCESS) {
    add_event_info("constraint task process fail");
    LOG_INFO("process constraint task fail", "ddl_event_info", ObDDLEventInfo(GCTX.self_addr()));
  }
  return ret;
}

int ObConstraintTask::update_check_constraint_finish(const int ret_code)
{
  int ret = OB_SUCCESS;
  check_job_ret_code_ = ret_code;
  return ret;
}

int ObConstraintTask::serialize_params_to_message(char *buf, const int64_t buf_len, int64_t &pos) const
{
  return serialize_alter_table_params(alter_table_arg_, buf, buf_len, pos);
}

int ObConstraintTask::deserialize_params_from_message(const char *buf, const int64_t data_len, int64_t &pos)
{
  return deserialize_alter_table_params(allocator_, alter_table_arg_, buf, data_len, pos);
}

int64_t ObConstraintTask::get_serialize_param_size() const
{
  return alter_table_params_size(alter_table_arg_);
}
