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

#define USING_LOG_PREFIX SERVER_OMT
#include "ob_ai_service.h"
#include <cinttypes>
#include "common/rowkey/ob_store_rowkey.h"
#include "observer/ai_service/ob_ai_service_executor.h"
#include "sql/privilege_check/ob_ai_model_priv_util.h"
#include "sql/session/ob_sql_session_info.h"
#include "sql/engine/ob_exec_context.h"
#include "observer/ob_inner_sql_connection.h"
#include "share/schema/ob_schema_getter_guard.h"
#include "share/schema/ob_table_schema.h"
#include "share/schema/ob_schema_utils.h"
#include "share/schema/ob_ai_column_schema.h"
#include "share/inner_table/ob_inner_table_schema_constants.h"
#include "lib/string/ob_sql_string.h"
#include "storage/tablelock/ob_lock_inner_connection_util.h"

using namespace oceanbase::share;
using namespace oceanbase::common;
namespace oceanbase
{
namespace omt
{

namespace
{

static const int64_t AI_WORKER_MAX_RESULT_HEX_BYTES = 32 * 1024 * 1024;
struct ObAIWorkerTaskResult
{
  ObAIWorkerTaskResult()
      : column_id_(OB_INVALID_ID), schema_(NULL), eval_ret_(OB_SUCCESS), result_hex_()
  {}
  uint64_t column_id_;
  const schema::ObAIColumnSchema *schema_;
  int eval_ret_;
  ObString result_hex_;
  TO_STRING_KV(KP_(schema), K_(eval_ret),
               "result_hex_length", result_hex_.length());
};

int append_ai_identifier(ObSqlString &sql, const ObString &identifier)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(sql.append("`"))) {
    LOG_WARN("failed to append identifier prefix", K(ret));
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < identifier.length(); ++i) {
    if ('`' == identifier.ptr()[i]) {
      if (OB_FAIL(sql.append("``"))) {
        LOG_WARN("failed to escape identifier", K(ret), K(identifier));
      }
    } else if (OB_FAIL(sql.append(identifier.ptr() + i, 1))) {
      LOG_WARN("failed to append identifier", K(ret), K(identifier));
    }
  }
  if (OB_SUCC(ret) && OB_FAIL(sql.append("`"))) {
    LOG_WARN("failed to append identifier suffix", K(ret));
  }
  return ret;
}

int append_ai_qualified_table(ObSqlString &sql,
                              const ObString &database_name,
                              const ObString &table_name)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(append_ai_identifier(sql, database_name))) {
    LOG_WARN("failed to append database identifier", K(ret), K(database_name));
  } else if (OB_FAIL(sql.append("."))) {
    LOG_WARN("failed to append qualified table delimiter", K(ret));
  } else if (OB_FAIL(append_ai_identifier(sql, table_name))) {
    LOG_WARN("failed to append table identifier", K(ret), K(table_name));
  }
  return ret;
}

bool is_ai_hex_value(const ObString &value)
{
  bool valid = 0 == value.length() % 2;
  for (int64_t i = 0; valid && i < value.length(); ++i) {
    const char c = value.ptr()[i];
    valid = ('0' <= c && c <= '9')
        || ('a' <= c && c <= 'f')
        || ('A' <= c && c <= 'F');
  }
  return valid;
}

int append_ai_pending_guard(ObSqlString &sql, const schema::ObTableSchema &base_schema,
                              const schema::ObAIColumnSchema &ai_schema, const ObString &request_hex)
{
  int ret = OB_SUCCESS;
  const auto *request_column = base_schema.get_column_schema(ai_schema.get_request_column_id());
  const auto *spec_column = base_schema.get_column_schema(ai_schema.get_result_spec_column_id());
  const auto *state_column = base_schema.get_column_schema(ai_schema.get_state_column_id());
  if (OB_ISNULL(request_column) || OB_ISNULL(spec_column)
      || OB_ISNULL(state_column)) {
    ret = OB_ERR_UNEXPECTED;
    LOG_WARN("AI pending guard metadata is missing", K(ret), K(ai_schema.get_column_id()));
  } else if (OB_FAIL(append_ai_identifier(
                 sql, request_column->get_column_name_str()))) {
    LOG_WARN("failed to append AI pending request guard", K(ret));
  } else if (OB_FAIL(sql.append_fmt(
                 " = X'%.*s' AND ", request_hex.length(),
                 request_hex.ptr()))) {
    LOG_WARN("failed to append AI pending request id", K(ret));
  } else if (OB_FAIL(append_ai_identifier(
                 sql, spec_column->get_column_name_str()))) {
    LOG_WARN("failed to append AI pending spec guard", K(ret));
  } else if (OB_FAIL(sql.append_fmt(
                 " = %ld AND ", ai_schema.get_spec_version()))) {
    LOG_WARN("failed to append AI pending spec version", K(ret));
  } else if (OB_FAIL(append_ai_identifier(
                 sql, state_column->get_column_name_str()))) {
    LOG_WARN("failed to append AI pending state guard", K(ret));
  } else if (OB_FAIL(sql.append_fmt(
                 " = %d",
                 static_cast<int>(schema::AI_COLUMN_VALUE_STATE_PENDING)))) {
    LOG_WARN("failed to append AI pending pending state", K(ret));
  }
  return ret;
}

