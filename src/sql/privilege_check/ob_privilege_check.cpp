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

#define USING_LOG_PREFIX SQL_SESSION
#include "sql/privilege_check/ob_privilege_check.h"
#include "lib/utility/ob_smart_call.h"
#include "sql/resolver/cmd/ob_load_data_stmt.h"

#include "sql/resolver/ddl/ob_create_table_stmt.h"
#include "sql/resolver/ddl/ob_create_database_stmt.h"
#include "sql/resolver/ddl/ob_alter_table_stmt.h"
#include "sql/resolver/cmd/ob_variable_set_stmt.h" // ObVariableSetStmt
#include "sql/resolver/ddl/ob_create_outline_stmt.h"
#include "sql/resolver/ddl/ob_alter_outline_stmt.h"
#include "sql/resolver/ddl/ob_drop_outline_stmt.h"
#include "sql/resolver/ddl/ob_drop_database_stmt.h"
#include "sql/resolver/ddl/ob_drop_index_stmt.h"
#include "sql/resolver/ddl/ob_drop_table_stmt.h"
#include "sql/resolver/dcl/ob_revoke_stmt.h"
#include "sql/resolver/dcl/ob_set_password_stmt.h"
#include "sql/resolver/dml/ob_update_stmt.h"
#include "sql/resolver/dcl/ob_grant_stmt.h"
#include "sql/resolver/dcl/ob_revoke_stmt.h"
#include "sql/resolver/ddl/ob_alter_database_stmt.h"
#include "sql/resolver/ddl/ob_truncate_table_stmt.h"
#include "sql/resolver/ddl/ob_rename_table_stmt.h"
#include "sql/resolver/ddl/ob_create_table_like_stmt.h"
#include "sql/resolver/ddl/ob_fork_table_stmt.h"
#include "sql/resolver/ddl/ob_fork_database_stmt.h"
#include "sql/resolver/ddl/ob_recyclebin_restore_stmt.h"
#include "sql/resolver/cmd/ob_call_procedure_stmt.h"
#include "sql/resolver/ddl/ob_lock_table_stmt.h"
#include "sql/resolver/ddl/ob_alter_routine_stmt.h"
#include "sql/resolver/ddl/ob_drop_routine_stmt.h"
#include "sql/resolver/ddl/ob_trigger_stmt.h"
#include "sql/resolver/ddl/ob_create_package_stmt.h"
#include "sql/resolver/ddl/ob_drop_package_stmt.h"
#include "sql/resolver/ddl/ob_optimize_stmt.h"
#include "sql/resolver/ddl/ob_analyze_stmt.h"
#include "sql/resolver/dcl/ob_alter_user_role_stmt.h"
#include "sql/optimizer/ob_optimizer_util.h"
#include "sql/resolver/cmd/ob_merge_table_stmt.h"
#include "sql/resolver/cmd/create_extension_stmt.h"
#include "sql/resolver/cmd/alter_extension_stmt.h"
#include "sql/resolver/cmd/drop_extension_stmt.h"

namespace oceanbase {
using namespace share;
using namespace share::schema;
using namespace common;
namespace sql {
#define ADD_NEED_PRIV(need_priv)                                              \
    if (OB_SUCC(ret) && OB_FAIL(need_privs.push_back(need_priv))) {           \
      LOG_WARN("Fail to add need_priv", K(need_priv), K(ret));                \
    }

int err_stmt_type_priv(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  UNUSED(session_priv);
  UNUSED(need_privs);
  int ret = OB_SUCCESS;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ret = OB_ERR_UNEXPECTED;
    LOG_ERROR("Stmt type should not be here", K(ret), "stmt type", basic_stmt->get_stmt_type());
  }
  return ret;
}

///@brief if you sure no priv needed for the stmt
int no_priv_needed(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  UNUSED(session_priv);
  UNUSED(basic_stmt);
  UNUSED(need_privs);
  return OB_SUCCESS;
}

// Package removal defers object-level authorization until the locked snapshot.
int get_drop_extension_stmt_need_privs(
    const ObSessionPrivInfo &session_priv, const ObStmt *basic_stmt, ObIArray<ObNeedPriv> &need_privs)
{
  UNUSED(need_privs);
  if (nullptr == basic_stmt || basic_stmt->get_stmt_type() != stmt::T_DROP_EXTENSION) return OB_INVALID_ARGUMENT;
  if (!session_priv.is_valid()) return OB_ERR_NO_PRIVILEGE;
  const auto &statement = *static_cast<const DropExtensionStmt *>(basic_stmt);
  if (statement.database_name().empty() || statement.database_id() == OB_INVALID_ID) return OB_INVALID_ARGUMENT;
  // Extension ownership and per-member ALTER ROUTINE grants cannot be inferred
  // from a name alone. Root MUST check both using its locked catalog snapshot;
  // a blanket database DROP/ALTER grant would reject valid object-level owners.
  return OB_SUCCESS;
}

// Initial installation support is pure SQL routines. Every member still passes
// normal resolution and DDL privilege checks; this is only package admission.
int get_create_extension_stmt_need_privs(
    const ObSessionPrivInfo &session_priv, const ObStmt *basic_stmt, ObIArray<ObNeedPriv> &need_privs)
{
  UNUSED(session_priv);
  if (nullptr == basic_stmt || basic_stmt->get_stmt_type() != stmt::T_CREATE_EXTENSION) {
    return OB_INVALID_ARGUMENT;
  }
  const auto &statement = *static_cast<const CreateExtensionStmt *>(basic_stmt);
  if (statement.database_name().empty() || statement.database_id() == OB_INVALID_ID) return OB_INVALID_ARGUMENT;
  ObNeedPriv privilege;
  privilege.db_ = statement.database_name();
  privilege.priv_level_ = OB_PRIV_DB_LEVEL;
  privilege.priv_set_ = OB_PRIV_CREATE_ROUTINE;
  return need_privs.push_back(privilege);
}

int get_alter_extension_stmt_need_privs(
    const ObSessionPrivInfo &session_priv, const ObStmt *basic_stmt, ObIArray<ObNeedPriv> &need_privs)
{
  UNUSED(need_privs);
  if (basic_stmt == nullptr || basic_stmt->get_stmt_type() != stmt::T_ALTER_EXTENSION) return OB_INVALID_ARGUMENT;
  if (!session_priv.is_valid()) return OB_ERR_NO_PRIVILEGE;
  const auto &statement = *static_cast<const AlterExtensionStmt *>(basic_stmt);
  if (statement.database_name().empty() || statement.database_id() == 0 ||
      statement.database_id() == OB_INVALID_ID) return OB_INVALID_ARGUMENT;
  // Root checks the installed owner on observation AND under the update lock;
  // each resolved operation then checks its real object privileges. Requiring
  // blanket database CREATE/ALTER rights here would reject attribute-only or
  // empty updates by an owner with sufficient object-level grants.
  return OB_SUCCESS;
}

/* Determine if expr contains columns from the specified table, the table level is marked by expr level and rel ids */
int expr_has_col_in_tab(
    const ObRawExpr *expr,
    const ObRelIds &rel_ids,
    bool& exists)
{
  int ret = OB_SUCCESS;
  bool is_stack_overflow = false;
  if (OB_ISNULL(expr)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(check_stack_overflow(is_stack_overflow))) {
  } else if (is_stack_overflow) {
    ret = OB_SIZE_OVERFLOW;
  } else if (expr->is_column_ref_expr()) {
    if (rel_ids.is_superset(expr->get_relation_ids())) {
      exists = true;
    }
  } else if (expr->has_flag(CNT_COLUMN)) {
    for (int64_t i = 0; OB_SUCC(ret) && !exists && i < expr->get_param_count(); ++i) {
      OZ (expr_has_col_in_tab(expr->get_param_expr(i), rel_ids, exists));
    }
  }
  return ret;
}

int add_col_priv_to_need_priv(
    const ObStmt *basic_stmt,
    const TableItem &table_item,
    ObIArray<ObNeedPriv> &need_privs)
{
  int ret = OB_SUCCESS;
  ObStmtExprGetter visitor;
  ObNeedPriv need_priv;
  need_priv.db_ = table_item.database_name_;
  need_priv.table_ = table_item.table_name_;
  need_priv.is_sys_table_ = table_item.is_system_table_;
  need_priv.is_for_update_ = table_item.for_update_;
  need_priv.priv_level_ = OB_PRIV_TABLE_LEVEL;
  const uint64_t table_id = table_item.table_id_;
  visitor.set_relation_scope();
  visitor.remove_scope(SCOPE_DML_COLUMN);
  visitor.remove_scope(SCOPE_DML_CONSTRAINT);
  visitor.remove_scope(SCOPE_DMLINFOS);
  ObSEArray<ObRawExpr *, 4> col_exprs;
  bool has_dml_info = false;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (basic_stmt->is_dml_write_stmt() &&
             OB_FAIL(static_cast<const ObDelUpdStmt*>(basic_stmt)->has_dml_table_info(
                                                            table_item.table_id_, has_dml_info))) {
  } else if (has_dml_info) {
    stmt::StmtType stmt_type = basic_stmt->get_stmt_type();
    switch (stmt_type) {
      case stmt::T_DELETE: {
        need_priv.priv_set_ = OB_PRIV_DELETE;
        ADD_NEED_PRIV(need_priv);
        break;
      }
      case stmt::T_REPLACE:
      case stmt::T_INSERT: {
        visitor.remove_scope(SCOPE_INSERT_DESC);
        visitor.remove_scope(SCOPE_DML_VALUE);
        const ObInsertStmt *insert_stmt = NULL;
        insert_stmt = static_cast<const ObInsertStmt*>(basic_stmt);
        if (OB_ISNULL(insert_stmt)) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          ObColumnRefRawExpr *value_desc = NULL;
          if (insert_stmt->is_replace()) {
            need_priv.priv_set_ = OB_PRIV_DELETE;
            ADD_NEED_PRIV(need_priv);
            need_priv.columns_.reuse();
          }
          need_priv.priv_set_ = OB_PRIV_INSERT;
          for (int i = 0; OB_SUCC(ret) && i < insert_stmt->get_values_desc().count(); ++i) {
            if (OB_ISNULL(value_desc = insert_stmt->get_values_desc().at(i))) {
              ret = OB_ERR_UNEXPECTED;
            } else if (table_id == value_desc->get_table_id()
                      && value_desc->get_column_id() >= OB_APP_MIN_COLUMN_ID) {
              OZ (need_priv.columns_.push_back(value_desc->get_column_name()));
            }
          }
          if (OB_SUCC(ret)) {
            ADD_NEED_PRIV(need_priv);
            need_priv.columns_.reuse();
          }

          if (OB_FAIL(ret)) {
          } else if (insert_stmt->is_insert_up()) {
            const ObIArray<ObAssignment> &assigns = insert_stmt->get_table_assignments();
            need_priv.priv_set_ = OB_PRIV_UPDATE;
            for (int j = 0; OB_SUCC(ret) && j < assigns.count(); ++j) {
              if (!assigns.at(j).is_implicit_) {
                const ObColumnRefRawExpr *col_expr = assigns.at(j).column_expr_;
                const ObRawExpr *expr = assigns.at(j).expr_;
                if (OB_ISNULL(col_expr) || OB_ISNULL(expr)) {
                  ret = OB_ERR_UNEXPECTED;
                } else if (OB_FAIL(ObRawExprUtils::extract_column_exprs(expr, col_exprs))) {
                } else if (col_expr->get_table_id() == table_id 
                        && col_expr->get_column_id() >= OB_APP_MIN_COLUMN_ID) {
                  OZ (need_priv.columns_.push_back(col_expr->get_column_name()));
                }
              }
            }
            if (OB_SUCC(ret)) {
              ADD_NEED_PRIV(need_priv);
              need_priv.columns_.reuse();
            }
          }
        }

        if (OB_SUCC(ret)) {
          if (OB_FAIL(append(col_exprs, insert_stmt->get_insert_table_info().column_in_values_vector_))) {
          }
        }

        break;
      }
      case stmt::T_UPDATE: {
        need_priv.priv_set_ = OB_PRIV_UPDATE;
        const ObUpdateStmt *update_stmt = NULL;
        update_stmt = static_cast<const ObUpdateStmt*>(basic_stmt);
        if (OB_ISNULL(update_stmt)) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          for (int i = 0; OB_SUCC(ret) && i < update_stmt->get_update_table_info().count(); ++i) {
            ObUpdateTableInfo* table_info = update_stmt->get_update_table_info().at(i);
            if (OB_ISNULL(table_info)) {
              ret = OB_ERR_UNEXPECTED;
            } else if (table_info->table_id_ == table_id) {
              const ObAssignments &assigns = table_info->assignments_;
              for (int j = 0; OB_SUCC(ret) && j < assigns.count(); ++j) {
                if (!assigns.at(j).is_implicit_) {
                  const ObColumnRefRawExpr *col_expr = assigns.at(j).column_expr_;
                  const ObRawExpr *value_expr = assigns.at(j).expr_;
                  if (OB_ISNULL(col_expr)) {
                    ret = OB_ERR_UNEXPECTED;
                  } else if (col_expr->get_table_id() == table_id 
                          && col_expr->get_column_id() >= OB_APP_MIN_COLUMN_ID) {
                    OZ (need_priv.columns_.push_back(col_expr->get_column_name()));
                  } else if (OB_FAIL(ObRawExprUtils::extract_column_exprs(value_expr, col_exprs))) {
                  }
                }
              }
            }
          }
        }
        if (OB_SUCC(ret)) {
          ADD_NEED_PRIV(need_priv);
          need_priv.columns_.reuse();
        }
        break;
      }
      default : {
        break;
      }
    }
  }
  if (OB_SUCC(ret)) {
    ObSEArray<ObRawExpr *, 4> rel_exprs;
    need_priv.priv_set_ = OB_PRIV_SELECT;
    if (OB_FAIL(static_cast<const ObDMLStmt *>(basic_stmt)->get_relation_exprs(rel_exprs, visitor))) {
    } else if (OB_FAIL(ObRawExprUtils::extract_column_exprs(rel_exprs, col_exprs))) {
    } else {
      for (int64_t i = 0; OB_SUCC(ret) && i < col_exprs.count(); i++) {
        if (OB_ISNULL(col_exprs.at(i)) || OB_UNLIKELY(!col_exprs.at(i)->is_column_ref_expr())) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          ObColumnRefRawExpr *col_expr = static_cast<ObColumnRefRawExpr *>(col_exprs.at(i));
          if (OB_ISNULL(col_expr)) {
            ret = OB_ERR_UNEXPECTED;
          } else if (col_expr->get_table_id() == table_id && col_expr->get_column_id() >= OB_APP_MIN_COLUMN_ID) {
            OZ (need_priv.columns_.push_back(col_expr->get_column_name()));
          }
        }
      }
      if (OB_SUCC(ret)) {
        if (need_priv.columns_.empty()) {
          if (basic_stmt->is_select_stmt()) {
            need_priv.check_any_column_priv_ = true;
            ADD_NEED_PRIV(need_priv);
            need_priv.check_any_column_priv_ = false;
          }
        } else {
          ADD_NEED_PRIV(need_priv);
          need_priv.columns_.reuse();
        }
      }
    }
  }
  return ret;
}

