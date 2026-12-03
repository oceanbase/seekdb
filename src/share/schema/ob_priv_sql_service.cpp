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

#define USING_LOG_PREFIX SHARE_SCHEMA
#include "share/schema/catalog_dml_sql_helper.h"
#include "ob_priv_sql_service.h"
#include <inttypes.h>

#include <stddef.h>

#include "share/schema/ob_user_sql_service.h"
#include "lib/allocator/page_arena.h"
#include "lib/container/ob_array.h"
#include "lib/container/ob_iarray.h"
#include "lib/ob_check_macros.h"
#include "lib/ob_define.h"
#include "lib/ob_errno.h"
#include "lib/oblog/ob_log.h"
#include "lib/oblog/ob_log_level.h"
#include "lib/oblog/ob_log_print_kv.h"
#include "lib/string/ob_sql_string.h"
#include "lib/utility/ob_fast_convert.h"
#include "lib/utility/ob_smart_var.h"
#include "lib/utility/utility.h"
#include "lib/worker.h"
#include "mysqlclient/ob_isql_client.h"
#include "mysqlclient/ob_mysql_proxy.h"
#include "mysqlclient/ob_mysql_result.h"
#include "mysqlclient/ob_mysql_transaction.h"
#include "object/ob_object.h"
#include "share/inner_table/ob_inner_table_schema_constants.h"
#include "share/ob_version_parser.h"
#include "share/ob_dml_sql_splicer.h"
#include "share/schema/ob_schema_getter_guard.h"
#include "share/schema/ob_schema_struct.h"
#include "share/schema/ob_schema_utils.h"
#include "share/schema/routine_privilege_overlay.h"
#include <tuple>