int evaluate_ai_task(observer::ObInnerSQLConnection &conn,
                     ObIAllocator &allocator,
                     const schema::ObDatabaseSchema &database_schema,
                     const schema::ObTableSchema &base_schema,
                     const ObString &rowkey_predicate,
                     const ObString &request_hex,
                     ObAIWorkerTaskResult &task,
                     bool &stale)
{
  int ret = OB_SUCCESS;
  ObSqlString sql;
  stale = false;
  if (OB_ISNULL(task.schema_)) {
    ret = OB_INVALID_ARGUMENT;
  }
  if (OB_SUCC(ret) && task.schema_->get_normalized_expr().empty()) {
    ret = OB_ERR_UNEXPECTED;
    LOG_WARN("AI column expression is empty", K(ret), KPC(task.schema_));
  } else if (OB_SUCC(ret)
             && OB_FAIL(sql.append_fmt(
                    "SELECT HEX((%.*s)) AS __ai_result FROM ",
                    task.schema_->get_normalized_expr().length(),
                    task.schema_->get_normalized_expr().ptr()))) {
    LOG_WARN("failed to append AI expression", K(ret), KPC(task.schema_));
  } else if (OB_SUCC(ret)
             && OB_FAIL(append_ai_qualified_table(
                    sql, database_schema.get_database_name_str(),
                    base_schema.get_table_name_str()))) {
    LOG_WARN("failed to append AI base table", K(ret));
  } else if (OB_SUCC(ret)
             && OB_FAIL(sql.append_fmt(" WHERE %.*s AND ",
                                      rowkey_predicate.length(),
                                      rowkey_predicate.ptr()))) {
    LOG_WARN("failed to append AI evaluation rowkey", K(ret));
  } else if (OB_SUCC(ret)
             && OB_FAIL(append_ai_pending_guard(sql, base_schema, *task.schema_, request_hex))) {
    LOG_WARN("failed to append AI evaluation guard", K(ret));
  } else if (OB_SUCC(ret) && OB_FAIL(sql.append(" LIMIT 1"))) {
    LOG_WARN("failed to finish AI evaluation SQL", K(ret));
  }

  if (OB_SUCC(ret)) {
    ObISQLClient::ReadResult read_result;
    sqlclient::ObMySQLResult *result = NULL;
    sql::ObSQLSessionInfo &session = conn.get_session();
    session.set_table_name_hidden(false);
    session.set_sql_mode(task.schema_->get_sql_mode());
    if (!task.schema_->get_time_zone().empty()
        && OB_FAIL(conn.set_session_variable(
               ObString::make_string("time_zone"),
               task.schema_->get_time_zone()))) {
      LOG_WARN("failed to restore AI expression time zone", K(ret),
               K(task.schema_->get_time_zone()));
    } else if (OB_FAIL(conn.execute_read(sql.string(), read_result))) {
      LOG_WARN("failed to evaluate AI column task", K(ret),
               K(task.schema_->get_table_id()),
               K(task.schema_->get_column_id()));
    } else if (OB_ISNULL(result = read_result.get_result())) {
      ret = OB_ERR_UNEXPECTED;
      LOG_WARN("AI evaluation result is null", K(ret));
    } else if (OB_FAIL(result->next())) {
      if (OB_ITER_END == ret) {
        ret = OB_SUCCESS;
        stale = true;
      } else {
        LOG_WARN("failed to read AI evaluation result", K(ret));
      }
    } else {
      ObString result_hex;
      if (OB_FAIL(result->get_varchar("__ai_result", result_hex))) {
        LOG_WARN("failed to read AI result", K(ret));
      } else if (!is_ai_hex_value(result_hex)) {
        ret = OB_ERR_UNEXPECTED;
        LOG_WARN("AI result is not valid hex", K(ret), K(result_hex.length()));
      } else if (result_hex.length() > AI_WORKER_MAX_RESULT_HEX_BYTES) {
        ret = OB_SIZE_OVERFLOW;
        LOG_WARN("AI result exceeds the per-value memory limit", KR(ret), K(result_hex.length()));
      } else if (OB_FAIL(ob_write_string(
                     allocator, result_hex, task.result_hex_))) {
        LOG_WARN("failed to copy AI result", K(ret), K(result_hex.length()));
      }
    }
  }
  return ret;
}

