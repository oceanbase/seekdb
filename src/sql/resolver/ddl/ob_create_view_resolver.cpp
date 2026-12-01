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

#define USING_LOG_PREFIX  SQL_RESV

#include "rust/sql_command.h"
#include "sql/resolver/ddl/ob_create_view_resolver.h"
#include <inttypes.h>
#include "sql/privilege_check/ob_privilege_check.h"
#include "sql/syntax.h"
#include "sql/printer/ob_select_stmt_printer.h"

namespace oceanbase
{
using namespace common;
using namespace obcall;
using namespace share::schema;
using namespace omt;
namespace sql
{
ObCreateViewResolver::ObCreateViewResolver(ObResolverParams &params) : ObCreateTableResolverBase(params)
{
}

ObCreateViewResolver::~ObCreateViewResolver()
{
}

command::DispatchRoute CreateViewStmt::dispatch_route() const
{
  return command::DispatchRoute::CreateTableOrView;
}

CreateViewStmt::CreateViewStmt()
{
  set_is_view_stmt(true);
}

CreateViewStmt::~CreateViewStmt() = default;

namespace command
{
struct ViewDefinitionAdapter
{
  ObCreateViewResolver &resolver;
  CreateViewStmt *statement = nullptr;
  ObSelectStmt *query = nullptr;
  ObString stored_definition;
  ObArray<ObString> column_names;