namespace oceanbase
{
using namespace common;
namespace share
{
namespace schema
{

int ObPrivSqlService::grant_database(
    const ObOriginalDBKey &db_priv_key,
    const ObPrivSet priv_set,
    const int64_t new_schema_version,
    const common::ObString *ddl_stmt_str,
    ObISQLClient &sql_client)
{
  int ret = OB_SUCCESS;
  const bool is_deleted = priv_set == 0;
  
  

  if (!db_priv_key.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    int64_t affected_rows = 0;
    ObDMLExecHelper exec(sql_client);
    ObDMLSqlSplicer dml;
    if (OB_FAIL(gen_db_priv_dml(db_priv_key, priv_set, dml))) {
    }

    // insert into __all_database_privilege
    if (OB_SUCC(ret)) {
      if (is_deleted) {
        if (OB_FAIL(exec.exec_delete(OB_ALL_DATABASE_PRIVILEGE_TNAME, dml, affected_rows))) {
        }
      } else {
        if (OB_FAIL(exec.exec_replace(OB_ALL_DATABASE_PRIVILEGE_TNAME, dml, affected_rows))) {
        }
      }

      if (OB_FAIL(ret)) {
      } else if (!is_single_row(affected_rows) && !is_double_row(affected_rows)) {
        ret = OB_ERR_UNEXPECTED;
      }
    }

    // insert into __all_database_privilege_history
    if (OB_SUCC(ret)) {
      if (is_deleted) {
        if (OB_FAIL(dml.add_pk_column("schema_version", new_schema_version))
            || OB_FAIL(dml.add_column("is_deleted", is_deleted))) {
        } else if (OB_FAIL(exec.exec_replace(OB_ALL_DATABASE_PRIVILEGE_HISTORY_TNAME, dml, affected_rows))) {
        } else if (!is_single_row(affected_rows)) {
          ret = OB_ERR_UNEXPECTED;
        }
      } else {
        if (OB_FAIL(add_db_priv_history(db_priv_key, priv_set, new_schema_version, sql_client))) {
        }
      }
    }

    // log operations
    if (OB_SUCC(ret)) {
      ObSchemaOperation priv_operation;
      
      priv_operation.user_id_ = db_priv_key.user_id_;
      priv_operation.database_name_ = db_priv_key.db_;
      priv_operation.op_type_ = (is_deleted ?
          OB_DDL_DEL_DB_PRIV : OB_DDL_GRANT_REVOKE_DB);
      priv_operation.schema_version_ = new_schema_version;
      priv_operation.ddl_stmt_str_ = ddl_stmt_str ? *ddl_stmt_str : ObString();
      if (OB_FAIL(log_operation(priv_operation, sql_client))) {
      }
    }
  }

  return ret;
}

int ObPrivSqlService::insert_objauth(
    const ObObjPrivSortKey &obj_priv_key,
    const int64_t new_schema_version,
    const share::ObRawObjPrivArray &obj_priv_array,
    const bool is_deleted,
    const uint64_t option,
    ObDMLExecHelper &exec,
    ObDMLSqlSplicer &dml)
{
  int ret = OB_SUCCESS;
  int64_t affected_rows = 0;
  share::ObRawObjPriv raw_obj_priv;

  if (obj_priv_array.count() > 0) {
    // A native routine grant can run on a borrowed caller connection whose
    // selected database is not oceanbase. Never resolve catalog names there.
    ObSqlString current_table, history_table;
    OZ (current_table.assign_fmt("%s.%s", OB_SYS_DATABASE_NAME, OB_ALL_OBJAUTH_TNAME));
    OZ (history_table.assign_fmt("%s.%s", OB_SYS_DATABASE_NAME, OB_ALL_OBJAUTH_HISTORY_TNAME));
    ARRAY_FOREACH(obj_priv_array, idx) {
      raw_obj_priv = obj_priv_array.at(idx);
      dml.reset();
      // insert into __all_objauth
      OZ (gen_obj_priv_dml_ora(obj_priv_key, raw_obj_priv,
                               option, dml, is_deleted));
      if (is_deleted) {
        OZ (exec.exec_delete(current_table.ptr(), dml, affected_rows));
      } else {
        OZ (exec.exec_replace(current_table.ptr(), dml, affected_rows));
      }
      if (OB_FAIL(ret)) {
      } else if (!is_single_row(affected_rows) && !is_double_row(affected_rows)) {
        if (is_deleted) {
          ret = OB_SEARCH_NOT_FOUND;
        } else {
          ret = OB_ERR_UNEXPECTED;
        }
      }
      // insert into __all_objauth_history
      if (OB_SUCC(ret)) {
        OZ (dml.add_pk_column("schema_version", new_schema_version));
        OZ (dml.add_column("is_deleted", is_deleted));
        OZ (exec.exec_insert(history_table.ptr(),
                            dml,
                            affected_rows));
        if (OB_SUCC(ret) && !is_single_row(affected_rows)) {
          ret = OB_ERR_UNEXPECTED;
        }
      }
    }
  }
  return ret;
}

/*
 * Only deal with Authorization operations of single object.
 * obj_priv_key : priv key of obj
 * obj_priv_array + option: new privs of obj
 * new_schema_version_ora : used for new schemas
 */
int ObPrivSqlService::grant_table(
    const ObTablePrivSortKey &table_priv_key,
    const ObPrivSet priv_set,
    const int64_t new_schema_version,
    const ObString *ddl_stmt_str,
    ObISQLClient &sql_client,
    const share::ObRawObjPrivArray &obj_priv_array,
    const uint64_t option,
    const ObObjPrivSortKey &obj_priv_key,
    const int64_t new_schema_version_ora,
    const bool is_grant,
    bool is_revoke_all_ora,
    const common::ObString &grantor,
    const common::ObString &grantor_host)
{
  int ret = OB_SUCCESS;
  const bool is_deleted = priv_set == 0;
  
  

  if (!table_priv_key.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if ((obj_priv_array.count()) > 0 && !obj_priv_key.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    int64_t affected_rows = 0;
    ObDMLExecHelper exec(sql_client);
    ObDMLSqlSplicer dml;
    if (OB_FAIL(gen_table_priv_dml(table_priv_key, priv_set, dml, grantor, grantor_host))) {
    }
    // insert into __all_table_privilege
    if (OB_SUCC(ret)) {
      if (is_deleted) {
        if (OB_FAIL(exec.exec_delete(OB_ALL_TABLE_PRIVILEGE_TNAME, dml, affected_rows))) {
        }
      } else {
        if (OB_FAIL(exec.exec_replace(OB_ALL_TABLE_PRIVILEGE_TNAME, dml, affected_rows))) {
        }
      }

      if (OB_FAIL(ret)) {
      } else if (!is_single_row(affected_rows) && !is_double_row(affected_rows)) {
        ret = OB_ERR_UNEXPECTED;
      }
    }

    // insert into __all_table_privilege_history
    if (OB_SUCC(ret)) {
      if (is_deleted) {
        if (OB_FAIL(dml.add_pk_column("schema_version", new_schema_version))
            || OB_FAIL(dml.add_column("is_deleted", is_deleted))) {
        } else if (OB_FAIL(exec.exec_replace(OB_ALL_TABLE_PRIVILEGE_HISTORY_TNAME, dml, affected_rows))) {
        } else if (!is_single_row(affected_rows)) {
          ret = OB_ERR_UNEXPECTED;
        }
      } else {
        if (OB_FAIL(add_table_priv_history(table_priv_key, priv_set,
                                           new_schema_version, sql_client,
                                           grantor, grantor_host))) {
        }
      }
    }

    // insert into __all_objauth_privileges
    OZ (insert_objauth(obj_priv_key,
                       new_schema_version_ora,
                       obj_priv_array,
                       !is_grant,
                       option,
                       exec,
                       dml),
        1UL, obj_priv_array);

    //log operation
    if (OB_SUCC(ret)) {
      ObSchemaOperation priv_operation;
      
      priv_operation.user_id_ = table_priv_key.user_id_;
      priv_operation.database_name_ = table_priv_key.db_;
      priv_operation.table_name_ = table_priv_key.table_;
      priv_operation.op_type_ = (is_deleted ?
          OB_DDL_DEL_TABLE_PRIV : OB_DDL_GRANT_REVOKE_TABLE);
      priv_operation.schema_version_ = new_schema_version;
      priv_operation.ddl_stmt_str_ = ddl_stmt_str ? *ddl_stmt_str : ObString();
      if (OB_FAIL(log_operation(priv_operation, sql_client))) {
      }
    }
    // log object privilege operation
    if (OB_SUCC(ret) && obj_priv_array.count() > 0) {
      OZ (log_obj_priv_operation(obj_priv_key,
                                new_schema_version_ora,
                                is_revoke_all_ora ?
                                  OB_DDL_OBJ_PRIV_DELETE : OB_DDL_OBJ_PRIV_GRANT_REVOKE,
                                NULL,
                                sql_client));
    }
  }
  return ret;
}

int ObPrivSqlService::gen_delete_routine_priv_sql(
    ObISQLClient &sql_client,
    const ObRoutinePrivSortKey &routine_priv_key,
    ObDMLSqlSplicer &dml)
{
  int ret = OB_SUCCESS;

  // why we need to SELECT before DELETE?
  // 
  // following case will write two rows of `routine_name` in different cases to __all_routine_privilege:
  //
  // create function `DB`.`f_Test`() returns int return 1;
  // grant execute on function `DB`.`f_test` to tester;
  // __all_routine_privilege:
  // +---------------+--------------+--------------+----------+---------+--------------+
  // | database_name | routine_name | routine_type | all_priv | grantor | grantor_host |
  // +---------------+--------------+--------------+----------+---------+--------------+
  // | db            | f_Test       |            2 |        3 | admin   | %            |
  // | db            | f_test       |            2 |        1 | admin   | %            |
  // +---------------+--------------+--------------+----------+---------+--------------+
  //
  // however, `routine_name` of __all_routine_privilege is of VARBINARY type, which is case-sensitive.
  // so DELETE statement will fail if condition `routine_name=routine_priv_key.routine_name_` is applied,
  // which causes -4016 and makes the routine cannot be deleted.
  //
  // to address this issue, we use `CAST(routine_name AS CHAR)=routine_priv_key.routine_name_` in a SELECT statement to compare in a case-insensivtie manner,
  // and find the original text written to __all_routine_privilege, then use it in DELETE statement.
  //
  // rowkey_columns = [
  //     ('user_id', 'int'),
  //     ('database_name', 'varbinary:OB_MAX_DATABASE_NAME_BINARY_LENGTH'),
  //     ('routine_name', 'varbinary:OB_MAX_ROUTINE_NAME_BINARY_LENGTH'),
  //     ('routine_type', 'int'),
  // ]
  //
  // pk columns and the fact that routine names are case-insensitive make sure at most one row is SELECTed.
  // __all_routine_privilege is consistent with priv_mgr, so at least one row is SELECTed.
  // as a result, we can expect exactly one row is SELECTed.
  //
  // in this way, we can always delete what was written, no matter `routine_name` in uppercase or lowercase.
  //

  ObSqlString sql;

  if (OB_FAIL(sql.append_fmt("SELECT routine_name FROM oceanbase.%s WHERE user_id=%" PRIu64 " AND database_name=",
                             OB_ALL_ROUTINE_PRIVILEGE_TNAME,
                             routine_priv_key.user_id_))) {
  } else if (OB_FAIL(sql_append_hex_escape_str(routine_priv_key.db_, sql))) {
  } else if (OB_FAIL(sql.append(" AND CAST(routine_name AS CHAR)="))) {
  } else if (OB_FAIL(sql_append_hex_escape_str(routine_priv_key.routine_, sql))) {
  } else if (OB_FAIL(sql.append_fmt(" AND routine_type=%" PRId64 "", routine_priv_key.routine_type_))) {
  } else {
    SMART_VAR(ObMySQLProxy::MySQLResult, result) {
      ObString routine_name;
      common::sqlclient::ObMySQLResult *res = nullptr;

      if (OB_FAIL(sql_client.read(result, sql.ptr()))) {
      } else if (OB_ISNULL(res = result.get_result())) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(res->next())) {
      } else {
        EXTRACT_VARCHAR_FIELD_MYSQL(*res, "routine_name", routine_name);
      }

      if (OB_FAIL(ret)) {
        // do nothing
      } else if (OB_FAIL(dml.add_pk_column("routine_name", ObHexEscapeSqlStr(routine_name)))) {
      }

      // only one row is expected
      if (OB_FAIL(ret)) {
        // do nothing
      } else if (OB_FAIL(res->next())) {
        if (OB_ITER_END != ret) {
        } else {
          ret = OB_SUCCESS;
        }
      } else {
        ret = OB_ERR_UNEXPECTED;
      }
    }
  }

  return ret;
}

int ObPrivSqlService::get_routine_priv_in_transaction(
    const ObRoutinePrivSortKey &key, ObMySQLTransaction &transaction, ObPrivSet &privileges)
{
  privileges = OB_PRIV_SET_EMPTY;
  int ret = OB_SUCCESS;
  ObSqlString sql;
  ObISQLClient::ReadResult result;
  common::sqlclient::ObMySQLResult *rows = nullptr;
  int64_t bits = 0;
  if (!key.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (!transaction.is_started()) {
    ret = OB_STATE_NOT_MATCH;
  } else if (OB_FAIL(sql.append_fmt("SELECT all_priv FROM oceanbase.%s WHERE user_id=%lu AND database_name=",
                                    OB_ALL_ROUTINE_PRIVILEGE_TNAME, key.user_id_))) {
  } else if (OB_FAIL(sql_append_hex_escape_str(key.db_, sql))) {
  } else if (OB_FAIL(sql.append(" AND CAST(routine_name AS CHAR)="))) {
  } else if (OB_FAIL(sql_append_hex_escape_str(key.routine_, sql))) {
  } else if (OB_FAIL(sql.append_fmt(" AND routine_type=%ld FOR UPDATE", key.routine_type_))) {
  } else if (OB_FAIL(transaction.read(result, sql.ptr()))) {
  } else if (nullptr == (rows = result.get_result())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ITER_END == (ret = rows->next())) {
    ret = OB_SUCCESS;
  } else if (OB_FAIL(ret)) {
  } else if (OB_FAIL(rows->get_int(static_cast<int64_t>(0), bits))) {
  } else if (bits < 0 || (bits & ~7) != 0) {
    ret = OB_INVALID_DATA;
  } else if (OB_ITER_END == (ret = rows->next())) {
    ret = OB_SUCCESS;
  } else if (OB_SUCC(ret)) {
    // Ambiguous case variants cannot be treated as one grant or silently ORed.
    ret = OB_INVALID_DATA;
  }
  const int close_ret = result.close();
  if (OB_SUCC(ret) && OB_SUCCESS != close_ret) ret = close_ret;
  if (OB_SUCC(ret)) {
    if ((bits & 1) != 0) privileges |= OB_PRIV_EXECUTE;
    if ((bits & 2) != 0) privileges |= OB_PRIV_ALTER_ROUTINE;
    if ((bits & 4) != 0) privileges |= OB_PRIV_GRANT;
  }
  return ret;
}

int ObPrivSqlService::grant_routine(
    const ObRoutinePrivSortKey &routine_priv_key,
    const ObPrivSet priv_set,
    const int64_t new_schema_version,
    const ObString *ddl_stmt_str,
    ObISQLClient &sql_client,
    const uint64_t option,
    const bool is_grant,
    const common::ObString &grantor,
    const common::ObString &grantor_host)
{
  int ret = OB_SUCCESS;
  const bool is_deleted = priv_set == 0;
  
  
  if (!routine_priv_key.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    int64_t affected_rows = 0;
    CatalogDMLSqlHelper exec(sql_client);
    ObDMLSqlSplicer dml;
    if (OB_FAIL(gen_routine_priv_dml(routine_priv_key, priv_set, dml, grantor, grantor_host))) {
    }
    // insert into __all_routine_privilege
    if (OB_SUCC(ret)) {
      if (is_deleted) {
        if (OB_FAIL(gen_delete_routine_priv_sql(sql_client, routine_priv_key, dml))) {
        } else if (OB_FAIL(exec.exec_delete(OB_ALL_ROUTINE_PRIVILEGE_TNAME, dml, affected_rows))) {
        }
      } else {
        if (OB_FAIL(dml.add_pk_column("routine_name", ObHexEscapeSqlStr(routine_priv_key.routine_)))) {
        } else if (OB_FAIL(exec.exec_replace(OB_ALL_ROUTINE_PRIVILEGE_TNAME, dml, affected_rows))) {
        }
      }

      if (OB_FAIL(ret)) {
      } else if (!is_single_row(affected_rows) && !is_double_row(affected_rows)) {
        ret = OB_ERR_UNEXPECTED;
      }
    }

    // insert into __all_routine_privilege_history
    if (OB_SUCC(ret)) {
      if (OB_FAIL(dml.add_pk_column("schema_version", new_schema_version))
          || OB_FAIL(dml.add_column("is_deleted", is_deleted))) {
      } else if (OB_FAIL(exec.exec_insert(OB_ALL_ROUTINE_PRIVILEGE_HISTORY_TNAME, dml, affected_rows))) {
      } else if (!is_single_row(affected_rows)) {
        ret = OB_ERR_UNEXPECTED;
      }
    }

    //log operation
    if (OB_SUCC(ret)) {
      ObSchemaOperation priv_operation;
      
      priv_operation.user_id_ = routine_priv_key.user_id_;
      priv_operation.database_name_ = routine_priv_key.db_;
      priv_operation.routine_name_ = routine_priv_key.routine_;
      priv_operation.routine_type_ = routine_priv_key.routine_type_;
      priv_operation.op_type_ = (is_deleted ?
          OB_DDL_DEL_ROUTINE_PRIV : OB_DDL_GRANT_ROUTINE_PRIV);
      priv_operation.schema_version_ = new_schema_version;
      priv_operation.ddl_stmt_str_ = ddl_stmt_str ? *ddl_stmt_str : ObString();
      if (OB_FAIL(log_operation(priv_operation, sql_client))) {
      }
    }
  }
  return ret;
}

int ObPrivSqlService::grant_column(
    const ObColumnPrivSortKey &column_priv_key,
    uint64_t column_priv_id,
    const ObPrivSet priv_set,
    const int64_t new_schema_version,
    const ObString *ddl_stmt_str,
    ObISQLClient &sql_client,
    const bool is_grant)
{
  int ret = OB_SUCCESS;
  const bool is_deleted = priv_set == 0;
  
  
  if (!column_priv_key.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_INVALID_ID == column_priv_id) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    int64_t affected_rows = 0;
    ObDMLExecHelper exec(sql_client);
    ObDMLSqlSplicer dml;
    if (OB_FAIL(gen_column_priv_dml(column_priv_key, column_priv_id, priv_set, dml))) {
    }
    // insert into __all_column_privilege
    if (OB_SUCC(ret)) {
      if (is_deleted) {
        if (OB_FAIL(exec.exec_delete(OB_ALL_COLUMN_PRIVILEGE_TNAME, dml, affected_rows))) {
        }
      } else {
        if (OB_FAIL(exec.exec_replace(OB_ALL_COLUMN_PRIVILEGE_TNAME, dml, affected_rows))) {
        }
      }

      if (OB_FAIL(ret)) {
      } else if (!is_single_row(affected_rows) && !is_double_row(affected_rows)) {
        ret = OB_ERR_UNEXPECTED;
      }
    }

    // insert into __all_column_privilege_history
    if (OB_SUCC(ret)) {
      if (OB_FAIL(dml.add_pk_column("schema_version", new_schema_version))
          || OB_FAIL(dml.add_column("is_deleted", is_deleted))) {
      } else if (OB_FAIL(exec.exec_insert(OB_ALL_COLUMN_PRIVILEGE_HISTORY_TNAME, dml, affected_rows))) {
      } else if (!is_single_row(affected_rows)) {
        ret = OB_ERR_UNEXPECTED;
      }
    }
    //log operation
    if (OB_SUCC(ret)) {
      ObSchemaOperation priv_operation;
      
      priv_operation.column_priv_id_ = column_priv_id;
      priv_operation.op_type_ = is_deleted ?
          OB_DDL_DEL_COLUMN_PRIV : OB_DDL_GRANT_COLUMN_PRIV;
      priv_operation.schema_version_ = new_schema_version;
      priv_operation.ddl_stmt_str_ = ddl_stmt_str ? *ddl_stmt_str : ObString();
      if (OB_FAIL(log_operation(priv_operation, sql_client))) {
      }
    }
  }
  return ret;
}

int ObPrivSqlService::gen_column_priv_dml(
    const ObColumnPrivSortKey &column_priv_key,
    const uint64_t priv_id,
    const ObPrivSet &priv_set,
    ObDMLSqlSplicer &dml)
{
  int ret = OB_SUCCESS;
  int64_t all_priv = 0;

  if ((priv_set & OB_PRIV_SELECT) != 0) { all_priv |= 1; }
  if ((priv_set & OB_PRIV_INSERT) != 0) { all_priv |= 2; } 
  if ((priv_set & OB_PRIV_UPDATE) != 0) { all_priv |= 4; } 
  if ((priv_set & OB_PRIV_REFERENCES) != 0) { all_priv |= 8; } 
  if (OB_FAIL(dml.add_pk_column("user_id", column_priv_key.user_id_))
      || OB_FAIL(dml.add_pk_column("priv_id", priv_id))
      || OB_FAIL(dml.add_column("database_name", column_priv_key.db_))
      || OB_FAIL(dml.add_column("table_name", column_priv_key.table_))
      || OB_FAIL(dml.add_column("column_name", column_priv_key.column_))
      || OB_FAIL(dml.add_column("all_priv", all_priv))) {
  }
  return ret;
}

int ObPrivSqlService::revoke_routine(
    const ObRoutinePrivSortKey &routine_priv_key,
    const ObPrivSet priv_set,
    const int64_t new_schema_version,
    const ObString *ddl_stmt_str,
    ObISQLClient &sql_client,
    const common::ObString &grantor,
    const common::ObString &grantor_host)
{
  return grant_routine(routine_priv_key,
                     priv_set,
                     new_schema_version,
                     ddl_stmt_str,
                     sql_client,
                     NO_OPTION,
                     false,
                     grantor,
                     grantor_host);
}


/*
 * This function handles grant/revoke operations for object privileges only.
 * Only deal with Authorization operations of single object.
 * obj_priv_key : priv key of obj
 * obj_priv_array + option: new privs of obj
 * new_schema_version_ora : used for new schemas
 */
static int lock_native_routine_for_privileges(const ObRoutineInfo &expected, ObMySQLTransaction &transaction)
{
  const auto valid_id = [](uint64_t id) { return id > 0 && id <= INT64_MAX; };
  if (!expected.is_native() || !expected.is_native_binding_valid() ||
      expected.get_routine_type() != ROUTINE_FUNCTION_TYPE || expected.get_package_id() != OB_INVALID_ID ||
      !valid_id(expected.get_routine_id()) || !valid_id(expected.get_database_id()) ||
      !valid_id(expected.get_owner_id()) || expected.get_schema_version() <= 0 ||
      expected.get_overload() < 0 || expected.get_routine_name().empty()) return OB_INVALID_ARGUMENT;
  if (!transaction.is_started()) return OB_STATE_NOT_MATCH;

  int ret = OB_SUCCESS;
  ObSqlString sql;
  // __all_routine's key includes package_id. Lock the exact standalone row,
  // including when this is the first grant and no object ACL row exists yet.
  if (OB_FAIL(sql.assign_fmt(
      "SELECT database_id,owner_id,overload,schema_version,routine_type,native_abi_version,"
      "routine_name,native_module_id,native_implementation_id FROM oceanbase.__all_routine "
      "WHERE routine_id=%lu AND package_id=%lu FOR UPDATE",
      expected.get_routine_id(), expected.get_package_id()))) return ret;
  {
    ObISQLClient::ReadResult result;
    if (OB_FAIL(transaction.read(result, sql.ptr()))) {
    } else if (!result.get_result()) ret = OB_ERR_UNEXPECTED;
    else {
      auto &row = *result.get_result();
      ret = row.next();
      if (ret == OB_ITER_END) ret = OB_ERR_SP_DOES_NOT_EXIST;
      const int64_t values[] = {int64_t(expected.get_database_id()), int64_t(expected.get_owner_id()),
          expected.get_overload(), expected.get_schema_version(), int64_t(ROUTINE_FUNCTION_TYPE),
          int64_t(expected.get_native_abi_version())};
      for (int64_t i = 0; OB_SUCC(ret) && i < 6; ++i) {
        int64_t value = 0;
        if (OB_FAIL(row.get_int(i, value))) {}
        else if (value != values[i]) ret = OB_STATE_NOT_MATCH;
      }
      const ObString names[] = {expected.get_routine_name(), expected.get_native_module_id(),
          expected.get_native_implementation_id()};
      for (int64_t i = 0; OB_SUCC(ret) && i < 3; ++i) {
        ObString value;
        if (OB_FAIL(row.get_varchar(i + 6, value))) {}
        else if (value != names[i]) ret = OB_STATE_NOT_MATCH;
      }
      if (OB_SUCC(ret)) {
        ret = row.next();
        if (ret == OB_ITER_END) ret = OB_SUCCESS;
        else if (ret == OB_SUCCESS) ret = OB_ERR_UNEXPECTED;
      }
    }
    const int close_ret = result.close();
    if (OB_SUCC(ret)) ret = close_ret;
    if (OB_FAIL(ret)) return ret;
  }

  return ret;
}

int ObPrivSqlService::get_native_routine_privileges_for_drop(const ObRoutineInfo &expected,
    ObMySQLTransaction &transaction, ObIArray<ObObjPriv> &privileges)
{
  return read_native_routine_privileges(expected, transaction, privileges);
}

int ObPrivSqlService::read_native_routine_privileges(const ObRoutineInfo &expected,
    ObMySQLTransaction &transaction, ObIArray<ObObjPriv> &privileges)
{
  privileges.reset();
  int ret = lock_native_routine_for_privileges(expected, transaction);
  if (OB_FAIL(ret)) return ret;
  ObSqlString sql;
  if (OB_FAIL(sql.assign_fmt(
      "SELECT grantee_id,grantor_id,col_id,priv_id,priv_option FROM oceanbase.__all_objauth "
      "WHERE obj_id=%lu AND objtype=%lu ORDER BY grantee_id,grantor_id,col_id,priv_id FOR UPDATE",
      expected.get_routine_id(), uint64_t(ObObjectType::FUNCTION)))) return ret;
  ObISQLClient::ReadResult result;
  if (OB_FAIL(transaction.read(result, sql.ptr()))) {
  } else if (!result.get_result()) ret = OB_ERR_UNEXPECTED;
  else {
    auto &row = *result.get_result();
    std::tuple<int64_t, int64_t, int64_t, int64_t> previous{};
    bool have_previous = false;
    while (OB_SUCC(ret) && (ret = row.next()) == OB_SUCCESS) {
      int64_t values[5] = {};
      for (int64_t i = 0; OB_SUCC(ret) && i < 5; ++i) ret = row.get_int(i, values[i]);
      if (OB_FAIL(ret)) break;
      const auto key = std::make_tuple(values[0], values[1], values[2], values[3]);
      if (values[0] <= 0 || values[1] <= 0 || values[2] < 0 ||
          values[3] <= OBJ_PRIV_ID_NONE || values[3] >= OBJ_PRIV_ID_MAX ||
          (values[4] != NO_OPTION && values[4] != GRANT_OPTION) ||
          (have_previous && !(previous < key))) {
        ret = OB_INVALID_DATA; break;
      }
      const bool new_group = !have_previous || std::get<0>(previous) != values[0] ||
          std::get<1>(previous) != values[1] || std::get<2>(previous) != values[2];
      if (new_group) {
        if (privileges.count() >= 16384) { ret = OB_SIZE_OVERFLOW; break; }
        ObObjPriv group;
        group.set_user_id(values[0]); group.set_grantee_id(values[0]); group.set_grantor_id(values[1]);
        group.set_obj_id(expected.get_routine_id()); group.set_objtype(uint64_t(ObObjectType::FUNCTION));
        group.set_col_id(values[2]); group.set_schema_version(expected.get_schema_version());
        if (OB_FAIL(privileges.push_back(group))) break;
      }
      ObPackedObjPriv bits = 0;
      if (OB_FAIL(ObPrivPacker::raw_obj_priv_to_packed_info(values[4], values[3], bits))) break;
      auto &group = privileges.at(privileges.count() - 1);
      group.set_obj_privs(group.get_obj_privs() | bits);
      if (!group.is_valid()) { ret = OB_INVALID_DATA; break; }
      previous = key;
      have_previous = true;
    }
    if (ret == OB_ITER_END) ret = OB_SUCCESS;
  }
  const int close_ret = result.close();
  if (OB_SUCC(ret)) ret = close_ret;
  if (OB_FAIL(ret)) privileges.reset();
  return ret;
}

int ObPrivSqlService::change_native_routine_privileges_authorized(ObSchemaGetterGuard &guard,
    const ObSessionPrivInfo &actor, const ObIArray<uint64_t> &enabled_roles,
    const ObRoutineInfo &expected, uint64_t grantor, uint64_t grantee, ObPrivSet rights,
    NativePrivilegeChange change, bool grant_option, int64_t new_schema_version,
    ObMySQLTransaction &transaction, const ObString *ddl_stmt_str,
    ObPackedObjPriv &before, ObPackedObjPriv &after, RoutinePrivilegeOverlay *private_view)
{
  before = after = 0;
  const ObPrivSet supported = OB_PRIV_EXECUTE | OB_PRIV_ALTER_ROUTINE;
  if (grantor == 0 || grantor > INT64_MAX || grantee == 0 || grantee > INT64_MAX ||
      rights == 0 || (rights & ~supported) != 0 || new_schema_version <= expected.get_schema_version() ||
      (change != NativePrivilegeChange::GRANT && change != NativePrivilegeChange::REVOKE &&
       change != NativePrivilegeChange::REVOKE_GRANT_OPTION) ||
      (grant_option && change != NativePrivilegeChange::GRANT)) return OB_INVALID_ARGUMENT;
  if (private_view && private_view->is_retired()) return OB_STATE_NOT_MATCH;
  try {
    const ObUserInfo *recipient = nullptr;
    int ret = guard.get_user_info(grantee, recipient);
    if (OB_FAIL(ret)) return ret;
    if (!recipient) return OB_USER_NOT_EXIST;
    ObSEArray<ObObjPriv, 4> grants;
    if (OB_FAIL(read_native_routine_privileges(expected, transaction, grants))) return ret;
    if (OB_FAIL(guard.check_native_routine_priv(actor, enabled_roles, expected,
        rights | OB_PRIV_GRANT, &grants, grantor))) return ret;
    // Same transaction, same locked object. Re-read the selected grantee's
    // current key for the delta; never use the authorization snapshot as a
    // replacement payload that could overwrite another grantor's rights.
    ret = change_native_routine_privileges(expected, grantor, grantee, rights,
        change, grant_option, new_schema_version, transaction, ddl_stmt_str, before, after, nullptr);
    if (OB_SUCC(ret) && private_view)
      ret = private_view->record_object_change(expected, grantor, grantee, new_schema_version,
          before, after, actor.user_id_);
    if (OB_FAIL(ret)) before = after = 0;
    return ret;
  } catch (const std::bad_alloc &) { before = after = 0; return OB_ALLOCATE_MEMORY_FAILED; }
  catch (...) { before = after = 0; return OB_ERR_UNEXPECTED; }
}

int ObPrivSqlService::change_native_routine_privileges(const ObRoutineInfo &expected,
    uint64_t grantor, uint64_t grantee, ObPrivSet rights, NativePrivilegeChange change,
    bool grant_option, int64_t new_schema_version, ObMySQLTransaction &transaction,
    const ObString *ddl_stmt_str, ObPackedObjPriv &before, ObPackedObjPriv &after,
    RoutinePrivilegeOverlay *private_view, bool skip_object_lock)
{
  return mutate_native_routine_privileges(expected, grantor, grantee, rights, change, grant_option,
      new_schema_version, transaction, ddl_stmt_str, before, after, private_view, nullptr,
      skip_object_lock);
}

int ObPrivSqlService::apply_native_routine_privilege_reduction(const ObRoutineInfo &expected,
    uint64_t grantor, uint64_t grantee, ObPackedObjPriv expected_before, ObPackedObjPriv desired_after,
    int64_t new_schema_version, ObMySQLTransaction &transaction, const ObString *ddl_stmt_str)
{
  ObPackedObjPriv allowed = 0;
  int ret = OB_SUCCESS;
  for (const ObRawObjPriv right : {OBJ_PRIV_ID_EXECUTE, OBJ_PRIV_ID_ALTER}) {
    ObPackedObjPriv plain = 0, grantable = 0;
    if (OB_FAIL(ObPrivPacker::raw_obj_priv_to_packed_info(NO_OPTION, right, plain)) ||
        OB_FAIL(ObPrivPacker::raw_obj_priv_to_packed_info(GRANT_OPTION, right, grantable))) return ret;
    for (const auto bits : {expected_before, desired_after})
      if ((bits & (grantable ^ plain)) && !(bits & plain)) return OB_INVALID_ARGUMENT;
    allowed |= grantable;
  }
  if ((expected_before & ~allowed) || (desired_after & ~expected_before)) return OB_INVALID_ARGUMENT;
  const NativeReduction reduction{expected_before, desired_after};
  ObPackedObjPriv before = 0, after = 0;
  return mutate_native_routine_privileges(expected, grantor, grantee, OB_PRIV_EXECUTE | OB_PRIV_ALTER_ROUTINE,
      NativePrivilegeChange::REVOKE, false, new_schema_version, transaction, ddl_stmt_str,
      before, after, nullptr, &reduction);
}

int ObPrivSqlService::mutate_native_routine_privileges(const ObRoutineInfo &expected,
    uint64_t grantor, uint64_t grantee, ObPrivSet rights, NativePrivilegeChange change,
    bool grant_option, int64_t new_schema_version, ObMySQLTransaction &transaction,
    const ObString *ddl_stmt_str, ObPackedObjPriv &before, ObPackedObjPriv &after,
    RoutinePrivilegeOverlay *private_view, const NativeReduction *reduction,
    bool skip_object_lock)
{
  before = after = 0;
  const auto valid_id = [](uint64_t id) { return id > 0 && id <= INT64_MAX; };
  const ObPrivSet supported = OB_PRIV_EXECUTE | OB_PRIV_ALTER_ROUTINE;
  if (!valid_id(grantor) || !valid_id(grantee) || new_schema_version <= expected.get_schema_version() ||
      rights == 0 || (rights & ~supported) != 0 ||
      (change != NativePrivilegeChange::GRANT && change != NativePrivilegeChange::REVOKE &&
       change != NativePrivilegeChange::REVOKE_GRANT_OPTION) ||
      (grant_option && change != NativePrivilegeChange::GRANT)) return OB_INVALID_ARGUMENT;
  if (private_view && private_view->is_retired()) return OB_STATE_NOT_MATCH;
  int ret = skip_object_lock ? OB_SUCCESS : lock_native_routine_for_privileges(expected, transaction);
  if (OB_FAIL(ret)) return ret;
  ObSqlString sql;
  const ObObjPrivSortKey key(expected.get_routine_id(), uint64_t(ObObjectType::FUNCTION),
      OBJ_LEVEL_FOR_TAB_PRIV, grantor, grantee);
  // Never use guard/session ACL here: a preceding statement in the caller's
  // transaction may already have changed a right or its grant option.
  if (OB_FAIL(sql.assign_fmt(
      "SELECT priv_id,priv_option FROM oceanbase.__all_objauth WHERE obj_id=%lu "
      "AND objtype=%lu AND col_id=%lu AND grantor_id=%lu AND grantee_id=%lu "
      "ORDER BY priv_id FOR UPDATE", key.obj_id_, key.obj_type_, key.col_id_, grantor, grantee))) return ret;
  const ObRawObjPriv raw[] = {OBJ_PRIV_ID_EXECUTE, OBJ_PRIV_ID_ALTER};
  int old_options[] = {-1, -1}; // absent, ordinary, grantable
  {
    ObISQLClient::ReadResult result;
    if (OB_FAIL(transaction.read(result, sql.ptr()))) {
    } else if (!result.get_result()) ret = OB_ERR_UNEXPECTED;
    else {
      auto &row = *result.get_result();
      while (OB_SUCC(ret) && (ret = row.next()) == OB_SUCCESS) {
        int64_t id = 0, option = 0;
        if (OB_FAIL(row.get_int(int64_t{0}, id)) || OB_FAIL(row.get_int(int64_t{1}, option))) break;
        const int index = id == raw[0] ? 0 : id == raw[1] ? 1 : -1;
        if (index < 0 || old_options[index] != -1 || (option != NO_OPTION && option != GRANT_OPTION)) {
          ret = OB_INVALID_DATA; break;
        }
        old_options[index] = int(option);
      }
      if (ret == OB_ITER_END) ret = OB_SUCCESS;
    }
    const int close_ret = result.close();
    if (OB_SUCC(ret)) ret = close_ret;
    if (OB_FAIL(ret)) return ret;
  }

  ObRawObjPrivArray ordinary, grantable, removed;
  ObPackedObjPriv old_bits = 0, new_bits = 0;
  const ObPrivSet requested[] = {OB_PRIV_EXECUTE, OB_PRIV_ALTER_ROUTINE};
  for (int i = 0; OB_SUCC(ret) && i < 2; ++i) {
    int next = old_options[i];
    if (reduction) {
      ObPackedObjPriv plain = 0, grantable = 0;
      if (OB_FAIL(ObPrivPacker::raw_obj_priv_to_packed_info(NO_OPTION, raw[i], plain)) ||
          OB_FAIL(ObPrivPacker::raw_obj_priv_to_packed_info(GRANT_OPTION, raw[i], grantable))) break;
      next = !(reduction->after & plain) ? -1 :
          (reduction->after & grantable) == grantable ? GRANT_OPTION : NO_OPTION;
    } else if (rights & requested[i]) {
      if (change == NativePrivilegeChange::GRANT)
        next = grant_option || old_options[i] == GRANT_OPTION ? GRANT_OPTION : NO_OPTION;
      else if (change == NativePrivilegeChange::REVOKE) next = -1;
      else if (next == GRANT_OPTION) next = NO_OPTION;
    }
    ObPackedObjPriv bits = 0;
    if (old_options[i] >= 0) {
      if (OB_FAIL(ObPrivPacker::raw_obj_priv_to_packed_info(old_options[i], raw[i], bits))) break;
      old_bits |= bits;
    }
    if (next >= 0) {
      if (OB_FAIL(ObPrivPacker::raw_obj_priv_to_packed_info(next, raw[i], bits))) break;
      new_bits |= bits;
    }
    if (next != old_options[i]) {
      ret = (next < 0 ? removed : next == GRANT_OPTION ? grantable : ordinary).push_back(raw[i]);
    }
  }
  if (OB_FAIL(ret)) return ret;
  if (reduction && old_bits != reduction->before) return OB_STATE_NOT_MATCH;
  if (old_bits != new_bits) {
    ObDMLExecHelper exec(transaction);
    ObDMLSqlSplicer dml;
    // Multiple changed rights still produce only ONE schema operation at the
    // reserved version. Unchanged rights must not acquire new history rows.
    if (OB_FAIL(insert_objauth(key, new_schema_version, ordinary, false, NO_OPTION, exec, dml)) ||
        OB_FAIL(insert_objauth(key, new_schema_version, grantable, false, GRANT_OPTION, exec, dml)) ||
        OB_FAIL(insert_objauth(key, new_schema_version, removed, true, NO_OPTION, exec, dml))) return ret;
    if (OB_FAIL(log_obj_priv_operation(key, new_schema_version,
        new_bits == 0 ? OB_DDL_OBJ_PRIV_DELETE : OB_DDL_OBJ_PRIV_GRANT_REVOKE,
        ddl_stmt_str, transaction))) return ret;
  }
  // Publish only after the SQL effects and their invalidation record succeed.
  // A view failure still aborts the caller's operation; it must roll back SQL.
  if (private_view && OB_FAIL(private_view->record_object_change(expected, grantor, grantee,
      new_schema_version, old_bits, new_bits))) return ret;
  before = old_bits;
  after = new_bits;
  return ret;
}

int ObPrivSqlService::grant_table_ora_only(
    const ObString *ddl_stmt_str,
    ObISQLClient &sql_client,
    const share::ObRawObjPrivArray &obj_priv_array,
    const uint64_t option,
    const ObObjPrivSortKey &obj_priv_key,
    const int64_t new_schema_version_ora,
    const bool is_deleted,
    bool is_delete_all)
{
  int ret = OB_SUCCESS;
  /* xinqi to do: set is_delete when executing revoke stmt */
  
  

  if (!obj_priv_key.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObDMLExecHelper exec(sql_client);
    ObDMLSqlSplicer dml;
    // insert into __all_objauth_privileges
    OZ (insert_objauth(obj_priv_key,
                       new_schema_version_ora,
                       obj_priv_array,
                       is_deleted,
                       option,
                       exec,
                       dml),
        1UL, obj_priv_array);

    // log object privilege operation
    if (OB_SUCC(ret) && obj_priv_array.count() > 0) {
      OZ (log_obj_priv_operation(obj_priv_key,
                                 new_schema_version_ora,
                                 is_delete_all ?
                                   OB_DDL_OBJ_PRIV_DELETE : OB_DDL_OBJ_PRIV_GRANT_REVOKE,
                                 ddl_stmt_str,
                                 sql_client));
    }
  }
  return ret;
}

int ObPrivSqlService::revoke_database(
    const ObOriginalDBKey &db_priv_key,
    const ObPrivSet priv_set,
    const int64_t new_schema_version,
    const ObString *ddl_stmt_str,
    ObISQLClient &sql_client)
{
  return grant_database(db_priv_key, priv_set, new_schema_version, ddl_stmt_str, sql_client);
}

int ObPrivSqlService::revoke_table(
    const ObTablePrivSortKey &table_priv_key,
    const ObPrivSet priv_set,
    const int64_t new_schema_version,
    const ObString *ddl_stmt_str,
    ObISQLClient &sql_client,
    const int64_t new_schema_version_ora,
    const ObObjPrivSortKey &obj_priv_key,
    const share::ObRawObjPrivArray &obj_priv_array,
    bool is_revoke_all,
    const common::ObString &grantor,
    const common::ObString &grantor_host)
{
  return grant_table(table_priv_key,
                     priv_set,
                     new_schema_version,
                     ddl_stmt_str,
                     sql_client,
                     obj_priv_array,
                     NO_OPTION,
                     obj_priv_key,
                     new_schema_version_ora,
                     false,
                     is_revoke_all,
                     grantor,
                     grantor_host);
}

int ObPrivSqlService::revoke_table_ora(
    const ObObjPrivSortKey &obj_priv_key,
    const share::ObRawObjPrivArray &obj_priv_array,
    const int64_t new_schema_version,
    const common::ObString *ddl_stmt_str,
    ObISQLClient &sql_client,
    bool is_revoke_all)
{
  return grant_table_ora_only(ddl_stmt_str,
                              sql_client,
                              obj_priv_array,
                              GRANT_OPTION,
                              obj_priv_key,
                              new_schema_version,
                              true,
                              is_revoke_all);
}

int ObPrivSqlService::delete_db_priv(
    const ObOriginalDBKey &org_db_key,
    const int64_t new_schema_version,
    common::ObISQLClient &sql_client,
    ObSchemaGetterGuard &schema_guard)
{
  int ret = OB_SUCCESS;
  
  

  if (!org_db_key.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    int64_t affected_rows = 0;
    ObDMLExecHelper exec(sql_client);
    ObDMLSqlSplicer dml;
    if (OB_FAIL(dml.add_pk_column("USER_ID", ObSchemaUtils::get_extract_schema_id(
                                               org_db_key.user_id_)))
        || OB_FAIL(dml.add_pk_column("DATABASE_NAME", ObHexEscapeSqlStr(org_db_key.db_)))
        || OB_FAIL(dml.add_gmt_modified())) {
    }

    // delete from __all_database_privilege
    if (FAILEDx(exec.exec_delete(
                   OB_ALL_DATABASE_PRIVILEGE_TNAME, dml, affected_rows))) {
    } else if (!is_single_row(affected_rows)) {
      //for mysql, if db name and table name is case sensitive, 
      //then for a privilege on t1 and T1 should exist 2 records in the inner table.
      // The inner-table key contains user_id and database_name.
      //the database_name is varchar, and its charset is utf8_general_ci(insensitive).
      //so the record number could only be one.
      //here we bypass now, should fix the bug, then delete this code.
      ObNameCaseMode mode = OB_NAME_CASE_INVALID;
      if (OB_FAIL(schema_guard.get_runtime_name_case_mode(mode))) {
      } else if (mode != OB_ORIGIN_AND_SENSITIVE) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        //by pass
      }
    }

    // mark delete in __all_dtabase_privilege_history
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(dml.add_pk_column("SCHEMA_VERSION", new_schema_version))
        || OB_FAIL(dml.add_column("IS_DELETED", 1))) {
    } else if (OB_FAIL(exec.exec_replace(OB_ALL_DATABASE_PRIVILEGE_HISTORY_TNAME, dml, affected_rows))) {
    } else if (!is_single_row(affected_rows)) {
      ret = OB_ERR_UNEXPECTED;
    }