// Lock the base row and select only derivations that still belong to this
// request. This keeps a single UPDATE for triggers, constraints and indexes.
int select_current_ai_tasks(observer::ObInnerSQLConnection &conn,
                            const schema::ObDatabaseSchema &database_schema,
                            const schema::ObTableSchema &base_schema,
                            const ObString &rowkey_predicate,
                            const ObString &request_hex,
                            ObIArray<const ObAIWorkerTaskResult *> &current)
{
  int ret = OB_SUCCESS;
  ObSqlString sql;
  OZ(sql.append("SELECT "));
  for (int64_t i = 0; OB_SUCC(ret) && i < current.count(); ++i) {
    OZ(sql.append(i > 0 ? ", IFNULL(" : "IFNULL("));
    OZ(append_ai_pending_guard(sql, base_schema, *current.at(i)->schema_, request_hex));
    OZ(sql.append(", 0)"));
  }
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(sql.append(" FROM "))) {
  } else if (OB_FAIL(append_ai_qualified_table(sql, database_schema.get_database_name_str(),
                                               base_schema.get_table_name_str()))) {
  } else if (OB_FAIL(sql.append_fmt(" WHERE %.*s FOR UPDATE", rowkey_predicate.length(), rowkey_predicate.ptr()))) {
  } else {
    ObISQLClient::ReadResult rows;
    sqlclient::ObMySQLResult *result = nullptr;
    if (OB_FAIL(conn.execute_read(sql.string(), rows))) {
    } else if (OB_ISNULL(result = rows.get_result())) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(result->next())) {
      if (OB_ITER_END == ret) {
        current.reset();
        ret = OB_SUCCESS;
      }
    } else {
      int64_t kept = 0;
      for (int64_t i = 0; OB_SUCC(ret) && i < current.count(); ++i) {
        int64_t matches = 0;
        if (OB_FAIL(result->get_int(i, matches))) {
        } else if (matches != 0) {
          current.at(kept++) = current.at(i);
        }
      }
      while (current.count() > kept) {
        current.pop_back();
      }
    }
  }
  return ret;
}

int update_ai_result(observer::ObInnerSQLConnection &conn,
                      const schema::ObDatabaseSchema &database_schema,
                      const schema::ObTableSchema &base_schema,
                      const ObString &rowkey_predicate,
                      const ObAIWorkerTaskResult &task,
                      bool &conversion_failed)
{
  int ret = OB_SUCCESS;
  int64_t base_affected_rows = 0;
  ObSqlString update_sql;
  conversion_failed = false;
  if (OB_FAIL(update_sql.append("UPDATE "))) {
    LOG_WARN("failed to start AI writeback SQL", K(ret));
  } else if (OB_FAIL(append_ai_qualified_table(
                 update_sql, database_schema.get_database_name_str(),
                 base_schema.get_table_name_str()))) {
    LOG_WARN("failed to append AI writeback base table", K(ret));
  } else if (OB_FAIL(update_sql.append(" SET "))) {
    LOG_WARN("failed to append AI writeback SET", K(ret));
  }
  if (OB_SUCC(ret)) {
    const schema::ObColumnSchemaV2 *result_column = OB_ISNULL(task.schema_)
        ? NULL : base_schema.get_column_schema(task.schema_->get_column_id());
    const schema::ObColumnSchemaV2 *state_column = OB_ISNULL(task.schema_)
        ? NULL : base_schema.get_column_schema(task.schema_->get_state_column_id());
    if (OB_ISNULL(result_column) || OB_ISNULL(state_column)) {
      ret = OB_ERR_UNEXPECTED;
      LOG_WARN("AI writeback column metadata is missing", K(ret));
    } else if (OB_FAIL(append_ai_identifier(
                   update_sql, result_column->get_column_name_str()))) {
      LOG_WARN("failed to append AI result column", K(ret));
    } else if (OB_SUCCESS == task.eval_ret_
               && OB_FAIL(update_sql.append_fmt(
                      " = CONVERT(X'%.*s' USING utf8mb4), ",
                      task.result_hex_.length(), task.result_hex_.ptr()))) {
      LOG_WARN("failed to append AI result value", K(ret));
    } else if (OB_SUCCESS != task.eval_ret_
               && OB_FAIL(update_sql.append(" = NULL, "))) {
      LOG_WARN("failed to append terminal AI null result", K(ret));
    } else if (OB_FAIL(append_ai_identifier(
                   update_sql, state_column->get_column_name_str()))) {
      LOG_WARN("failed to append AI value state column", K(ret));
    } else {
      const schema::ObAIColumnValueState value_state =
          OB_SUCCESS == task.eval_ret_ ? schema::AI_COLUMN_VALUE_STATE_READY
                                       : schema::AI_COLUMN_VALUE_STATE_FAILED;
      if (OB_FAIL(update_sql.append_fmt(
              " = %d", static_cast<int>(value_state)))) {
        LOG_WARN("failed to append AI value state", K(ret));
      }
    }
  }
  if (OB_SUCC(ret)
      && OB_FAIL(update_sql.append_fmt(" WHERE %.*s",
                                      rowkey_predicate.length(),
                                      rowkey_predicate.ptr()))) {
    LOG_WARN("failed to append AI writeback rowkey", K(ret));
  }
  if (OB_SUCC(ret) && OB_FAIL(conn.execute_write(update_sql.string(), base_affected_rows))) {
    conversion_failed = ret == OB_ERR_DATA_TOO_LONG || ret == OB_DATA_OUT_OF_RANGE
        || ret == OB_ERR_TRUNCATED_WRONG_VALUE_FOR_FIELD || ret == OB_ERR_TRUNCATED_WRONG_VALUE
        || ret == OB_ERR_DATA_TRUNCATED || ret == OB_ERR_INCORRECT_STRING_VALUE
        || ret == OB_ERR_INVALID_JSON_TEXT || ret == OB_ERR_INVALID_VECTOR_DIM
        || ret == OB_INVALID_NUMERIC || ret == OB_INVALID_DATE_VALUE || ret == OB_INVALID_DATE_FORMAT;
    LOG_WARN("failed to publish AI result", K(ret), K(task.column_id_));
  } else if (OB_SUCC(ret) && base_affected_rows != 1) {
    ret = OB_EAGAIN;
  }
  return ret;
}

