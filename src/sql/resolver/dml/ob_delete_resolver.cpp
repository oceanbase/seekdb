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
#include "sql/resolver/dml/sql_binding_adapter.h"
#include "sql/resolver/dml/ob_delete_resolver.h"
#include "sql/optimizer/ob_optimizer_util.h"

/**
 * DELETE syntax supported by seekdb
 *
 * Single-Table Syntax:
 *   DELETE FROM tbl_name
 *   [PARTITION (partition_name,...)]
 *   [WHERE where_condition]
 *   [ORDER BY ...]
 *   [LIMIT row_count]
 *
 * Multiple-Table Syntax
 *   DELETE tbl_name[.*] [, tbl_name[.*]] ...
 *   FROM table_references
 *   [WHERE where_condition]
 *  Or:
 *   DELETE FROM tbl_name[.*] [, tbl_name[.*]] ...
 *   USING table_references
 *   [WHERE where_condition]
 */
namespace oceanbase
{
using namespace common;
using namespace share;
using namespace share::schema;
namespace sql
{
ObDeleteResolver::ObDeleteResolver(ObResolverParams &params)
  : ObDelUpdResolver(params)
{
  params.contain_dml_ = true;
}

ObDeleteResolver::~ObDeleteResolver()
{
}

int ObDeleteResolver::resolve(const peg::Node &query)
{
  int ret = OB_SUCCESS;
  // create the delete stmt
  ObDeleteStmt *delete_stmt = NULL;
  bool is_multi_table_delete = false;
  bool bound_in_rust = false;
  bool bound_view_target = false;
  if (OB_ISNULL(session_info_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(delete_stmt = create_stmt<ObDeleteStmt>())) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
    LOG_ERROR("create delete stmt failed", K(ret));
  } else if (query.kind() != peg::NodeKind::Delete) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    stmt_ = delete_stmt;
    ObSEArray<const ObTableSchema *, 1> schemas;
    binding::CatalogReader catalog(params_, schemas, binding::CatalogUse::Delete, !session_info_->is_table_name_hidden());
    binding::StatementBinding result;
    ObSEArray<ObRawExpr *, 4> coalesced;
    OZ(resolve_outline_data_hints());
    if (OB_SUCC(ret) && binding::is_candidate(query, params_)) {
      bool safe_updates = false;
      OZ(session_info_->get_sql_safe_updates(safe_updates));
      OZ(binding::bind(query, params_, safe_updates, catalog, result));
      if (OB_SUCC(ret) && result.diagnostic.status == binding::BindStatus::Bound) {
        bound_in_rust = true;
        is_multi_table_delete = !result.delete_targets.empty();
        OZ(lower_bound_delete_targets(result, catalog, coalesced, bound_view_target));
      } else if (OB_SUCC(ret) && result.diagnostic.status != binding::BindStatus::Unsupported) {
        ret = binding::report_error(result.diagnostic);
      }
    }
    if (OB_SUCC(ret) && !bound_in_rust) {
      OZ(resolve_with_clause(query));
      OZ(resolve_table_list(query, is_multi_table_delete));
    }
    if (OB_SUCC(ret)) {
      for (int64_t i = 0; OB_SUCC(ret) && i < delete_tables_.count(); ++i) {
        const TableItem *table_item = delete_tables_.at(i);
        if (OB_ISNULL(table_item)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(generate_delete_table_info(*table_item))) {
        } else { /*do nothing*/ }
      }
    }

    if (OB_SUCC(ret)) {
      if (OB_FAIL(check_multi_delete_table_conflict())) {
      }
    }

    if (OB_SUCC(ret) && bound_in_rust) {
      OZ(resolve_hints({}));
      if (result.filter_diagnostic.status == binding::BindStatus::Bound) {
        if (!result.filter.empty()) {
          current_scope_ = T_WHERE_SCOPE;
          OZ(binding::lower_filter(result, catalog, *delete_stmt, params_, *this, &coalesced));
        }
      } else if (result.filter_diagnostic.status == binding::BindStatus::Unsupported) {
        OZ(resolve_where_clause(peg::query_has_filter(query) ? &peg::query_filter(query) : nullptr));
      } else if (OB_SUCC(ret)) {
        ret = binding::report_error(result.filter_diagnostic);
      }
      if (result.tail_diagnostic.status == binding::BindStatus::Bound) {
        if (!result.order.empty()) {
          current_scope_ = T_ORDER_SCOPE;
        }
        OZ(binding::lower_write_tail(result, catalog, *delete_stmt, params_, *this, &coalesced));
      } else if (result.tail_diagnostic.status == binding::BindStatus::Unsupported) {
        OZ(resolve_order_clause(peg::query_order(query)));
        OZ(resolve_limit_clause(peg::query_has_limit(query) ? &peg::query_limit(query) : nullptr, true));
      } else if (OB_SUCC(ret)) {
        ret = binding::report_error(result.tail_diagnostic);
      }
      OZ(delete_stmt->formalize_stmt(session_info_,
          bound_view_target || !result.sources.empty() || !result.subqueries.empty()));
    } else if (OB_SUCC(ret)) {
      if (OB_FAIL(resolve_hints(peg::query_hints(query)))) {
      } else if (OB_FAIL(resolve_where_clause(peg::query_has_filter(query) ? &peg::query_filter(query) : nullptr))) {
      } else if (OB_FAIL(resolve_order_clause(peg::query_order(query)))) {
      } else if (OB_FAIL(resolve_limit_clause(peg::query_has_limit(query) ? &peg::query_limit(query) : nullptr, true))) {
      } else if (OB_FAIL(delete_stmt->formalize_stmt(session_info_))) {
      } else { /*do nothing*/ }
    }

    if (OB_SUCC(ret)) {
      if (OB_FAIL(view_pullup_part_exprs())) {
      } else if (OB_FAIL(check_view_deletable())) {
      } else if (OB_FAIL(delete_stmt->check_dml_need_filter_null())) {
      } else if (OB_FAIL(delete_stmt->check_dml_source_from_join())) {
      } else if ((!bound_in_rust || bound_view_target || is_multi_table_delete)
                 && OB_FAIL(check_safe_update_mode(delete_stmt, is_multi_table_delete))) {
      } else { /*do nothing */ }
    }
  }
  return ret;
}

int ObDeleteResolver::lower_bound_delete_targets(const binding::StatementBinding &bound,
                                                 const binding::CatalogReader &catalog,
                                                 ObIArray<ObRawExpr *> &coalesced, bool &view_target)
{
  int ret = OB_SUCCESS;
  ObDeleteStmt &stmt = *get_delete_stmt();
  const bool explicit_targets = !bound.delete_targets.empty();
  if (bound.sources.empty()) {
    TableItem *target = nullptr;
    const uint64_t occurrence_id = generate_table_id();
    OZ(binding::lower_write_relation(bound, catalog, occurrence_id, stmt, params_, *this, target));
    if (OB_SUCC(ret) && (explicit_targets || target->is_view_table_)) {
      OZ(column_namespace_checker_.add_reference_table(target));
    }
    OZ(stmt.add_from_item(occurrence_id, false));
  } else {
    OZ(lower_write_sources(bound, catalog, coalesced));
  }
  const size_t target_count = explicit_targets ? bound.delete_targets.size() : 1;
  for (size_t i = 0; OB_SUCC(ret) && i < target_count; ++i) {
    const size_t relation = explicit_targets ? bound.delete_targets[i] : 0;
    CK(relation < static_cast<size_t>(stmt.get_table_size()));
    TableItem *target = nullptr;
    OX(target = stmt.get_table_item(relation));
    CK(OB_NOT_NULL(target));
    if (OB_SUCC(ret) && (explicit_targets || target->is_view_table_)) {
      OZ(check_need_fired_trigger(target));
    }
    OZ(delete_tables_.push_back(target));
  }
  for (size_t i = 0; OB_SUCC(ret) && i < target_count; ++i) {
    TableItem &target = *delete_tables_.at(i);
    if (target.is_view_table_) {
      view_target = true;
      const size_t relation = explicit_targets ? bound.delete_targets[i] : 0;
      OZ(set_base_table_for_view(target, true, binding::view_definition(bound, relation)));
      OZ(add_all_column_to_updatable_view(stmt, target));
    }
  }
  return ret;
}

int ObDeleteResolver::check_safe_update_mode(ObDeleteStmt *delete_stmt, bool is_multi_table_delete)
{
  int ret = OB_SUCCESS;
  bool is_sql_safe_updates = false;
  if (OB_ISNULL(params_.session_info_) || OB_ISNULL(delete_stmt)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(params_.session_info_->get_sql_safe_updates(is_sql_safe_updates))) {
  } else if (is_sql_safe_updates) {
    /*Update table values in mysql safe mode, needs to meet:
    * Precondition: single table delete, cannot be multi-table delete, must contain where condition;
    * The following conditions must meet at least one:
    * 1.contains limit, there are relevant columns in the where condition;
    * 2.where condition can extract query range ==> Since extracting query range can only be done in the optimizer phase, this condition will be checked in
    *   the optimizer phase
    */
    if (is_multi_table_delete || delete_stmt->get_condition_exprs().empty()) {//precondition}
      ret = OB_ERR_SAFE_UPDATE_MODE_NEED_WHERE_OR_LIMIT;
    } else if (delete_stmt->has_limit()) {//condition 1
      bool is_const_expr = true;
      for (int64_t i = 0;
            OB_SUCC(ret) && is_const_expr && i < delete_stmt->get_condition_exprs().count();
            ++i) {
        const ObRawExpr *expr = delete_stmt->get_condition_expr(i);
        if (OB_ISNULL(expr)) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          is_const_expr = expr->is_const_expr();
        }
      }
      if (OB_SUCC(ret) && is_const_expr) {
        ret = OB_ERR_SAFE_UPDATE_MODE_NEED_WHERE_OR_LIMIT;
      }
    }
  } else {/*do nothing*/}
  return ret;
}