  int prepare(TableNameInput table, ViewOperation operation);
  ViewProjection project(const peg::Node &body, rust::Slice<const ViewAliasInput> aliases);
  int assemble(bool generate_aliases, ViewCheckOption check, bool needs_drop_privilege);
};

static ObString view_text(rust::Slice<const uint8_t> text)
{
  return ObString(static_cast<int32_t>(text.size()), reinterpret_cast<const char *>(text.data()));
}

int ViewDefinitionAdapter::prepare(TableNameInput input, ViewOperation operation)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(resolver.allocator_) || OB_ISNULL(resolver.session_info_) || OB_ISNULL(resolver.params_.query_ctx_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(statement = resolver.create_stmt<CreateViewStmt>())) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
    LOG_ERROR("create view stmt failed", K(ret));
  } else {
    auto &arg = statement->get_create_table_arg();
    auto &schema = arg.schema_;
    statement->set_allocator(*resolver.allocator_);
    schema.set_force_view(false);
    schema.set_define_user_id(resolver.session_info_->get_priv_user_id());
    schema.set_view_created_method_flag(static_cast<ObViewCreatedMethodFlag>(operation != ViewOperation::Create));

    ObString db_name;
    ObString view_name;
    bool explicit_database = false;
    ObNameCaseMode mode = OB_NAME_CASE_INVALID;
    uint64_t database_id = OB_INVALID_ID;
    if (OB_FAIL(resolver.resolve_table_name(view_text(input.table), input.has_database, view_text(input.database),
        view_name, db_name, explicit_database))) {
    } else if (OB_FAIL(resolver.set_database_name(db_name))) {
    } else if (OB_FAIL(resolver.normalize_table_or_database_names(view_name))) {
    } else if (OB_FAIL(ob_write_string(*resolver.allocator_, db_name, statement->get_non_const_db_name()))) {
    } else if (OB_FAIL(resolver.session_info_->get_name_case_mode(mode))) {
    } else if (OB_FAIL(ObSQLUtils::check_and_convert_table_name(CS_TYPE_UTF8MB4_GENERAL_CI,
        mode != OB_LOWERCASE_AND_INSENSITIVE, view_name))) {
    } else if (OB_FAIL(schema.set_table_name(view_name))) {
    } else if (OB_ISNULL(resolver.schema_checker_)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(resolver.schema_checker_->get_database_id(statement->get_database_name(), database_id))) {
      if (ret == OB_ERR_BAD_DATABASE) {
        LOG_USER_ERROR(OB_ERR_BAD_DATABASE, statement->get_database_name().length(),
            statement->get_database_name().ptr());
      }
      LOG_WARN("failed to get database id", K(ret), K(statement->get_database_name()));
    } else {
      schema.set_database_id(database_id);
    }
  }
  return ret;
}

ViewProjection ViewDefinitionAdapter::project(const peg::Node &body, rust::Slice<const ViewAliasInput> aliases)
{
  int ret = OB_SUCCESS;
  ViewProjection projection{};
  auto &schema = statement->get_create_table_arg().schema_;
  ObViewTableResolver query_resolver(resolver.params_, statement->get_database_name(), schema.get_table_name());
  query_resolver.params_.is_from_create_view_ = true;
  query_resolver.params_.is_specified_col_name_ = !aliases.empty();
  query_resolver.set_current_view_level(1);
  query_resolver.set_is_top_stmt(true);
  query_resolver.set_has_resolved_field_list(false);
  query_resolver.set_is_create_view(true);
  const auto span = body.span();
  stored_definition = ObString(span.end - span.start, resolver.params_.syntax_->original_source().ptr() + span.start);

  if (OB_FAIL(ObSQLUtils::convert_sql_text_to_schema_for_storing(*resolver.allocator_,
      resolver.session_info_->get_dtc_params(), stored_definition, ObCharset::COPY_STRING_ON_SAME_CHARSET))) {
  } else if (OB_FAIL(query_resolver.resolve(body))) {
  } else if (aliases.empty() && OB_FAIL(query_resolver.check_auto_gen_column_names())) {
  } else if (OB_FAIL(resolver.params_.query_ctx_->query_hint_.init_query_hint(
      resolver.params_.allocator_, resolver.params_.session_info_, query_resolver.get_select_stmt()))) {
  }

  if (schema.is_sys_table()) {
    schema.set_table_type(SYSTEM_VIEW);
  } else if (schema.is_user_table()) {
    schema.set_table_type(USER_VIEW);
  }
  for (const auto &alias : aliases) {
    if (OB_SUCC(ret)) {
      ObString name;
      if (OB_FAIL(resolver.resolve_column_name(name, &alias.node))) {
      } else if (OB_FAIL(column_names.push_back(name))) {
      }
    }
  }
  ObCollationType collation = CS_TYPE_INVALID;
  if (OB_FAIL(ret)) {
  } else if (OB_ISNULL(query = query_resolver.get_select_stmt()) || OB_ISNULL(query->get_real_stmt())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (!aliases.empty() && OB_FAIL(resolver.session_info_->get_collation_connection(collation))) {
  } else {
    projection.column_count = query->get_select_item_size();
    projection.aliases.reserve(aliases.size());
    for (size_t i = 0; OB_SUCC(ret) && i < aliases.size(); ++i) {
      const auto source = aliases[i].node.text();
      ObString normalized = syntax_text(source);
      if (OB_FAIL(ObCharset::tolower(collation, normalized, normalized, *resolver.allocator_))) {
      } else {
        ViewAlias result;
        result.normalized.reserve(normalized.length());
        for (int32_t j = 0; j < normalized.length(); ++j) {
          result.normalized.push_back(normalized.ptr()[j]);
        }
        projection.aliases.push_back(std::move(result));
      }
    }
  }
  projection.code = ret;
  return projection;
}

int ViewDefinitionAdapter::assemble(bool generate_aliases, ViewCheckOption check, bool needs_drop_privilege)
{
  int ret = OB_SUCCESS;
  auto &arg = statement->get_create_table_arg();
  auto &schema = arg.schema_;
  ObArray<ObString> comments;
  ObString expanded_definition;
  if (generate_aliases && OB_FAIL(resolver.assign_default_column_aliases(*query))) {
  } else if (OB_FAIL(resolver.add_column_infos(*query, schema, *resolver.allocator_,
      *resolver.session_info_, column_names, comments))) {
  } else if (OB_FAIL(resolver.collect_dependency_infos(resolver.params_.query_ctx_, arg))) {
  } else {
    const auto check_option = check == ViewCheckOption::Local ? VIEW_CHECK_OPTION_LOCAL
        : check == ViewCheckOption::Cascaded ? VIEW_CHECK_OPTION_CASCADED : VIEW_CHECK_OPTION_NONE;
    auto &view_schema = schema.get_view_schema();
    view_schema.set_view_definition(stored_definition);
    view_schema.set_view_check_option(check_option);
    view_schema.set_view_is_updatable(true);
    ObCharsetType charset = CHARSET_INVALID;
    ObCollationType collation = CS_TYPE_INVALID;
    if (OB_FAIL(resolver.session_info_->get_character_set_client(charset))) {
    } else if (OB_FAIL(resolver.session_info_->get_collation_connection(collation))) {
    } else {
      view_schema.set_character_set_client(charset);
      view_schema.set_collation_connection(collation);
      bool with_check_option = check_option != VIEW_CHECK_OPTION_NONE;
      if (with_check_option && OB_FAIL(ObResolverUtils::view_with_check_option_allowed(query, with_check_option))) {
      }
    }
  }
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(resolver.print_rebuilt_view_stmt(query,
      column_names.empty() ? nullptr : &column_names, expanded_definition))) {
  } else if (OB_FAIL(schema.set_view_definition(expanded_definition))) {
  } else if (OB_FAIL(resolver.check_privilege_needed(*statement, *query, needs_drop_privilege))) {
    LOG_WARN("fail to check privilege needed", K(ret));
  }
  return ret;
}

int32_t prepare_view_target(ViewDefinitionAdapter &ctx, TableNameInput table, ViewOperation operation) noexcept
{
  return ctx.prepare(table, operation);
}

ViewProjection resolve_view_projection(ViewDefinitionAdapter &ctx, const peg::Node &query,
    rust::Slice<const ViewAliasInput> aliases) noexcept
{
  return ctx.project(query, aliases);
}

int32_t assemble_view_schema(ViewDefinitionAdapter &ctx, bool generate_aliases, ViewCheckOption check,
    bool needs_drop_privilege) noexcept
{
  return ctx.assemble(generate_aliases, check, needs_drop_privilege);
}
} // namespace command