// Lock the persisted definition in the writeback transaction. A concurrent
// redefinition updates this same row, so its commit orders publication.
// Like ALTER, acquire the base table lock before touching its AI metadata.
int lock_ai_definition(observer::ObInnerSQLConnection &conn,
                       const schema::ObAIColumnSchema &definition, bool &current)
{
  int ret = OB_SUCCESS;
  ObSqlString sql;
  ObISQLClient::ReadResult rows;
  sqlclient::ObMySQLResult *result = nullptr;
  int64_t version = 0;
  current = false;
  using namespace transaction::tablelock;
  if (OB_FAIL(ObInnerConnectionLockUtil::lock_table(
          definition.get_table_id(), ROW_EXCLUSIVE, 0 /* try lock */, &conn))) {
    if (ret == OB_TABLE_NOT_EXIST) {
      ret = OB_SUCCESS;
    }
  } else if (OB_FAIL(sql.assign_fmt("SELECT spec_version FROM oceanbase.%s WHERE table_id = %lu"
                             " AND column_id = %lu FOR UPDATE", OB_ALL_AI_COLUMN_TNAME,
                             schema::ObSchemaUtils::get_extract_schema_id(definition.get_table_id()),
                             definition.get_column_id()))) {
  } else if (OB_FAIL(conn.execute_read(sql.string(), rows))) {
  } else if (OB_ISNULL(result = rows.get_result())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(result->next())) {
    if (OB_ITER_END == ret) {
      ret = OB_SUCCESS;
    }
  } else if (OB_FAIL(result->get_int("spec_version", version))) {
  } else {
    current = version == definition.get_spec_version();
  }
  return ret;
}

// The caller owns the transaction so publication can share a commit with its checkpoint.
int publish_ai_results(observer::ObInnerSQLConnection &conn,
                       const schema::ObDatabaseSchema &database_schema,
                       const schema::ObTableSchema &base_schema,
                       const ObString &rowkey_predicate,
                       const ObString &request_hex,
                       const ObIArray<ObAIWorkerTaskResult> &tasks,
                       ObIArray<const ObAIWorkerTaskResult *> &current)
{
  int ret = OB_SUCCESS;
  current.reset();
  if (!server_is_write_enabled() || !is_primary_role(server_role())) {
    return OB_NOT_MASTER;
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < tasks.count(); ++i) {
    const ObAIWorkerTaskResult &task = tasks.at(i);
    bool active = false;
    if (OB_FAIL(lock_ai_definition(conn, *task.schema_, active))) {
      LOG_WARN("failed to lock AI definition", K(ret), K(task.column_id_));
    } else if (active && OB_FAIL(current.push_back(&task))) {
    }
  }
  conn.get_session().set_table_name_hidden(false);
  if (OB_SUCC(ret) && !current.empty()
      && OB_FAIL(select_current_ai_tasks(conn, database_schema, base_schema, rowkey_predicate,
                                         request_hex, current))) {
    LOG_WARN("failed to verify AI request on the base row", K(ret), K(base_schema.get_table_id()));
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < current.count(); ++i) {
    ObAIWorkerTaskResult task = *current.at(i);
    bool conversion_failed = false;
    if (OB_FAIL(update_ai_result(conn, database_schema, base_schema, rowkey_predicate,
                                 task, conversion_failed))
        && conversion_failed && task.eval_ret_ == OB_SUCCESS) {
      // The row and definition remain locked. Publish FAILED in the same transaction.
      task.eval_ret_ = ret;
      ret = update_ai_result(conn, database_schema, base_schema, rowkey_predicate,
                             task, conversion_failed);
    }
  }
  return ret;
}