    // log operation
    if (OB_SUCC(ret)) {
      ObSchemaOperation priv_operation;
      priv_operation.schema_version_ = new_schema_version;
      
      priv_operation.user_id_ = org_db_key.user_id_;
      priv_operation.database_name_ = org_db_key.db_;
      priv_operation.op_type_ = OB_DDL_DEL_DB_PRIV;
      if (OB_FAIL(log_operation(priv_operation, sql_client))) {
      }
    }
  }

  return ret;
}

int ObPrivSqlService::delete_table_priv(
    const ObTablePrivSortKey &table_priv_key,
    const int64_t new_schema_version,
    ObISQLClient &sql_client,
    ObSchemaGetterGuard &schema_guard)
{
  int ret = OB_SUCCESS;
  
  

  if (!table_priv_key.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    int64_t affected_rows = 0;
    ObDMLExecHelper exec(sql_client);
    ObDMLSqlSplicer dml;
    if (OB_FAIL(dml.add_pk_column("USER_ID", ObSchemaUtils::get_extract_schema_id(
                                                table_priv_key.user_id_)))
        || OB_FAIL(dml.add_pk_column("DATABASE_NAME", ObHexEscapeSqlStr(table_priv_key.db_)))
        || OB_FAIL(dml.add_pk_column("TABLE_NAME", ObHexEscapeSqlStr(table_priv_key.table_)))
        || OB_FAIL(dml.add_gmt_modified())) {
    }

    // delete from __all_table_privilege
    if (FAILEDx(exec.exec_delete(
                   OB_ALL_TABLE_PRIVILEGE_TNAME, dml, affected_rows))) {
    } else if (!is_single_row(affected_rows)) {
        //for mysql, if db name and table name is case sensitive, 
      //then for a privilege on t1 and T1 should exist 2 records in the inner table.
      // The inner-table key contains user_id, database_name, and table_name.
      //the database_name and table_name is varchar, and its charset is utf8_general_ci(insensitive).
      //so the records number could be only exist one.
      //here we bypass now, should fix the bug, then delete this code.
      ObNameCaseMode mode = OB_NAME_CASE_INVALID;
      if (OB_FAIL(schema_guard.get_runtime_name_case_mode(mode))) {
      } else if (mode != OB_ORIGIN_AND_SENSITIVE) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        // by pass
      }
    }

    // mark delete in __all_table_privilege_history
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(dml.add_pk_column("SCHEMA_VERSION", new_schema_version))
        || OB_FAIL(dml.add_column("IS_DELETED", 1))) {
    } else if (OB_FAIL(exec.exec_replace(OB_ALL_TABLE_PRIVILEGE_HISTORY_TNAME, dml, affected_rows))) {
    } else if (!is_single_row(affected_rows)) {
      ret = OB_ERR_UNEXPECTED;
    }

