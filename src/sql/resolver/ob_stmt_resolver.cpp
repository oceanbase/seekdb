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

#define USING_LOG_PREFIX SQL_RESV
#include "sql/resolver/ob_stmt_resolver.h"

#include "sql/session/ob_sql_session_info.h"

namespace oceanbase
{
using namespace common;
using namespace share::schema;
namespace sql
{

uint64_t ObStmtResolver::generate_table_id()
{
  if (NULL != params_.query_ctx_) {
    return params_.query_ctx_->available_tb_id_--;
  } else {
    LOG_WARN_RET(OB_ERR_UNEXPECTED, "query ctx pointer is null");
    return OB_INVALID_ID;
  }
}

int ObStmtResolver::resolve_table_relation_node(const peg::Node *node,
                                                ObString &table_name,
                                                ObString &db_name,
                                                bool is_org/*false*/)
{
  int ret = OB_SUCCESS;
  bool is_db_explicit = false;
  if (OB_FAIL(resolve_table_relation_node_v2(node,
                                             table_name,
                                             db_name,
                                             is_db_explicit,
                                             is_org))) {
  } else {
    // do nothing
  }
  return ret;
}
// description: parse association table
//
// @param [in] node         The node related to the associated table
// @param [out] table_name  The associated table name filled into arg
// @param [out] db_name     The associated database name filled into arg

// @return oceanbase error code defined in lib/ob_errno.def
int ObStmtResolver::resolve_table_relation_node_v2(const peg::Node *node,
                                                   ObString &table_name,
                                                   ObString &db_name,
                                                   bool &is_db_explicit,
                                                   bool is_org /*false*/)
{
  const bool has_database = peg::relation_has_database(*node);
  return resolve_table_name(syntax_text(peg::relation_name(*node).text()),
      has_database, has_database ? syntax_text(peg::relation_database(*node).text()) : ObString(),
      table_name, db_name, is_db_explicit, is_org);
}

int ObStmtResolver::resolve_table_name(const ObString &table_text,
                                       bool has_database,
                                       const ObString &database_text,
                                       ObString &table_name,
                                       ObString &db_name,
                                       bool &is_db_explicit,
                                       bool is_org)
{
  int ret = OB_SUCCESS;
  is_db_explicit = false;
  ObNameCaseMode mode = OB_NAME_CASE_INVALID;
  ObCollationType cs_type = CS_TYPE_INVALID;
  if (OB_ISNULL(session_info_) || OB_ISNULL(allocator_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(ob_write_string(*allocator_, table_text, table_name))) {
  } else if (OB_FAIL(session_info_->get_name_case_mode(mode))) {
  } else if (OB_FAIL(session_info_->get_collation_connection(cs_type))) {
  } else {
    bool perserve_lettercase = (mode != OB_LOWERCASE_AND_INSENSITIVE);
    int tmp_ret = ObSQLUtils::check_and_convert_table_name(cs_type, perserve_lettercase, table_name);
    // Because the index table has a prefix, so when checking if table_name is too long for the first time, we need to continue to obtain db information to determine if it is an index table
    if (OB_SUCCESS == tmp_ret || OB_ERR_TOO_LONG_IDENT == tmp_ret
        || ((session_info_->get_ddl_info().is_ddl() || session_info_->get_ddl_info().is_dummy_ddl_for_inner_visibility()) &&
            OB_WRONG_TABLE_NAME == tmp_ret)) {
      if (!has_database) {
        if (is_org || params_.is_resolve_fake_cte_table_) {
          db_name = ObString::make_empty_string();
        } else if (session_info_->get_database_name().empty()) {
          ret = OB_ERR_NO_DB_SELECTED;
          LOG_WARN("No database selected");
        } else {
          db_name = session_info_->get_database_name();
        }
      } else {
        is_db_explicit = true;
        if (OB_FAIL(ob_write_string(*allocator_, database_text, db_name))) {
        } else if (OB_FAIL(ObSQLUtils::check_and_convert_db_name(cs_type, perserve_lettercase, db_name))) {
        } else {
          CK (OB_NOT_NULL(schema_checker_->get_schema_guard()));
          OZ (ObSQLUtils::cvt_db_name_to_org(*schema_checker_->get_schema_guard(),
                                             session_info_,
                                             db_name,
                                             allocator_));
        }
      }
      if (OB_SUCCESS == ret && (OB_ERR_TOO_LONG_IDENT == tmp_ret || OB_WRONG_TABLE_NAME == tmp_ret)) {
         // Directly querying the index table, the table name length restriction is relaxed due to the index prefix
         stmt::StmtType stmt_type = (NULL == get_basic_stmt()) ? stmt::T_NONE : get_basic_stmt()->get_stmt_type();
         bool is_index_table = false;
         
         const bool is_hidden = session_info_->is_table_name_hidden();
         const bool is_built_in_index = true;
         if (OB_FAIL(schema_checker_->check_table_exists(db_name, table_name, true, is_hidden, is_index_table))) {
         } else if (!is_index_table && // check again
             OB_FAIL(schema_checker_->check_table_exists(db_name, table_name, true, is_hidden, is_index_table, is_built_in_index))) {
         } else if (OB_FAIL(ObSQLUtils::check_and_convert_table_name(cs_type, perserve_lettercase, table_name, stmt_type, is_index_table))) {
         }
      } else if (OB_ERR_TOO_LONG_IDENT == tmp_ret) {
        // For compatibility with MySQL, prioritize returning the error code from the first table name check
        ret = tmp_ret;
      } else {  } // do  nothing
    } else {
      ret = tmp_ret;
    }
  }
  return ret;
}

int ObStmtResolver::resolve_ref_factor(const peg::Node *node,
                                       ObSQLSessionInfo *session_info,
                                       ObIAllocator &allocator,
                                       ObString &table_name, 
                                       ObString &db_name)
{
  int ret = OB_SUCCESS;
  ObNameCaseMode mode = OB_NAME_CASE_INVALID;
  if (OB_ISNULL(node) || OB_ISNULL(session_info)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    const peg::Node &relation = peg::relation_name(*node);
    const auto relation_text = relation.text();
    const bool has_database = peg::relation_has_database(*node);
    ObCollationType cs_type = CS_TYPE_INVALID;
    if (OB_FAIL(ob_write_string(allocator,
        syntax_text(relation_text), table_name))) {
    } else if (OB_FAIL(session_info->get_name_case_mode(mode))) {
    } else if (OB_FAIL(session_info->get_collation_connection(cs_type))) {
    } else {
      bool perserve_lettercase = (mode != OB_LOWERCASE_AND_INSENSITIVE);
      if (OB_FAIL(ObSQLUtils::check_and_convert_table_name(cs_type, perserve_lettercase, table_name))) {
      } else {
        if (!has_database) {
          if (session_info->get_database_name().empty()) {
            ret = OB_ERR_NO_DB_SELECTED;
            LOG_WARN("No database selected");
          } else {
            db_name = session_info->get_database_name();
          }
        } else {
          const peg::Node &database = peg::relation_database(*node);
          const auto database_text = database.text();
          if (OB_FAIL(ob_write_string(allocator,
              syntax_text(database_text), db_name))) {
          } else if (OB_FAIL(ObSQLUtils::check_and_convert_db_name(cs_type, perserve_lettercase, db_name))) {
          }
        }
      }
    }

  }
  return ret;
}

int ObStmtResolver::resolve_database_factor(const peg::Node *node,
                                            uint64_t &database_id,
                                            ObString &db_name)
{
  int ret = OB_SUCCESS;
  database_id = OB_INVALID_ID;
  if (OB_ISNULL(node)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (const auto node_text = node->text();
             OB_FAIL(ob_write_string(*allocator_,
      syntax_text(node_text), db_name))) {
  } else if (OB_FAIL(schema_checker_->get_database_id(db_name, database_id))) {
    LOG_USER_ERROR(OB_ERR_BAD_DATABASE, db_name.length(), db_name.ptr());
  }
  return ret;
}

int ObStmtResolver::normalize_table_or_database_names(ObString &name)
{
  int ret = OB_SUCCESS;
  ObNameCaseMode case_mode;
  if (name.empty() || OB_ISNULL(session_info_)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(session_info_->get_name_case_mode(case_mode))) {
  } else if (OB_LOWERCASE_AND_INSENSITIVE == case_mode) {
    ObCharset::casedn(CS_TYPE_UTF8MB4_GENERAL_CI, name);
  }
  
  return ret;
}

int ObStmtResolver::get_column_schema(const uint64_t table_id,
    const ObString &column_name,
    const share::schema::ObColumnSchemaV2 *&column_schema,
    const bool get_hidden /* = false */,
    bool is_link /* = false */)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(schema_checker_) || OB_ISNULL(session_info_)) {
    ret = OB_NOT_INIT;
    SQL_RESV_LOG(WARN, "not init", K(ret), KP(schema_checker_), KP(session_info_));
  } else {
    const bool hidden = get_hidden || session_info_->is_inner();

    // Generated columns added by function-based indexes are hidden but may
    // still be selected through this path.
    if (OB_FAIL(schema_checker_->get_column_schema( table_id, column_name, column_schema, true, is_link))) {
    } else if (!hidden && column_schema->is_hidden() && !column_schema->is_generated_column()) {
      ret = OB_ERR_BAD_FIELD_ERROR;
      LOG_INFO("do not get hidden column", K(table_id), K(column_name), K(ret));
    }
  }
  return ret;
}

int ObStmtResolver::get_column_schema(const uint64_t table_id,
    const uint64_t column_id,
    const share::schema::ObColumnSchemaV2 *&column_schema,
    const bool get_hidden /* = false */,
    bool is_link /* = false */)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(schema_checker_) || OB_ISNULL(session_info_)) {
    ret = OB_NOT_INIT;
    SQL_RESV_LOG(WARN, "not init", K(ret), KP(schema_checker_), KP(session_info_));
  } else {
    const bool hidden = get_hidden || session_info_->is_inner();
    if (OB_FAIL(schema_checker_->get_column_schema( table_id, column_id, column_schema, hidden, is_link))) {
    }
  }
  return ret;
}

int ObStmtResolver::check_table_name_equal(const ObString &name1, const ObString &name2, bool &equal)
{
  int ret = OB_SUCCESS;
  ObNameCaseMode case_mode = OB_NAME_CASE_INVALID;
  equal = false;
  if (OB_ISNULL(session_info_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(session_info_->get_name_case_mode(case_mode))) {
  } else if (OB_NAME_CASE_INVALID == case_mode) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    equal = ObCharset::case_mode_equal(case_mode, name1, name2);
  }
  return ret;
}

}  // namespace sql
}  // namespace oceanbase