int get_dml_stmt_need_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObNeedPriv need_priv;
    stmt::StmtType stmt_type = basic_stmt->get_stmt_type();
    switch (stmt_type) {
      case stmt::T_SELECT : {
        const ObSelectStmt *select_stmt = static_cast<const ObSelectStmt*>(basic_stmt);
        if (select_stmt->is_from_show_stmt()) {
          //do not check priv for show stmt.
          // Now most show statements filter out information that the user does not have permission to see
          break;
        }
      }//fall through for non-show select
      case stmt::T_INSERT :
      case stmt::T_REPLACE :
      case stmt::T_DELETE :
      case stmt::T_UPDATE : {
        ObPrivSet priv_set = 0;
        ObString op_literal;
        if (stmt::T_SELECT == stmt_type) {
          priv_set = OB_PRIV_SELECT;
          op_literal = ObString::make_string("SELECT");
          const ObSelectStmt *select_stmt = static_cast<const ObSelectStmt*>(basic_stmt);
          if (select_stmt->is_select_into_outfile() || select_stmt->is_select_into_dumpfile()) {
            ObNeedPriv need_priv;
            need_priv.priv_set_ = OB_PRIV_FILE;
            need_priv.priv_level_ = OB_PRIV_USER_LEVEL;
            ADD_NEED_PRIV(need_priv);
          }
        } else if (stmt::T_INSERT == stmt_type) {
          priv_set = OB_PRIV_INSERT;
          op_literal = ObString::make_string("INSERT");
          if (static_cast<const ObInsertStmt*>(basic_stmt)->is_insert_up()) {
            priv_set |= (OB_PRIV_UPDATE | OB_PRIV_SELECT);
            op_literal = ObString::make_string("INSERT, UPDATE");
          }
          op_literal = ObString::make_string("INSERT");
        } else if (stmt::T_REPLACE == stmt_type) {
          priv_set = OB_PRIV_INSERT | OB_PRIV_DELETE;
          op_literal = ObString::make_string("INSERT, DELETE");
        } else if (stmt::T_DELETE == stmt_type) {
          priv_set = OB_PRIV_DELETE | OB_PRIV_SELECT;
          op_literal = ObString::make_string("DELETE");
        } else if (stmt::T_UPDATE == stmt_type) {
          priv_set = OB_PRIV_UPDATE | OB_PRIV_SELECT;
          op_literal = ObString::make_string("UPDATE");
        } else { } //do nothing
        const ObDMLStmt *dml_stmt = static_cast<const ObDMLStmt*>(basic_stmt);
        int64_t table_size = dml_stmt->get_table_size();
        for (int64_t i = 0; OB_SUCC(ret) && i < table_size; i++) {
          const TableItem *table_item = dml_stmt->get_table_item(i);
          if (OB_ISNULL(table_item)) {
            ret = OB_ERR_UNEXPECTED;
          } else if (TableItem::BASE_TABLE == table_item->type_
            || TableItem::ALIAS_TABLE == table_item->type_
            || table_item->is_view_table_) {
            need_priv.db_ = table_item->database_name_;
            need_priv.table_ = table_item->table_name_;
            need_priv.is_sys_table_ = table_item->is_system_table_;
            need_priv.is_for_update_ = table_item->for_update_;
            need_priv.priv_level_ = OB_PRIV_TABLE_LEVEL;
            //no check for information_schema select
            if (stmt::T_SELECT != dml_stmt->get_stmt_type()
                && ObPrivilegeCheck::is_mysql_org_table(table_item->database_name_, table_item->table_name_)) {
              ret = OB_ERR_NO_TABLE_PRIVILEGE;
              LOG_USER_ERROR(OB_ERR_NO_TABLE_PRIVILEGE, op_literal.length(), op_literal.ptr(),
                             session_priv.user_name_.length(), session_priv.user_name_.ptr(),
                             session_priv.host_name_.length(),session_priv.host_name_.ptr(),
                             table_item->table_name_.length(), table_item->table_name_.ptr());
            }
            if (OB_SUCC(ret)) {
              bool has = false;
              if (stmt::T_SELECT == dml_stmt->get_stmt_type()) {
                need_priv.priv_set_ = priv_set;
              } else if (OB_FAIL(static_cast<const ObDelUpdStmt*>(dml_stmt)->has_dml_table_info(
                                                              table_item->table_id_, has))) {
              } else {
                need_priv.priv_set_ = has ? priv_set : OB_PRIV_SELECT;
              }
            }
            if (OB_SUCC(ret)) {
              if (table_item->is_view_table_ && !table_item->alias_name_.empty()) {
                if (table_item->is_extended_all_or_user_sys_view_for_alias()) {
                  need_priv.priv_set_ &= ~OB_PRIV_SELECT;
                }
              } else if (table_item->is_extended_all_or_user_sys_view()) {
                need_priv.priv_set_ &= ~OB_PRIV_SELECT;
              }
            }
            if (OB_SUCC(ret)) {
              if (OB_FAIL(add_col_priv_to_need_priv(basic_stmt, *table_item, need_privs))) {
              }
            }
          }
        }
        break;
      }
      default: {
        ret = OB_ERR_UNEXPECTED;
      }
    }
  }
  return ret;
}