int configure_ai_session(observer::ObInnerSQLConnection &conn,
                         const schema::ObDatabaseSchema &database,
                         const schema::ObAIColumnSchema &definition)
{
  int ret = OB_SUCCESS;
  auto &session = conn.get_session();
  session.set_table_name_hidden(false);
  session.set_sql_mode(definition.get_sql_mode());
  if (OB_FAIL(session.set_default_database(database.get_database_name_str()))) {
  } else if (!definition.get_time_zone().empty()
             && OB_FAIL(conn.set_session_variable(ObString::make_string("time_zone"), definition.get_time_zone()))) {
  }
  return ret;
}

int prepare_ai_key_predicate(sql::ObSQLSessionInfo &session, const schema::ObTableSchema &table,
                             const ObStoreRowkey &key, ObIAllocator &allocator,
                             ObSqlString &predicate)
{
  int ret = OB_SUCCESS;
  if (key.get_obj_cnt() == 0 || key.get_obj_cnt() != table.get_rowkey_info().get_size()) {
    return OB_SCHEMA_ERROR;
  }
  ObObjPrintParams params = CREATE_OBJ_PRINT_PARAM(&session);
  params.need_cast_expr_ = true;
  // Row keys are data even when the definition uses NO_BACKSLASH_ESCAPES.
  params.character_hex_safe_represent_ = true;
  for (int64_t i = 0; OB_SUCC(ret) && i < key.get_obj_cnt(); ++i) {
    uint64_t column_id = OB_INVALID_ID;
    const schema::ObColumnSchemaV2 *column = nullptr;
    int64_t length = 128;
    char *literal = nullptr;
    int64_t pos = 0;
    if (OB_FAIL(table.get_rowkey_info().get_column_id(i, column_id))) {
    } else if (OB_ISNULL(column = table.get_column_schema(column_id))) {
      ret = OB_SCHEMA_ERROR;
    } else if (OB_ISNULL(literal = static_cast<char *>(allocator.alloc(length)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_FAIL(key.get_obj_ptr()[i].print_sql_literal(literal, length, pos, allocator, params))) {
    } else if (i > 0 && OB_FAIL(predicate.append(" AND "))) {
    } else if (OB_FAIL(append_ai_identifier(predicate, column->get_column_name_str()))) {
    } else if (OB_FAIL(predicate.append(" = "))) {
    } else if (OB_FAIL(predicate.append(literal, pos))) {
    }
  }
  return ret;
}

} // namespace

int evaluate_ai_column_change(observer::ObInnerSQLConnection &conn,
                              const schema::ObDatabaseSchema &database,
                              const schema::ObTableSchema &table,
                              const schema::ObAIColumnSchema &definition,
                              const ObStoreRowkey &rowkey, ObIAllocator &allocator,
                              AIColumnResult &result, bool &publish)
{
  int ret = OB_SUCCESS;
  publish = false;
  ObArenaAllocator scratch("AIColumnKey");
  ObSqlString predicate;
  ObSqlString query;
  ObString request;
  const auto *request_column = table.get_column_schema(definition.get_request_column_id());
  const auto *state_column = table.get_column_schema(definition.get_state_column_id());
  const auto *spec_column = table.get_column_schema(definition.get_result_spec_column_id());
  if (!server_is_write_enabled() || !is_primary_role(server_role())) {
    ret = OB_NOT_MASTER;
  } else if (OB_ISNULL(request_column) || OB_ISNULL(state_column) || OB_ISNULL(spec_column)) {
    ret = OB_SCHEMA_ERROR;
  } else if (OB_FAIL(configure_ai_session(conn, database, definition))) {
  } else if (OB_FAIL(prepare_ai_key_predicate(conn.get_session(), table, rowkey, scratch, predicate))) {
  } else if (OB_FAIL(query.append("SELECT HEX("))) {
  } else if (OB_FAIL(append_ai_identifier(query, request_column->get_column_name_str()))) {
  } else if (OB_FAIL(query.append(") AS ai_request FROM "))) {
  } else if (OB_FAIL(append_ai_qualified_table(query, database.get_database_name_str(), table.get_table_name_str()))) {
  } else if (OB_FAIL(query.append_fmt(" WHERE %s AND ", predicate.ptr()))) {
  } else if (OB_FAIL(append_ai_identifier(query, state_column->get_column_name_str()))) {
  } else if (OB_FAIL(query.append_fmt(" = %d AND ", static_cast<int>(schema::AI_COLUMN_VALUE_STATE_PENDING)))) {
  } else if (OB_FAIL(append_ai_identifier(query, spec_column->get_column_name_str()))) {
  } else if (OB_FAIL(query.append_fmt(" = %ld", definition.get_spec_version()))) {
  } else {
    ObISQLClient::ReadResult rows;
    sqlclient::ObMySQLResult *reader = nullptr;
    ObString value;
    if (OB_FAIL(conn.execute_read(query.string(), rows))) {
    } else if (OB_ISNULL(reader = rows.get_result())) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(reader->next())) {
      if (ret == OB_ITER_END) {
        ret = OB_SUCCESS;
      }
    } else if (OB_FAIL(reader->get_varchar("ai_request", value))) {
    } else if (value.length() != 32 || !is_ai_hex_value(value)) {
      ret = OB_INVALID_DATA;
    } else if (OB_FAIL(ob_write_string(allocator, value, request))) {
    }
  }
  if (OB_SUCC(ret) && !request.empty()) {
    ObAIWorkerTaskResult task;
    task.schema_ = &definition;
    bool stale = false;
    for (int64_t attempt = 0; OB_SUCC(ret); ++attempt) {
      if (!server_is_write_enabled() || !is_primary_role(server_role())) {
        ret = OB_NOT_MASTER;
      } else {
        task.eval_ret_ = evaluate_ai_task(conn, allocator, database, table, predicate.string(),
                                          request, task, stale);
        if (task.eval_ret_ == OB_ALLOCATE_MEMORY_FAILED || task.eval_ret_ == OB_SCHEMA_EAGAIN
            || task.eval_ret_ == OB_NOT_MASTER || task.eval_ret_ == OB_TRANS_KILLED) {
          ret = task.eval_ret_;
          break;
        }
        if (task.eval_ret_ == OB_SUCCESS || attempt >= definition.get_max_retries()) {
          if (task.eval_ret_ != OB_SUCCESS) {
            LOG_WARN("AI column request exhausted retries", K(task.eval_ret_), K(attempt),
                     K(table.get_table_id()), K(definition.get_column_id()), K(definition.get_spec_version()), K(request));
          }
          publish = !stale;
          result = {table.get_table_id(), definition.get_column_id(), definition.get_spec_version(),
                    &rowkey, request, task.result_hex_, task.eval_ret_};
          break;
        }
        const int64_t shift = attempt < 4 ? attempt : 4;
        ob_usleep(50000L << shift);
      }
    }
  }
  return ret;
}