int ObDeleteResolver::check_multi_delete_table_conflict()
{
  int ret = OB_SUCCESS;
  const ObDeleteStmt *delete_stmt = get_delete_stmt();
  if (OB_ISNULL(delete_stmt)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (delete_stmt->get_delete_table_info().count() <= 1) {
    /*do nothing*/
  } else {
    const ObIArray<ObDeleteTableInfo*> &tables_info = delete_stmt->get_delete_table_info();
    for (int64_t i = 0; OB_SUCC(ret) && i < tables_info.count() - 1; ++i) {
      if (OB_ISNULL(tables_info.at(i))) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        for (int64_t j = i + 1; OB_SUCC(ret) && j < tables_info.count(); ++j) {
          if (OB_ISNULL(tables_info.at(j))) {
            ret = OB_ERR_UNEXPECTED;
          } else if (tables_info.at(i)->ref_table_id_ == tables_info.at(j)->ref_table_id_) {
            ret = OB_NOT_SUPPORTED;
            LOG_USER_ERROR(OB_NOT_SUPPORTED, "multiple aliases to same table");
          }
        }
      }
    }
  }
  return ret;
}

int ObDeleteResolver::resolve_table_list(const peg::Node &query, bool &is_multi_table_delete)
{
  int ret = OB_SUCCESS;
  TableItem *table_item = NULL;
  is_multi_table_delete = false;
  const auto targets = peg::delete_targets(query);
  const auto sources = peg::query_sources(query);
  ObDeleteStmt *delete_stmt = get_delete_stmt();
  CK(OB_NOT_NULL(delete_stmt));

  for (int64_t i = 0; OB_SUCC(ret) && i < sources.size(); ++i) {
    const auto &source = sources[i];
    if (OB_SUCC(ret)) {
      if (OB_FAIL(ObDMLResolver::resolve_table(source, table_item))) {
      } else if (table_item->is_function_table() || table_item->is_json_table()) { // invalid delete target
        ret = OB_WRONG_TABLE_NAME;
      } else if (OB_FAIL(column_namespace_checker_.add_reference_table(table_item))) {
      } else if (OB_FAIL(delete_stmt->add_from_item(table_item->table_id_,
                                                    table_item->is_joined_table()))) {
      } else {
        /*
          In order to share the same logic with 'select' to generate access path costly, we
          add the table in the udpate stmt in the from_item list as well.
         */
      }
    }
  }

  if (OB_SUCC(ret)) {
    if (targets.empty()) {
      //single table delete, delete list is same with from list
      CK(delete_stmt->get_table_size() == 1);
      OZ(delete_tables_.push_back(delete_stmt->get_table_item(0)));
      OZ (check_need_fired_trigger(table_item));
    } else {
      //multi table delete
      is_multi_table_delete = true;
      ObString table_name;
      ObString db_name;
      for (int64_t i = 0; OB_SUCC(ret) && i < targets.size(); ++i) {
        table_name.reset();
        db_name.reset();
        table_item = NULL;
        const auto &target = targets[i];
        if (OB_FAIL(resolve_table_relation_node(&target, table_name, db_name, true))) {
        } else if (OB_FAIL(find_delete_table_with_mysql_rule(db_name, table_name, table_item))) {
        } else if (OB_ISNULL(table_item)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_UNLIKELY(ObOptimizerUtil::find_item(delete_tables_, table_item))) {
          ret = OB_ERR_NONUNIQ_TABLE;
          LOG_USER_ERROR(OB_ERR_NONUNIQ_TABLE, table_item->table_name_.length(),
                      table_item->table_name_.ptr());
        } else if (OB_FAIL(check_need_fired_trigger(table_item))) {
        } else if (OB_FAIL(delete_tables_.push_back(table_item))) {
        }
      }
    }
  }

  if (OB_SUCC(ret)) {
    FOREACH_CNT_X(table_item, delete_tables_, OB_SUCC(ret)) {
      if (NULL != *table_item) {
        if ((*table_item)->cte_type_ != TableItem::NOT_CTE) {
          ret = OB_ERR_NON_UPDATABLE_TABLE;
          const ObString &table_name = (*table_item)->alias_name_.empty() ? (*table_item)->table_name_ : (*table_item)->alias_name_;
          ObString scope_name = "DELETE";
          LOG_USER_ERROR(OB_ERR_NON_UPDATABLE_TABLE,
                          table_name.length(), table_name.ptr(),
                          scope_name.length(), scope_name.ptr());
        } else if ((*table_item)->is_generated_table() || (*table_item)->is_temp_table()) {
          if (OB_FAIL(set_base_table_for_view(**table_item))) {
          } else if (OB_FAIL(add_all_column_to_updatable_view(*delete_stmt, **table_item))) {
          }
        }
      }
    }
  }

  return ret;
}