    // log operation
    if (OB_SUCC(ret)) {
      ObSchemaOperation priv_operation;
      priv_operation.schema_version_ = new_schema_version;
      
      priv_operation.user_id_ = table_priv_key.user_id_;
      priv_operation.database_name_ = table_priv_key.db_;
      priv_operation.table_name_ = table_priv_key.table_;
      priv_operation.op_type_ = OB_DDL_DEL_TABLE_PRIV;
      if (OB_FAIL(log_operation(priv_operation, sql_client))) {
      }
    }
  }
  return ret;
}

int ObPrivSqlService::log_obj_priv_operation(
    const ObObjPrivSortKey &obj_priv_key,
    const int64_t new_schema_version,
    const ObSchemaOperationType op_type,
    const ObString *ddl_stmt_str,
    ObISQLClient &sql_client)
{
  int ret = OB_SUCCESS;
  ObSchemaOperation priv_operation;
  priv_operation.schema_version_ = new_schema_version;
  
  priv_operation.set_obj_id(obj_priv_key.obj_id_);
  priv_operation.set_grantee_id(obj_priv_key.grantee_id_);
  priv_operation.set_grantor_id(obj_priv_key.grantor_id_);
  priv_operation.set_col_id(obj_priv_key.col_id_);
  ObFastFormatInt ff(obj_priv_key.obj_type_);
  priv_operation.table_name_ = ObString(ff.length(), ff.ptr());
  priv_operation.op_type_ = op_type;
  priv_operation.ddl_stmt_str_ = ddl_stmt_str ? *ddl_stmt_str : ObString();

  if (OB_FAIL(log_operation(priv_operation, sql_client))) {
  }
  return ret;
}