namespace
{
int invalidate_ai_snapshot_rows(observer::ObInnerSQLConnection &writer,
                                const schema::ObAIColumnSchema &definition,
                                const ObSqlString &update, const ObSqlString &conditions,
                                bool &active)
{
  int ret = OB_SUCCESS;
  int64_t affected_rows = 0;
  ObSqlString statement;
  if (!server_is_write_enabled() || !is_primary_role(server_role())) {
    ret = OB_NOT_MASTER;
  } else if (OB_FAIL(statement.assign_fmt("%s WHERE %s", update.ptr(), conditions.ptr()))) {
  } else if (OB_FAIL(writer.start_transaction())) {
  } else {
    if (OB_FAIL(lock_ai_definition(writer, definition, active))) {
    } else if (active && OB_FAIL(writer.execute_write(statement.string(), affected_rows))) {
    }
    if (OB_SUCC(ret)) {
      ret = writer.commit();
    } else {
      (void)writer.rollback();
    }
  }
  return ret;
}

int scan_ai_snapshot(observer::ObInnerSQLConnection &reader, observer::ObInnerSQLConnection &writer,
                     const schema::ObDatabaseSchema &database, const schema::ObTableSchema &table,
                     const schema::ObAIColumnSchema &definition, bool &active)
{
  int ret = OB_SUCCESS;
  const auto *request = table.get_column_schema(definition.get_request_column_id());
  const auto *spec = table.get_column_schema(definition.get_result_spec_column_id());
  const auto *state = table.get_column_schema(definition.get_state_column_id());
  const auto *output = table.get_column_schema(definition.get_column_id());
  if (OB_ISNULL(request) || OB_ISNULL(spec) || OB_ISNULL(state) || OB_ISNULL(output)) {
    return OB_SCHEMA_ERROR;
  }
  ObSqlString name;
  ObSqlString request_name;
  ObSqlString spec_name;
  ObSqlString update;
  ObSqlString select;
  const int64_t key_count = table.get_rowkey_info().get_size();
  OZ(append_ai_qualified_table(name, database.get_database_name_str(), table.get_table_name_str()));
  OZ(append_ai_identifier(request_name, request->get_column_name_str()));
  OZ(append_ai_identifier(spec_name, spec->get_column_name_str()));
  OZ(select.append("SELECT "));
  for (int64_t k = 0; OB_SUCC(ret) && k < key_count; ++k) {
    uint64_t id = OB_INVALID_ID;
    const schema::ObColumnSchemaV2 *column = nullptr;
    if (OB_FAIL(table.get_rowkey_info().get_column_id(k, id))) {
    } else if (OB_ISNULL(column = table.get_column_schema(id))) {
      ret = OB_SCHEMA_ERROR;
    } else if (OB_FAIL(append_ai_identifier(select, column->get_column_name_str()))) {
    } else if (OB_FAIL(select.append(", "))) {
    }
  }
  OZ(select.append_fmt("IFNULL(HEX(%s), ''), COALESCE(%s, CAST(0 AS UNSIGNED))"
                       " FROM %s WHERE COALESCE(%s, 0) < %ld",
                       request_name.ptr(), spec_name.ptr(), name.ptr(), spec_name.ptr(), definition.get_spec_version()));
  OZ(update.append_fmt("UPDATE %s SET ", name.ptr()));
  OZ(append_ai_identifier(update, output->get_column_name_str()));
  OZ(update.append(" = NULL, "));
  OZ(append_ai_identifier(update, state->get_column_name_str()));
  OZ(update.append_fmt(" = %d, %s = %ld, %s = UNHEX(REPLACE(UUID(), '-', ''))",
                       static_cast<int>(schema::AI_COLUMN_VALUE_STATE_PENDING), spec_name.ptr(),
                       definition.get_spec_version(), request_name.ptr()));
  ObISQLClient::ReadResult rows;
  sqlclient::ObMySQLResult *result = nullptr;
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(reader.execute_read(select.string(), rows))) {
  } else if (OB_ISNULL(result = rows.get_result())) {
    ret = OB_ERR_UNEXPECTED;
  }
  ObSqlString conditions;
  int64_t count = 0;
  while (OB_SUCC(ret) && active && OB_SUCCESS == (ret = result->next())) {
    ObArenaAllocator scratch("AIScanKey");
    ObSEArray<ObObj, 4> values;
    ObStoreRowkey key;
    ObString observed_request;
    uint64_t observed_spec = 0;
    OZ(values.prepare_allocate(key_count));
    for (int64_t k = 0; OB_SUCC(ret) && k < key_count; ++k) {
      OZ(result->get_obj(k, values.at(k), reader.get_session().get_timezone_info(), &scratch));
    }
    OZ(key.assign(values.get_data(), key_count));
    OZ(result->get_varchar(key_count, observed_request));
    OZ(result->get_uint(key_count + 1, observed_spec));
    if (OB_SUCC(ret) && !observed_request.empty()
        && (observed_request.length() != 32 || !is_ai_hex_value(observed_request))) {
      ret = OB_INVALID_DATA;
    }
    OZ(conditions.append(count == 0 ? "(" : " OR ("));
    OZ(prepare_ai_key_predicate(writer.get_session(), table, key, scratch, conditions));
    OZ(conditions.append_fmt(" AND COALESCE(%s, 0) = %" PRIu64 " AND %s ", spec_name.ptr(), observed_spec, request_name.ptr()));
    if (observed_request.empty()) {
      OZ(conditions.append("IS NULL)"));
    } else {
      OZ(conditions.append_fmt("= X'%.*s')", observed_request.length(), observed_request.ptr()));
    }
    if (OB_SUCC(ret) && ++count == 64) {
      OZ(invalidate_ai_snapshot_rows(writer, definition, update, conditions, active));
      conditions.reuse();
      count = 0;
    }
  }
  if (ret == OB_ITER_END) {
    ret = OB_SUCCESS;
    if (count > 0) {
      OZ(invalidate_ai_snapshot_rows(writer, definition, update, conditions, active));
    }
  }
  return ret;
}
} // namespace