int get_alter_table_stmt_need_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(stmt::T_ALTER_TABLE != basic_stmt->get_stmt_type())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObNeedPriv need_priv;
    const ObAlterTableStmt *stmt = static_cast<const ObAlterTableStmt*>(basic_stmt);
    const ObSArray<obcall::ObCreateForeignKeyArg> &foreign_keys = stmt->get_read_only_foreign_key_arg_list();
    if (stmt->has_rename_action()) {
      need_priv.db_ = stmt->get_org_database_name();
      need_priv.table_ = stmt->get_org_table_name();
      need_priv.priv_set_ = OB_PRIV_ALTER | OB_PRIV_DROP;
      need_priv.priv_level_ = OB_PRIV_TABLE_LEVEL;
      ADD_NEED_PRIV(need_priv);
      need_priv.db_ = stmt->get_database_name();
      need_priv.table_ = stmt->get_table_name();
      need_priv.priv_set_ = OB_PRIV_CREATE | OB_PRIV_INSERT;
      need_priv.priv_level_ = OB_PRIV_TABLE_LEVEL;
      ADD_NEED_PRIV(need_priv);
    } else {
      need_priv.db_ = stmt->get_org_database_name();
      need_priv.table_ = stmt->get_org_table_name();
      need_priv.priv_set_ = OB_PRIV_ALTER;
      need_priv.priv_level_ = OB_PRIV_TABLE_LEVEL;
      ADD_NEED_PRIV(need_priv);

    }
    // check references privilege
    if (OB_SUCC(ret)) {
      for (int64_t i = 0; OB_SUCC(ret) && i < foreign_keys.count(); i++) {
        need_priv.db_ = foreign_keys.at(i).parent_database_;
        need_priv.table_ = foreign_keys.at(i).parent_table_;
        need_priv.priv_level_ = OB_PRIV_TABLE_LEVEL;
        need_priv.priv_set_ = OB_PRIV_REFERENCES;
        ADD_NEED_PRIV(need_priv);
      }
    }
  }
  return ret;
}

int get_create_database_stmt_need_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(stmt::T_CREATE_DATABASE != basic_stmt->get_stmt_type())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObNeedPriv need_priv;
    const ObCreateDatabaseStmt *stmt = static_cast<const ObCreateDatabaseStmt*>(basic_stmt);
    if (OB_FAIL(ret)) {
    } else {
      need_priv.db_ = stmt->get_database_name();
      need_priv.priv_set_ = OB_PRIV_CREATE;
      need_priv.priv_level_ = OB_PRIV_DB_LEVEL;
      ADD_NEED_PRIV(need_priv);
    }
  }
  return ret;
}

int get_alter_database_stmt_need_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(stmt::T_ALTER_DATABASE != basic_stmt->get_stmt_type())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObNeedPriv need_priv;
    const ObAlterDatabaseStmt *stmt = static_cast<const ObAlterDatabaseStmt*>(basic_stmt);
    const ObString &db_name = stmt->get_database_name();
    if (0 == db_name.case_compare(OB_INFORMATION_SCHEMA_NAME)
        || 0 == db_name.case_compare(OB_SYS_DATABASE_NAME)) {
      ret = OB_ERR_NO_DB_PRIVILEGE;
      LOG_USER_ERROR(OB_ERR_NO_DB_PRIVILEGE, session_priv.user_name_.length(), session_priv.user_name_.ptr(),
                     session_priv.host_name_.length(), session_priv.host_name_.ptr(),
                     db_name.length(), db_name.ptr());
    } else {
      need_priv.db_ = stmt->get_database_name();
      need_priv.priv_set_ = OB_PRIV_ALTER;
      need_priv.priv_level_ = OB_PRIV_DB_LEVEL;
      ADD_NEED_PRIV(need_priv);
    }
  }
  return ret;
}

int get_drop_database_stmt_need_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(stmt::T_DROP_DATABASE != basic_stmt->get_stmt_type())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObNeedPriv need_priv;
    const ObDropDatabaseStmt *stmt = static_cast<const ObDropDatabaseStmt*>(basic_stmt);
    if (OB_FAIL(ObPrivilegeCheck::can_do_drop_operation_on_db(session_priv, stmt->get_database_name()))) {
    } else {
      need_priv.db_ = stmt->get_database_name();
      need_priv.priv_set_ = OB_PRIV_DROP;
      need_priv.priv_level_ = OB_PRIV_DB_LEVEL;
      ADD_NEED_PRIV(need_priv);
    }
  }
  return ret;
}

int get_create_table_stmt_need_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(stmt::T_CREATE_TABLE != basic_stmt->get_stmt_type())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObNeedPriv need_priv;
    const ObCreateTableStmt *stmt = static_cast<const ObCreateTableStmt*>(basic_stmt);
    if (OB_FAIL(ret)) {
    } else if (stmt->is_view_table()){
      for (int64_t i = 0; i < stmt->get_view_need_privs().count(); i++) {
        LOG_INFO("output need privs", K(stmt->get_view_need_privs().at(i)), K(i));
      }
      if (OB_FAIL(need_privs.assign(stmt->get_view_need_privs()))) {
      }
    } else {
      const ObSelectStmt *select_stmt = stmt->get_sub_select();
      const ObSArray<obcall::ObCreateForeignKeyArg> &foreign_keys = stmt->get_read_only_foreign_key_arg_list();
      if (NULL != select_stmt) {
        need_priv.priv_set_ = OB_PRIV_CREATE | OB_PRIV_INSERT;
      } else {
        need_priv.priv_set_ = OB_PRIV_CREATE;
      }
      need_priv.db_ = stmt->get_database_name();
      need_priv.table_ = stmt->get_table_name();
      need_priv.priv_level_ = OB_PRIV_TABLE_LEVEL;
      ADD_NEED_PRIV(need_priv);
      if (OB_SUCC(ret) && NULL != select_stmt) {
        OZ (ObPrivilegeCheck::get_stmt_need_privs(session_priv, select_stmt, need_privs));
      }
      // check references privilege
      if (OB_SUCC(ret)) {
        for (int64_t i = 0; OB_SUCC(ret) && i < foreign_keys.count(); i++) {
          need_priv.db_ = foreign_keys.at(i).parent_database_;
          need_priv.table_ = foreign_keys.at(i).parent_table_;
          need_priv.priv_level_ = OB_PRIV_TABLE_LEVEL;
          need_priv.priv_set_ = OB_PRIV_REFERENCES;
          ADD_NEED_PRIV(need_priv);
        }
      }
    }
  }
  return ret;
}

int get_drop_table_stmt_need_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(stmt::T_DROP_TABLE != basic_stmt->get_stmt_type())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObNeedPriv need_priv;
    const ObDropTableStmt *stmt = static_cast<const ObDropTableStmt*>(basic_stmt);
    const ObIArray<obcall::ObTableItem> &tables = stmt->get_drop_table_arg().tables_;
    for (int64_t i = 0; OB_SUCC(ret) && i < tables.count(); i++) {
      const obcall::ObTableItem &table_item = tables.at(i);
      need_priv.db_ = table_item.database_name_;
      need_priv.table_ = table_item.table_name_;
      need_priv.priv_set_ = OB_PRIV_DROP;
      need_priv.priv_level_ = OB_PRIV_TABLE_LEVEL;
      ADD_NEED_PRIV(need_priv);
    }
  }
  return ret;
}

int get_create_outline_stmt_need_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  int ret = OB_SUCCESS;
  ObNeedPriv need_priv;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(stmt::T_CREATE_OUTLINE != basic_stmt->get_stmt_type())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const ObCreateOutlineStmt *stmt = static_cast<const ObCreateOutlineStmt*>(basic_stmt);
    need_priv.db_ = stmt->get_create_outline_arg().db_name_;
    need_priv.priv_set_ = OB_PRIV_CREATE;
    need_priv.priv_level_ = OB_PRIV_DB_LEVEL;
    ADD_NEED_PRIV(need_priv);
  }
  return ret;
}

int get_alter_outline_stmt_need_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  int ret = OB_SUCCESS;
  ObNeedPriv need_priv;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(stmt::T_ALTER_OUTLINE != basic_stmt->get_stmt_type())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const ObAlterOutlineStmt *stmt = static_cast<const ObAlterOutlineStmt*>(basic_stmt);
    need_priv.db_ = stmt->get_alter_outline_arg().db_name_;
    need_priv.priv_set_ = OB_PRIV_ALTER;
    need_priv.priv_level_ = OB_PRIV_DB_LEVEL;
    ADD_NEED_PRIV(need_priv);
  }
  return ret;
}

int get_drop_outline_stmt_need_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  int ret = OB_SUCCESS;
  ObNeedPriv need_priv;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(stmt::T_DROP_OUTLINE != basic_stmt->get_stmt_type())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const ObDropOutlineStmt *stmt = static_cast<const ObDropOutlineStmt*>(basic_stmt);
    need_priv.db_ = stmt->get_drop_outline_arg().db_name_;
    need_priv.priv_set_ = OB_PRIV_DROP;
    need_priv.priv_level_ = OB_PRIV_DB_LEVEL;
    ADD_NEED_PRIV(need_priv);
  }
  return ret;
}

int get_create_index_stmt_need_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(stmt::T_CREATE_INDEX != basic_stmt->get_stmt_type())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObNeedPriv need_priv;
    const ObCreateIndexStmt *stmt = static_cast<const ObCreateIndexStmt*>(basic_stmt);
    need_priv.db_ = stmt->get_database_name();
    need_priv.table_ = stmt->get_table_name();
    need_priv.priv_set_ = OB_PRIV_INDEX;
    need_priv.priv_level_ = OB_PRIV_TABLE_LEVEL;
    ADD_NEED_PRIV(need_priv);
  }
  return ret;
}

int get_drop_index_stmt_need_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(stmt::T_DROP_INDEX != basic_stmt->get_stmt_type())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObNeedPriv need_priv;
    const ObDropIndexStmt *stmt = static_cast<const ObDropIndexStmt*>(basic_stmt);
    need_priv.db_ = stmt->get_database_name();
    need_priv.table_ = stmt->get_table_name();
    need_priv.priv_set_ = OB_PRIV_INDEX;
    need_priv.priv_level_ = OB_PRIV_TABLE_LEVEL;
    ADD_NEED_PRIV(need_priv);
  }
  return ret;
}