/*
 * remove all the privs of obj granted by grantor/grantee
 * eg:grant select, update on t1 to u1
 */
int ObPrivSqlService::delete_obj_priv(
    const ObObjPriv &obj_priv,
    const int64_t new_schema_version,
    ObISQLClient &sql_client)
{
  int ret = OB_SUCCESS;
  
  

  if (!obj_priv.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObDMLExecHelper exec(sql_client);
    ObDMLSqlSplicer dml;
    ObRawObjPrivArray raw_priv_array;
    /* obj_priv map to raw_priv_array */
    OZ (ObPrivPacker::raw_obj_priv_from_pack(obj_priv.get_obj_privs(), raw_priv_array));

    /* insert objauth and objauth_history*/
    OZ (insert_objauth(obj_priv.get_sort_key(),
                       new_schema_version,
                       raw_priv_array,
                       true,
                       NO_OPTION,
                       exec,
                       dml));

    OZ (log_obj_priv_operation(obj_priv.get_sort_key(),
                               new_schema_version,
                               OB_DDL_OBJ_PRIV_DELETE,
                               NULL,
                               sql_client));
  }

  return ret;
}

int ObPrivSqlService::add_db_priv_history(
    const ObOriginalDBKey &db_priv_key,
    const ObPrivSet &priv_set,
    const int64_t schema_version,
    common::ObISQLClient &sql_client)
{
  int ret = OB_SUCCESS;
  
  
  ObDMLExecHelper exec(sql_client);
  ObDMLSqlSplicer dml;
  int64_t affected_rows = 0;
  LOG_INFO("for test", K(priv_set));
  if (OB_FAIL(gen_db_priv_dml(db_priv_key, priv_set, dml))) {
  } else {
    const int64_t is_deleted = 0;
    if (OB_FAIL(dml.add_pk_column("schema_version", schema_version))
        || OB_FAIL(dml.add_column("is_deleted", is_deleted))) {
    }  else if (OB_FAIL(exec.exec_replace(OB_ALL_DATABASE_PRIVILEGE_HISTORY_TNAME,
            dml, affected_rows))) {
    } else if (!is_single_row(affected_rows)) {
      ret = OB_ERR_UNEXPECTED;
    }
  }
  return ret;
}