int scan_ai_column_baseline(observer::ObInnerSQLConnection &writer,
                            const schema::ObDatabaseSchema &database, const schema::ObTableSchema &table,
                            const schema::ObAIColumnSchema &definition)
{
  int ret = OB_SUCCESS;
  sqlclient::ObISQLConnectionGuard reader_guard;
  observer::ObInnerSQLConnection *reader = nullptr;
  bool active = true;
  if (!server_is_write_enabled() || !is_primary_role(server_role())) {
    ret = OB_NOT_MASTER;
  } else if (OB_FAIL(observer::ObInnerSQLConnection::create_connection_with_owned_session(false, 0, reader_guard))) {
  } else if (OB_ISNULL(reader = static_cast<observer::ObInnerSQLConnection *>(reader_guard.get_ptr()))) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(configure_ai_session(*reader, database, definition))) {
  } else if (OB_FAIL(configure_ai_session(writer, database, definition))) {
  } else if (OB_FAIL(reader->start_transaction(true))) {
  } else {
    writer.get_session().set_ai_column_internal_dml(true);
    ret = scan_ai_snapshot(*reader, writer, database, table, definition, active);
    writer.get_session().set_ai_column_internal_dml(false);
    const int release_ret = reader->rollback();
    if (OB_SUCC(ret)) {
      ret = release_ret;
    }
  }
  if (OB_SUCC(ret) && active) {
    ObSqlString mark;
    int64_t affected = 0;
    if (!server_is_write_enabled() || !is_primary_role(server_role())) {
      ret = OB_NOT_MASTER;
    } else if (OB_FAIL(mark.assign_fmt("UPDATE oceanbase.%s SET scan_spec=spec_version, scan_fence=current_scn()"
                                       " WHERE table_id=%lu AND column_id=%lu AND spec_version=%ld"
                                       " AND backfilled_spec<spec_version AND scan_spec<spec_version",
                                       OB_ALL_AI_COLUMN_TNAME, schema::ObSchemaUtils::get_extract_schema_id(table.get_table_id()),
                                       definition.get_column_id(), definition.get_spec_version()))) {
    } else if (OB_FAIL(writer.execute_write(mark.string(), affected))) {
    }
  }
  return ret;
}