static int get_native_routine_dcl_need_privs(const ObSessionPrivInfo &session,
    const obcall::NativeRoutinePrivilegeTarget &target, const ObString &database,
    const ObString &name, uint64_t object, ObObjectType type, ObPrivLevel level,
    ObPrivSet rights, bool create_user, ObIArray<ObNeedPriv> &needs)
{
  const ObPrivSet operations = OB_PRIV_EXECUTE | OB_PRIV_ALTER_ROUTINE;
  if (!target.resolved_ || !target.is_valid() || level != OB_PRIV_ROUTINE_LEVEL ||
      type != ObObjectType::FUNCTION || object != target.routine_.get_routine_id() ||
      name.case_compare(target.routine_.get_routine_name()) != 0 ||
      (rights & operations) == 0 || (rights & ~(operations | OB_PRIV_GRANT)) != 0)
    return OB_INVALID_ARGUMENT;
  int ret = ObPrivilegeCheck::can_do_grant_on_db_table(session, rights, database, name);
  if (ret != OB_SUCCESS) return ret;
  ObNeedPriv need(database, name, OB_PRIV_ROUTINE_LEVEL, rights | OB_PRIV_GRANT,
      false, ObObjectType::FUNCTION);
  need.native_routine_id_ = object;
  need.native_routine_version_ = target.routine_.get_schema_version();
  if (OB_FAIL(needs.push_back(need))) return ret;
  if (create_user) {
    ObNeedPriv user(ObString(), ObString(), OB_PRIV_USER_LEVEL, OB_PRIV_CREATE_USER, false);
    ret = needs.push_back(user);
  }
  return ret;
}

template <typename Stmt>
static int append_grant_or_revoke_need_privs(const Stmt *stmt, ObNeedPriv &need_priv,
                                             ObIArray<ObNeedPriv> &need_privs)
{
  int ret = OB_SUCCESS;
  need_priv.db_ = stmt->get_database_name();
  need_priv.table_ = stmt->get_table_name();
  need_priv.priv_set_ = stmt->get_priv_set() | OB_PRIV_GRANT;
  need_priv.priv_level_ = stmt->get_grant_level();
  need_priv.obj_type_ = stmt->get_object_type();
  ADD_NEED_PRIV(need_priv);
  #define DEF_COLUM_NEED_PRIV(priv_prefix, priv_type) \
    ObNeedPriv priv_prefix##_need_priv;  \
    priv_prefix##_need_priv.db_ = stmt->get_database_name(); \
    priv_prefix##_need_priv.table_ = stmt->get_table_name(); \
    priv_prefix##_need_priv.priv_set_ = priv_type | OB_PRIV_GRANT; \
    priv_prefix##_need_priv.priv_level_ = OB_PRIV_TABLE_LEVEL;

  DEF_COLUM_NEED_PRIV(sel, OB_PRIV_SELECT);
  DEF_COLUM_NEED_PRIV(ins, OB_PRIV_INSERT);
  DEF_COLUM_NEED_PRIV(upd, OB_PRIV_UPDATE);
  DEF_COLUM_NEED_PRIV(ref, OB_PRIV_REFERENCES);

  #undef DEF_COLUM_NEED_PRIV

  for (int64_t i = 0; OB_SUCC(ret) && i < stmt->get_column_privs().count(); i++) {
    const ObString &column_name = stmt->get_column_privs().at(i).first;
    ObPrivSet priv_set = stmt->get_column_privs().at(i).second;
    if ((stmt->get_priv_set() & priv_set) != 0) {
      //contains in table priv already.
    } else if (0 != (priv_set & OB_PRIV_SELECT)) {
      ret = sel_need_priv.columns_.push_back(column_name);
    } else if (0 != (priv_set & OB_PRIV_INSERT)) {
      ret = ins_need_priv.columns_.push_back(column_name);
    } else if (0 != (priv_set & OB_PRIV_UPDATE)) {
      ret = upd_need_priv.columns_.push_back(column_name);
    } else if (0 != (priv_set & OB_PRIV_REFERENCES)) {
      ret = ref_need_priv.columns_.push_back(column_name);
    }
  }

  #define ADD_COLUMN_NEED_PRIV(priv_prefix) \
    if (OB_FAIL(ret)) { \
    } else if (priv_prefix##_need_priv.columns_.count() != 0) { \
      ADD_NEED_PRIV(priv_prefix##_need_priv); \
    }

  ADD_COLUMN_NEED_PRIV(sel);
  ADD_COLUMN_NEED_PRIV(ins);
  ADD_COLUMN_NEED_PRIV(upd);
  ADD_COLUMN_NEED_PRIV(ref);
  #undef ADD_COLUMN_NEED_PRIV
  return ret;
}

int get_grant_stmt_need_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(stmt::T_GRANT != basic_stmt->get_stmt_type())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (!static_cast<const ObGrantStmt *>(basic_stmt)->native_target().is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (const auto *grant = static_cast<const ObGrantStmt *>(basic_stmt);
      grant->native_target().resolved_) {
    ret = get_native_routine_dcl_need_privs(session_priv, grant->native_target(),
        grant->get_database_name(), grant->get_table_name(), grant->get_object_id(),
        grant->get_object_type(), grant->get_grant_level(), grant->get_priv_set(),
        grant->need_create_user_priv(), need_privs);
  } else {
    ObNeedPriv need_priv;
    const ObGrantStmt *stmt = static_cast<const ObGrantStmt *>(basic_stmt);
    if (OB_FAIL(ObPrivilegeCheck::can_do_grant_on_db_table(session_priv, stmt->get_priv_set(),
                                         stmt->get_database_name(),
                                         stmt->get_table_name()))) {
    } else if (stmt->need_create_user_priv() &&
               !(session_priv.user_priv_set_ & OB_PRIV_CREATE_USER)) {
      ret = OB_ERR_CREATE_USER_WITH_GRANT;
      LOG_WARN("Need create user priv", K(ret), "user priv", ObPrintPrivSet(session_priv.user_priv_set_));
    } else if (is_root_user(session_priv.user_id_)) {
      //not neccessary
    } else {
      ret = append_grant_or_revoke_need_privs(stmt, need_priv, need_privs);
    }
  }
  return ret;
}

int get_revoke_stmt_need_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(stmt::T_REVOKE != basic_stmt->get_stmt_type())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (!static_cast<const ObRevokeStmt *>(basic_stmt)->native_target().is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (const auto *revoke = static_cast<const ObRevokeStmt *>(basic_stmt);
      revoke->native_target().resolved_) {
    ret = get_native_routine_dcl_need_privs(session_priv, revoke->native_target(),
        revoke->get_database_name(), revoke->get_table_name(), revoke->get_object_id(),
        revoke->get_object_type(), revoke->get_grant_level(), revoke->get_priv_set(), false, need_privs);
  } else if (is_root_user(session_priv.user_id_)) {
    // not necessary
  } else {
    ObNeedPriv need_priv;
    const ObRevokeStmt *stmt = static_cast<const ObRevokeStmt *>(basic_stmt);
    if (stmt->get_grant_level() == OB_PRIV_USER_LEVEL && stmt->get_priv_set() == OB_PRIV_ALL) {
      need_priv.db_ = stmt->get_database_name();
      need_priv.table_ = stmt->get_table_name();
      need_priv.priv_set_ = OB_PRIV_CREATE_USER;
      need_priv.priv_level_ = stmt->get_grant_level();
      need_priv.obj_type_ = stmt->get_object_type();
      ADD_NEED_PRIV(need_priv);

      ObSchemaGetterGuard schema_guard;
      bool need_add = false;
      CK (GCTX.schema_service_ != NULL);
      OZ(GCTX.schema_service_->get_runtime_schema_guard(schema_guard));
      for (int i = 0; OB_SUCC(ret) && i < stmt->get_users().count(); i++) {
        const ObUserInfo *user_info = NULL;
        OZ(schema_guard.get_user_info(stmt->get_users().at(i), user_info));
        CK (user_info != NULL);
        OX(need_add = (0 != (user_info->get_priv_set() & OB_PRIV_SUPER)));
      }
      if (OB_FAIL(ret)) {
      } else if (need_add) { //mysql8.0 if exists dynamic privs, then need SYSTEM_USER dynamic privilge to revoke all, now use SUPER to do so.
        need_priv.db_ = stmt->get_database_name();
        need_priv.table_ = stmt->get_table_name();
        need_priv.priv_set_ = OB_PRIV_SUPER;
        need_priv.priv_level_ = stmt->get_grant_level();
        need_priv.obj_type_ = stmt->get_object_type();
        ADD_NEED_PRIV(need_priv);
      }
    } else if (OB_FAIL(ObPrivilegeCheck::can_do_grant_on_db_table(session_priv, stmt->get_priv_set(),
                                         stmt->get_database_name(),
                                         stmt->get_table_name()))) {
    } else if (stmt->get_revoke_all()) {
      //check privs at resolver
    } else {
      ret = append_grant_or_revoke_need_privs(stmt, need_priv, need_privs);
    }
  }
  return ret;
}

int get_create_user_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  UNUSED(session_priv);
  int ret = OB_SUCCESS;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObNeedPriv need_priv;
    stmt::StmtType stmt_type = basic_stmt->get_stmt_type();
    switch (stmt_type) {//TODO deleted switch
      case stmt::T_LOCK_USER :
      case stmt::T_ALTER_USER_ROLE :
      case stmt::T_ALTER_USER:
      case stmt::T_SET_PASSWORD :
      case stmt::T_RENAME_USER :
      case stmt::T_DROP_USER :
      case stmt::T_CREATE_USER : {
        if (stmt::T_SET_PASSWORD == stmt_type
            && static_cast<const ObSetPasswordStmt*>(basic_stmt)->get_for_current_user()) {
        } else if (stmt::T_ALTER_USER_ROLE == stmt_type
                   && !!static_cast<const ObAlterUserRoleStmt*>(basic_stmt)->get_set_role_flag()) {
        } else {
          need_priv.priv_set_ = OB_PRIV_CREATE_USER;
          need_priv.priv_level_ = OB_PRIV_USER_LEVEL;
          ADD_NEED_PRIV(need_priv);
        }
        break;
      }
      default: {
        ret = OB_INVALID_ARGUMENT;
        break;
      }
    }
  }
  return ret;
}