int ObPrivSqlService::add_table_priv_history(
    const ObTablePrivSortKey &table_priv_key,
    const ObPrivSet &priv_set,
    const int64_t schema_version,
    common::ObISQLClient &sql_client,
    const common::ObString &grantor,
    const common::ObString &grantor_host)
{
  int ret = OB_SUCCESS;
  
  
  ObDMLExecHelper exec(sql_client);
  ObDMLSqlSplicer dml;
  int64_t affected_rows = 0;
  if (OB_FAIL(gen_table_priv_dml(table_priv_key, priv_set, dml, grantor, grantor_host))) {
  } else {
    const int64_t is_deleted = 0;
    if (OB_FAIL(dml.add_pk_column("schema_version", schema_version))
        || OB_FAIL(dml.add_column("is_deleted", is_deleted))) {
    } else if (OB_FAIL(exec.exec_replace(OB_ALL_TABLE_PRIVILEGE_HISTORY_TNAME,
        dml, affected_rows))) {
    } else if (!is_single_row(affected_rows)) {
      ret = OB_ERR_UNEXPECTED;
    }
  }
  return ret;
}

int ObPrivSqlService::gen_obj_priv_dml_ora(
    const ObObjPrivSortKey &obj_priv_key,
    share::ObRawObjPriv &raw_obj_priv,
    const uint64_t option,
    ObDMLSqlSplicer &dml,
    bool is_deleted)
{
  int ret = OB_SUCCESS;
  OZ (dml.add_pk_column("obj_id", ObSchemaUtils::get_extract_schema_id(
                                              obj_priv_key.obj_id_)));
  OZ (dml.add_pk_column("objtype", obj_priv_key.obj_type_));
  OZ (dml.add_pk_column("col_id", obj_priv_key.col_id_));
  OZ (dml.add_pk_column("grantor_id", ObSchemaUtils::get_extract_schema_id(
                                              obj_priv_key.grantor_id_)));
  OZ (dml.add_pk_column("grantee_id", ObSchemaUtils::get_extract_schema_id(
                                              obj_priv_key.grantee_id_)));
  OZ (dml.add_pk_column("priv_id", raw_obj_priv));
  if (!is_deleted) {
    OZ (dml.add_column("priv_option", option));
  }
  OZ (dml.add_gmt_modified());
  return ret;
}

int ObPrivSqlService::gen_table_priv_dml(
    const ObTablePrivSortKey &table_priv_key,
    const ObPrivSet &priv_set,
    ObDMLSqlSplicer &dml,
    const common::ObString &grantor,
    const common::ObString &grantor_host)
{
  int ret = OB_SUCCESS;
  ObPrivSet priv_others = 0;
  priv_others |= (priv_set & OB_PRIV_REFERENCES) != 0 ? OB_PRIV_OTHERS_REFERENCES : 0;
  priv_others |= (priv_set & OB_PRIV_TRIGGER) != 0 ? OB_PRIV_OTHERS_TRIGGER : 0;
  if (OB_FAIL(dml.add_pk_column("user_id", ObSchemaUtils::get_extract_schema_id(
                                              table_priv_key.user_id_)))
      || OB_FAIL(dml.add_pk_column("database_name", ObHexEscapeSqlStr(table_priv_key.db_)))
      || OB_FAIL(dml.add_pk_column("table_name", ObHexEscapeSqlStr(table_priv_key.table_)))
      || OB_FAIL(dml.add_column("PRIV_ALTER", priv_set & OB_PRIV_ALTER ? 1 : 0))
      || OB_FAIL(dml.add_column("PRIV_CREATE", priv_set & OB_PRIV_CREATE ? 1 : 0))
      || OB_FAIL(dml.add_column("PRIV_DELETE", priv_set & OB_PRIV_DELETE ? 1 : 0))
      || OB_FAIL(dml.add_column("PRIV_DROP", priv_set & OB_PRIV_DROP ? 1 : 0))
      || OB_FAIL(dml.add_column("PRIV_GRANT_OPTION", priv_set & OB_PRIV_GRANT ? 1 : 0))
      || OB_FAIL(dml.add_column("PRIV_INSERT", priv_set & OB_PRIV_INSERT ? 1 : 0))
      || OB_FAIL(dml.add_column("PRIV_UPDATE", priv_set & OB_PRIV_UPDATE ? 1 : 0))
      || OB_FAIL(dml.add_column("PRIV_SELECT", priv_set & OB_PRIV_SELECT ? 1 : 0))
      || OB_FAIL(dml.add_column("PRIV_INDEX", priv_set & OB_PRIV_INDEX ? 1 : 0))
      || OB_FAIL(dml.add_column("PRIV_CREATE_VIEW", priv_set & OB_PRIV_CREATE_VIEW ? 1 : 0))
      || OB_FAIL(dml.add_column("PRIV_SHOW_VIEW", priv_set & OB_PRIV_SHOW_VIEW ? 1 : 0))
      || OB_FAIL(dml.add_gmt_modified())) {
  } else if (OB_FAIL(dml.add_column("PRIV_OTHERS", priv_others))) {
  } else if (grantor.length() > 0 && OB_FAIL(dml.add_column("GRANTOR", grantor))) {
  } else if (grantor_host.length() > 0 && OB_FAIL(dml.add_column("GRANTOR_HOST", grantor_host))) {
  }
  return ret;
}

int ObPrivSqlService::gen_routine_priv_dml(
    const ObRoutinePrivSortKey &routine_priv_key,
    const ObPrivSet &priv_set,
    ObDMLSqlSplicer &dml,
    const common::ObString &grantor,
    const common::ObString &grantor_host)
{
  int ret = OB_SUCCESS;
  int64_t all_priv = 0;
  if ((priv_set & OB_PRIV_EXECUTE) != 0) { all_priv |= 1; }
  if ((priv_set & OB_PRIV_ALTER_ROUTINE) != 0) { all_priv |= 2; } 
  if ((priv_set & OB_PRIV_GRANT) != 0) { all_priv |= 4; } 
  if (OB_FAIL(dml.add_pk_column("user_id", routine_priv_key.user_id_))
      || OB_FAIL(dml.add_pk_column("database_name", ObHexEscapeSqlStr(routine_priv_key.db_)))
      // add routine_name outside
      // || OB_FAIL(dml.add_pk_column("routine_name", ObHexEscapeSqlStr(routine_priv_key.routine_)))
      || OB_FAIL(dml.add_pk_column("routine_type", routine_priv_key.routine_type_))
      || OB_FAIL(dml.add_column("all_priv", all_priv))) {
  }

  if (OB_FAIL(ret)) {
  } else {
    if (grantor.length() > 0 && OB_FAIL(dml.add_column("GRANTOR", grantor))) {
    } else if (grantor_host.length() > 0 && OB_FAIL(dml.add_column("GRANTOR_HOST", grantor_host))) {
    }
  }
  return ret;
}