int ObDeleteResolver::find_delete_table_with_mysql_rule(const ObString &db_name,
                                                        const ObString &table_name,
                                                        TableItem *&table_item)
{
  int ret = OB_SUCCESS;
  ObDMLStmt *stmt = get_stmt();
  CK(OB_NOT_NULL(stmt));
  CK(OB_NOT_NULL(session_info_));
  ObString final_db_name;
  table_item = NULL;
  ObSEArray<const TableItem*, 2> table_items;
  OZ(stmt->get_all_table_item_by_tname(session_info_, db_name, table_name, table_items));
  if (OB_SUCC(ret)) {
    if (table_items.count() == 1) {
      table_item = const_cast<TableItem*>(table_items.at(0));
      if (!db_name.empty() && !table_item->alias_name_.empty()) {
       table_item = NULL;
      }
    } else if (db_name.empty()) {
      // If table_items contains multiple table_item, it means the delete clause did not specify the database_name of the table
      // and all tables in the from clause are base tables, for example delete t1.* from db1.t1, db2.t1;
      // In this case, we consider the database_name in the delete clause to be consistent with that on the session
      ObString final_db_name = session_info_->get_database_name();
      if (final_db_name.empty()) {
        ret = OB_ERR_NO_DB_SELECTED;
        LOG_WARN("no database selected");
      }
      for (int64_t i = 0; OB_SUCC(ret) && OB_ISNULL(table_item) && i < table_items.count(); ++i) {
        if (ObCharset::case_insensitive_equal(final_db_name, table_items.at(i)->database_name_)
            && ObCharset::case_insensitive_equal(table_name, table_items.at(i)->table_name_)) {
          table_item = const_cast<TableItem*>(table_items.at(i));
        }
      }
    }
  }
  if (OB_SUCC(ret)) {
    if (OB_ISNULL(table_item)) {
      ret = OB_ERR_UNKNOWN_TABLE;
      ObString print_table_name = concat_table_name(db_name, table_name);
      ObString scope_name = ObString::make_string("MULTI DELETE");
      LOG_USER_ERROR(OB_ERR_UNKNOWN_TABLE, print_table_name.length(), print_table_name.ptr(),
                     scope_name.length(), scope_name.ptr());
    } else if (!table_item->is_basic_table() && !table_item->is_generated_table() && !table_item->is_temp_table()) {
      ret = OB_ERR_NON_UPDATABLE_TABLE;
      ObString print_table_name = concat_table_name(db_name, table_name);
      ObString scope_name = ObString::make_string("DELETE");
      LOG_USER_ERROR(OB_ERR_NON_UPDATABLE_TABLE, print_table_name.length(), print_table_name.ptr(),
                     scope_name.length(), scope_name.ptr());
    }
  }
  return ret;
}