int get_role_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  UNUSED(session_priv);
  int ret = OB_SUCCESS;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObNeedPriv need_priv;
    stmt::StmtType stmt_type = basic_stmt->get_stmt_type();
    switch (stmt_type) {
      case stmt::T_CREATE_ROLE: {
        need_priv.priv_set_ = OB_PRIV_CREATE_USER | OB_PRIV_CREATE_ROLE;
        need_priv.priv_level_ = OB_PRIV_USER_LEVEL;
        need_priv.priv_check_type_ = OB_PRIV_CHECK_ANY;
        ADD_NEED_PRIV(need_priv);
        break;
      }
      case stmt::T_DROP_ROLE: {
        need_priv.priv_set_ = OB_PRIV_CREATE_USER | OB_PRIV_DROP_ROLE;
        need_priv.priv_level_ = OB_PRIV_USER_LEVEL;
        need_priv.priv_check_type_ = OB_PRIV_CHECK_ANY;
        ADD_NEED_PRIV(need_priv);
        break;
      }
      case stmt::T_GRANT_ROLE: {
        need_priv.priv_set_ = OB_PRIV_SUPER;
        need_priv.priv_level_ = OB_PRIV_USER_LEVEL;
        ADD_NEED_PRIV(need_priv);
        break;
      }
      case stmt::T_REVOKE_ROLE: {
        need_priv.priv_set_ = OB_PRIV_SUPER;
        need_priv.priv_level_ = OB_PRIV_USER_LEVEL;
        ADD_NEED_PRIV(need_priv);
        break;
      }
      default: {
        ret = OB_INVALID_ARGUMENT;
        break;
      }
    }
  }
  return ret;
}

int get_variable_set_stmt_need_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  UNUSED(session_priv);
  int ret = OB_SUCCESS;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(stmt::T_VARIABLE_SET != basic_stmt->get_stmt_type())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObNeedPriv need_priv;
    const ObVariableSetStmt *stmt = static_cast<const ObVariableSetStmt *>(basic_stmt);
    if (stmt->has_global_variable()) {
      // Return alter system instead of super.
      need_priv.priv_set_ = OB_PRIV_ALTER_SYSTEM;
      need_priv.priv_level_ = OB_PRIV_USER_LEVEL;
      ADD_NEED_PRIV(need_priv);
    }
  }
  return ret;
}

int get_routine_stmt_need_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(stmt::T_CREATE_ROUTINE != basic_stmt->get_stmt_type() 
                        && stmt::T_DROP_ROUTINE != basic_stmt->get_stmt_type()
                        && stmt::T_ALTER_ROUTINE != basic_stmt->get_stmt_type())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (stmt::T_CREATE_ROUTINE == basic_stmt->get_stmt_type()) {
    const ObCreateRoutineStmt *stmt = static_cast<const ObCreateRoutineStmt*>(basic_stmt); 
    if (stmt->get_routine_arg().routine_info_.get_routine_type() == ObRoutineType::ROUTINE_PROCEDURE_TYPE 
        || stmt->get_routine_arg().routine_info_.get_routine_type() == ObRoutineType::ROUTINE_FUNCTION_TYPE) { 
      ObNeedPriv need_priv;
      need_priv.table_ = stmt->get_routine_arg().routine_info_.get_routine_name(); 
      need_priv.db_ = stmt->get_routine_arg().db_name_; 
      need_priv.obj_type_ = stmt->get_routine_arg().routine_info_.get_routine_type() == ObRoutineType::ROUTINE_PROCEDURE_TYPE ? ObObjectType::PROCEDURE : ObObjectType::FUNCTION; 
      need_priv.priv_level_ = OB_PRIV_ROUTINE_LEVEL; 
      need_priv.priv_set_ = OB_PRIV_CREATE_ROUTINE; 
      ADD_NEED_PRIV(need_priv); 
      if (stmt->get_routine_arg().routine_info_.is_native()) {
        ObNeedPriv native_priv;
        native_priv.priv_level_ = OB_PRIV_USER_LEVEL;
        native_priv.priv_set_ = OB_PRIV_SUPER;
        ADD_NEED_PRIV(native_priv);
      }
    }
  } else if (stmt::T_ALTER_ROUTINE == basic_stmt->get_stmt_type()) {
    const ObAlterRoutineStmt *stmt = static_cast<const ObAlterRoutineStmt*>(basic_stmt); 
    if (stmt->get_routine_arg().routine_info_.get_routine_type() == ObRoutineType::ROUTINE_PROCEDURE_TYPE 
        || stmt->get_routine_arg().routine_info_.get_routine_type() == ObRoutineType::ROUTINE_FUNCTION_TYPE) { 
      ObNeedPriv need_priv;
      need_priv.table_ = stmt->get_routine_arg().routine_info_.get_routine_name(); 
      need_priv.db_ = stmt->get_routine_arg().db_name_; 
      need_priv.obj_type_ = stmt->get_routine_arg().routine_info_.get_routine_type() == ObRoutineType::ROUTINE_PROCEDURE_TYPE ? ObObjectType::PROCEDURE : ObObjectType::FUNCTION; 
      need_priv.priv_level_ = OB_PRIV_ROUTINE_LEVEL; 
      need_priv.priv_set_ = OB_PRIV_ALTER_ROUTINE; 
      ADD_NEED_PRIV(need_priv); 
    }
  } else if (stmt::T_DROP_ROUTINE == basic_stmt->get_stmt_type()) {
    const ObDropRoutineStmt *stmt = static_cast<const ObDropRoutineStmt*>(basic_stmt); 
    if (stmt->get_routine_arg().routine_type_ == ObRoutineType::ROUTINE_PROCEDURE_TYPE 
        || stmt->get_routine_arg().routine_type_ == ObRoutineType::ROUTINE_FUNCTION_TYPE) { 
      ObNeedPriv need_priv;
      need_priv.table_ = stmt->get_routine_arg().routine_name_; 
      need_priv.db_ = stmt->get_routine_arg().db_name_; 
      need_priv.obj_type_ = stmt->get_routine_arg().routine_type_ == ObRoutineType::ROUTINE_PROCEDURE_TYPE ? ObObjectType::PROCEDURE : ObObjectType::FUNCTION; 
      need_priv.priv_level_ = OB_PRIV_ROUTINE_LEVEL; 
      need_priv.priv_set_ = OB_PRIV_ALTER_ROUTINE; 
      ADD_NEED_PRIV(need_priv); 
    }
  }
  return ret;
}

int get_table_maintenance_stmt_need_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  UNUSED(session_priv);
  int ret = OB_SUCCESS;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (stmt::T_OPTIMIZE_TABLE == basic_stmt->get_stmt_type()) {
    const auto &tables = static_cast<const ObOptimizeTableStmt *>(basic_stmt)->get_optimize_table_arg().tables_;
    for (int64_t i = 0; OB_SUCC(ret) && i < tables.count(); ++i) {
      ObNeedPriv need_priv;
      need_priv.priv_level_ = OB_PRIV_TABLE_LEVEL;
      need_priv.db_ = tables.at(i).database_name_;
      need_priv.table_ = tables.at(i).table_name_;
      need_priv.priv_set_ = OB_PRIV_SELECT | OB_PRIV_INSERT;
      ADD_NEED_PRIV(need_priv);
    }
  } else if (stmt::T_ANALYZE == basic_stmt->get_stmt_type()) {
    const auto &tables = static_cast<const ObAnalyzeStmt *>(basic_stmt)->get_tables();
    for (int64_t i = 0; OB_SUCC(ret) && i < tables.count(); ++i) {
      ObNeedPriv need_priv;
      need_priv.priv_level_ = OB_PRIV_TABLE_LEVEL;
      need_priv.db_ = tables.at(i).get_database_name();
      need_priv.table_ = tables.at(i).get_table_name();
      need_priv.priv_set_ = OB_PRIV_SELECT | OB_PRIV_INSERT;
      ADD_NEED_PRIV(need_priv);
    }
  } else {
    ret = OB_INVALID_ARGUMENT;
  }
  return ret;
}

int get_package_stmt_need_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  UNUSED(session_priv);
  int ret = OB_SUCCESS;
  ObNeedPriv need_priv;
  need_priv.priv_level_ = OB_PRIV_DB_LEVEL;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (stmt::T_CREATE_PACKAGE == basic_stmt->get_stmt_type()
             || stmt::T_CREATE_PACKAGE_BODY == basic_stmt->get_stmt_type()) {
    const obcall::ObCreatePackageArg &arg =
        static_cast<const ObCreatePackageStmt *>(basic_stmt)->get_create_package_arg();
    need_priv.db_ = arg.db_name_;
    need_priv.priv_set_ = OB_PRIV_CREATE_ROUTINE;
    // A body supplies executable code for an existing specification. Replacing
    // either part must not be authorized by CREATE ROUTINE alone.
    if (arg.is_replace_ || arg.package_info_.is_package_body()) {
      need_priv.priv_set_ |= OB_PRIV_ALTER_ROUTINE;
    }
    ADD_NEED_PRIV(need_priv);
  } else if (stmt::T_DROP_PACKAGE == basic_stmt->get_stmt_type()) {
    need_priv.db_ = static_cast<const ObDropPackageStmt *>(basic_stmt)->get_drop_package_arg().db_name_;
    need_priv.priv_set_ = OB_PRIV_ALTER_ROUTINE;
    ADD_NEED_PRIV(need_priv);
  } else {
    ret = OB_INVALID_ARGUMENT;
  }
  return ret;
}

int get_trigger_stmt_need_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(stmt::T_CREATE_TRIGGER != basic_stmt->get_stmt_type()
                        && stmt::T_DROP_TRIGGER != basic_stmt->get_stmt_type())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    if (stmt::T_CREATE_TRIGGER == basic_stmt->get_stmt_type()) {
      const ObCreateTriggerStmt *stmt = static_cast<const ObCreateTriggerStmt*>(basic_stmt);
      ObNeedPriv need_priv;
      need_priv.table_ = stmt->get_trigger_arg().base_object_name_;
      need_priv.db_ = stmt->get_trigger_arg().base_object_database_;
      need_priv.priv_level_ = OB_PRIV_TABLE_LEVEL;
      need_priv.priv_set_ = OB_PRIV_TRIGGER;
      ADD_NEED_PRIV(need_priv);
    } else if (stmt::T_DROP_TRIGGER == basic_stmt->get_stmt_type()) {
      const ObDropTriggerStmt *stmt = static_cast<const ObDropTriggerStmt*>(basic_stmt);
      if(stmt->is_exist) {
        ObNeedPriv need_priv;
        need_priv.table_ = stmt->trigger_table_name_;
        need_priv.db_ = stmt->get_trigger_arg().trigger_database_;
        need_priv.priv_level_ = OB_PRIV_TABLE_LEVEL;
        need_priv.priv_set_ = OB_PRIV_TRIGGER;
        ADD_NEED_PRIV(need_priv);
      }
    }
  }
  return ret;
}