int ObPrivSqlService::gen_db_priv_dml(
    const ObOriginalDBKey &db_priv_key,
    const ObPrivSet &priv_set,
    ObDMLSqlSplicer &dml)
{
  int ret = OB_SUCCESS;
  ObPrivSet priv_others = 0;
  priv_others |= (priv_set & OB_PRIV_EXECUTE) != 0 ? OB_PRIV_OTHERS_EXECUTE : 0;
  priv_others |= (priv_set & OB_PRIV_ALTER_ROUTINE) != 0 ? OB_PRIV_OTHERS_ALTER_ROUTINE : 0;
  priv_others |= (priv_set & OB_PRIV_CREATE_ROUTINE) != 0 ? OB_PRIV_OTHERS_CREATE_ROUTINE : 0;
  priv_others |= (priv_set & OB_PRIV_REFERENCES) != 0 ? OB_PRIV_OTHERS_REFERENCES : 0;
  priv_others |= (priv_set & OB_PRIV_TRIGGER) != 0 ? OB_PRIV_OTHERS_TRIGGER : 0;
  priv_others |= (priv_set & OB_PRIV_LOCK_TABLE) != 0 ? OB_PRIV_OTHERS_LOCK_TABLE : 0;
  if (OB_FAIL(dml.add_pk_column("user_id", ObSchemaUtils::get_extract_schema_id(
                                              db_priv_key.user_id_)))
      || OB_FAIL(dml.add_pk_column("database_name", ObHexEscapeSqlStr(db_priv_key.db_)))
      || OB_FAIL(dml.add_column("PRIV_ALTER", priv_set & OB_PRIV_ALTER ? 1 : 0))
      || OB_FAIL(dml.add_column("PRIV_CREATE", priv_set & OB_PRIV_CREATE ? 1 : 0))
      || OB_FAIL(dml.add_column("PRIV_DELETE", priv_set & OB_PRIV_DELETE ? 1 : 0))
      || OB_FAIL(dml.add_column("PRIV_DROP", priv_set & OB_PRIV_DROP ? 1 : 0))
      || OB_FAIL(dml.add_column("PRIV_GRANT_OPTION", priv_set & OB_PRIV_GRANT ? 1 : 0))
      || OB_FAIL(dml.add_column("PRIV_INSERT", priv_set & OB_PRIV_INSERT ? 1 : 0))
      || OB_FAIL(dml.add_column("PRIV_UPDATE", priv_set & OB_PRIV_UPDATE ? 1 : 0))
      || OB_FAIL(dml.add_column("PRIV_SELECT", priv_set & OB_PRIV_SELECT ? 1 : 0))
      || OB_FAIL(dml.add_column("PRIV_INDEX", priv_set & OB_PRIV_INDEX ? 1 : 0))
      || OB_FAIL(dml.add_column("PRIV_CREATE_VIEW", priv_set & OB_PRIV_CREATE_VIEW ? 1 : 0))
      || OB_FAIL(dml.add_column("PRIV_SHOW_VIEW", priv_set & OB_PRIV_SHOW_VIEW ? 1 : 0))
      || OB_FAIL(dml.add_gmt_modified())) {
  } else if (OB_FAIL(dml.add_column("PRIV_OTHERS", priv_others))) {
  }

  return ret;
}

/* construct DML for __all_sysauth */
int ObPrivSqlService::gen_grant_sys_priv_dml(
    const uint64_t grantee_id,
    const uint64_t option,
    const ObRawPriv &raw_priv,
    ObDMLSqlSplicer &dml)
{
  uint64_t pure_grantee_id;

  pure_grantee_id = ObSchemaUtils::get_extract_schema_id(grantee_id);
  int ret = OB_SUCCESS;
  if (OB_FAIL(dml.add_pk_column("grantee_id", pure_grantee_id))
      || OB_FAIL(dml.add_pk_column("priv_id", raw_priv))
      || OB_FAIL(dml.add_column("priv_option", option))
      || OB_FAIL(dml.add_gmt_modified())) {
  }
  return ret;
}

int ObPrivSqlService::alter_user_default_role(
    const ObUserInfo &user_info,
    const int64_t new_schema_version,
    const ObString *ddl_stmt_str,
    ObIArray<uint64_t> &role_id_array,
    ObIArray<uint64_t> &disable_flag_array,
    ObISQLClient &sql_client)
{
  int ret = OB_SUCCESS;
  
  
  const uint64_t user_id = user_info.get_user_id();
  uint64_t role_id = OB_INVALID_ID;

  if (!is_valid_id(user_id)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObDMLSqlSplicer dml;
    int64_t affected_rows = 0;
    ObDMLExecHelper exec(sql_client);

    for (int64_t i = 0; OB_SUCC(ret) && i < role_id_array.count(); i++) {
      dml.reset();

      role_id = role_id_array.at(i);
      if (OB_FAIL(dml.add_pk_column("grantee_id", ObSchemaUtils::get_extract_schema_id(
                                                  user_id)))
          || OB_FAIL(dml.add_pk_column("role_id", ObSchemaUtils::get_extract_schema_id(
                                                  role_id)))
          || OB_FAIL(dml.add_column("disable_flag",disable_flag_array.at(i)))
          || OB_FAIL(dml.add_gmt_modified())) {
      }

      // replace __all_role_grantee_map
      OZ (exec.exec_update(OB_ALL_ROLE_GRANTEE_MAP_TNAME, dml, affected_rows));
      if (OB_SUCC(ret) && !is_single_row(affected_rows)) {
        ret = OB_ERR_UNEXPECTED;
      }

      // insert __all_role_grantee_map_history
      OZ (dml.add_pk_column("schema_version", new_schema_version));
      OZ (dml.add_column("is_deleted", 0));
      OZ (exec.exec_insert(OB_ALL_ROLE_GRANTEE_MAP_HISTORY_TNAME, dml, affected_rows));
      if (OB_SUCC(ret) && !is_single_row(affected_rows)) {
        ret = OB_ERR_UNEXPECTED;
      }
    }

    // log operation
    if (OB_SUCC(ret)) {
      if (OB_FAIL((schema_service_.get_user_sql_service()).grant_revoke_user(user_info,
          new_schema_version,
          ddl_stmt_str,
          sql_client,
          false))) {
      }
    }
  }

  return ret;
}


int ObPrivSqlService::grant_revoke_role(
    const ObUserInfo &user_info,
    const common::ObIArray<uint64_t> &role_ids,
    // Instead of using role_ids, use specified_role_info directly when is not null.
    const ObUserInfo *specified_role_info,
    const int64_t new_schema_version,
    const common::ObString *ddl_stmt_str,
    common::ObISQLClient &sql_client,
    const bool is_grant,
    ObSchemaGetterGuard &schema_guard,
    const uint64_t option)
{
  int ret = OB_SUCCESS;
  
  const uint64_t grantee_id = user_info.get_user_id();
  const int64_t is_deleted = is_grant ? 0 : 1;
  ObSqlString sql;
  int64_t affected_rows = 0;

  // __all_role_grantee_map
  if (OB_FAIL(ret)) {
  } else if (is_grant) {
    // grant role to grantee
    // grant role to user (reentrantly)
    if (OB_FAIL(sql.append_fmt("REPLACE INTO %s VALUES ", OB_ALL_ROLE_GRANTEE_MAP_TNAME))) {
    } else {
      for (int64_t i = 0; OB_SUCC(ret) && i < role_ids.count(); i++) {
        const uint64_t role_id = role_ids.at(i);
        if (0 != i) {
          if (OB_FAIL(sql.append_fmt(", "))) {
          }
        }
        // gmt_create, gmt_modified
        if (FAILEDx(sql.append_fmt("(now(6), now(6), %" PRIu64 ", %" PRIu64 ", %" PRIu64 ", %" PRIu64 ")",
            ObSchemaUtils::get_extract_schema_id(grantee_id),
            ObSchemaUtils::get_extract_schema_id(role_id),
            option,
            static_cast<uint64_t>(1)  /* disable flag */))) {
        }
      }
      if (FAILEDx(sql_client.write(sql.ptr(), affected_rows))) {
      }
    }
  } else {
    // revoke role from grantee
    if (OB_FAIL(sql.append_fmt("DELETE FROM %s WHERE GRANTEE_ID = %" PRIu64 " and ROLE_ID IN (",
        OB_ALL_ROLE_GRANTEE_MAP_TNAME,
        ObSchemaUtils::get_extract_schema_id(grantee_id)))) {
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < role_ids.count(); i++) {
      const uint64_t role_id = role_ids.at(i);
      if (0 != i) {
        if (OB_FAIL(sql.append_fmt(", "))) {
        }
      }
      if (FAILEDx(sql.append_fmt("%" PRIu64 "", ObSchemaUtils::get_extract_schema_id(role_id)))) {
      }
    }
    if (OB_SUCC(ret)) {
      if (OB_FAIL(sql.append_fmt(")"))) {
      } else if (OB_FAIL(sql_client.write(sql.ptr(), affected_rows))) {
      } else if (role_ids.count() != affected_rows) {
        ret = OB_ERR_UNEXPECTED;
      }
    }
  }

  // insert into __all_role_grantee_map_history
  sql.reset();
  if (FAILEDx(sql.append_fmt("INSERT INTO %s VALUES ", OB_ALL_ROLE_GRANTEE_MAP_HISTORY_TNAME))) {
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < role_ids.count(); i++) {
      const uint64_t role_id = role_ids.at(i);
      if (0 != i) {
        if (OB_FAIL(sql.append_fmt(", "))) {
        }
      }
      if (FAILEDx(sql.append_fmt("(now(6), now(6), %" PRIu64 ", %" PRIu64 ", %" PRId64 ", %" PRId64 ", %" PRIu64 ", %" PRIu64 ")",
          ObSchemaUtils::get_extract_schema_id(grantee_id),
          ObSchemaUtils::get_extract_schema_id(role_id),
          new_schema_version,
          is_deleted,
          option,
          static_cast<uint64_t>(1)/* disable flag */))) {
      }
    }
    if (OB_SUCC(ret)) {
      if (OB_FAIL(sql_client.write(sql.ptr(), affected_rows))) {
      } else if (role_ids.count() != affected_rows) {
        ret = OB_ERR_UNEXPECTED;
      }
    }
  }

  // log operations, update user_info
  if (OB_SUCC(ret)) {
    // If specified_role_info is not NULL, this grant sql is used after "create role" automaticlly,
    // therefore we do not log this sql into log_operation
    // to avoid remote machine redo this "grant" by setting ddl_stmt_str NULL
    if (is_grant && OB_NOT_NULL(specified_role_info)) {
      ddl_stmt_str = NULL;
    }
    if (OB_FAIL((schema_service_.get_user_sql_service()).grant_revoke_user(user_info,
        new_schema_version,
        ddl_stmt_str,
        sql_client,
        false))) {
    }
  }
  // log operations, update role_info
  if (OB_SUCC(ret)) {
    common::ObArray<ObUserInfo> role_infos;
    if (is_grant && OB_NOT_NULL(specified_role_info)) {
      // User role_info offered by ddl_operator
      if (OB_FAIL(role_infos.push_back(*specified_role_info))) {
      }
    } else {
      // Get role_info from schema
      for (int64_t i = 0; OB_SUCC(ret) && i < role_ids.count(); i++) {
        const uint64_t role_id = role_ids.at(i);
        const ObUserInfo *role= NULL;
        if (FAILEDx(schema_guard.get_user_info(role_id, role))) {
        } else if (NULL == role) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          const ObUserInfo role_info_tmp = *role;
          if (OB_FAIL(role_infos.push_back(role_info_tmp))) {
          }
        }
      }
    }

    if (OB_SUCC(ret)) {
      if (OB_FAIL((schema_service_.get_user_sql_service()).update_user_schema_version(role_infos,
          NULL,
          sql_client))) {
      }
    }
  }

  return ret;
}