int ObDeleteResolver::generate_delete_table_info(const TableItem &table_item)
{
  int ret = OB_SUCCESS;
  const TableItem &base_table_item = table_item.get_base_table_item();
  void *ptr = NULL;
  const ObTableSchema *table_schema = NULL;
  ObDeleteStmt *delete_stmt = get_delete_stmt();
  ObDeleteTableInfo *table_info = NULL;
  uint64_t index_tid[OB_MAX_AUX_TABLE_PER_MAIN_TABLE];
  int64_t gindex_cnt = OB_MAX_AUX_TABLE_PER_MAIN_TABLE;
  int64_t binlog_row_image = ObBinlogRowImage::FULL;
  if (OB_ISNULL(schema_checker_) || OB_ISNULL(params_.session_info_) ||
      OB_ISNULL(allocator_) || OB_ISNULL(delete_stmt)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(schema_checker_->get_table_schema(
                                                       base_table_item.ref_id_,
                                                       table_schema))) {
  } else if (OB_ISNULL(table_schema)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(schema_checker_->get_can_write_index_array(base_table_item.ref_id_,
                                                                index_tid, gindex_cnt, true))) {
  } else if (OB_FAIL(params_.session_info_->get_binlog_row_image(binlog_row_image))) {
  } else if (NULL == (ptr = allocator_->alloc(sizeof(ObDeleteTableInfo)))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    table_info = new(ptr) ObDeleteTableInfo();
    if (OB_FAIL(table_info->part_ids_.assign(base_table_item.part_ids_))) {
    } else {
      // todo @zimiao error logging also need all columns ?
      if (OB_FAIL(add_all_rowkey_columns_to_stmt(table_item, table_info->column_exprs_))) {
      } else if (need_all_columns(*table_schema, binlog_row_image)) {
        if (OB_FAIL(add_all_columns_to_stmt(table_item, table_info->column_exprs_))) {
        }
      } else if (OB_FAIL(add_all_index_rowkey_to_stmt(table_item,
                                                      table_info->column_exprs_))) {
      } else if (OB_FAIL(add_all_lob_columns_to_stmt(table_item, table_info->column_exprs_))) {
      }
      if (OB_SUCC(ret)) {
        table_info->table_id_ = table_item.table_id_;
        table_info->target_table_ref_id_ = base_table_item.table_id_;
        table_info->ref_table_id_ = base_table_item.ref_id_;
        table_info->table_name_ = table_schema->get_table_name_str();
      }
    }
    if (OB_SUCC(ret)) {
      TableItem *rowkey_doc = NULL;
      if (OB_FAIL(delete_stmt->get_delete_table_info().push_back(table_info))) {
      } else if (gindex_cnt > 0) {
        delete_stmt->set_has_global_index(true);
      } else { /*do nothing*/ }
    }
  }
  return ret;
}