int get_truncate_table_stmt_need_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(stmt::T_TRUNCATE_TABLE != basic_stmt->get_stmt_type())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObNeedPriv need_priv;
    const ObTruncateTableStmt *stmt = static_cast<const ObTruncateTableStmt *>(basic_stmt);
    need_priv.db_ = stmt->get_database_name();
    need_priv.table_ = stmt->get_table_name();
    need_priv.priv_set_ = OB_PRIV_DROP;
    need_priv.priv_level_ = OB_PRIV_TABLE_LEVEL;
    ADD_NEED_PRIV(need_priv);
  }
  return ret;
}

int get_rename_table_stmt_need_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(stmt::T_RENAME_TABLE != basic_stmt->get_stmt_type())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObNeedPriv need_priv;
    const ObRenameTableStmt *stmt = static_cast<const ObRenameTableStmt *>(basic_stmt);
    {
      const obcall::ObRenameTableArg &arg = stmt->get_rename_table_arg();
      for (int64_t idx = 0; OB_SUCC(ret) && idx < arg.rename_table_items_.count(); ++idx) {
        const obcall::ObRenameTableItem &table_item = arg.rename_table_items_.at(idx);
        need_priv.db_ = table_item.origin_db_name_;
        need_priv.table_ = table_item.origin_table_name_;
        need_priv.priv_set_ = OB_PRIV_DROP | OB_PRIV_ALTER;
        need_priv.priv_level_ = OB_PRIV_TABLE_LEVEL;
        ADD_NEED_PRIV(need_priv);
        need_priv.db_ = table_item.new_db_name_;
        need_priv.table_ = table_item.new_table_name_;
        need_priv.priv_set_ = OB_PRIV_CREATE | OB_PRIV_INSERT;
        need_priv.priv_level_ = OB_PRIV_TABLE_LEVEL;
        ADD_NEED_PRIV(need_priv);
      }
    }
  }
  return ret;
}

int get_create_table_like_stmt_need_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(stmt::T_CREATE_TABLE_LIKE != basic_stmt->get_stmt_type())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObNeedPriv need_priv;
    const ObCreateTableLikeStmt *stmt = static_cast<const ObCreateTableLikeStmt *>(basic_stmt);
    if (OB_FAIL(ret)) {
    } else {
      need_priv.db_ = stmt->get_origin_db_name();
      need_priv.table_ = stmt->get_origin_table_name();
      need_priv.priv_set_ = OB_PRIV_SELECT;
      need_priv.priv_level_ = OB_PRIV_TABLE_LEVEL;
      ADD_NEED_PRIV(need_priv);
      need_priv.db_ = stmt->get_new_db_name();
      need_priv.table_ = stmt->get_new_table_name();
      need_priv.priv_set_ = OB_PRIV_CREATE;
      need_priv.priv_level_ = OB_PRIV_TABLE_LEVEL;
      ADD_NEED_PRIV(need_priv);
    }
  }
  return ret;
}

int get_fork_table_stmt_need_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(stmt::T_FORK_TABLE != basic_stmt->get_stmt_type())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObNeedPriv need_priv;
    const ObForkTableStmt *stmt = static_cast<const ObForkTableStmt *>(basic_stmt);
    const obcall::ObForkTableArg &fork_table_arg = stmt->get_fork_table_arg();
    if (OB_FAIL(ret)) {
    } else {
      // Need SELECT privilege on source table
      need_priv.db_ = fork_table_arg.src_database_name_;
      need_priv.table_ = fork_table_arg.src_table_name_;
      need_priv.priv_set_ = OB_PRIV_SELECT;
      need_priv.priv_level_ = OB_PRIV_TABLE_LEVEL;
      ADD_NEED_PRIV(need_priv);
      // Need CREATE privilege on destination database
      need_priv.db_ = fork_table_arg.dst_database_name_;
      need_priv.table_ = fork_table_arg.dst_table_name_;
      need_priv.priv_set_ = OB_PRIV_CREATE;
      need_priv.priv_level_ = OB_PRIV_TABLE_LEVEL;
      ADD_NEED_PRIV(need_priv);
    }
  }
  return ret;
}

int get_fork_database_stmt_need_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(stmt::T_FORK_DATABASE != basic_stmt->get_stmt_type())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObNeedPriv need_priv;
    const ObForkDatabaseStmt *stmt = static_cast<const ObForkDatabaseStmt *>(basic_stmt);
    const obcall::ObForkDatabaseArg &fork_database_arg = stmt->get_fork_database_arg();
    if (OB_FAIL(ret)) {
    } else {
      // Need SELECT privilege on source database
      need_priv.db_ = fork_database_arg.src_database_name_;
      need_priv.priv_set_ = OB_PRIV_SELECT;
      need_priv.priv_level_ = OB_PRIV_DB_LEVEL;
      ADD_NEED_PRIV(need_priv);
      // Need CREATE privilege on destination database
      need_priv.db_ = fork_database_arg.dst_database_name_;
      need_priv.priv_set_ = OB_PRIV_CREATE;
      need_priv.priv_level_ = OB_PRIV_DB_LEVEL;
      ADD_NEED_PRIV(need_priv);
    }
  }
  return ret;
}

int get_server_super_priv(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObNeedPriv need_priv;
    need_priv.priv_set_ = OB_PRIV_SUPER;
    need_priv.priv_level_ = OB_PRIV_USER_LEVEL;
    ADD_NEED_PRIV(need_priv);
  }
  return ret;
}

int get_server_alter_system_priv(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObNeedPriv need_priv;
    need_priv.priv_set_ = OB_PRIV_ALTER_SYSTEM;
    need_priv.priv_level_ = OB_PRIV_USER_LEVEL;
    ADD_NEED_PRIV(need_priv);
  }
  return ret;
}

int get_boot_strap_stmt_need_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(stmt::T_BOOTSTRAP != basic_stmt->get_stmt_type())) {
    ret = OB_INVALID_ARGUMENT;
    LOG_WARN("Stmt type should be T_BOOTSTRAP",
             K(ret), "stmt type", basic_stmt->get_stmt_type());
  } else {
    ObNeedPriv need_priv;
    need_priv.priv_set_ = OB_PRIV_BOOTSTRAP;
    need_priv.priv_level_ = OB_PRIV_USER_LEVEL;
    ADD_NEED_PRIV(need_priv);
  }
  return ret;
}

int get_load_data_stmt_need_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  UNUSED(session_priv);
  int ret = OB_SUCCESS;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(stmt::T_LOAD_DATA != basic_stmt->get_stmt_type())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const ObLoadDataStmt *load_data_stmt = static_cast<const ObLoadDataStmt *>(basic_stmt);
    if (OB_SUCC(ret)) {
      ObNeedPriv need_priv;
      need_priv.db_ = load_data_stmt->get_load_arguments().database_name_;
      need_priv.table_ = load_data_stmt->get_load_arguments().table_name_;
      need_priv.priv_set_ = OB_PRIV_INSERT;
      need_priv.is_sys_table_ = false;
      need_priv.is_for_update_ = false;
      need_priv.priv_level_ = OB_PRIV_TABLE_LEVEL;
      ADD_NEED_PRIV(need_priv);
    }
    if (OB_SUCC(ret)) {
      ObNeedPriv need_priv;
      need_priv.priv_set_ = OB_PRIV_FILE;
      need_priv.priv_level_ = OB_PRIV_USER_LEVEL;
      ADD_NEED_PRIV(need_priv);
    }
  }

  return ret;
}

int get_restore_table_stmt_need_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  UNUSED(session_priv);
  int ret = OB_SUCCESS;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (stmt::T_RECYCLEBIN_RESTORE_TABLE != basic_stmt->get_stmt_type()) {
    ret = OB_INVALID_ARGUMENT;
    LOG_WARN("Stmt type should be T_RECYCLEBIN_RESTORE_TABLE",
             K(ret), "stmt type", basic_stmt->get_stmt_type());
  } else {
    ObNeedPriv need_priv;
    need_priv.priv_set_ = OB_PRIV_SUPER;
    need_priv.priv_level_ = OB_PRIV_USER_LEVEL;
    ADD_NEED_PRIV(need_priv);
  }
  return ret;
}

int get_purge_recyclebin_stmt_need_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  UNUSED(session_priv);
  int ret = OB_SUCCESS;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (stmt::T_PURGE_RECYCLEBIN != basic_stmt->get_stmt_type()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObNeedPriv need_priv;
    need_priv.priv_set_ = OB_PRIV_DROP;
    need_priv.priv_level_ = OB_PRIV_USER_LEVEL;
    ADD_NEED_PRIV(need_priv);
  }
  return ret;
}

int get_restore_database_stmt_need_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  UNUSED(session_priv);
  int ret = OB_SUCCESS;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(stmt::T_RECYCLEBIN_RESTORE_DATABASE != basic_stmt->get_stmt_type())) {
    ret = OB_INVALID_ARGUMENT;
    LOG_WARN("Stmt type should be T_RECYCLEBIN_RESTORE_DATABASE",
             K(ret), "stmt type", basic_stmt->get_stmt_type());
  } else {
    ObNeedPriv need_priv;
    need_priv.priv_set_ = OB_PRIV_SUPER;
    need_priv.priv_level_ = OB_PRIV_USER_LEVEL;
    ADD_NEED_PRIV(need_priv);
  }
  return ret;
}