int ObPrivSqlService::grant_sys_priv_to_ur(
    const uint64_t grantee_id,
    const uint64_t option,
    const ObRawPrivArray &priv_array,
    const int64_t new_schema_version,
    const common::ObString *ddl_stmt_str,
    common::ObISQLClient &sql_client,
    const bool is_grant,
    const bool is_revoke_all)
{
  int ret = OB_SUCCESS;
  
  ObDMLExecHelper exec(sql_client);
  ObSqlString sql;
  int64_t affected_rows = 0;
  // grant sys priv to grantee
  // grant sys priv to user (reentrantly)
  ObDMLSqlSplicer dml;
  ARRAY_FOREACH(priv_array, idx) {
    dml.reset();
    /*
     * There are three cases for grant:
     * 1. grant
     *      insert __all_sysauth
     * 2. grant with option
     *      insert __all_sysauth
     * 3. add addtional option
     *      replace __all_sysauth
     * There is only one case for revoke.
    */
    dml.reset();
    OZ (gen_grant_sys_priv_dml(grantee_id, option, priv_array.at(idx), dml));
    if (is_grant) {
      OZ (exec.exec_replace(OB_ALL_SYSAUTH_TNAME, dml, affected_rows));
    } else {
      OZ (exec.exec_delete(OB_ALL_SYSAUTH_TNAME, dml, affected_rows));
    }
    if (OB_SUCC(ret) && !is_single_row(affected_rows) && !is_double_row(affected_rows)) {
      ret = OB_ERR_UNEXPECTED;
    }
    // insert __all_sysauth_history
    OZ (dml.add_pk_column("schema_version", new_schema_version));
    OZ (dml.add_column("is_deleted", !is_grant));
    OZ (exec.exec_insert(OB_ALL_SYSAUTH_HISTORY_TNAME, dml, affected_rows));
    if (OB_SUCC(ret) && !is_single_row(affected_rows)) {
      ret = OB_ERR_UNEXPECTED;
    }
  }
  // log operations
  if (OB_SUCC(ret)) {
    ObSchemaOperation priv_operation;
    priv_operation.schema_version_ = new_schema_version;
    
    priv_operation.grantee_id_ = grantee_id;
    /* user_id reuse to store grantee_id */
    priv_operation.user_id_ = grantee_id;
    if (!is_revoke_all) {
      priv_operation.op_type_ = OB_DDL_SYS_PRIV_GRANT_REVOKE;
    } else {
      priv_operation.op_type_ = OB_DDL_SYS_PRIV_DELETE;
    }
    priv_operation.ddl_stmt_str_ = ddl_stmt_str ? *ddl_stmt_str : ObString();
    if (OB_FAIL(log_operation(priv_operation, sql_client))) {
    }
  }

  return ret;
}

int ObPrivSqlService::grant_object(
    const ObObjMysqlPrivSortKey &obj_mysql_priv_key,
    const ObPrivSet priv_set,
    const int64_t new_schema_version,
    const ObString *ddl_stmt_str,
    ObISQLClient &sql_client,
    const uint64_t option,
    const bool is_grant,
    const common::ObString &grantor,
    const common::ObString &grantor_host)
{
  int ret = OB_SUCCESS;
  const bool is_deleted = (priv_set == 0);
  if (!obj_mysql_priv_key.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    int64_t affected_rows = 0;
    ObDMLExecHelper exec(sql_client);
    ObDMLSqlSplicer dml;
    if (OB_FAIL(gen_obj_mysql_priv_dml(
            obj_mysql_priv_key, priv_set, dml, grantor, grantor_host))) {
    }
    if (OB_SUCC(ret)) {
      if (is_deleted) {
        if (OB_FAIL(exec.exec_delete(OB_ALL_OBJAUTH_MYSQL_TNAME, dml, affected_rows))) {
        }
      } else if (OB_FAIL(exec.exec_replace(
                     OB_ALL_OBJAUTH_MYSQL_TNAME, dml, affected_rows))) {
      }
      if (OB_FAIL(ret)) {
      } else if (!is_single_row(affected_rows) && !is_double_row(affected_rows)) {
        ret = OB_ERR_UNEXPECTED;
      }
    }

    if (OB_SUCC(ret)) {
      if (is_deleted) {
        if (OB_FAIL(dml.add_pk_column("schema_version", new_schema_version))
            || OB_FAIL(dml.add_column("is_deleted", is_deleted))) {
        } else if (OB_FAIL(exec.exec_replace(
                       OB_ALL_OBJAUTH_MYSQL_HISTORY_TNAME, dml, affected_rows))) {
        } else if (!is_single_row(affected_rows)) {
          ret = OB_ERR_UNEXPECTED;
        }
      } else if (OB_FAIL(add_obj_mysql_priv_history(
                     obj_mysql_priv_key,
                     priv_set,
                     new_schema_version,
                     sql_client,
                     grantor,
                     grantor_host))) {
      }
    }

    if (OB_SUCC(ret)) {
      ObSchemaOperation priv_operation;
      priv_operation.user_id_ = obj_mysql_priv_key.user_id_;
      priv_operation.obj_name_ = obj_mysql_priv_key.object_name_;
      priv_operation.obj_type_ = obj_mysql_priv_key.object_type_;
      priv_operation.op_type_ =
          is_deleted ? OB_DDL_DEL_OBJ_MYSQL_PRIV : OB_DDL_GRANT_OBJ_MYSQL_PRIV;
      priv_operation.schema_version_ = new_schema_version;
      priv_operation.ddl_stmt_str_ = ddl_stmt_str ? *ddl_stmt_str : ObString();
      if (OB_FAIL(log_operation(priv_operation, sql_client))) {
      }
    }
  }
  UNUSED(option);
  UNUSED(is_grant);
  return ret;
}

int ObPrivSqlService::revoke_object(
    const ObObjMysqlPrivSortKey &object_priv_key,
    const ObPrivSet priv_set,
    const int64_t new_schema_version,
    const ObString *ddl_stmt_str,
    ObISQLClient &sql_client,
    const common::ObString &grantor,
    const common::ObString &grantor_host)
{
  return grant_object(object_priv_key,
                      priv_set,
                      new_schema_version,
                      ddl_stmt_str,
                      sql_client,
                      NO_OPTION,
                      false,
                      grantor,
                      grantor_host);
}

int ObPrivSqlService::delete_obj_mysql_priv(
    const ObObjMysqlPriv &obj_priv,
    const int64_t new_schema_version,
    ObISQLClient &sql_client)
{
  int ret = OB_SUCCESS;
  if (!obj_priv.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const ObObjMysqlPrivSortKey object_priv_key = obj_priv.get_sort_key();
    OZ (grant_object(object_priv_key,
                     0,
                     new_schema_version,
                     NULL,
                     sql_client,
                     NO_OPTION,
                     false,
                     ObString(),
                     ObString()));
  }
  return ret;
}

int ObPrivSqlService::add_obj_mysql_priv_history(
    const ObObjMysqlPrivSortKey &obj_mysql_priv_key,
    const ObPrivSet &priv_set,
    const int64_t schema_version,
    common::ObISQLClient &sql_client,
    const common::ObString &grantor,
    const common::ObString &grantor_host)
{
  int ret = OB_SUCCESS;
  ObDMLExecHelper exec(sql_client);
  ObDMLSqlSplicer dml;
  int64_t affected_rows = 0;
  if (OB_FAIL(gen_obj_mysql_priv_dml(
          obj_mysql_priv_key, priv_set, dml, grantor, grantor_host))) {
  } else {
    const int64_t is_deleted = 0;
    if (OB_FAIL(dml.add_pk_column("schema_version", schema_version))
        || OB_FAIL(dml.add_column("is_deleted", is_deleted))) {
    } else if (OB_FAIL(exec.exec_replace(
                   OB_ALL_OBJAUTH_MYSQL_HISTORY_TNAME, dml, affected_rows))) {
    } else if (!is_single_row(affected_rows)) {
      ret = OB_ERR_UNEXPECTED;
    }
  }
  return ret;
}

int ObPrivSqlService::gen_obj_mysql_priv_dml(
    const ObObjMysqlPrivSortKey &obj_mysql_priv_key,
    const ObPrivSet &priv_set,
    ObDMLSqlSplicer &dml,
    const common::ObString &grantor,
    const common::ObString &grantor_host)
{
  int ret = OB_SUCCESS;
  int64_t all_priv = 0;
  if ((priv_set & OB_PRIV_READ) != 0) { all_priv |= 1; }
  if ((priv_set & OB_PRIV_WRITE) != 0) { all_priv |= 2; }
  if ((priv_set & OB_PRIV_GRANT) != 0) { all_priv |= 4; }
  if (OB_FAIL(dml.add_pk_column("user_id", obj_mysql_priv_key.user_id_))
      || OB_FAIL(dml.add_pk_column(
          "obj_name", ObHexEscapeSqlStr(obj_mysql_priv_key.object_name_)))
      || OB_FAIL(dml.add_pk_column("obj_type", obj_mysql_priv_key.object_type_))
      || OB_FAIL(dml.add_column("all_priv", all_priv))) {
  } else if (grantor.length() > 0 && OB_FAIL(dml.add_column("GRANTOR", grantor))) {
  } else if (grantor_host.length() > 0
             && OB_FAIL(dml.add_column("GRANTOR_HOST", grantor_host))) {
  }
  return ret;
}

} //end of schema
} //end of share
} //end of oceanbase