int ObDeleteResolver::check_view_deletable()
{
  int ret = OB_SUCCESS;
  // uv_check_basic && mysql join already checked in set_base_table_for_view()
  FOREACH_CNT_X(it, delete_tables_, OB_SUCC(ret)) {
    const TableItem *table = *it;
    if (OB_ISNULL(*it)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (!table->is_generated_table() && !table->is_temp_table()) {
      continue;
    } else if (OB_ISNULL(table->ref_query_)) {
      ret = OB_ERR_UNEXPECTED;
    }

    if (OB_SUCC(ret)) {
      if (OB_SUCC(ret)) {
        bool has_subquery = false;
        bool has_dependent_subquery = false;
        bool ref_update_table = false;
        if (OB_FAIL(ObResolverUtils::uv_check_select_item_subquery(
            *table, has_subquery, has_dependent_subquery, ref_update_table))) {
        } else {
          ret = (has_dependent_subquery || ref_update_table) ? OB_ERR_NON_UPDATABLE_TABLE : OB_SUCCESS;
        }
      }

      if (OB_ERR_NON_UPDATABLE_TABLE == ret) {
        ObString str = "DELETE";
        LOG_USER_ERROR(OB_ERR_NON_UPDATABLE_TABLE,
            table->get_table_name().length(), table->get_table_name().ptr(),
            str.length(), str.ptr());
      }
    }
  }

  return ret;
}

}  // namespace sql
}