int ObCreateViewResolver::resolve(const peg::Node &statement)
{
  int ret = OB_SUCCESS;
  command::ViewDefinitionAdapter adapter{*this};
  auto binding = command::bind_view_statement(statement, adapter);
  switch (binding->view_status()) {
    case command::ViewBindingStatus::Bound:
      adapter.statement->binding_.emplace(std::move(binding));
      break;
    case command::ViewBindingStatus::UnexpectedStatement:
      ret = OB_ERR_UNEXPECTED;
      break;
    case command::ViewBindingStatus::SemanticError:
      ret = binding->view_error_code();
      break;
    case command::ViewBindingStatus::WrongColumnCount:
      ret = OB_ERR_VIEW_WRONG_LIST;
      break;
    case command::ViewBindingStatus::DuplicateAlias: {
      const auto duplicate = binding->duplicate_alias();
      ret = OB_ERR_COLUMN_DUPLICATE;
      LOG_USER_ERROR(OB_ERR_COLUMN_DUPLICATE, static_cast<int32_t>(duplicate.size()),
          reinterpret_cast<const char *>(duplicate.data()));
      break;
    }
  }
  return ret;
}

int ObCreateViewResolver::assign_default_column_aliases(ObSelectStmt &select_stmt)
{
  int ret = OB_SUCCESS;
  hash::ObHashSet<ObString> names;
  ObArray<int64_t> automatic;
  if (OB_FAIL(names.create(select_stmt.get_select_item_size()))) {
  } else if (OB_FAIL(check_view_stmt_col_name(select_stmt, automatic, names))) {
  } else if (OB_FAIL(create_alias_names_auto(automatic, &select_stmt, names))) {
  }
  return ret;
}