int get_purge_table_stmt_need_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  UNUSED(session_priv);
  int ret = OB_SUCCESS;
  if (OB_ISNULL(stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(stmt::T_PURGE_TABLE != stmt->get_stmt_type())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObNeedPriv need_priv;
    need_priv.priv_set_ = OB_PRIV_SUPER;
    need_priv.priv_level_ = OB_PRIV_USER_LEVEL;
    ADD_NEED_PRIV(need_priv);
  }
  return ret;
}

int get_purge_index_stmt_need_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  UNUSED(session_priv);
  int ret = OB_SUCCESS;
  if (OB_ISNULL(stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(stmt::T_PURGE_INDEX != stmt->get_stmt_type())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObNeedPriv need_priv;
    need_priv.priv_set_ = OB_PRIV_SUPER;
    need_priv.priv_level_ = OB_PRIV_USER_LEVEL;
    ADD_NEED_PRIV(need_priv);
  }
  return ret;
}

int get_purge_database_stmt_need_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  UNUSED(session_priv);
  int ret = OB_SUCCESS;
  if (OB_ISNULL(stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(stmt::T_PURGE_DATABASE != stmt->get_stmt_type())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObNeedPriv need_priv;
    need_priv.priv_set_ = OB_PRIV_SUPER;
    need_priv.priv_level_ = OB_PRIV_USER_LEVEL;
    ADD_NEED_PRIV(need_priv);
  }
  return ret;

}

int get_lock_table_priv(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  int ret = OB_SUCCESS;
  ObNeedPriv need_priv;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(stmt::T_LOCK_TABLE != basic_stmt->get_stmt_type())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    const ObLockTableStmt *stmt = static_cast<const ObLockTableStmt*>(basic_stmt);
    int64_t table_size = stmt->get_table_size();
    for (int64_t i = 0; OB_SUCC(ret) && i < table_size; i++) {
      const TableItem *table_item = stmt->get_table_item(i);
      if (OB_ISNULL(table_item)) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        need_priv.db_ = table_item->database_name_;
        need_priv.priv_set_ = OB_PRIV_LOCK_TABLE;
        need_priv.priv_level_ = OB_PRIV_DB_LEVEL;
        ADD_NEED_PRIV(need_priv);

        if (OB_SUCC(ret)) {
          need_priv.db_ = table_item->database_name_;
          need_priv.table_ = table_item->table_name_;
          need_priv.is_sys_table_ = table_item->is_system_table_;
          need_priv.is_for_update_ = table_item->for_update_;
          need_priv.priv_set_ = OB_PRIV_SELECT;
          need_priv.priv_level_ = OB_PRIV_TABLE_LEVEL;
          ADD_NEED_PRIV(need_priv);
        }
      }
    }
  }
  return ret;
}

int get_merge_table_stmt_need_privs(
    const ObSessionPrivInfo &session_priv,
    const ObStmt *basic_stmt,
    ObIArray<ObNeedPriv> &need_privs)
{
  int ret = OB_SUCCESS;
  UNUSED(session_priv);
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (stmt::T_MERGE_TABLE != basic_stmt->get_stmt_type()) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    const ObMergeTableStmt *merge_stmt = static_cast<const ObMergeTableStmt *>(basic_stmt);
    ObNeedPriv need_priv;
    need_priv.priv_level_ = OB_PRIV_TABLE_LEVEL;
    need_priv.is_sys_table_ = false;
    need_priv.db_ = merge_stmt->get_inc_db_name();
    need_priv.table_ = merge_stmt->get_inc_table_name();
    need_priv.priv_set_ = OB_PRIV_SELECT;
    ADD_NEED_PRIV(need_priv);
    if (OB_SUCC(ret)) {
      need_priv.db_ = merge_stmt->get_cur_db_name();
      need_priv.table_ = merge_stmt->get_cur_table_name();
      need_priv.priv_set_ = OB_PRIV_SELECT | OB_PRIV_INSERT | OB_PRIV_UPDATE;
      ADD_NEED_PRIV(need_priv);
    }
  }
  return ret;
}

const ObGetStmtNeedPrivsFunc ObPrivilegeCheck::priv_check_funcs_[] =
{
#define OB_STMT_TYPE_DEF(stmt_type, priv_check_func, id, action_type) priv_check_func,
#include "share/statement/ob_stmt_type.h"
#undef OB_STMT_TYPE_DEF
};

int ObPrivilegeCheck::check_read_only(const ObSqlCtx &ctx,
                                      const stmt::StmtType stmt_type,
                                      const bool has_global_variable,
                                      const ObStmtNeedPrivs &stmt_need_privs)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(ctx.session_info_) || OB_ISNULL(ctx.schema_guard_)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (ctx.session_info_->has_user_super_privilege()) {
    // super priv check
  } else {
    if (ObStmt::is_write_stmt(stmt_type, has_global_variable) &&
        OB_FAIL(ctx.schema_guard_->verify_read_only(
                                                    stmt_need_privs))) {
    }
  }
  return ret;
}

/* New entry point for permission checking. */
int ObPrivilegeCheck::check_privilege_new(
    const ObSqlCtx &ctx,
    const ObStmt *basic_stmt,
    ObStmtNeedPrivs &stmt_need_privs)
{
  int ret = OB_SUCCESS;
  OZ (check_privilege(ctx, basic_stmt, stmt_need_privs));
  return ret;
}

int ObPrivilegeCheck::check_privilege(
    const ObSqlCtx &ctx,
    const ObStmt *basic_stmt,
    ObStmtNeedPrivs &stmt_need_privs)
{
  int ret = OB_SUCCESS;
  if (ctx.disable_privilege_check_ == PRIV_CHECK_FLAG_DISABLE) {
    //do not check privilege
  } else {
    if (OB_ISNULL(basic_stmt)
        || OB_ISNULL(ctx.session_info_)
        || OB_ISNULL(ctx.schema_guard_)) {
      ret = OB_INVALID_ARGUMENT;
    } else if (basic_stmt->is_explain_stmt()) {
      basic_stmt = static_cast<const ObExplainStmt*>(basic_stmt)->get_explain_query_stmt();
      if (OB_ISNULL(basic_stmt)) {
        ret = OB_ERR_UNEXPECTED;
      }
    } else {
      //do nothing
    }

    if (OB_SUCC(ret)) {
      common::ObSEArray<ObNeedPriv, 4> tmp_need_privs;
      ObSessionPrivInfo session_priv;
      bool has_global_variable = false;
      if (OB_FAIL(ctx.session_info_->get_session_priv_info(session_priv))) {
      } else if (OB_FAIL(get_stmt_need_privs(session_priv, basic_stmt, tmp_need_privs))) {
      } else if (OB_FAIL(stmt_need_privs.need_privs_.assign(tmp_need_privs))) {
      } else if (basic_stmt->get_stmt_type() == stmt::T_VARIABLE_SET) {
        has_global_variable = 
                           static_cast<const ObVariableSetStmt*>(basic_stmt)->has_global_variable();
      }
      OZ (check_read_only(ctx, basic_stmt->get_stmt_type(), has_global_variable, stmt_need_privs));
      if (OB_SUCC(ret) && OB_FAIL(check_privilege(ctx, stmt_need_privs))) {
        LOG_WARN("privilege check not passed", K(ret));
      }
    }
  }
  return ret;
}

int adjust_session_priv(ObSchemaGetterGuard &schema_guard,
                        ObSessionPrivInfo &session_priv) {
  int ret = OB_SUCCESS;
  const ObUserInfo *user_info = NULL;
  if (OB_ISNULL(user_info = schema_guard.get_user_info(session_priv.user_id_))) {
    ret = OB_USER_NOT_EXIST;
  } else {
    session_priv.user_name_ = user_info->get_user_name_str();
    session_priv.host_name_ = user_info->get_host_name_str();
  }
  return ret;
}

int ObPrivilegeCheck::check_privilege(
    const ObSqlCtx &ctx,
    const ObStmtNeedPrivs &stmt_need_priv)
{
  int ret = OB_SUCCESS;
  if (ctx.disable_privilege_check_ == PRIV_CHECK_FLAG_DISABLE) {
    //do not check privilege
  } else {
    ObSessionPrivInfo session_priv;
    if (OB_ISNULL(ctx.session_info_) || OB_ISNULL(ctx.schema_guard_)) {
      ret = OB_INVALID_ARGUMENT;
    } else {
      if (OB_FAIL(ctx.session_info_->get_session_priv_info(session_priv))) {
      } else if (ctx.session_info_->get_user_id() != ctx.session_info_->get_priv_user_id()
          && OB_FAIL(adjust_session_priv(*ctx.schema_guard_, session_priv))) {
      } else if (OB_UNLIKELY(!session_priv.is_valid())) {
        ret = OB_INVALID_ARGUMENT;
      } else if (OB_FAIL(const_cast<ObSchemaGetterGuard *>(ctx.schema_guard_)->check_priv(
               session_priv, ctx.session_info_->get_enable_role_array(), stmt_need_priv))) {
      } else {
        //do nothing
      }
      LOG_DEBUG("check priv",
                K(session_priv),
                "enable_roles", ctx.session_info_->get_enable_role_array());
    }
  }
  return ret;
}