int publish_ai_column_change(observer::ObInnerSQLConnection &conn, const AIColumnResult &result)
{
  int ret = OB_SUCCESS;
  schema::ObSchemaGetterGuard guard;
  const schema::ObTableSchema *table = nullptr;
  const schema::ObDatabaseSchema *database = nullptr;
  const schema::ObAIColumnSchema *definition = nullptr;
  ObArenaAllocator scratch("AIColumnKey");
  ObSqlString predicate;
  ObAIWorkerTaskResult task;
  ObSEArray<ObAIWorkerTaskResult, 1> tasks;
  ObSEArray<const ObAIWorkerTaskResult *, 1> current;
  if (!server_is_write_enabled() || !is_primary_role(server_role())) {
    ret = OB_NOT_MASTER;
  } else if (OB_FAIL(GCTX.schema_service_->get_runtime_schema_guard_with_version_in_inner_table(guard))) {
  } else if (OB_FAIL(guard.get_table_schema(result.table_id_, table))) {
  } else if (table == nullptr || nullptr == (definition = table->get_ai_column_schema(result.column_id_))
             || definition->get_spec_version() != result.spec_version_) {
    // DROP or redefinition superseded this evaluation.
  } else if (OB_FAIL(guard.get_database_schema(table->get_database_id(), database))) {
  } else if (OB_ISNULL(database)) {
    ret = OB_SCHEMA_ERROR;
  } else if (OB_FAIL(configure_ai_session(conn, *database, *definition))) {
  } else if (OB_FAIL(prepare_ai_key_predicate(conn.get_session(), *table, *result.rowkey_, scratch, predicate))) {
  } else {
    task.schema_ = definition;
    task.column_id_ = result.column_id_;
    task.result_hex_ = result.result_hex_;
    task.eval_ret_ = result.evaluation_error_;
    if (OB_FAIL(tasks.push_back(task))) {
    } else if (OB_FAIL(publish_ai_results(conn, *database, *table, predicate.string(),
                                          result.request_hex_, tasks, current))) {
    }
  }
  return ret;
}

int ObAiService::get_ai_service_guard(ObAiServiceGuard &ai_service_guard)
{
  // TODO: implement after cache support
  int ret = OB_SUCCESS;
  return ret;
}

ObAiServiceGuard::ObAiServiceGuard()
  : local_allocator_(ObMemAttr("AiServiceGuard", ObCtxIds::DEFAULT_CTX_ID))
{
}

ObAiServiceGuard::~ObAiServiceGuard()
{
}

int ObAiServiceGuard::check_access_privilege()
{
  int ret = OB_SUCCESS;
  bool has_priv = false;

  sql::ObSQLSessionInfo *session = nullptr;
  if (OB_ISNULL(session = THIS_WORKER.get_session())) {
    // system background task thread do not have session, skip check
  } else {
    ObArenaAllocator tmp_allocator;
    share::schema::ObSchemaGetterGuard *schema_guard = session->get_cur_exec_ctx()->get_sql_ctx()->schema_guard_;
    if (OB_ISNULL(schema_guard)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      sql::ObAIServiceEndpointPrivUtil priv_util(*schema_guard);
      share::schema::ObSessionPrivInfo session_priv;
      uint64_t user_id = session->get_priv_user_id();
      if (user_id == OB_INVALID_ID) {
        user_id = OB_SYS_USER_ID;
      }
      if (OB_FAIL(schema_guard->get_session_priv_info(
                                                    user_id,
                                                    session->get_database_name(),
                                                    session_priv))) {
      } else if (OB_FAIL(priv_util.check_access_ai_model_priv(tmp_allocator, session_priv, has_priv))) {
      } else if (!has_priv) {
        ret = OB_ERR_NO_PRIVILEGE;
        LOG_WARN("no privilege for ai model access", K(ret));
        LOG_USER_ERROR(OB_ERR_NO_PRIVILEGE, "access ai model");
      }
    }
  }

  return ret;
}

int ObAiServiceGuard::get_ai_endpoint_by_ai_model_name(const common::ObString &ai_model_name, const share::ObAiModelEndpointInfo *&endpoint_info, bool need_check)
{
  int ret = OB_SUCCESS;
  ObAiModelEndpointInfo *tmp_endpoint_info = nullptr;

  if (need_check && OB_FAIL(check_access_privilege())) {
    LOG_WARN("failed to check access privilege", K(ret));
  } else if (OB_ISNULL(tmp_endpoint_info = OB_NEWx(ObAiModelEndpointInfo, &local_allocator_))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_FAIL(ObAiServiceExecutor::read_ai_endpoint_by_ai_model_name(local_allocator_, ai_model_name, *tmp_endpoint_info))) {
  } else {
    endpoint_info = tmp_endpoint_info;
  }
  return ret;
}

} // namespace omt
} // namespace oceanbase