// get all tables/view in subquery.
int ObCreateViewResolver::get_sel_priv_tables_in_subquery(const ObSelectStmt *select_stmt,
                                         hash::ObHashMap<int64_t, const TableItem *> &select_tables,
                                         CtePrivileges &cte_privs)
{
  int ret = OB_SUCCESS;
  ObString info_schema(OB_INFORMATION_SCHEMA_NAME);
  if (NULL != select_stmt) {
    for (int64_t i = 0; OB_SUCC(ret) && i < select_stmt->get_table_items().count(); i++) {
      const TableItem *table_item = select_stmt->get_table_item(i);
      const TableItem *dummy_item = NULL;
      if (OB_ISNULL(table_item)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (!(table_item->is_basic_table() || table_item->is_view_table_)) {
        /* do nothing */
      } else if (OB_FAIL(select_tables.get_refactored(table_item->ref_id_, dummy_item))) {
        if (OB_HASH_NOT_EXIST != ret) {
        } else {
          ret = OB_SUCCESS;
          bool is_database_name_equal = false;
          if (OB_FAIL(ObResolverUtils::name_case_cmp(session_info_, table_item->database_name_,
                                                     info_schema, OB_TABLE_NAME_CLASS,
                                                     is_database_name_equal))) {
          } else if (is_database_name_equal) {
            //do nothing
          } else if (OB_FAIL(select_tables.set_refactored(table_item->ref_id_, table_item))) {
          }
        }
      }
    }
    if (OB_SUCC(ret) && OB_FAIL(get_sel_priv_tables_in_children(*select_stmt, select_tables, cte_privs))) {
    }
  }
  return ret;
}

int ObCreateViewResolver::get_sel_priv_tables_in_children(const ObSelectStmt &stmt,
                                         hash::ObHashMap<int64_t, const TableItem *> &select_tables,
                                         CtePrivileges &cte_privs)
{
  int ret = OB_SUCCESS;
  ObSEArray<ObSelectStmt *, 4> child_stmts;
  if (OB_FAIL(stmt.get_child_stmts(child_stmts))) {
  } else if (OB_FAIL(ObPrivilegeCheck::get_cte_definition_need_privs(*session_info_, stmt,
                                                                   cte_privs.visited_stmts_, cte_privs.need_privs_))) {
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < child_stmts.count(); ++i) {
    const ObSelectStmt *child_stmt = child_stmts.at(i);
    if (OB_ISNULL(child_stmt)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (child_stmt->is_view_stmt()) {
      // The parent statement checks privileges on the named view.
    } else if (OB_FAIL(SMART_CALL(get_sel_priv_tables_in_subquery(child_stmt, select_tables, cte_privs)))) {
    }
  }
  return ret;
}

/* select (expr or sub_query) from (table/view/generated table) elsewhere (expr or subquery)
 * - tables will appear at select expr, select sub_query, from item, elsewhere expr
 * - only pure column ref expr to a table/view in select expr need any privileges
 * - select sub_query, from item, elsewhere expr need select privileges
 */
int ObCreateViewResolver::get_need_priv_tables(ObSelectStmt &root_stmt,
                                         hash::ObHashMap<int64_t, const TableItem *> &select_tables,
                                         hash::ObHashMap<int64_t, const TableItem *> &any_tables,
                                         CtePrivileges &cte_privs)
{
  int ret = OB_SUCCESS;
  ObRelIds select_table_ids;  // select priv tables in root_stmt
  ObString info_schema(OB_INFORMATION_SCHEMA_NAME);
  const TableItem *dummy_item = NULL;
  // 1. get tables in select_item, need select privilege
  for (int64_t i = 0; OB_SUCC(ret) && i < root_stmt.get_select_item_size(); i++) {
    const ObRawExpr *expr = root_stmt.get_select_item(i).expr_;
    if (OB_ISNULL(expr)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (!expr->is_column_ref_expr()) {
      if (OB_FAIL(select_table_ids.add_members(expr->get_relation_ids()))) {
      } else { /* do nothing */ }
    }
  }
  // 2. get tables in elsewhere, need select privilege
  if (OB_SUCC(ret)) {
    ObSEArray<ObRawExpr *, 4> else_exprs; // exprs in elsewhere
    ObStmtExprGetter visitor;
    visitor.set_relation_scope();
    visitor.remove_scope(SCOPE_SELECT);
    visitor.set_recursive(false);
    if (OB_FAIL(root_stmt.get_relation_exprs(else_exprs, visitor))) {
    } else {
      for (int64_t i = 0; OB_SUCC(ret) && i < else_exprs.count(); i++) {
        const ObRawExpr *expr = else_exprs.at(i);
        if (OB_ISNULL(expr)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(select_table_ids.add_members(expr->get_relation_ids()))) {
        } else { /* do nothing */ }
      }
    }
  }
  if (OB_SUCC(ret) && OB_FAIL(get_sel_priv_tables_in_children(root_stmt, select_tables, cte_privs))) {
  }
  // 4. get tables at from_scope tables/views, need any privileges
  if (OB_SUCC(ret)) {
    for (int64_t i = 0; OB_SUCC(ret) && i < root_stmt.get_table_items().count(); i++) {
      const TableItem *table_item = root_stmt.get_table_item(i);
      bool is_database_name_equal = false;
      if (OB_ISNULL(table_item)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (!(table_item->is_basic_table() || table_item->is_view_table_)) {
        /* do nothing */
      } else if (OB_FAIL(select_tables.get_refactored(table_item->ref_id_, dummy_item))) {
        if (OB_HASH_NOT_EXIST != ret) {
        } else {
          ret = OB_SUCCESS;
          if (OB_FAIL(ObResolverUtils::name_case_cmp(session_info_, table_item->database_name_,
                                       info_schema, OB_TABLE_NAME_CLASS, is_database_name_equal))) {
          } else if (is_database_name_equal) {
            /* do nothing */ 
          } else if (select_table_ids.has_member(root_stmt.get_table_bit_index(table_item->table_id_))) {
            if (OB_FAIL(select_tables.set_refactored(table_item->ref_id_, table_item))) {
            }
          } else {
            if (OB_FAIL(any_tables.get_refactored(table_item->ref_id_, dummy_item))) {
              if (OB_HASH_NOT_EXIST != ret) {
              } else {
                ret = OB_SUCCESS;
                if (OB_FAIL(any_tables.set_refactored(table_item->ref_id_, table_item))) {
                }
              }
            }
          }
        }
      } else { /* do nothing */ }
    }
  }
  return ret;
}

// MySQL5.7 privilege check refrence https://dev.mysql.com/doc/refman/5.7/en/create-view.html
int ObCreateViewResolver::check_privilege_needed(ObCreateTableStmt &stmt,
    ObSelectStmt &select_stmt, bool needs_drop_privilege)
{
  int ret = OB_SUCCESS;
  const bool is_sys_table = false;
  int64_t table_size = select_stmt.get_table_size();
  common::hash::ObHashMap<int64_t, const TableItem *> select_tables;
  common::hash::ObHashMap<int64_t, const TableItem *> any_tables;
  CtePrivileges cte_privs;
  ObNeedPriv need_priv(stmt.get_database_name(), stmt.get_table_name(), OB_PRIV_TABLE_LEVEL,
                       OB_PRIV_DROP, is_sys_table);
  if (OB_ISNULL(session_info_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(select_tables.create(8, "DDLResolver"))) {
  } else if (OB_FAIL(any_tables.create(8, "DDLResolver"))) {
  } else if (OB_FAIL(get_need_priv_tables(select_stmt, select_tables, any_tables, cte_privs))) {
  }
  if (OB_SUCC(ret)) {
    int64_t need_privs_size = 2 + select_tables.size() + any_tables.size() + cte_privs.need_privs_.count();
    if (OB_FAIL(stmt.get_view_need_privs().reserve(need_privs_size))) {
    } else if (needs_drop_privilege &&
               OB_FAIL(stmt.add_view_need_priv(need_priv))) {
    } else if (OB_FALSE_IT(need_priv.priv_set_ = OB_PRIV_CREATE_VIEW)) {
    } else if (OB_FAIL(stmt.add_view_need_priv(need_priv))) {
    } else {
      if (!any_tables.empty()) {
        hash::ObHashMap<int64_t, const TableItem *>::iterator iter = any_tables.begin();
        for (; OB_SUCC(ret) && iter != any_tables.end(); iter++) {
          ObString database_name;
          ObString table_name;
          const TableItem *table_item = iter->second;
          if (OB_ISNULL(table_item)) {
            ret = OB_ERR_UNEXPECTED;
          } else if (OB_FAIL(ob_write_string(*allocator_, table_item->database_name_,
                                             database_name))) {
          } else if (OB_FAIL(ob_write_string(*allocator_, table_item->table_name_, table_name))) {
          } else {
            ObNeedPriv need_priv_else(database_name, table_name, OB_PRIV_TABLE_LEVEL,
                                      OB_PRIV_SELECT | OB_PRIV_INSERT | OB_PRIV_UPDATE | OB_PRIV_DELETE,
                                      table_item->is_system_table_, table_item->for_update_,
                                      OB_PRIV_CHECK_ANY);
            if (OB_FAIL(stmt.add_view_need_priv(need_priv_else))) {
            }
          }
        }
      }
      if (OB_SUCC(ret) && !select_tables.empty()) {
        hash::ObHashMap<int64_t, const TableItem *>::iterator iter = select_tables.begin();
        for (; OB_SUCC(ret) && iter != select_tables.end(); iter++) {
          ObString database_name;
          ObString table_name;
          const TableItem *table_item = iter->second;
          if (OB_ISNULL(table_item)) {
            ret = OB_ERR_UNEXPECTED;
          } else if (OB_FAIL(ob_write_string(*allocator_, table_item->database_name_,
                                             database_name))) {
          } else if (OB_FAIL(ob_write_string(*allocator_, table_item->table_name_, table_name))) {
          } else {
            ObNeedPriv need_priv_else(database_name, table_name, OB_PRIV_TABLE_LEVEL,
                                      OB_PRIV_SELECT, table_item->is_system_table_,
                                      table_item->for_update_);
            if (OB_FAIL(stmt.add_view_need_priv(need_priv_else))) {
            }
          }
        }
      }
      if (OB_SUCC(ret) && OB_FAIL(append(stmt.get_view_need_privs(), cte_privs.need_privs_))) {
      }
    }
  }
  if (select_tables.created()) {
    int tmp_ret = OB_SUCCESS;
    if (OB_UNLIKELY(OB_SUCCESS != (tmp_ret = select_tables.destroy()))) {
      LOG_WARN("failed to destroy select_tables map", K(tmp_ret));
      ret = COVER_SUCC(tmp_ret);
    }
  }
  if (any_tables.created()) {
    int tmp_ret = OB_SUCCESS;
    if (OB_UNLIKELY(OB_SUCCESS != (tmp_ret = any_tables.destroy()))) {
      LOG_WARN("failed to destroy any_tables map", K(tmp_ret));
      ret = COVER_SUCC(tmp_ret);
    }
  }
  return ret;
}
int ObCreateViewResolver::print_rebuilt_view_stmt(const ObSelectStmt *stmt,
                                                  common::ObIArray<common::ObString> *column_list,
                                                  common::ObString &expanded_view)
{
  int ret = OB_SUCCESS;
  char *buf = NULL;
  int64_t buf_len = OB_MAX_SQL_LENGTH;
  int64_t pos = 0;
  bool is_set_subquery = false;
  if (OB_ISNULL(buf = static_cast<char *>(allocator_->alloc(buf_len)))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_ISNULL(params_.query_ctx_) || OB_ISNULL(params_.schema_checker_)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    do {
      pos = 0;
      ObObjPrintParams obj_print_params(params_.query_ctx_->get_timezone_info());
      obj_print_params.print_origin_stmt_ = true;
      ObSelectStmtPrinter stmt_printer(buf, buf_len, &pos, stmt,
                                      params_.schema_checker_->get_schema_guard(),
                                      obj_print_params, true);
      stmt_printer.set_column_list(column_list);
      stmt_printer.set_is_first_stmt_for_hint(true);  // need print global hint
      if (OB_FAIL(stmt_printer.do_print())) {
        if (OB_SIZE_OVERFLOW == ret && buf_len < OB_MAX_PACKET_LENGTH) {
          buf_len = std::min(buf_len * 2, OB_MAX_PACKET_LENGTH);
          if (OB_ISNULL(buf = static_cast<char *>(allocator_->alloc(buf_len)))) {
            ret = OB_ALLOCATE_MEMORY_FAILED;
          }
        } else {
        }
      } else {
        expanded_view.assign_ptr(buf, pos);
      }
    } while (OB_SIZE_OVERFLOW == ret && buf_len < OB_MAX_PACKET_LENGTH);
  }
  return ret;
}


int ObCreateViewResolver::check_view_stmt_col_name(
    ObSelectStmt &select_stmt,
    ObArray<int64_t> &index_array,
    common::hash::ObHashSet<ObString> &view_col_names)
{
  /*
  * for real_alis name report error, otherwise auto gen col name
  * 1. column name is to long
  * 2. column name end with space
  * 3. column name already exists
  */
  int ret = OB_SUCCESS;
  int hash_ret = OB_HASH_NOT_EXIST;
  ObCollationType cs_type = CS_TYPE_INVALID;
  bool need_gen_name = false;
  int64_t select_item_size = select_stmt.get_select_item_size();
  if (OB_FAIL(session_info_->get_collation_connection(cs_type))) {
  }
  /*
  *check real alias name first
  *create view v as select 'K ','k','c' as 'k';
  *->| Name_exp_1 | Name_exp_2 | k |
  */
  for (int64_t i = 0; OB_SUCC(ret) && i < select_item_size; ++i) {
    ObString dup_col_name;
    ObString col_name = select_stmt.get_select_item(i).alias_name_;
    SelectItem& select_item = select_stmt.get_select_item(i);
    bool is_real_alias_ = select_item.is_real_alias_ ||
                          ObRawExprUtils::is_column_ref_skip_implicit_cast(select_item.expr_);
    if (is_real_alias_) {
      if (OB_FAIL(ObCharset::tolower(cs_type, col_name, dup_col_name, *allocator_))) {
      } else if (dup_col_name.length() > static_cast<size_t>(OB_MAX_VIEW_COLUMN_NAME_LENGTH_MYSQL)) {
        ret = OB_WRONG_COLUMN_NAME;
        LOG_USER_ERROR(OB_WRONG_COLUMN_NAME, col_name.length(), col_name.ptr());
      } else if (OB_FAIL(ObSQLUtils::check_column_name(cs_type, dup_col_name))) {
      } else if ((OB_HASH_EXIST == (hash_ret = view_col_names.exist_refactored(dup_col_name)))) {
        ret = OB_ERR_COLUMN_DUPLICATE;
        LOG_USER_ERROR(OB_ERR_COLUMN_DUPLICATE, dup_col_name.length(), dup_col_name.ptr());
      } else if (OB_FAIL(view_col_names.set_refactored(dup_col_name, 0))) {
      }
    }
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < select_item_size; ++i) {
    ObString dup_col_name;
    ObString col_name = select_stmt.get_select_item(i).alias_name_;
    SelectItem& select_item = select_stmt.get_select_item(i);
    bool need_gen_name = false;
    bool is_real_alias_ = select_item.is_real_alias_ ||
                          ObRawExprUtils::is_column_ref_skip_implicit_cast(select_item.expr_);
    if (!is_real_alias_) {
      if (OB_FAIL(ObCharset::tolower(cs_type, col_name, dup_col_name, *allocator_))) {
      } else if (dup_col_name.length() > static_cast<size_t>(OB_MAX_VIEW_COLUMN_NAME_LENGTH_MYSQL)) {
          need_gen_name = true;
      } else if (OB_FAIL(ObSQLUtils::check_column_name(cs_type, dup_col_name))) {
        if (ret == OB_WRONG_COLUMN_NAME) {
          need_gen_name = true;
          ret = OB_SUCCESS;
        } else {
        }
      } else if ((OB_HASH_EXIST == (hash_ret = view_col_names.exist_refactored(dup_col_name)))) {
        need_gen_name = true;
        ret = OB_SUCCESS;
      } else if (OB_FAIL(view_col_names.set_refactored(dup_col_name, 0))) {
      }
      if (OB_SUCC(ret) && need_gen_name) {
        if (OB_FAIL(add_var_to_array_no_dup(index_array, i))){
        }
      }
    }
  }
  return ret;
}
// This function is used when the non-alias column name exceeds 64 characters, set the column name to a system-generated column name, eg: Name_exp_1
int ObCreateViewResolver::create_alias_names_auto(
    ObArray<int64_t> &index_array,
    ObSelectStmt *select_stmt,
    common::hash::ObHashSet<ObString> &view_col_names)
{
  int ret = OB_SUCCESS;
  int64_t long_col_name_num = index_array.size();
  uint64_t auto_name_id = 1;
  ObString tmp_col_name;
  int hash_ret = OB_HASH_EXIST;
  ObCollationType cs_type = CS_TYPE_INVALID;
  bool need_gen_name = false;
  ObString dup_col_name;
  if (OB_FAIL(session_info_->get_collation_connection(cs_type))) {
  }
  for (int64_t j = 0; OB_SUCC(ret) && j < long_col_name_num; ++j) {
    // Create system-generated column names and check for conflicts
    hash_ret = OB_HASH_EXIST;
    char temp_str_buf[number::ObNumber::MAX_PRINTABLE_SIZE];
    while (OB_SUCC(ret) && OB_HASH_EXIST == hash_ret) {
      if (snprintf(temp_str_buf, sizeof(temp_str_buf), "Name_exp_%" PRIu64, auto_name_id) < 0) {
        ret = OB_SIZE_OVERFLOW;SQL_RESV_LOG(WARN, "failed to generate buffer for temp_str_buf", K(ret));
      }
      if (OB_SUCC(ret)) {
        tmp_col_name = ObString::make_string(temp_str_buf);
        if (OB_FAIL(ObCharset::tolower(cs_type, tmp_col_name, dup_col_name, *allocator_))) {
        }
      }
      if (OB_HASH_EXIST == (hash_ret = view_col_names.exist_refactored(dup_col_name))) {
        ++auto_name_id;
      }
    }
    if (OB_SUCC(ret)) {
      ObString col_name;
      if (OB_FAIL(ob_write_string(*allocator_, tmp_col_name, col_name))) {
      } else {
        select_stmt->get_select_item(index_array[j]).alias_name_.assign_ptr(col_name.ptr(), col_name.length());
        // Insert col_name into hash set
        if (OB_FAIL(ObCharset::tolower(cs_type, col_name, dup_col_name, *allocator_))) {
        } else if (OB_FAIL(view_col_names.set_refactored(dup_col_name, 0))) {
        }
      }
    }
  }

  return ret;
}

int ObCreateViewResolver::collect_dependency_infos(ObQueryCtx *query_ctx,
                                                   ObCreateTableArg &create_arg)
{
  int ret = OB_SUCCESS;
  int64_t max_ref_obj_schema_version = -1;
  CK (OB_NOT_NULL(query_ctx));
  if (OB_FAIL(ret)) {
  } else {
    OZ (ObDependencyInfo::collect_dep_infos(query_ctx->reference_obj_tables_,
                                            create_arg.dep_infos_,
                                            ObObjectType::VIEW,
                                            OB_INVALID_ID,
                                            max_ref_obj_schema_version));
    OX (create_arg.schema_.set_max_dependency_version(max_ref_obj_schema_version));
  }

  CK (OB_NOT_NULL(schema_checker_));
  CK (OB_NOT_NULL(session_info_));
  if (OB_SUCC(ret)) {
    ObSchemaGetterGuard *schema_guard = schema_checker_->get_schema_guard();
    
    if (OB_ISNULL(schema_guard)) {
      ret = OB_ERR_UNEXPECTED;
    }
  }

  return ret;
}
int ObCreateViewResolver::add_column_infos(ObSelectStmt &select_stmt,
                                           ObTableSchema &table_schema,
                                           ObIAllocator &alloc,
                                           ObSQLSessionInfo &session_info,
                                           const ObIArray<ObString> &column_list,
                                           const ObIArray<ObString> &comment_list)
{
  int ret = OB_SUCCESS;
  ObIArray<SelectItem> &select_items = select_stmt.get_select_items();
  ObColumnSchemaV2 column;
  int64_t cur_column_id = OB_APP_MIN_COLUMN_ID;
  share::schema::ObSchemaGetterGuard schema_guard;
  if (OB_FAIL(GCTX.schema_service_->get_runtime_schema_guard(schema_guard))) {
  } else {
    if ((!column_list.empty() && OB_UNLIKELY(column_list.count() != select_items.count()))
        || (!comment_list.empty() && OB_UNLIKELY(comment_list.count() != select_items.count()))) {
      ret = OB_ERR_VIEW_INVALID;
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < select_items.count(); ++i) {
      const SelectItem &select_item = select_items.at(i);
      const ObRawExpr *expr = select_item.expr_;
      column.reset();
      column.set_column_id(cur_column_id++);
      if (!column_list.empty()) {
        OZ(column.set_column_name(column_list.at(i)));
      } else if (!select_item.alias_name_.empty()) {
        OZ(column.set_column_name(select_item.alias_name_));
      } else {
        OZ(column.set_column_name(select_item.expr_name_));
      }
      if (OB_SUCC(ret) && !comment_list.empty()) {
        OZ(column.set_comment(comment_list.at(i)));
      }

      if (OB_FAIL(ret)) {
      } else if (OB_UNLIKELY(NULL == expr)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(fill_column_meta_infos(*expr,
                                                table_schema.get_charset_type(), 
                                                table_schema.get_table_id(),
                                                session_info,
                                                column))) {
      } else if (OB_FAIL(resolve_column_default_value(&select_stmt, select_item, column, alloc, session_info))) {
      } else if (OB_FAIL(table_schema.add_column(column))) {
      } else {
      }
    }
  }
  return ret;
}

int ObCreateViewResolver::fill_column_meta_infos(const ObRawExpr &expr,
                                                 const ObCharsetType charset_type,
                                                 const uint64_t table_id,
                                                 sql::ObSQLSessionInfo &session_info,
                                                 ObColumnSchemaV2 &column)
{
  int ret = OB_SUCCESS;
  ObObjMeta column_meta = expr.get_result_type().get_obj_meta();
  column.set_meta_type(column_meta);
  column.set_charset_type(charset_type);
  column.set_collation_type(expr.get_collation_type());
  column.set_accuracy(expr.get_accuracy());
  column.set_zero_fill(expr.get_result_type().has_result_flag(ZEROFILL_FLAG));
  column.set_nullable(expr.get_result_type().is_not_null_for_read() ? false : true);
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(fill_column_with_subschema(expr, session_info, column))) {
  } else if (OB_FAIL(adjust_number_decimal_column_accuracy_within_max(column))) {
  } else if ((column.is_string_type() || column.is_json())
              && (column.get_meta_type().is_lob() || column.get_meta_type().is_json())
              && OB_FAIL(check_text_column_length_and_promote(column, table_id, true))) {
  }
  return ret;
}

int ObCreateViewResolver::resolve_column_default_value(const sql::ObSelectStmt *select_stmt,
                                                       const sql::SelectItem &select_item,
                                                       ObColumnSchemaV2 &column_schema,
                                                       ObIAllocator &alloc,
                                                       ObSQLSessionInfo &session_info)
{
  int ret = OB_SUCCESS;
  ObObj casted_cell;
  ObObj &res_obj = column_schema.get_cur_default_value();
  res_obj.reset();
  UNUSED(session_info);
  const ObObj *res_cell = NULL;
  ColumnItem column_item;
  if (OB_ISNULL(select_stmt)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(ObResolverUtils::resolve_default_value_and_expr_from_select_item(select_item, column_item, select_stmt))) {
  } else if (OB_FAIL(ob_write_obj(alloc, column_item.default_value_, res_obj))) {
  } else if (OB_ISNULL(select_item.expr_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (ob_is_enum_or_set_type(column_item.default_value_.get_type())
             || ob_is_collection_sql_type(column_item.default_value_.get_type())) {
    if (OB_FAIL(fill_column_with_subschema(*select_item.expr_, session_info, column_schema))) {
    }
  }
  return ret;
}


}  // namespace sql
}  // namespace oceanbase