int ObPrivilegeCheck::check_maintenance_priv(const ObSqlCtx &ctx,
                                            const ObString &database_name,
                                            const ObString &table_name,
                                            const ObPrivSet required_privs)
{
  int ret = OB_SUCCESS;
  ObSchemaGetterGuard *guard = const_cast<ObSchemaGetterGuard *>(ctx.schema_guard_);
  ObSQLSessionInfo *session = ctx.session_info_;
  if (OB_ISNULL(session) || OB_ISNULL(guard)
      || (database_name.empty() && !table_name.empty())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (!session->is_real_inner_session()) {
    ObSessionPrivInfo session_priv;
    ObArenaAllocator allocator(ObModIds::OB_TEMP_VARIABLES);
    ObStmtNeedPrivs required(allocator);
    ObNeedPriv need_priv;
    need_priv.db_ = database_name;
    need_priv.table_ = table_name;
    need_priv.priv_set_ = required_privs;
    need_priv.priv_level_ = database_name.empty() ? OB_PRIV_USER_LEVEL
                          : table_name.empty() ? OB_PRIV_DB_LEVEL : OB_PRIV_TABLE_LEVEL;
    if (OB_FAIL(guard->get_session_priv_info(session->get_priv_user_id(), database_name, session_priv))) {
    } else if (OB_FAIL(required.need_privs_.init(1))) {
    } else if (OB_FAIL(required.need_privs_.push_back(need_priv))) {
    } else {
      ret = guard->check_priv(session_priv, session->get_enable_role_array(), required);
    }
  }
  return ret;
}

int ObPrivilegeCheck::append_cte_stmts(const ObDMLStmt &stmt,
                                      bool include_unreferenced_ctes,
                                      ObIArray<ObSelectStmt *> &visited_ctes,
                                      ObIArray<ObSelectStmt *> &child_stmts)
{
  int ret = OB_SUCCESS;
  const ObIArray<TableItem *> &items = include_unreferenced_ctes
      ? stmt.get_cte_definitions() : stmt.get_table_items();
  for (int64_t i = 0; OB_SUCC(ret) && i < items.count(); ++i) {
    const TableItem *table_item = items.at(i);
    if (OB_ISNULL(table_item)) {
      ret = OB_ERR_UNEXPECTED;
    } else if ((include_unreferenced_ctes || table_item->is_temp_table())
               && OB_NOT_NULL(table_item->ref_query_)
               && !has_exist_in_array(visited_ctes, table_item->ref_query_)) {
      if (OB_FAIL(visited_ctes.push_back(table_item->ref_query_))) {
      } else if (OB_FAIL(child_stmts.push_back(table_item->ref_query_))) {
      }
    }
  }
  return ret;
}

int ObPrivilegeCheck::get_cte_definition_need_privs(const ObSQLSessionInfo &session_info,
                                                   const ObDMLStmt &stmt,
                                                   ObIArray<ObSelectStmt *> &visited_ctes,
                                                   ObIArray<ObNeedPriv> &need_privs)
{
  int ret = OB_SUCCESS;
  ObSEArray<ObSelectStmt *, 4> cte_stmts;
  ObSessionPrivInfo session_priv;
  const bool include_unreferenced_ctes = true;
  if (OB_FAIL(append_cte_stmts(stmt, include_unreferenced_ctes, visited_ctes, cte_stmts))) {
  } else if (!cte_stmts.empty() && OB_FAIL(session_info.get_session_priv_info(session_priv))) {
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < cte_stmts.count(); ++i) {
    if (OB_FAIL(SMART_CALL(get_stmt_need_privs(session_priv, cte_stmts.at(i),
                                               include_unreferenced_ctes, need_privs, visited_ctes)))) {
    }
  }
  return ret;
}

int ObPrivilegeCheck::get_stmt_need_privs(const ObSessionPrivInfo &session_priv,
                                          const ObStmt *basic_stmt,
                                          ObIArray<ObNeedPriv> &need_privs)
{
  ObSEArray<ObSelectStmt *, 4> visited_ctes;
  return get_stmt_need_privs(session_priv, basic_stmt, false /* include_unreferenced_ctes */,
                             need_privs, visited_ctes);
}

int ObPrivilegeCheck::get_stmt_need_privs(const ObSessionPrivInfo &session_priv,
                                          const ObStmt *basic_stmt,
                                          bool include_unreferenced_ctes,
                                          ObIArray<ObNeedPriv> &need_privs,
                                          ObIArray<ObSelectStmt *> &visited_ctes)
{
  int ret = OB_SUCCESS;
  const ObDMLStmt *dml_stmt = NULL;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(one_level_stmt_need_priv(session_priv, basic_stmt, need_privs))) {
  } else if (basic_stmt->is_show_stmt()
             || (stmt::T_SELECT == basic_stmt->get_stmt_type()
                 && static_cast<const ObSelectStmt*>(basic_stmt)->is_from_show_stmt())) {
    //do not check sub-stmt of show_stmt
  } else if ((dml_stmt = dynamic_cast<const ObDMLStmt*>(basic_stmt))) {
    ObArray<ObSelectStmt*> child_stmts;
    if (OB_FAIL(dml_stmt->get_child_stmts(child_stmts))) {
    } else if (OB_FAIL(append_cte_stmts(*dml_stmt, include_unreferenced_ctes, visited_ctes, child_stmts))) {
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < child_stmts.count(); ++i) {
      const ObSelectStmt *sub_stmt = child_stmts.at(i);
      if (OB_ISNULL(sub_stmt)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (sub_stmt->is_view_stmt() && ObStmt::is_dml_stmt(basic_stmt->get_stmt_type())) {
        //do not check privilege of view stmt
      } else if (OB_FAIL(SMART_CALL(get_stmt_need_privs(session_priv, sub_stmt,
                                                      include_unreferenced_ctes, need_privs, visited_ctes)))) {
      } else {
        //do nothing
      }
    }
  }
  return ret;
}


int ObPrivilegeCheck::one_level_stmt_need_priv(const ObSessionPrivInfo &session_priv,
                                               const ObStmt *basic_stmt,
                                               ObIArray<ObNeedPriv> &need_privs)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(basic_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(!session_priv.is_valid())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    stmt::StmtType stmt_type = basic_stmt->get_stmt_type();
    if (stmt_type < 0
        || stmt::get_stmt_type_idx(stmt_type) >= static_cast<int64_t>(sizeof(priv_check_funcs_) / sizeof(ObGetStmtNeedPrivsFunc))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_ISNULL(priv_check_funcs_[stmt::get_stmt_type_idx(stmt_type)])) {
      ret = OB_ERR_UNEXPECTED;
      LOG_WARN("No stmt privilege check function", K(ret), K(stmt_type));
    } else if (OB_FAIL(priv_check_funcs_[stmt::get_stmt_type_idx(stmt_type)](session_priv, basic_stmt, need_privs))) {
    } else { }//do nothing
  }
  return ret;
}

int ObPrivilegeCheck::can_do_grant_on_db_table(
    const ObSessionPrivInfo &session_priv,
    const ObPrivSet priv_set,
    const ObString &db_name,
    const ObString &table_name)
{
  int ret = OB_SUCCESS;
  if (0 == db_name.case_compare(OB_INFORMATION_SCHEMA_NAME)) {
    ret = OB_ERR_NO_DB_PRIVILEGE;
    LOG_USER_ERROR(OB_ERR_NO_DB_PRIVILEGE, session_priv.user_name_.length(), session_priv.user_name_.ptr(),
                   session_priv.host_name_.length(),session_priv.host_name_.ptr(),
                   db_name.length(), db_name.ptr());
  }
  return ret;
}

int ObPrivilegeCheck::can_do_drop_operation_on_db(
    const ObSessionPrivInfo &session_priv,
    const ObString &db_name)
{
  int ret = OB_SUCCESS;
  if (0 == db_name.case_compare(OB_INFORMATION_SCHEMA_NAME)
      || 0 == db_name.case_compare(OB_SYS_DATABASE_NAME)
      || 0 == db_name.case_compare(OB_RECYCLEBIN_SCHEMA_NAME)
      || 0 == db_name.case_compare(OB_PUBLIC_SCHEMA_NAME)
      || 0 == db_name.case_compare(OB_MYSQL_SCHEMA_NAME)) {
      ret = OB_ERR_NO_DB_PRIVILEGE;
      LOG_USER_ERROR(OB_ERR_NO_DB_PRIVILEGE, session_priv.user_name_.length(), session_priv.user_name_.ptr(),
                     session_priv.host_name_.length(),session_priv.host_name_.ptr(),
                     db_name.length(), db_name.ptr());
  }
  return ret;
}

bool ObPrivilegeCheck::is_mysql_org_table(const ObString &db_name, const ObString &table_name)
{
  bool bret = false;
  if (0 == db_name.case_compare(OB_MYSQL_SCHEMA_NAME)) {
     if (0 == table_name.case_compare("user") || 0 == table_name.case_compare("db")){
       bret = true;
     }
  }
  return bret;
}

int ObPrivilegeCheck::check_password_expired(const ObSqlCtx &ctx, const stmt::StmtType stmt_type)
{
  int ret = OB_SUCCESS;
  if (stmt::T_SET_PASSWORD == stmt_type) {
    // do nothing
  } else if (OB_ISNULL(ctx.session_info_)) {
    ret = OB_NOT_INIT;
  } else if (ctx.session_info_->is_password_expired()) {
    ret = OB_ERR_MUST_CHANGE_PASSWORD;
    LOG_WARN("the password is out of date, please change the password", K(ret));
  }
  return ret;
}

int ObPrivilegeCheck::check_password_expired_on_connection(const uint64_t user_id,
    ObSchemaGetterGuard &schema_guard,
    ObSQLSessionInfo &session)
{
  int ret = OB_SUCCESS;
  if (is_root_user(user_id)) {
    //do nothing
  } else if (OB_FAIL(check_password_life_time_mysql(user_id, schema_guard, session))) {
  }
  return ret;
}

int ObPrivilegeCheck::check_password_life_time_mysql(const uint64_t user_id,
    ObSchemaGetterGuard &schema_guard,
    ObSQLSessionInfo &session)
{
  int ret = OB_SUCCESS;
  const share::schema::ObUserInfo *user_info = NULL;
  uint64_t password_life_time = 0;
  if (OB_FAIL(session.get_sys_variable(share::SYS_VAR_DEFAULT_PASSWORD_LIFETIME,
                                              password_life_time))) {
  } else if (password_life_time != ObPasswordLifeTime::FOREVER) {
    if (OB_FAIL(schema_guard.get_user_info(user_id, user_info))) {
    } else if (NULL == user_info) {
      ret = OB_USER_NOT_EXIST;
    } else if (check_password_expired_time(user_info->get_password_last_changed(),
                                                  password_life_time)) {
      session.set_password_expired(true);
      LOG_WARN("the password may have expired", K(ret));
    }
  }
  return ret;
}

bool ObPrivilegeCheck::check_password_expired_time(int64_t password_last_changed_ts,
                                                  int64_t password_life_time)
{
  bool is_expired = false;
  int64_t now = ObClockGenerator::getClock();
  int64_t timeline = now - password_life_time * 24 * 60 * 60 * 1000 * 1000UL;
  if (OB_UNLIKELY(timeline < 0)) {
    /*do nothing*/
  } else if ((uint64_t)(timeline) > (uint64_t)password_last_changed_ts) {
    is_expired = true;
    LOG_WARN_RET(OB_SUCCESS, "the password is out of date, please change the password");
  }
  return is_expired;
}


#undef ADD_NEED_PRIV

}
}
