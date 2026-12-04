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
#include "sql/resolver/dml/ob_select_resolver.h"
#include <inttypes.h>
#include "lib/ob_date_unit_type.h"
#include "lib/ob_name_def.h"
#include "lib/oblog/ob_warning_buffer.h"
#include "lib/utility/ob_common_utility.h"
#include "sql/syntax.h"
#include "sql/resolver/dml/sql_binding_adapter.h"
#include "sql/resolver/dml/ob_default_value_utils.h"
#include "sql/resolver/dml/ob_del_upd_resolver.h"
#include "sql/resolver/dml/ob_aggr_expr_push_up_analyzer.h"
#include "sql/resolver/dml/ob_group_by_checker.h"
#include "sql/resolver/dml/ob_insert_resolver.h"
#include "sql/resolver/dml/ob_view_table_resolver.h"
#include "sql/engine/expr/ob_expr_version.h"
#include "sql/engine/expr/cast_type_descriptor.h"
#include "sql/optimizer/ob_optimizer_util.h"
#include "sql/rewrite/ob_transform_utils.h"
#include "sql/resolver/cmd/ob_load_data_stmt.h"
#include "sql/resolver/expr/numeric_literal.h"
#include "sql/resolver/expr/literal_decode_options.h"
#include "sql/resolver/expr/temporal_literal_value.h"
#include "sql/plan_cache/literal_token.h"
#include "sql/engine/expr/ob_json_param_type.h"

#include "sql/executor/ob_memory_tracker.h"
namespace oceanbase
{
using namespace common;
using namespace share;
using namespace share::schema;
namespace sql
{

ObSelectResolver::ObSelectResolver(ObResolverParams &params)
  : ObDMLResolver(params),
    has_calc_found_rows_(false),
    has_top_limit_(false),
    in_set_query_(false),
    is_sub_stmt_(false),
    is_hybrid_search_subquery_(false),
    in_exists_subquery_(false),
    standard_group_checker_(),
    is_left_child_(false),
    having_has_self_column_(false),
    has_grouping_(false),
    has_group_by_clause_(false),
    has_nested_aggr_(false),
    is_top_stmt_(false),
    has_resolved_field_list_(false)
{
  params_.is_from_create_view_ = params.is_from_create_view_;
  params_.is_from_create_table_ = params.is_from_create_table_;
  params_.is_specified_col_name_ = params.is_specified_col_name_;
  auto_name_id_ = 1;
}

ObSelectResolver::~ObSelectResolver()
{
}

ObSelectStmt *ObSelectResolver::get_select_stmt()
{
  return static_cast<ObSelectStmt*>(stmt_);
}

int ObSelectResolver::resolve_set_query(const peg::Node &parse_tree)
{
  int ret = OB_SUCCESS;
  bool recursive_union = false;
  bool resolve_happened = false;
  if (OB_FAIL(check_query_is_recursive_union(parse_tree, recursive_union))) {
  } else if (recursive_union) {
    if (OB_FAIL(do_resolve_set_query_in_recursive_cte(parse_tree))) {
    }
  } else if (OB_FAIL(try_resolve_values_table_from_union(parse_tree, resolve_happened))) {
  } else if (resolve_happened) {
    OPT_TRACE("resolve values table from union", resolve_happened);
    OPT_TRACE(get_stmt());
  } else if (OB_FAIL(do_resolve_set_query_in_normal(parse_tree))) {
  }
  return ret;
}

int ObSelectResolver::do_check_node_in_cte_recursive_union(const peg::Node *query,
                                                           bool &recursive_union)
{
  int ret = OB_SUCCESS;
  auto relations = peg::relation_references(*query);
  while (!recursive_union && relations->advance_relation()) {
    const peg::Node &relation = relations->relation_reference();
    const auto &name = peg::relation_name(relation);
    const auto name_text = name.text();
    const ObString table_name(syntax_text(name_text));
    recursive_union = cte_ctx_.is_with_resolver()
        && !peg::relation_has_database(relation)
        && !table_name.empty()
        && ObCharset::case_insensitive_equal(cte_ctx_.current_cte_table_name_, table_name);
  }
  return ret;
}

/*
 * test if a query node contains recursive nodes
 *  why is it necessary to swap the left and right branches?
 *  with cte(c1) as (select 1 from dual union all select c1+1 from cte where c1 < 100)
 *  select * from cte;
 *
 *  with cte(c1) as (select c1+1 from cte where c1 < 100 union all select 1 from dual)
 *  select * from cte;
 *
 *  Recursive CTE parsing is sensitive to branch order: the recursive branch
 *  depends on the non-recursive branch being parsed first, because otherwise
 *  the type of the cte table column is unknown. Therefore, first determine
 *  whether the set query shape is recursive.
 */
int ObSelectResolver::check_query_is_recursive_union(const peg::Node &parse_tree,
                                                     bool &recursive_union)
{
  int ret = OB_SUCCESS;
  const auto operands = peg::query_set_operands(parse_tree);
  ObSelectStmt *select_stmt = get_select_stmt();
  recursive_union = false;
  if (!cte_ctx_.is_with_resolver()) {
    // recursive_union = false
  } else if (OB_ISNULL(select_stmt)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < operands.size(); i++) {
      bool is_recursive_union = false;
      if (OB_FAIL(do_check_node_in_cte_recursive_union(&operands[i],
                                                       is_recursive_union))) {
      } else {
        recursive_union |= is_recursive_union;
      }
    }
  }
  return ret;
}

/* 1. recursive can only use union all syntax.
 * 2. recursive query blocks must follow non-recursive query blocks.
 * 3. recursive query blocks cannot appear in subqueries.
*/
int ObSelectResolver::do_resolve_set_query_in_recursive_cte(const peg::Node &parse_tree)
{
  int ret = OB_SUCCESS;
  ObSelectStmt *select_stmt = get_select_stmt();
  const auto operands = peg::query_set_operands(parse_tree);
  bool is_set_recursive_union = false;
  if (OB_FAIL(ret)) {
  } else if (OB_ISNULL(select_stmt)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(set_stmt_set_type(select_stmt, peg::query_set_operator(parse_tree)))) {
  } else if (OB_FAIL(resolve_with_clause(parse_tree))) {
  } else {
    const int64_t n_set_child = operands.size();
    for (int64_t i = 0; OB_SUCC(ret) && i < n_set_child; ++i) {
      const peg::Node *child_node = NULL;
      ObSelectStmt *child_stmt = NULL;
      ObSelectResolver child_resolver(params_);
      child_resolver.set_current_level(current_level_);
      child_resolver.set_current_view_level(current_view_level_);
      child_resolver.set_in_set_query(true);
      child_resolver.set_parent_namespace_resolver(parent_namespace_resolver_);
      child_resolver.set_calc_found_rows(i == 0 ? has_calc_found_rows_ : false);
      if (OB_ISNULL(child_node = &operands[i])) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(child_resolver.set_cte_ctx(cte_ctx_))) {
      } else if (OB_FAIL(add_cte_table_to_children(child_resolver))) {
      } else {
        if (i != n_set_child - 1) {
          child_resolver.cte_ctx_.set_recursive_left_branch();
        } else {
          child_resolver.cte_ctx_.set_recursive_right_branch(select_stmt->get_set_query(0),
                                                             !select_stmt->is_set_distinct());
        }
      }
      if (OB_SUCC(ret)) {
        if (OB_FAIL(child_resolver.resolve_child_stmt(*child_node))) {
          if (OB_ERR_NEED_INIT_BRANCH_IN_RECURSIVE_CTE == ret && i != n_set_child - 1) {
            if (cte_ctx_.has_recursive_word_) {
              ret = OB_ERR_CTE_NEED_QUERY_BLOCKS;  // mysql error: Recursive Common Table Expression 'cte' should have one or
                                                  // more non-recursive query blocks followed by one or more recursive ones
            } else {
              ret = OB_TABLE_NOT_EXIST;
            }
          } else {
          }
        } else if (OB_ISNULL(child_stmt = child_resolver.get_child_stmt())) {
          ret = OB_ERR_UNEXPECTED;
        } else if (i != n_set_child - 1 &&
                   OB_FAIL(ObRawExprUtils::wrap_enum_set_for_stmt(*params_.expr_factory_,
                                                                  child_stmt,
                                                                  session_info_))) {
          LOG_WARN("failed to wrap_enum_set_for_stmt", KPC(child_stmt));
        } else {
          is_set_recursive_union = i == n_set_child - 1 && child_resolver.cte_ctx_.is_recursive();
          if (i == 0) {
            select_stmt->set_calc_found_rows(child_stmt->is_calc_found_rows());
            if (OB_FAIL(select_stmt->add_set_query(child_stmt))) {
            } else if (!cte_ctx_.has_cte_param_list_ && !child_resolver.cte_ctx_.cte_col_names_.empty()) {
              cte_ctx_.cte_col_names_.reset();
              if (OB_FAIL(append(cte_ctx_.cte_col_names_, child_resolver.cte_ctx_.cte_col_names_))) {
              }
            }
          } else if (OB_FAIL(ObOptimizerUtil::try_add_cast_to_set_child_list(allocator_,
                                                               session_info_, params_.expr_factory_,
                                                               select_stmt->is_set_distinct(),
                                                               select_stmt->get_set_query(),
                                                               child_stmt, is_set_recursive_union,
                                                               &cte_ctx_.cte_col_names_))) {
          } else if (OB_FAIL(select_stmt->add_set_query(child_stmt))) {
          }
        }
        /* MySQL
         * The types of the CTE result columns are inferred from the column types of the nonrecursive SELECT part only,
         * and the columns are all nullable. For type determination, the recursive SELECT part is ignored.
        */
      }
    }
  }

  if (OB_SUCC(ret)) {
    if (OB_FAIL(ObOptimizerUtil::gen_set_target_list(allocator_, session_info_,
                                                     params_.expr_factory_, select_stmt))) {
    } else if (!is_set_recursive_union) {
      /* do nothing */
    } else if (select_stmt->is_set_distinct() || ObSelectStmt::UNION != select_stmt->get_set_op()) {
      // Must be union all
      ret = OB_NOT_SUPPORTED;
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "recursive WITH clause using operation not union all");
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "recursive WITH clause using union (distinct) operation");
    } else if (OB_FAIL(check_recursive_cte_limited())) {
    } else if (peg::query_has_limit(parse_tree)) {
      ret = OB_ERR_CTE_ILLEGAL_RECURSIVE_BRANCH;
    } else {
      /**
      * Set whether this set query is a recursive type in the with clause
      * This stmt with set op as union is marked as recursive union, during subsequent expansion, the regular union all operator will be replaced by R union operator
      */
      select_stmt->set_recursive_union(true);
    }
  }

  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(resolve_into_clause(parse_tree))) {
  } else if (OB_FAIL(resolve_order_clause(peg::query_order(parse_tree)))) {
  } else if (OB_FAIL(resolve_limit_clause((peg::query_has_limit(parse_tree) ? &peg::query_limit(parse_tree) : nullptr)))) {

  } else if (OB_FAIL(resolve_set_query_hint())) {
  } else if (OB_FAIL(select_stmt->formalize_stmt(session_info_))) {
  } else if (OB_FAIL(check_udt_set_query())) {
  } else if (has_top_limit_) {
    has_top_limit_ = false;
    select_stmt->set_has_top_limit(peg::query_has_limit(parse_tree));
  }
  return ret;
}

// just add id name pair to generate qb name.
int ObSelectResolver::resolve_set_query_hint()
{
  int ret = OB_SUCCESS;
  ObDMLStmt *stmt = NULL;
  ObQueryCtx *query_ctx = NULL;
  ObString qb_name;
  if (OB_ISNULL(stmt = get_stmt()) || OB_ISNULL(query_ctx = stmt->get_query_ctx())) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(query_ctx->get_query_hint_for_update().set_stmt_id_map_info(*stmt, qb_name))) {
  }
  return ret;
}

/* 1. The process of type inference (A union B) union (C union D) is not equal to A union B union C union D
      Adding the cast process cast(cast(A, R1), R2) != cast(A, R2)
      After adding cast, the UNION containing parentheses can be expanded
 * 2. calc_found_rows
 * 3. is_serial_set_order_forced
 */
int ObSelectResolver::do_resolve_set_query_in_normal(const peg::Node &parse_tree)
{
  int ret = OB_SUCCESS;
  ObSelectStmt *select_stmt = get_select_stmt();
  const auto operands = peg::query_set_operands(parse_tree);
  bool force_serial_set_order = false;
  if (OB_ISNULL(select_stmt) || OB_ISNULL(session_info_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(set_stmt_set_type(select_stmt, peg::query_set_operator(parse_tree)))) {
  } else if (OB_FAIL(resolve_into_clause(parse_tree))) {
  } else if (OB_FAIL(resolve_with_clause(parse_tree))) {
  } else {
    const int64_t num_child = operands.size();
    select_stmt->get_set_query().reuse();
    for (int64_t i = 0; OB_SUCC(ret) && i < num_child; i++) {
      const peg::Node *child_node = &operands[i];
      ObSelectStmt *child_stmt = NULL;
      bool enable_pullup = false;
      if (OB_ISNULL(child_node) ||
          OB_UNLIKELY(peg::NodeKind::Select != child_node->kind())) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(do_resolve_set_query(*child_node, child_stmt, i == 0))) {
      } else if (OB_FAIL(check_set_child_into_pullup(*select_stmt, *child_stmt, i == 0))) {
      } else if (OB_FAIL(check_set_child_stmt_pullup(*child_stmt, enable_pullup))) {
      } else if (OB_FAIL(append_set_branch(*select_stmt, *child_stmt, enable_pullup))) {
      }
    }
  }

  if (OB_SUCC(ret)) {
    if (OB_FAIL(ObOptimizerUtil::gen_set_target_list(allocator_, session_info_,
                                                     params_.expr_factory_, select_stmt))) {
    } else {
      // first branch is_calc_found_rows then this is is_calc_found_rows
      select_stmt->set_calc_found_rows(select_stmt->get_set_query(0)->is_calc_found_rows());
    }
  }

  if (OB_FAIL(ret)) {
    //do nothing
  } else if (OB_FAIL(session_info_->is_serial_set_order_forced(force_serial_set_order))) {
  } else if (force_serial_set_order && peg::query_set_operator(parse_tree) == peg::SetOperator::UnionAll) {
    // for set query except union-all/recursive, when force serial set order, will add select expr as order by expr
    force_serial_set_order = false;
  }

  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(resolve_order_clause(peg::query_order(parse_tree), force_serial_set_order))) {
  } else if (OB_FAIL(resolve_limit_clause((peg::query_has_limit(parse_tree) ? &peg::query_limit(parse_tree) : nullptr)))) {

  } else if (OB_FAIL(resolve_set_query_hint())) {
  } else if (OB_FAIL(select_stmt->formalize_stmt(session_info_))) {
  } else if (OB_FAIL(check_udt_set_query())) {
  } else if (has_top_limit_) {
    has_top_limit_ = false;
    select_stmt->set_has_top_limit(peg::query_has_limit(parse_tree));
  }
  return ret;
}

int ObSelectResolver::append_set_branch(ObSelectStmt &statement, ObSelectStmt &child, bool pull_up)
{
  int ret = OB_SUCCESS;
  auto &children = statement.get_set_query();
  if (pull_up) {
    if (!children.empty()) {
      OZ(ObOptimizerUtil::try_add_cast_to_set_child_list(allocator_, session_info_,
          params_.expr_factory_, statement.is_set_distinct(), children, child.get_set_query()));
    }
    OZ(append(children, child.get_set_query()));
  } else {
    if (!children.empty()) {
      OZ(ObOptimizerUtil::try_add_cast_to_set_child_list(allocator_, session_info_,
          params_.expr_factory_, statement.is_set_distinct(), children, &child));
    }
    OZ(children.push_back(&child));
  }
  return ret;
}

int ObSelectResolver::check_set_child_stmt_pullup(const ObSelectStmt &child_stmt,
                                                  bool &enable_pullup)
{
  int ret = OB_SUCCESS;
  enable_pullup = false;
  ObSelectStmt *select_stmt = get_select_stmt();
  if (OB_ISNULL(select_stmt) || OB_UNLIKELY(!select_stmt->is_set_stmt())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (child_stmt.is_set_stmt() &&
             ObSelectStmt::UNION == select_stmt->get_set_op() &&
             child_stmt.get_set_op() == select_stmt->get_set_op() &&
             child_stmt.is_set_distinct() == select_stmt->is_set_distinct() &&
             !child_stmt.has_order_by() &&
             !child_stmt.has_limit() &&
             !child_stmt.has_fetch()) {
    enable_pullup = true;
  } else {
    enable_pullup = false;
  }
  return ret;
}

int ObSelectResolver::check_set_child_into_pullup(ObSelectStmt &select_stmt,
                                                  ObSelectStmt &child_stmt,
                                                  bool is_first_child)
{
  int ret = OB_SUCCESS;
  if (NULL != child_stmt.get_select_into()) {
    if (is_first_child && NULL == select_stmt.get_select_into()) {  //only the first set query can have select into
      select_stmt.set_select_into(child_stmt.get_select_into());
      child_stmt.set_select_into(NULL);
    } else {
      ret = OB_INAPPROPRIATE_INTO;
    }
  }
  return ret;
}

int ObSelectResolver::check_udt_set_query()
{
  int ret = OB_SUCCESS;
  ObSelectStmt *select_stmt = get_select_stmt();
  if (OB_ISNULL(select_stmt)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (select_stmt->is_set_stmt()) {
    if (select_stmt->get_set_op() == ObSelectStmt::UNION && !select_stmt->is_set_distinct()) {
      // UNION ALL
      // do nothing
    } else {
      for (int64_t i = 0; OB_SUCC(ret) && i < select_stmt->get_select_item_size(); i++) {
        ObRawExpr *expr = select_stmt->get_select_item(i).expr_;
        if (OB_ISNULL(expr)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (expr->get_result_type().is_ext()) {
          ret = OB_NOT_SUPPORTED;
          LOG_USER_ERROR(OB_NOT_SUPPORTED, "set operator for udt");
        }
      }
    }
  }
  return ret;
}

int ObSelectResolver::do_resolve_set_query(const peg::Node &parse_tree,
                                           ObSelectStmt *&child_stmt,
                                           const bool is_left_child) /*default false*/
{
  int ret = OB_SUCCESS;
  child_stmt = NULL;
  ObSelectResolver child_resolver(params_);

  child_resolver.set_current_level(current_level_);
  child_resolver.set_current_view_level(current_view_level_);
  child_resolver.set_in_set_query(true);
  child_resolver.set_parent_namespace_resolver(parent_namespace_resolver_);
  child_resolver.set_calc_found_rows(is_left_child && has_calc_found_rows_);
  child_resolver.set_is_left_child(is_left_child);

  if (OB_FAIL(child_resolver.set_cte_ctx(cte_ctx_))) {
  } else if (OB_FAIL(add_cte_table_to_children(child_resolver))) {
  } else if (OB_FAIL(child_resolver.resolve_child_stmt(parse_tree))) {
  } else if (OB_ISNULL(child_stmt = child_resolver.get_child_stmt())) {
    ret = OB_ERR_UNEXPECTED;
  }

  return ret;
}

int ObSelectResolver::set_stmt_set_type(ObSelectStmt *select_stmt,
                                        peg::SetOperator operation)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(select_stmt)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    select_stmt->assign_set_distinct();
    switch (operation) {
    case peg::SetOperator::Union:
      select_stmt->assign_set_op(ObSelectStmt::UNION);
      break;
    case peg::SetOperator::UnionAll:
      select_stmt->assign_set_op(ObSelectStmt::UNION);
      select_stmt->assign_set_all();
      break;
    case peg::SetOperator::Intersect:
      select_stmt->assign_set_op(ObSelectStmt::INTERSECT);
      break;
    case peg::SetOperator::Except:
      select_stmt->assign_set_op(ObSelectStmt::EXCEPT);
      break;
    default:
      ret = OB_ERR_OPERATOR_UNKNOWN;
      LOG_WARN("unknown set operator of set clause");
      break;
    }
  }
  return ret;
}


int ObSelectResolver::check_recursive_cte_limited()
{
  int ret = OB_SUCCESS;
  ObSelectStmt *select_stmt = NULL;
  ObSelectStmt *right_stmt = NULL;
  if (OB_ISNULL(select_stmt = get_select_stmt()) ||
      OB_ISNULL(right_stmt = select_stmt->get_set_query(1))) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_UNLIKELY(right_stmt->has_group_by())) {
    ret = OB_NOT_SUPPORTED;
    LOG_USER_ERROR(OB_NOT_SUPPORTED, "group by in recursive with clause");
  } else if (OB_UNLIKELY(right_stmt->has_limit())){
    ret = OB_NOT_SUPPORTED;
    LOG_USER_ERROR(OB_NOT_SUPPORTED, "limit in recursive with clause");
  } else if (OB_UNLIKELY(right_stmt->has_top_limit())) {
    ret = OB_NOT_SUPPORTED;
    LOG_USER_ERROR(OB_NOT_SUPPORTED, "limit in recursive with clause");
  } else if (OB_UNLIKELY(right_stmt->has_distinct())) {
    ret = OB_NOT_SUPPORTED;
    LOG_USER_ERROR(OB_NOT_SUPPORTED, "distinct in recursive with clause");
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < right_stmt->get_select_items().count(); ++i) {
      SelectItem& item = right_stmt->get_select_items().at(i);
      if (OB_UNLIKELY(item.expr_->is_aggr_expr())) {
        ret = OB_NOT_SUPPORTED;
        LOG_USER_ERROR(OB_NOT_SUPPORTED, "aggregation in recursive with clause");
      }
    }
  }
  return ret;
}


// Group-by checker validates expressions after the group-by clause against
// group-by expressions.
int ObSelectResolver::check_group_by()
{
  int ret = OB_SUCCESS;
  ObSelectStmt *select_stmt = get_select_stmt();
  CK(OB_NOT_NULL(select_stmt), OB_NOT_NULL(session_info_));
  CK(OB_NOT_NULL(select_stmt->get_query_ctx()));
  bool only_need_constraints = true;
  if (is_only_full_group_by_on(session_info_->get_sql_mode()) &&
    !select_stmt->get_query_ctx()->is_prepare_stmt()) {
    // During the parsing process, standard group checker will record the columns and exprs that need to be checked, after all statements have been parsed completely
    if (OB_FAIL(standard_group_checker_.check_only_full_group_by())) {
    }
  }

  if (OB_SUCC(ret)) {
    // skip add const constraint during prepare stage in PL
    const ParamStore *param_store = (NULL != params_.secondary_namespace_) ? NULL : params_.param_list_;
    if (OB_FAIL(ObGroupByChecker::check_group_by(param_store,
                                                 select_stmt,
                                                 having_has_self_column_,
                                                 has_group_by_clause(),
                                                 only_need_constraints))) {
    }
  }

  // replace with same group by columns.
  // Calculations above groupby are handled uniformly here:
  // 1. the expression tree (subtree) in select item/having/order item needs each to be found in the group by columns
  // 2. Recursively find if it is in the groupby column, and replace the pointer of the column in groupby.
  if (OB_SUCC(ret)) {
    if (OB_FAIL(ObTransformUtils::replace_stmt_expr_with_groupby_exprs(select_stmt, NULL))) {
    }
  }
  return ret;
}

// 1. lob or udt type can't be ordered
// 2. the order item should be exists in select items if has distinct
int ObSelectResolver::check_and_mark_aggr_in_having_scope(ObSelectStmt *select_stmt) {
  int ret = OB_SUCCESS;
  if (OB_ISNULL(select_stmt)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < select_stmt->get_having_expr_size(); ++i) {
      ObRawExpr* expr = select_stmt->get_having_exprs().at(i);
      ObArray<ObAggFunRawExpr*> aggrs;
      if (OB_ISNULL(expr)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(ObTransformUtils::extract_aggr_expr(expr, aggrs))) {
      } else {
        // having aggr must in inner stmt
        for (int64_t j = 0; OB_SUCC(ret) && j < aggrs.count(); ++j) {
          ObAggFunRawExpr* aggr_expr = aggrs.at(j);
          if (OB_ISNULL(aggr_expr)) {
            ret = OB_ERR_UNEXPECTED;
          } else if (aggr_expr->contain_nested_aggr()) {
            ret = OB_ERR_WRONG_FIELD_WITH_GROUP;
            LOG_USER_ERROR(OB_ERR_WRONG_FIELD_WITH_GROUP,
                           aggr_expr->get_expr_name().length(),
                           aggr_expr->get_expr_name().ptr());
          } else {
            aggr_expr->set_nested_aggr_inner_stmt(true);
          }
        }
      }
    }
  }
  return ret;
}

// block :
// 1 id and aggr(aggr(col)) in diff level
// select id from test group by id order by max(max(id));
// select id from test group by id order by max(max(data));
// select id, max(max(data)) from test group by id;
// select item must be outer
// select max(data) + 1 as data1 group by id order by max(data1);
int ObSelectResolver::check_aggr_in_select_scope(ObSelectStmt *select_stmt) {
  int ret = OB_SUCCESS;
  if (OB_ISNULL(select_stmt)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObIArray<SelectItem> &select_items = select_stmt->get_select_items();
    for (int64_t i = 0; OB_SUCC(ret) && i < select_items.count(); ++i) {
      ObArray<ObAggFunRawExpr*> aggrs;
      if (OB_ISNULL(select_items.at(i).expr_)) {
        ret = OB_INVALID_ARGUMENT;
        // Example: select 1, sum(max(c1)) from t1 group by c1;
      } else if (select_items.at(i).expr_->is_const_expr()) {
        //do nothing
      } else if (!select_items.at(i).expr_->has_flag(CNT_AGG)) {
        // Report "not a single-group group function" for this shape.
        // select id, max(max(id))
        ret = OB_ERR_WRONG_FIELD_WITH_GROUP;
        ObString column_name = select_items.at(i).is_real_alias_ ?
              select_items.at(i).alias_name_ :
              select_items.at(i).expr_name_;
        LOG_USER_ERROR(OB_ERR_WRONG_FIELD_WITH_GROUP,
                      column_name.length(),
                      column_name.ptr());
      } else if (OB_FAIL(ObTransformUtils::extract_aggr_expr(select_items.at(i).expr_, aggrs))){
      } else {
        for (int64_t j = 0; OB_SUCC(ret) && j < aggrs.count(); ++j) {
          ObAggFunRawExpr* aggr_expr = aggrs.at(j);
          if (OB_ISNULL(aggr_expr)) {
            ret = OB_ERR_UNEXPECTED;
          } else if (aggr_expr->in_inner_stmt()) {
            ret = OB_ERR_NOT_A_SINGLE_GROUP_FUNCTION;
          }
        }
      }
    }
    if (OB_SUCC(ret)) {
      if (select_stmt->get_group_expr_size() == 0 &&
          select_stmt->get_rollup_expr_size() == 0) {
        ret = OB_NOT_SUPPORTED;
        LOG_USER_ERROR(OB_NOT_SUPPORTED, "nested group function without group by");
      }
    }
  }
  return ret;
}

int ObSelectResolver::mark_aggr_in_select_scope(ObSelectStmt *select_stmt) {
  int ret = OB_SUCCESS;
  if (OB_ISNULL(select_stmt)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObRawExprCopier copier(*params_.expr_factory_);
    ObIArray<SelectItem> &select_items = select_stmt->get_select_items();
    ObSEArray<ObAggFunRawExpr*, 4> origin_mark_inner_expr;
    for (int64_t i = 0; OB_SUCC(ret) && i < select_items.count(); ++i) {
      ObArray<ObAggFunRawExpr*> aggrs;
      if (OB_ISNULL(select_items.at(i).expr_)) {
        ret = OB_INVALID_ARGUMENT;
      } else if (OB_FAIL(ObTransformUtils::extract_aggr_expr(select_items.at(i).expr_, aggrs))){
      } else {
        for (int64_t j = 0; OB_SUCC(ret) && j < aggrs.count(); ++j) {
          ObAggFunRawExpr* aggr_expr = aggrs.at(j);
          if (OB_ISNULL(aggr_expr)) {
            ret = OB_ERR_UNEXPECTED;
          } else if (aggr_expr->in_inner_stmt()) {
            // select max(id) + 1 from test group by id having max(id) = 1 order by max(id),max(max(data));
            // select sum(b),sum(b) + sum(c) as inn from t3 group by b,c having sum(b)+sum(c) > 1 order by 1,sum(b) + sum(sum(e + c));
            if(OB_FAIL(add_var_to_array_no_dup(origin_mark_inner_expr, aggr_expr))) {
            }
          } else {
            aggr_expr->set_nested_aggr_inner_stmt(false);
          }
        }
      }
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < origin_mark_inner_expr.count(); ++i) {
      ObRawExpr *aggr_expr = origin_mark_inner_expr.at(i);
      ObRawExpr *aggr_expr_cp = NULL;
      if (OB_FAIL(ObRawExprCopier::copy_expr_node(*params_.expr_factory_, aggr_expr, aggr_expr_cp))) {
      } else if (aggr_expr_cp == NULL) {
      } else {
        ObAggFunRawExpr* new_agg = static_cast<ObAggFunRawExpr*>(aggr_expr_cp);
        new_agg->set_nested_aggr_inner_stmt(false);
        if (OB_FAIL(copier.add_replaced_expr(aggr_expr, new_agg))) {
        } else if (OB_FAIL(select_stmt->add_agg_item(*new_agg))) {
        }
      }
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < select_items.count(); ++i) {
      ObRawExpr* new_expr = NULL;
      if (OB_ISNULL(select_items.at(i).expr_)) {
        ret = OB_INVALID_ARGUMENT;
      } else if (OB_FAIL(copier.copy_on_replace(select_items.at(i).expr_, new_expr))) {
      } else if (new_expr == NULL) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        select_items.at(i).expr_ = new_expr;
      }
    }
    ObIArray<OrderItem> &order_items = select_stmt->get_order_items();
    for (int64_t i = 0; OB_SUCC(ret) && i < order_items.count(); ++i) {
      ObRawExpr* new_expr = NULL;
      if (OB_ISNULL(order_items.at(i).expr_)) {
        ret = OB_INVALID_ARGUMENT;
      } else if (OB_FAIL(copier.copy_on_replace(order_items.at(i).expr_, new_expr))) {
      } else if (new_expr == NULL) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        order_items.at(i).expr_ = new_expr;
      }
    }
  }
  return ret;
}

// if orderby has aggr(aggr) then orderby should be outer else it should be inner
// positive example following max(data) have to checked;
// select max(data) group by id order by max(max(data));
// select max(id) group by id order by max(max(id));
// negetive example following max(data) should not to be checked in inner stmt
// select id from test group by id having max(data) = 1 ordered by max(max(data))
int ObSelectResolver::mark_aggr_in_order_by_scope(ObSelectStmt *select_stmt) {
  int ret = OB_SUCCESS;
  if (OB_ISNULL(select_stmt)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObIArray<SelectItem> &select_items = select_stmt->get_select_items();
    ObSEArray<ObAggFunRawExpr*, 4> select_agg_expr;

    for (int64_t i = 0; OB_SUCC(ret) && i < select_items.count(); ++i) {
      ObArray<ObAggFunRawExpr*> aggrs;
      if (OB_ISNULL(select_items.at(i).expr_)) {
        ret = OB_INVALID_ARGUMENT;
      } else if (OB_FAIL(ObTransformUtils::extract_aggr_expr(select_items.at(i).expr_, aggrs))){
      } else {
        for (int64_t j = 0; OB_SUCC(ret) && j < aggrs.count(); ++j) {
          ObAggFunRawExpr* aggr_expr = aggrs.at(j);
          if (OB_ISNULL(aggr_expr)) {
            ret = OB_ERR_UNEXPECTED;
          } else if (OB_FAIL(add_var_to_array_no_dup(select_agg_expr, aggr_expr))) {
          }
        }
      }
    }

    ObIArray<OrderItem> &order_items = select_stmt->get_order_items();
    for (int64_t i = 0; OB_SUCC(ret) && i < order_items.count(); ++i) {
      ObArray<ObAggFunRawExpr*> aggrs;
      if (OB_ISNULL(order_items.at(i).expr_)) {
        ret = OB_INVALID_ARGUMENT;
        // Example: select 1, sum(max(c1)) from t1 group by c1;
      } else if (order_items.at(i).expr_->is_const_expr()) {
        // do nothing
      } else if (OB_FAIL(ObTransformUtils::extract_aggr_expr(order_items.at(i).expr_, aggrs))) {
      } else {
        for (int64_t j = 0; OB_SUCC(ret) && j < aggrs.count(); ++j) {
          ObAggFunRawExpr* aggr_expr = aggrs.at(j);
          if (OB_ISNULL(aggr_expr)) {
            ret = OB_ERR_UNEXPECTED;
          } else if (aggr_expr->contain_nested_aggr()) {
            aggr_expr->set_nested_aggr_inner_stmt(false);
          } else {
            if(!aggr_expr->in_inner_stmt()) {
              // there are two types of aggr in order by
              // 1 derive from the select -- outer
              // 2 derive from the having -- inner
              // 3 new appear in order by -- inner
              // select max(id) from test group by id order by 1,max(max(data));
              // select max(id) from test group by id order by max(id),max(max(data));
              // select sum(b) + sum(c) from t3 group by b,c having sum(b)+sum(c) > 1 order by 1,sum(b) + sum(sum(e + c));
              // select sum(b) + sum(c),sum(sum(b)) from t3 group by b,c having sum(b)+sum(c) > 1 order by 1,sum(b) + sum(sum(e + c));
              // The following statement can compile but fails at execution.
              // select sum(b) + sum(c) from t3 group by b,c having sum(b)+sum(c) > 1 order by 1,sum(b) + sum(sum(e + c)) + sum(e);
              if (!has_exist_in_array(select_agg_expr, aggr_expr)) {
                aggr_expr->set_nested_aggr_inner_stmt(true);
              }
            }
            // this branch means aggr_expr in_inner_stmt
            // select sub(c) from test group by b having sum(b) > 1 order by sum(b)
          }
        }
      }
    }
  }
  return ret;
}

namespace {

rust::Vec<uint8_t> copy_name(const ObString &name)
{
  rust::Vec<uint8_t> copy;
  const auto bytes = sql_bytes(name);
  copy.reserve(bytes.size());
  for (const uint8_t byte : bytes) {
    copy.push_back(byte);
  }
  return copy;
}

std::optional<binding::CatalogScalar> catalog_scalar(ObObjType type)
{
  using Scalar = binding::CatalogScalar;
  switch (type) {
    case ObTinyIntType: return Scalar::Signed8;
    case ObSmallIntType: return Scalar::Signed16;
    case ObMediumIntType: return Scalar::Signed24;
    case ObInt32Type: return Scalar::Signed32;
    case ObIntType: return Scalar::Signed64;
    case ObUTinyIntType: return Scalar::Unsigned8;
    case ObUSmallIntType: return Scalar::Unsigned16;
    case ObUMediumIntType: return Scalar::Unsigned24;
    case ObUInt32Type: return Scalar::Unsigned32;
    case ObUInt64Type: return Scalar::Unsigned64;
    case ObFloatType: return Scalar::Float32;
    case ObDoubleType: return Scalar::Float64;
    case ObUFloatType: return Scalar::UnsignedFloat32;
    case ObUDoubleType: return Scalar::UnsignedFloat64;
    case ObNumberType: return Scalar::Decimal;
    case ObUNumberType: return Scalar::UnsignedDecimal;
    case ObDecimalIntType: return Scalar::CompactDecimal;
    case ObDateTimeType: return Scalar::DateTime;
    case ObTimestampType: return Scalar::Timestamp;
    case ObDateType: return Scalar::Date;
    case ObTimeType: return Scalar::Time;
    case ObYearType: return Scalar::Year;
    case ObMySQLDateType: return Scalar::MysqlDate;
    case ObMySQLDateTimeType: return Scalar::MysqlDateTime;
    case ObCharType: return Scalar::Character;
    case ObVarcharType: return Scalar::Varchar;
    case ObHexStringType: return Scalar::HexString;
    case ObTinyTextType: return Scalar::TinyText;
    case ObTextType: return Scalar::Text;
    case ObMediumTextType: return Scalar::MediumText;
    case ObLongTextType: return Scalar::LongText;
    case ObBitType: return Scalar::Bit;
    case ObEnumType: return Scalar::Enum;
    case ObSetType: return Scalar::Set;
    case ObJsonType: return Scalar::Json;
    default: return std::nullopt;
  }
}

} // namespace

const ObTableSchema *binding::CatalogReader::table(size_t index) const
{
  return index < static_cast<size_t>(tables_.count()) ? tables_.at(index) : nullptr;
}

const ObTableSchema *binding::CatalogReader::table_by_id(uint64_t id, size_t local_index) const
{
  const ObTableSchema *hint = table(local_index);
  if (hint != nullptr && hint->get_table_id() == id) {
    return hint;
  }
  for (int64_t i = 0; i < tables_.count(); ++i) {
    if (tables_.at(i)->get_table_id() == id) {
      return tables_.at(i);
    }
  }
  return nullptr;
}

bool binding::CatalogReader::has_stored_function(rust::Slice<const uint8_t> database,
                                                  rust::Slice<const uint8_t> name) const
{
  bool exists = false;
  return params_.schema_checker_ != nullptr && params_.session_info_ != nullptr
      && OB_SUCCESS == ObResolverUtils::check_routine_exists(
          *params_.schema_checker_, *params_.session_info_, syntax_text(database), ObString(),
          syntax_text(name), share::schema::ROUTINE_FUNCTION_TYPE, exists)
      && exists;
}

int32_t binding::CatalogReader::read_table_partition_ids(uint64_t id, rust::Slice<const uint8_t> name,
                                                         rust::Vec<uint64_t> &ids) const
{
  const auto *schema = table_by_id(id, 0);
  return schema == nullptr ? OB_ERR_UNEXPECTED : TableSchemaReader(*schema).read_partition_ids(name, ids);
}

namespace {
class PersistentCatalogScope {
public:
  explicit PersistentCatalogScope(ObSchemaGetterGuard *guard)
      : guard_(guard), session_id_(guard == nullptr ? 0 : guard->get_session_id())
  {
    if (guard_ != nullptr) {
      guard_->set_session_id(0);
    }
  }
  ~PersistentCatalogScope()
  {
    if (guard_ != nullptr) {
      guard_->set_session_id(session_id_);
    }
  }
  PersistentCatalogScope(const PersistentCatalogScope &) = delete;
  PersistentCatalogScope &operator=(const PersistentCatalogScope &) = delete;
private:
  ObSchemaGetterGuard *const guard_;
  const uint64_t session_id_;
};
}

binding::HybridSearchQueries::HybridSearchQueries(ObResolverParams &params)
  : params_(params), previous_(params.hybrid_search_queries_)
{
  if (previous_ == nullptr) {
    params_.hybrid_search_queries_ = this;
  }
}

binding::HybridSearchQueries::~HybridSearchQueries()
{
  params_.hybrid_search_queries_ = previous_;
}

bool binding::HybridSearchQueries::find(const peg::Node &source, ObString &sql) const
{
  for (const auto &query : queries_) {
    if (query.source == &source) {
      sql = query.sql;
      return true;
    }
  }
  return false;
}

int binding::HybridSearchQueries::remember(const peg::Node &source, const ObString &sql)
{
  return queries_.push_back(Query{&source, sql});
}

bool binding::CatalogReader::can_generate_hybrid_query() const
{
  return params_.hybrid_search_queries_ != nullptr && params_.query_ctx_ != nullptr;
}

rust::Vec<uint8_t> binding::CatalogReader::generate_hybrid_query(const peg::Node &source) const
{
  if (!can_generate_hybrid_query()) {
    return {};
  }
  bool enabled = false;
  bool specified = false;
  const auto &options = params_.query_ctx_->get_global_hint().opt_params_;
  if (OB_SUCCESS != options.get_bool_opt_param(
          ObOptParamHint::OptParamType::HIDDEN_COLUMN_VISIBLE, enabled, specified)
      || (specified && !enabled)) {
    return {};
  }
  ObString sql;
  auto &queries = *params_.hybrid_search_queries_;
  if (!queries.find(source, sql)) {
    ObWarningBufferIgnoreScope warnings;
    if (OB_SUCCESS != translate_hybrid_search_query(params_, source, sql)
        || ob_get_tsi_warning_buffer()->get_total_warning_count() != 0
        || sql.empty()
        || OB_SUCCESS != queries.remember(source, sql)) {
      return {};
    }
  }
  return copy_name(sql);
}

rust::Vec<binding::TableFacts> binding::CatalogReader::read_tables(
    rust::Slice<const TableRequest> names, bool persistent_only, bool include_hidden_rowid)
{
  PersistentCatalogScope visibility(persistent_only ? params_.schema_checker_->get_schema_guard() : nullptr);
  rust::Vec<TableFacts> result;
  result.reserve(names.size());
  bool continue_lookup = true;
  for (const auto &name : names) {
    TableFacts facts{};
    facts.status = LookupStatus::Unsupported;
    if (continue_lookup && !name.database.empty()) {
      facts = read_table(name, include_hidden_rowid || include_hidden_rowid_);
    }
    continue_lookup = facts.status == LookupStatus::Table || facts.status == LookupStatus::View;
    result.push_back(std::move(facts));
  }
  return result;
}

static binding::TableFacts read_view_facts(const ObTableSchema &schema, const ObResolverParams &params)
{
  binding::TableFacts facts{};
  ObString definition;
  const int ret = ObSQLUtils::generate_view_definition_for_resolve(*params.allocator_,
      params.session_info_->get_local_collation_connection(), schema.get_view_schema(), definition);
  if (ret == OB_SUCCESS) {
    facts.status = binding::LookupStatus::View;
    facts.id = schema.get_table_id();
    facts.version = schema.get_schema_version();
    facts.view_sql = copy_name(definition);
  } else {
    facts.status = binding::LookupStatus::Error;
    facts.error = ret;
  }
  return facts;
}

binding::TableFacts binding::CatalogReader::read_table(const TableRequest &request, bool include_hidden_rowid)
{
  TableFacts facts{};
  facts.status = LookupStatus::Unsupported;
  auto &checker = *params_.schema_checker_;
  uint64_t database_id = OB_INVALID_ID;
  const ObString db = syntax_text(request.database);
  const ObString table_name = syntax_text(request.name);
  int ret = checker.get_database_id(db, database_id);
  if (OB_ERR_BAD_DATABASE == ret) {
    facts.status = LookupStatus::Missing;
    return facts;
  } else if (OB_SUCC(ret) && is_information_schema_database_id(database_id)) {
    return facts;
  }
  const ObTableSchema *schema = nullptr;
  OZ(checker.get_table_schema(database_id, table_name, false, false, false, schema));
  if (OB_TABLE_NOT_EXIST == ret) {
    // Direct index selection and synthetic DUAL are resolved by the legacy path.
    bool select_index_enabled = false;
    ret = params_.session_info_->is_select_index_enabled(select_index_enabled);
    if (OB_SUCC(ret)) {
      facts.status = select_index_enabled || table_name.case_compare("dual") == 0
          ? LookupStatus::Unsupported : LookupStatus::Missing;
      return facts;
    }
  }
  if (OB_FAIL(ret)) {
    facts.status = LookupStatus::Error;
    facts.error = ret;
  } else if (allow_views_ && schema != nullptr && schema->is_view_table()
      && !is_sys_view(schema->get_table_id()) && !schema->is_in_recyclebin()) {
    facts = read_view_facts(*schema, params_);
    if (facts.status == LookupStatus::View && OB_FAIL(tables_.push_back(schema))) {
      facts.status = LookupStatus::Error;
      facts.error = ret;
    }
  } else if (schema != nullptr && schema->is_user_table() && !schema->is_ctas_tmp_table()
      && !schema->is_in_recyclebin()) {
    facts = read_table_facts(*schema, include_hidden_rowid);
    if (facts.status == LookupStatus::Table && OB_FAIL(tables_.push_back(schema))) {
      facts.status = LookupStatus::Error;
      facts.error = ret;
    }
  }
  return facts;
}

binding::TableFacts binding::CatalogReader::write_target_facts() const
{
  const auto *schema = table(0);
  if (schema == nullptr) {
    return TableFacts{};
  }
  return schema->is_view_table() ? read_view_facts(*schema, params_) : read_table_facts(*schema);
}

binding::TableFacts binding::CatalogReader::read_table_facts(const ObTableSchema &schema, bool include_hidden_rowid) const
{
  TableFacts facts{};
  facts.status = LookupStatus::Unsupported;
  if (use_ == CatalogUse::Delete && schema.has_generated_column()) {
    for (auto it = schema.column_begin(); it != schema.column_end(); ++it) {
      const auto *column = *it;
      if (column == nullptr) {
        return facts;
      }
      // DELETE's host materializer computes internal full-text index keys.
      const bool fulltext_key = column->is_hidden() && column->is_fulltext_column()
          && column->is_virtual_generated_column();
      if (column->is_generated_column() && column->is_hidden()
          && !column->is_prefix_column() && !fulltext_key) {
        return facts;
      }
    }
  }
  facts.columns.reserve(schema.get_column_count());
  ObColumnIterByPrevNextID columns(schema);
  const ObColumnSchemaV2 *column = nullptr;
  int ret = OB_SUCCESS;
  while (OB_SUCC(columns.next(column))) {
    if (column == nullptr) {
      facts.status = LookupStatus::Error;
      facts.error = OB_ERR_UNEXPECTED;
      return facts;
    }
    const bool index_expression = use_ != CatalogUse::Write &&
        (column->is_prefix_column() || column->is_func_idx_column());
    const bool hidden_rowid = include_hidden_rowid
        && column->get_column_id() == OB_HIDDEN_PK_INCREMENT_COLUMN_ID;
    if ((!column->is_hidden() || index_expression || hidden_rowid) && !column->is_shadow_column()) {
      auto scalar = catalog_scalar(column->get_data_type());
      uint32_t collection_width = 0;
      uint8_t array_depth = 0;
      auto map_key_scalar = CatalogScalar::Unsupported;
      uint32_t map_key_width = 0;
      if (column->is_collection() && column->get_extended_type_info().count() == 1) {
        const auto collection = classify_collection_column(sql_bytes(column->get_extended_type_info().at(0)));
        if (collection.scalar != CatalogScalar::Unsupported) {
          scalar = collection.scalar;
          collection_width = collection.collection_width;
          array_depth = collection.array_depth;
          map_key_scalar = collection.map_key_scalar;
          map_key_width = collection.map_key_width;
        }
      }
      if (!scalar) {
        return facts;
      }
      const TypeFacts type{*scalar, column->is_nullable(), column->get_accuracy().get_precision(),
          column->get_accuracy().get_scale(), column->get_accuracy().get_length(),
          column->get_accuracy().get_length_semantics() == LS_CHAR,
          static_cast<uint16_t>(column->get_collation_type()), collection_width, array_depth,
          map_key_scalar, map_key_width};
      facts.columns.push_back(CatalogColumn{column->get_column_id(),
          copy_name(column->get_column_name_str()), column->is_hidden(), column->is_invisible_column(), column->is_not_null_for_read(),
          column->is_autoincrement(), column->is_generated_column(), type});
    }
  }
  if (OB_ITER_END != ret) {
    facts.status = LookupStatus::Error;
    facts.error = ret;
  } else {
    facts.status = LookupStatus::Table;
    facts.id = schema.get_table_id();
    facts.version = schema.get_schema_version();
    facts.has_triggers = !schema.get_trigger_list().empty();
  }
  return facts;
}

binding::ParameterFact binding::CatalogReader::read_parameter(size_t index) const
{
  using Status = ParameterStatus;
  ParameterFact result{Status::Unsupported, {}};
  const auto *params = params_.param_list_;
  if (params == nullptr) {
    return result;
  }
  if (params_.is_prepare_protocol_ && params->empty()) {
    result.status = Status::Prepare;
  } else if (index >= static_cast<size_t>(params->count())) {
    result.status = Status::Missing;
  } else {
    const ObObjParam &param = params->at(index);
    const auto &meta = params_.is_prepare_protocol_ && param.get_type() != ObNullType
        ? param.get_meta() : param.get_param_meta();
    if (meta.get_type() == ObNullType) {
      result.status = Status::Null;
    } else if (!param.is_ext()) {
      if (const auto scalar = catalog_scalar(meta.get_type())) {
        result.status = Status::Scalar;
        result.ty = TypeFacts{*scalar, (param.get_result_flag() & NOT_NULL_FLAG) == 0,
            param.get_accuracy().get_precision(), param.get_accuracy().get_scale(),
            param.get_accuracy().get_length(), param.get_accuracy().get_length_semantics() == LS_CHAR,
            static_cast<uint16_t>(meta.get_collation_type()), 0, 0, CatalogScalar::Unsupported, 0};
      }
    }
  }
  return result;
}

static peg::LiteralKind temporal_token_kind(binding::TemporalLiteralKind kind)
{
  using Kind = binding::TemporalLiteralKind;
  switch (kind) {
    case Kind::Date:
    case Kind::MysqlDate:
      return peg::LiteralKind::Date;
    case Kind::Time:
      return peg::LiteralKind::Time;
    case Kind::DateTime:
    case Kind::MysqlDateTime:
      return peg::LiteralKind::Timestamp;
  }
  return peg::LiteralKind::Date;
}

binding::ProjectionTemplateBinding binding::CatalogReader::read_projection_template(
    const peg::Node &projection) const
{
  ProjectionTemplateBinding result{};
  const auto *templates = params_.select_item_param_infos_;
  if (!params_.is_prepare_protocol_ && params_.session_info_->get_local_ob_enable_plan_cache()
      && templates != nullptr && templates->created()) {
    if (const auto *info = templates->get(&projection)) {
      result.present = true;
      result.name = copy_name(ObString(info->name_len_, info->paramed_field_name_));
      result.escaped_string = info->esc_str_flag_;
      result.null_literal = info->null_literal_;
      for (const int64_t position : info->questions_pos_) {
        result.questions.push_back(position);
      }
      for (const int64_t index : info->params_idx_) {
        result.parameters.push_back(index);
        if (info->neg_params_idx_.has_member(index)) {
          result.negative_parameters.push_back(index);
        }
      }
    }
  }
  return result;
}

static const peg::Node *binding_root(const ObResolverParams &params)
{
  const auto *statement = params.syntax_ != nullptr ? params.syntax_->statement() : nullptr;
  return statement != nullptr && statement->kind() == peg::NodeKind::Explain
      ? &peg::explain_statement(*statement) : statement;
}

static bool is_insert_source_query(const peg::Node *statement, const peg::Node &syntax)
{
  return statement != nullptr && statement->kind() == peg::NodeKind::Insert
      && peg::insert_source(*statement) == peg::InsertSource::Query
      && &peg::insert_query(*statement) == &syntax;
}

static bool is_ctas_query(const peg::Node *statement, const peg::Node &syntax)
{
  return statement != nullptr && statement->kind() == peg::NodeKind::CreateTable
      && peg::table_definition(*statement).select_mode != peg::TableSelectMode::None
      && &peg::table_definition_query(*statement) == &syntax;
}

bool binding::is_candidate(const peg::Node &syntax, const ObResolverParams &params,
                           bool allow_insert_source, bool generated_hybrid_query)
{
  const ObSQLSessionInfo *session = params.session_info_;
  const peg::Node *statement = binding_root(params);
  if (session == nullptr || statement == nullptr) {
    return false;
  }
  const bool insert_source = allow_insert_source && is_insert_source_query(statement, syntax);
  const bool create_table = params.is_from_create_table_ && is_ctas_query(statement, syntax);
  const bool create_view = params.is_from_create_view_ && statement->kind() == peg::NodeKind::CreateView
      && &peg::view_definition(*statement).query == &syntax;
  const bool direct = (statement == &syntax || insert_source)
      && !params.is_from_create_table_ && !params.is_from_create_view_;
  const bool generated = generated_hybrid_query && statement == &syntax && !params.is_in_sys_view_;
  // User SQL executed via SPI keeps the caller session and the ordinary SQL namespace.
  const bool user_pl = params.is_from_pl_ && session->is_user_session();
  return (direct || create_table || create_view || generated)
      && params.syntax_->metadata().parse_mode_ == peg::ParseMode::Sql
      && !params.syntax_->metadata().pl_context_
      && params.secondary_namespace_ == nullptr
      && (!session->is_inner() || user_pl) && !params.is_restore_
      && !session->get_ddl_info().is_ddl()
      && !session->get_ddl_info().is_dummy_ddl_for_inner_visibility();
}

int binding::bind(const peg::Node &syntax, const ObResolverParams &params,
                  bool safe_updates, CatalogReader &catalog, StatementBinding &result,
                  rust::Slice<const ValuesTargetColumn> values_target, const InsertSelectUpdate *insert,
                  bool allow_found_rows, TableRequest creating_view, bool generated_hybrid_query)
{
  int ret = OB_SUCCESS;
  bool decimal_literals = false;
  bool mysql_dates = false;
  bool sql_auto_is_null = false;
  bool no_backslash_escapes = false;
  int64_t div_precision_increment = 0;
  int64_t max_allowed_packet = 0;
  ObNameCaseMode case_mode = OB_NAME_CASE_INVALID;
  ObCollationType collation = CS_TYPE_INVALID;
  IS_NO_BACKSLASH_ESCAPES(params.session_info_->get_sql_mode(), no_backslash_escapes);
  OZ(ObSQLUtils::check_enable_decimalint(params.session_info_, decimal_literals));
  OZ(ObSQLUtils::check_enable_mysql_compatible_dates(params.session_info_, false, mysql_dates));
  OZ(params.session_info_->get_name_case_mode(case_mode));
  OZ(params.session_info_->get_collation_connection(collation));
  OZ(params.session_info_->get_div_precision_increment(div_precision_increment));
  OZ(params.session_info_->get_sql_auto_is_null(sql_auto_is_null));
  (void)params.session_info_->get_max_allowed_packet(max_allowed_packet);
  int64_t inlist_threshold = params.session_info_->get_inlist_rewrite_threshold();
  bool allow_stored_rowid_hint = false;
  if (params.query_ctx_ != nullptr) {
    const auto &query_hint = params.query_ctx_->get_query_hint();
    const auto &options = params.query_ctx_->get_global_hint().opt_params_;
    OZ(options.get_integer_opt_param(ObOptParamHint::INLIST_REWRITE_THRESHOLD, inlist_threshold));
    const bool has_outline = params.outline_ != nullptr && params.outline_->statement() != nullptr;
    if (catalog.allow_views() && !has_outline
        && !query_hint.has_outline_data() && !query_hint.has_user_def_outline()) {
      bool enabled = false;
      bool specified = false;
      allow_stored_rowid_hint = OB_SUCCESS == options.get_bool_opt_param(
          ObOptParamHint::HIDDEN_COLUMN_VISIBLE, enabled, specified) && (!specified || enabled);
    }
  }
  const auto *effects = !generated_hybrid_query && params.parameterization_ != nullptr
      ? params.parameterization_->effects() : nullptr;
  const stmt::StmtType statement_type = params.session_info_->get_stmt_type();
  const bool infer_decimal_integer = decimal_literals
      && !ObStmt::is_ddl_stmt(statement_type, true) && !ObStmt::is_show_stmt(statement_type);
  const bool procedural_into = params.is_from_pl_ || params.secondary_namespace_ != nullptr
      || (params.is_dynamic_sql_ && !params.is_prepare_protocol_);
  const auto *root = binding_root(params);
  const bool restrict_nested_into = is_insert_source_query(root, syntax)
      || (params.is_from_create_table_ && is_ctas_query(root, syntax));
  const Context context{decimal_literals, sql_auto_is_null, infer_decimal_integer,
      params.session_info_->get_min_const_integer_precision(),
      is_no_unsigned_subtraction(params.session_info_->get_sql_mode()), static_cast<int16_t>(div_precision_increment),
      static_cast<size_t>(std::max<int64_t>(0, inlist_threshold)),
      case_mode == OB_ORIGIN_AND_SENSITIVE, case_mode == OB_LOWERCASE_AND_INSENSITIVE, safe_updates,
      !params.is_prepare_stage_ && !params.is_dynamic_sql_ && params.secondary_namespace_ == nullptr
          && !params.is_from_create_table_ && !params.is_from_create_view_,
      params.query_ctx_ == nullptr ? 0 : params.query_ctx_->subquery_count_,
      params.query_ctx_ == nullptr ? 0 : params.query_ctx_->anonymous_view_count_,
      static_cast<size_t>(OB_MAX_QB_NAME_LENGTH),
      root != nullptr && root->kind() != peg::NodeKind::Insert
          ? static_cast<size_t>(common::OB_USER_ROW_MAX_COLUMNS_COUNT) : 0,
      root == &syntax && !generated_hybrid_query, restrict_nested_into,
      procedural_into
          ? IntoVariableMode::Procedural
          : params.is_prepare_protocol_ ? IntoVariableMode::Prepared : IntoVariableMode::Text,
      allow_found_rows,
      static_cast<uint16_t>(collation), ObCharset::charset_type_by_coll(collation) == CHARSET_UTF8MB4,
      !params.is_prepare_protocol_ ? OrderParameterMode::Unsupported
          : params.is_prepare_stage_ ? OrderParameterMode::Prepare : OrderParameterMode::Constant,
      mysql_dates,
      static_cast<uint16_t>(params.is_in_sys_view_ ? ObCharset::get_system_collation() : collation),
      params.is_from_create_view_,
      params.is_in_sys_view_,
      catalog.includes_hidden_rowid(),
      allow_stored_rowid_hint,
      params.session_info_->get_sql_mode(), max_allowed_packet, no_backslash_escapes};
  peg::StackBounds view_stack{};
  if (catalog.allow_views() || catalog.can_generate_hybrid_query()) {
    void *address = nullptr;
    size_t size = 0;
    if (OB_SUCCESS == get_stackattr(address, size)) {
      const uintptr_t low = reinterpret_cast<uintptr_t>(address);
      if (low <= UINTPTR_MAX - size) {
        view_stack = peg::StackBounds{low, low + size};
      }
    }
  }
  const ParseInput input{sql_bytes(params.syntax_->original_source()), effects,
                         insert == nullptr ? nullptr : insert->syntax,
                         parser_mode(params.session_info_->get_sql_mode()), view_stack, creating_view};
  OX(result = bind_statement(syntax, input,
      insert == nullptr ? TableFacts{} : insert->target.write_target_facts(),
      sql_bytes(params.session_info_->get_database_name()), context, values_target, catalog));
  return ret;
}

static ObStmtScope binding_column_scope(binding::ColumnScope scope)
{
  using Scope = binding::ColumnScope;
  switch (scope) {
    case Scope::From: return T_FROM_SCOPE;
    case Scope::On: return T_ON_SCOPE;
    case Scope::Where: return T_WHERE_SCOPE;
    case Scope::Group: return T_GROUP_SCOPE;
    case Scope::Having: return T_HAVING_SCOPE;
    case Scope::Order: return T_ORDER_SCOPE;
    case Scope::NamedWindow: return T_NAMED_WINDOWS_SCOPE;
    default: return T_FIELD_LIST_SCOPE;
  }
}

static int report_select_options_error(binding::BindStatus status)
{
  using Status = binding::BindStatus;
  if (status == Status::ConflictingSelectQuantifiers) {
    LOG_USER_ERROR(OB_ERR_WRONG_USAGE, "ALL and DISTINCT");
    return OB_ERR_WRONG_USAGE;
  } else if (status == Status::MisplacedFoundRows) {
    LOG_USER_ERROR(OB_ERR_CANT_USE_OPTION_HERE, "SQL_CALC_FOUND_ROWS");
    return OB_ERR_CANT_USE_OPTION_HERE;
  }
  return OB_ERR_UNEXPECTED;
}

int binding::report_error(const Diagnostic &result)
{
  using Status = binding::BindStatus;
  const ObString scope = ObString::make_string(get_scope_name(binding_column_scope(result.scope)));
  switch (result.status) {
    case Status::ConflictingSelectQuantifiers:
    case Status::MisplacedFoundRows:
      return report_select_options_error(result.status);
    case Status::MissingParameter:
      return OB_ERR_BIND_VARIABLE_NOT_EXIST;
    case Status::ViewVariable:
      return OB_ERR_VIEW_SELECT_CONTAIN_QUESTIONMARK;
    case Status::UndeclaredIntoVariable: {
      const ObString name = syntax_text(result.name);
      LOG_USER_ERROR(OB_ERR_SP_UNDECLARED_VAR, name.length(), name.ptr());
      return OB_ERR_SP_UNDECLARED_VAR;
    }
    case Status::UnsupportedPreparedIntoVariable:
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "dynamic sql into variable not a question mark");
      return OB_NOT_SUPPORTED;
    case Status::JsonValueDefaultNull:
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "JSON_VALUE DEFAULT NULL is");
      return OB_NOT_SUPPORTED;
    case Status::InappropriateInto:
      return OB_INAPPROPRIATE_INTO;
    case Status::ViewInto:
      return OB_ERR_VIEW_SELECT_CONTAIN_INTO;
    case Status::QualifiedUsingColumn:
      return OB_ERR_QUALIFIER_EXISTS_FOR_USING_COLUMN;
    case Status::UnsupportedNaturalJoinSource:
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "current table item");
      return OB_NOT_SUPPORTED;
    case Status::DistinctNotAllowed: return OB_DISTINCT_NOT_ALLOWED;
    case Status::DuplicateLambdaParameter: return OB_ERR_PARAM_DUPLICATE;
    case Status::UnnestColumnCount:
    case Status::MapArgumentCount: return OB_ERR_PARAM_SIZE;
    case Status::LambdaArgumentCount:
      LOG_USER_ERROR(OB_ERR_PARAM_SIZE, static_cast<int>(sizeof("lambda function") - 1), "lambda function");
      return OB_ERR_PARAM_SIZE;
    case Status::InvalidAggregate:
      return OB_ERR_INVALID_GROUP_FUNC_USE;
    case Status::InvalidGroupKey: {
      const ObString name = syntax_text(result.name);
      LOG_USER_ERROR(OB_WRONG_GROUP_FIELD, name.length(), name.ptr());
      return OB_WRONG_GROUP_FIELD;
    }
    case Status::NestedGroupRow:
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "group by nested row");
      return OB_NOT_SUPPORTED;
    case Status::NoDatabase:
      return OB_ERR_NO_DB_SELECTED;
    case Status::SafeUpdatesRequiresFilter:
      return OB_ERR_SAFE_UPDATE_MODE_NEED_WHERE_OR_LIMIT;
    case Status::MissingTable: {
      ObCStringHelper helper;
      LOG_USER_ERROR(OB_TABLE_NOT_EXIST, helper.convert(syntax_text(result.database)),
          helper.convert(syntax_text(result.name)));
      return OB_TABLE_NOT_EXIST;
    }
    case Status::UnknownColumn: {
      const ObString name = syntax_text(result.name);
      LOG_USER_ERROR(OB_ERR_BAD_FIELD_ERROR, name.length(), name.ptr(), scope.length(), scope.ptr());
      return OB_ERR_BAD_FIELD_ERROR;
    }
    case Status::AmbiguousColumn: {
      const ObString name = syntax_text(result.name);
      LOG_USER_ERROR(OB_NON_UNIQ_ERROR, name.length(), name.ptr(), scope.length(), scope.ptr());
      return OB_NON_UNIQ_ERROR;
    }
    case Status::NonUpdatableUpdateTarget:
    case Status::NonUpdatableDeleteTarget: {
      const ObString name = syntax_text(result.name);
      const ObString operation = result.status == Status::NonUpdatableUpdateTarget ? "UPDATE" : "DELETE";
      LOG_USER_ERROR(OB_ERR_NON_UPDATABLE_TABLE, name.length(), name.ptr(), operation.length(), operation.ptr());
      return OB_ERR_NON_UPDATABLE_TABLE;
    }
    case Status::UnknownDeleteTarget: {
      const ObString name = syntax_text(result.name);
      const ObString target_scope = ObString::make_string("MULTI DELETE");
      LOG_USER_ERROR(OB_ERR_UNKNOWN_TABLE, name.length(), name.ptr(), target_scope.length(), target_scope.ptr());
      return OB_ERR_UNKNOWN_TABLE;
    }
    case Status::DuplicateTable: {
      const ObString name = syntax_text(result.name);
      LOG_USER_ERROR(OB_ERR_NONUNIQ_TABLE, name.length(), name.ptr());
      return OB_ERR_NONUNIQ_TABLE;
    }
    case Status::DuplicateWriteColumn: {
      ObCStringHelper helper;
      LOG_USER_ERROR(OB_ERR_FIELD_SPECIFIED_TWICE,
                     helper.convert(syntax_text(result.name)));
      return OB_ERR_FIELD_SPECIFIED_TWICE;
    }
    case Status::DuplicateDerivedColumn: {
      const ObString name = syntax_text(result.name);
      LOG_USER_ERROR(OB_ERR_COLUMN_DUPLICATE, name.length(), name.ptr());
      return OB_ERR_COLUMN_DUPLICATE;
    }
    case Status::DerivedColumnCount:
      return OB_ERR_VIEW_WRONG_LIST;
    case Status::CommonTableColumnCount:
      return OB_ERR_CTE_COLUMN_NUMBER_NOT_MATCH;
    case Status::RecursiveCteRequiresUnion:
      return OB_ERR_NEED_UNION_ALL_IN_RECURSIVE_CTE;
    case Status::RecursiveCteRequiresAnchor:
      return OB_ERR_CTE_NEED_QUERY_BLOCKS;
    case Status::RecursiveCteMultipleBranches:
      return OB_ERR_NEED_ONLY_TWO_BRANCH_IN_RECURSIVE_CTE;
    case Status::RecursiveCteOneReference:
      return OB_ERR_CTE_RECURSIVE_QUERY_NAME_REFERENCED_MORE_THAN_ONCE;
    case Status::RecursiveCteNestedReference:
      return OB_ERR_NEED_REFERENCE_ITSELF_DIRECTLY_IN_RECURSIVE_CTE;
    case Status::RecursiveCteInvalidBranch:
      return OB_ERR_CTE_ILLEGAL_RECURSIVE_BRANCH;
    case Status::RecursiveCteJoin:
      return OB_ERR_ILLEGAL_JOIN_IN_RECURSIVE_CTE;
    case Status::RecursiveCteDistinct:
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "recursive UNION DISTINCT in Recursive Common Table Expression");
      return OB_NOT_SUPPORTED;
    case Status::SetColumnCount:
      return OB_ERR_COLUMN_SIZE;
    case Status::EmptyValuesRow:
      return OB_ERR_VALUES_CLAUSE_NEED_HAVE_COLUMN;
    case Status::TooManyValuesColumns:
      return OB_ERR_TOO_MANY_COLUMNS;
    case Status::ValuesTargetColumnCount:
      LOG_USER_ERROR(OB_ERR_COULUMN_VALUE_NOT_MATCH, static_cast<int64_t>(result.catalog_error));
      return OB_ERR_COULUMN_VALUE_NOT_MATCH;
    case Status::GeneratedValuesTarget: {
      const ObString table = syntax_text(result.database);
      const ObString column = syntax_text(result.name);
      LOG_USER_ERROR(OB_NON_DEFAULT_VALUE_FOR_GENERATED_COLUMN,
          column.length(), column.ptr(), table.length(), table.ptr());
      return OB_NON_DEFAULT_VALUE_FOR_GENERATED_COLUMN;
    }
    case Status::SetOrderTable: {
      const ObString name = syntax_text(result.name);
      LOG_USER_ERROR(OB_ERR_TABLENAME_NOT_ALLOWED_HERE, name.length(), name.ptr());
      return OB_ERR_TABLENAME_NOT_ALLOWED_HERE;
    }
    case Status::SubqueryColumnCount:
      LOG_USER_ERROR(OB_ERR_INVALID_COLUMN_NUM, static_cast<int64_t>(result.catalog_error));
      return OB_ERR_INVALID_COLUMN_NUM;
    case Status::NoTablesUsed:
      return OB_ERR_NO_TABLES_USED;
    case Status::DuplicateStar:
      return OB_ERR_STAR_DUPLICATE;
    case Status::UnknownStarTable: {
      const ObString name = syntax_text(result.name);
      LOG_USER_ERROR(OB_ERR_BAD_TABLE, name.length(), name.ptr());
      return OB_ERR_BAD_TABLE;
    }
    case Status::CatalogError:
      return result.catalog_error;
    case Status::InvalidView:
    case Status::RecursiveView: {
      const ObString database = syntax_text(result.database);
      const ObString name = syntax_text(result.name);
      if (result.status == Status::InvalidView) {
        LOG_USER_ERROR(OB_ERR_VIEW_INVALID, database.length(), database.ptr(), name.length(), name.ptr());
        return OB_ERR_VIEW_INVALID;
      } else {
        LOG_USER_ERROR(OB_ERR_VIEW_RECURSIVE, database.length(), database.ptr(), name.length(), name.ptr());
        return OB_ERR_VIEW_RECURSIVE;
      }
    }
    case Status::TemporalConversionError:
      return result.catalog_error == OB_SUCCESS ? OB_ERR_UNEXPECTED : result.catalog_error;
    case Status::InvalidWindowPlacement:
      return OB_ERR_INVALID_WINDOW_FUNCTION_PLACE;
    case Status::InvalidWindowUse:
      return OB_ERR_INVALID_WINDOW_FUNC_USE;
    case Status::WindowFrameSyntax:
      return OB_ERR_PARSER_SYNTAX;
    case Status::WindowRangeOrder:
      return OB_ERR_WINDOW_RANGE_FRAME_ORDER_TYPE;
    case Status::PositionalWindowOrder:
      return OB_ERR_WINDOW_ILLEGAL_ORDER_BY;
    case Status::WindowArgumentCount: {
      const ObString name = syntax_text(result.name);
      LOG_USER_ERROR(OB_ERR_PARAM_SIZE, name.length(), name.ptr());
      return OB_ERR_PARAM_SIZE;
    }
    case Status::WindowArgumentQuantifier: {
      const ObString name = syntax_text(result.name);
      LOG_USER_ERROR(OB_ERR_WRONG_PARAMETERS_TO_NATIVE_FCT, name.length(), name.ptr());
      return OB_ERR_WRONG_PARAMETERS_TO_NATIVE_FCT;
    }
    case Status::NonConstantWindowPosition:
      LOG_USER_ERROR(OB_INVALID_ARGUMENT, "nth_value");
      return OB_INVALID_ARGUMENT;
    case Status::TooManyNamedWindows:
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "named windows more than 127");
      return OB_NOT_SUPPORTED;
    case Status::MissingWindowDefinition:
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "ref not existed window");
      return OB_NOT_SUPPORTED;
    case Status::CyclicWindowDefinition:
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "circle ref window");
      return OB_NOT_SUPPORTED;
    case Status::DuplicateWindowDefinition:
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "duplicate window name");
      return OB_NOT_SUPPORTED;
    case Status::UnknownWindowDefinition: {
      const ObString name = syntax_text(result.name);
      LOG_USER_ERROR(OB_ERR_WINDOW_NAME_IS_NOT_DEFINE, name.length(), name.ptr());
      return OB_ERR_WINDOW_NAME_IS_NOT_DEFINE;
    }
    case Status::InheritedWindowFrame: {
      const ObString name = syntax_text(result.name);
      LOG_USER_ERROR(OB_EER_WINDOW_NO_INHERIT_FRAME, name.length(), name.ptr());
      return OB_EER_WINDOW_NO_INHERIT_FRAME;
    }
    case Status::InheritedWindowPartition:
      LOG_USER_ERROR(OB_EER_WINDOW_NO_CHILD_PARTITIONING);
      return OB_EER_WINDOW_NO_CHILD_PARTITIONING;
    case Status::InheritedWindowOrder: {
      const ObString name = syntax_text(result.name);
      const ObString parent = syntax_text(result.database);
      LOG_USER_ERROR(OB_EER_WINDOW_NO_REDEFINE_ORDER_BY,
                     name.length(), name.ptr(), parent.length(), parent.ptr());
      return OB_EER_WINDOW_NO_REDEFINE_ORDER_BY;
    }
    default:
      return OB_ERR_UNEXPECTED;
  }
}

static int write_bound_database_name(const ObTableSchema &schema, ObResolverParams &params,
                                     ObIAllocator &allocator, ObString &name)
{
  int ret = OB_SUCCESS;
  const ObSimpleDatabaseSchema *database = nullptr;
  CK(OB_NOT_NULL(params.schema_checker_));
  CK(OB_NOT_NULL(params.schema_checker_->get_schema_guard()));
  OZ(params.schema_checker_->get_schema_guard()->get_database_schema(schema.get_database_id(), database));
  CK(OB_NOT_NULL(database));
  OZ(ob_write_string(allocator, database->get_database_name_str(), name));
  return ret;
}

int ObDMLResolver::lower_bound_table(const binding::TableBinding &relation, const ObTableSchema &schema,
                                    uint64_t occurrence_id, ObDMLStmt &stmt, TableItem *&item)
{
  int ret = OB_SUCCESS;
  ObIAllocator &allocator = *params_.allocator_;
  if (OB_ISNULL(item = stmt.create_table_item(allocator))) {
    return OB_ALLOCATE_MEMORY_FAILED;
  }
  item->type_ = relation.alias.empty() ? TableItem::BASE_TABLE : TableItem::ALIAS_TABLE;
  item->ref_id_ = relation.id;
  item->table_id_ = occurrence_id;
  item->ddl_schema_version_ = relation.version;
  item->table_type_ = schema.get_table_type();
  OZ(write_bound_database_name(schema, params_, allocator, item->database_name_));
  OZ(ob_write_string(allocator, syntax_text(relation.name), item->table_name_));
  OZ(ob_write_string(allocator, syntax_text(relation.alias), item->alias_name_));

  ObSchemaObjVersion dependency;
  dependency.object_id_ = relation.id;
  dependency.object_type_ = DEPENDENCY_TABLE;
  dependency.version_ = relation.version;
  dependency.is_db_explicit_ = params_.is_in_view_ || relation.database_explicit;
  OZ(stmt.add_global_dependency_table(dependency));
  OZ(stmt.add_ref_obj_version(get_view_ref_id(), schema.get_database_id(), ObObjectType::VIEW,
      dependency, allocator));
  OZ(stmt.add_bound_table_item(*item));
  if (schema.get_part_level() != PARTITION_LEVEL_ZERO || !schema.get_simple_index_infos().empty()) {
    OZ(resolve_table_partition_expr(*item, schema));
  }
  const bool has_constraints = schema.get_constraint_count() != 0 || !schema.get_foreign_key_infos().empty();
  if ((stmt.is_select_stmt() || has_constraints) && schema.has_generated_column()) {
    OZ(resolve_generated_column_expr_temp(*item, schema));
  }
  if (has_constraints) {
    OZ(resolve_table_constraint_items(item, &schema));
  }
  return ret;
}

int binding::lower_column(uint64_t column_id, const ObTableSchema &schema, TableItem &table,
                          ObDMLStmt &stmt, ObResolverParams &params, ObRawExpr *&expr,
                          ObDMLResolver *stored_column_resolver)
{
  int ret = OB_SUCCESS;
  if (const ColumnItem *existing = stmt.get_column_item_by_id(table.table_id_, column_id)) {
    expr = existing->expr_;
    return ret;
  }
  const ObColumnSchemaV2 *column = schema.get_column_schema(column_id);
  CK(OB_NOT_NULL(column));
  if (OB_SUCC(ret) && stored_column_resolver != nullptr
      && (column->is_generated_column() || column->is_default_expr_v2_column())) {
    return stored_column_resolver->lower_stored_column(table, *column, stmt, expr);
  }
  ColumnItem item;
  OZ(binding::initialize_column(schema, *column, table, params, item));
  if (OB_SUCC(ret)) {
    ObColumnRefRawExpr *column_expr = item.expr_;
    item.table_id_ = table.table_id_;
    item.column_id_ = column_id;
    item.column_name_ = column->get_column_name_str();
    item.base_tid_ = table.ref_id_;
    item.base_cid_ = column_id;
    OZ(stmt.add_column_item(item));
    OZ(column_expr->pull_relation_id());
    OZ(column_expr->calc_hash());
    expr = column_expr;
  }
  return ret;
}

namespace binding {

struct OuterScope {
  BoundExpressions &parent;
  ObIArray<ObExecParamRawExpr *> &parameters;
};

struct CteScope {
  const ObIArray<TableItem *> *definitions;
  const CteScope *parent;
  const ObTableSchema *working_table = nullptr;

  const TableItem *definition(size_t levels, size_t index) const
  {
    for (const CteScope *scope = this; scope != nullptr; scope = scope->parent) {
      if (scope->definitions != nullptr && levels-- == 0) {
        return index < static_cast<size_t>(scope->definitions->count())
            ? scope->definitions->at(index) : nullptr;
      }
    }
    return nullptr;
  }

  const ObTableSchema *working_schema() const
  {
    for (const CteScope *scope = this; scope != nullptr; scope = scope->parent) {
      if (scope->working_table != nullptr) {
        return scope->working_table;
      }
    }
    return nullptr;
  }
};

struct CteDeclaration {
  const ObString &name;
  const rust::Vec<binding::DerivedColumnAlias> &column_aliases;
};

static int apply_group_ordering(ObSelectStmt &stmt, const ObIArray<OrderItem> &order_items)
{
  int ret = OB_SUCCESS;
  bool sort_output = true;
  if (!stmt.get_rollup_exprs().empty()) {
    for (int64_t i = 0; OB_SUCC(ret) && i < order_items.count(); ++i) {
      OZ(stmt.add_rollup_dir(order_items.at(i).order_type_));
    }
    const rust::String rollup_value = config::_use_hash_rollup();
    const ObString policy(static_cast<int32_t>(rollup_value.size()), rollup_value.data());
    sort_output = policy.case_compare("auto") == 0 || policy.case_compare("forced") == 0;
  }
  if (sort_output) {
    OZ(append(stmt.get_order_items(), order_items));
  }
  return ret;
}

int lower_bound_parameter(const binding::ExpressionBinding &expression, ObResolverParams &params,
                          ObRawExpr *&output);
int lower_bound_constant(const binding::ExpressionBinding &expression, ObResolverParams &params,
                         ObRawExpr *&output);
int lower_bound_literal(binding::ExpressionKind kind, const ObString &text, uint16_t collation, ObResolverParams &params,
                        ObRawExpr *&output);
int lower_bound_temporal_literal(const binding::ExpressionBinding &literal, ObResolverParams &params,
                                 ObRawExpr *&output);

struct BoundExpressions {
  const binding::CatalogReader &catalog;
  ObDMLStmt &stmt;
  ObResolverParams &params;
  const binding::StatementBinding &bound;
  ObDMLResolver &resolver;
  ObSEArray<ObRawExpr *, 4> coalesced;
  const OuterScope *outer = nullptr;
  ObSEArray<ObQueryRefRawExpr *, 4> subquery_refs;
  const CteScope *ctes = nullptr;
  const ObIArray<ObRawExpr *> *insert_source_columns = nullptr;
  const ObIArray<ObRawExpr *> *write_coalesced = nullptr;
  const ObIArray<ObRawExpr *> *lambda_inputs = nullptr;
  ObSEArray<ObMatchFunRawExpr *, 1> match_exprs{};

  int lower(const binding::ExpressionBinding &expression, ObRawExpr *&expr);
  int lower_outer(binding::ExpressionBinding expression, ObRawExpr *&expr);
  int lower_subquery(const binding::ExpressionBinding &expression, ObRawExpr *&expr);
  int lower_condition_subqueries(const binding::OperationBinding &operation);
  int lower_condition_subqueries(const binding::ExpressionBinding &value);
  int lower_window(const binding::WindowBinding &window, ObRawExpr *&expr);
  int share(ObRawExpr *&expr);
  int lower_operation(const binding::OperationBinding &operation, ObRawExpr *&expr, size_t index);
  int lower_match_against(const binding::OperationBinding &operation, ObRawExpr *&expr);
  int resolve_matches(ObRawExpr *&expr, ObStmtScope scope);
  int lower_array_lambda(const binding::OperationBinding &operation, ObItemType type, ObRawExpr *&expr);
  int lower_aggregate(size_t index, const binding::OperationBinding &operation,
                      ObItemType type, ObRawExpr *&expr);
  int create_aggregate(ObItemType type, size_t first, size_t count,
                       bool distinct, ObAggFunRawExpr *&aggregate);
  int lower_order(const binding::OrderBinding &key, OrderItem &item, ObStmtScope scope = T_ORDER_SCOPE);
  int lower_limit();
  int predicates(const rust::Vec<binding::OperationBinding> &predicates,
                 ObIArray<ObRawExpr *> &conditions, ObStmtScope scope);
  int join_keys(const rust::Vec<binding::JoinKeyBinding> &keys, ResolverJoinInfo *compatibility);
};

static int lower_scalar_leaf(const binding::ExpressionBinding &value,
                             const rust::Vec<uint8_t> &literal_bytes,
                             ObResolverParams &params, ObRawExpr *&expr,
                             ObDMLStmt *stmt = nullptr)
{
  using Kind = binding::ExpressionKind;
  int ret = OB_SUCCESS;
  switch (value.kind) {
    case Kind::PrepareParameter:
    case Kind::Parameter:
      OZ(lower_bound_parameter(value, params, expr));
      break;
    case Kind::Null:
    case Kind::Boolean:
    case Kind::SignedInteger:
    case Kind::UnsignedInteger:
      OZ(lower_bound_constant(value, params, expr));
      break;
    case Kind::ZeroDate: {
      ObConstRawExpr *zero = nullptr;
      OZ(ObRawExprUtils::build_zero_date_expr(*params.expr_factory_,
                                             temporal_value_type(value.temporal_kind), zero));
      OX(expr = zero);
      break;
    }
    case Kind::TemporalLiteral:
      OZ(lower_bound_temporal_literal(value, params, expr));
      break;
    case Kind::TextLiteral:
    case Kind::HexLiteral:
    case Kind::IntroducedHexLiteral:
    case Kind::DoubleLiteral:
    case Kind::DecimalLiteral:
    case Kind::UserVariable:
    case Kind::InvalidTemporalLiteral: {
      CK(value.relation <= literal_bytes.size(),
         value.integer <= literal_bytes.size() - value.relation,
         value.integer <= INT32_MAX);
      if (OB_SUCC(ret)) {
        const auto *text = reinterpret_cast<const char *>(literal_bytes.data() + value.relation);
        const ObString literal(static_cast<int32_t>(value.integer), text);
        if (value.kind == Kind::InvalidTemporalLiteral) {
          ret = report_invalid_temporal_literal(temporal_token_kind(value.temporal_kind), literal);
        } else if (value.kind == Kind::UserVariable) {
          if (stmt == nullptr) {
            OZ(ObRawExprUtils::build_get_user_var(*params.expr_factory_, literal, expr));
          } else {
            ObVarInfo info;
            info.type_ = USER_VAR;
            ObSEArray<ObVarInfo, 1> variables;
            OZ(ob_write_string(params.expr_factory_->get_allocator(), literal, info.name_));
            OZ(ObRawExprUtils::build_get_user_var(*params.expr_factory_, info.name_, expr, nullptr,
                                                 stmt->get_query_ctx(), &stmt->get_user_vars()));
            OZ(variables.push_back(info));
            OZ(ObRawExprUtils::merge_variables(variables, stmt->get_query_ctx()->variables_));
          }
        } else {
          OZ(lower_bound_literal(value.kind, literal, value.literal_collation, params, expr));
        }
      }
      break;
    }
    case Kind::Default: {
      ObConstRawExpr *value_expr = nullptr;
      OZ(params.expr_factory_->create_raw_expr(T_DEFAULT, value_expr));
      if (OB_SUCC(ret)) {
        ObObj null;
        null.set_null();
        value_expr->set_value(null);
        expr = value_expr;
      }
      break;
    }
    default:
      ret = OB_ERR_UNEXPECTED;
      break;
  }
  return ret;
}

int BoundExpressions::lower(const binding::ExpressionBinding &value, ObRawExpr *&expr)
{
  using Kind = binding::ExpressionKind;
  int ret = OB_SUCCESS;
  switch (value.kind) {
    case Kind::Coalesced: {
      const auto &columns = write_coalesced == nullptr ? coalesced : *write_coalesced;
      CK(value.relation < static_cast<size_t>(columns.count()));
      OX(expr = columns.at(value.relation));
      break;
    }
    case Kind::Column: {
      TableItem *table = value.relation < static_cast<size_t>(stmt.get_table_size())
          ? stmt.get_table_item(value.relation) : nullptr;
      CK(OB_NOT_NULL(table));
      if (OB_SUCC(ret) && (table->is_generated_table() || table->is_temp_table() || table->is_lateral_table())) {
        OZ(resolver.lower_derived_column(*table, value.integer, expr));
      } else if (OB_SUCC(ret) && (table->is_values_table() || table->is_function_table())) {
        const auto *column = stmt.get_column_item_by_id(table->table_id_, OB_APP_MIN_COLUMN_ID + value.integer);
        CK(OB_NOT_NULL(column), OB_NOT_NULL(column->expr_));
        OX(expr = column->expr_);
      } else if (OB_SUCC(ret) && table->is_json_table()) {
        CK(OB_NOT_NULL(table->json_table_def_));
        if (OB_SUCC(ret)) {
          const uint64_t column_id = table->json_table_def_->table_type_ == MulModeTableType::OB_UNNEST_TABLE_TYPE
              ? value.integer : OB_APP_MIN_COLUMN_ID + value.integer;
          const auto *column = stmt.get_column_item_by_id(table->table_id_, column_id);
          CK(OB_NOT_NULL(column), OB_NOT_NULL(column->expr_));
          OX(expr = column->expr_);
        }
      } else if (OB_SUCC(ret) && table->is_fake_cte_table()) {
        const ObTableSchema *schema = ctes == nullptr ? nullptr : ctes->working_schema();
        CK(OB_NOT_NULL(schema));
        OZ(binding::lower_column(OB_APP_MIN_COLUMN_ID + value.integer,
                                 *schema, *table, stmt, params, expr));
      } else if (OB_SUCC(ret)) {
        const ObTableSchema *schema = catalog.table_by_id(table->ref_id_, value.relation);
        CK(OB_NOT_NULL(schema));
        OZ(binding::lower_column(value.integer, *schema, *table, stmt, params, expr, &resolver));
      }
      break;
    }
    case Kind::InsertSelectColumn: {
      CK(insert_source_columns != nullptr, stmt.is_insert_stmt());
      CK(value.relation < static_cast<size_t>(insert_source_columns->count()));
      auto &insert = static_cast<ObInsertResolver &>(resolver);
      OZ(insert.expose_insert_source_column(*insert_source_columns->at(value.relation), expr));
      break;
    }
    case Kind::InsertedValue:
    case Kind::InsertedSelectValue: {
      auto input = value;
      input.kind = value.kind == Kind::InsertedValue ? Kind::Column : Kind::InsertSelectColumn;
      ObRawExpr *column = nullptr;
      ObSysFunRawExpr *function = nullptr;
      OZ(lower(input, column));
      OZ(params.expr_factory_->create_raw_expr(T_FUN_SYS_VALUES, function));
      OX(function->set_func_name(ObString::make_string("values")));
      OZ(function->init_param_exprs(1));
      OZ(function->add_param_expr(column));
      OX(expr = function);
      break;
    }
    case Kind::LambdaParameter: {
      CK(OB_NOT_NULL(lambda_inputs));
      CK(value.relation < static_cast<size_t>(lambda_inputs->count()));
      ObVarRawExpr *parameter = nullptr;
      OZ(params.expr_factory_->create_raw_expr(T_EXEC_VAR, parameter));
      if (OB_SUCC(ret)) {
        parameter->set_ref_index(value.relation);
        parameter->set_ref_expr(lambda_inputs->at(value.relation));
        expr = parameter;
      }
      break;
    }
    case Kind::Operation:
      CK(value.relation < bound.operations.size());
      OZ(lower_operation(bound.operations[value.relation], expr, value.relation));
      break;
    case Kind::OutputColumn: {
      CK(stmt.is_select_stmt());
      auto &query = static_cast<ObSelectStmt &>(stmt);
      CK(value.relation < static_cast<size_t>(query.get_select_item_size()));
      OX(expr = query.get_select_item(value.relation).expr_);
      break;
    }
    case Kind::OuterColumn:
    case Kind::OuterCoalesced:
    case Kind::OuterOutput:
      OZ(lower_outer(value, expr));
      break;
    case Kind::Subquery:
      OZ(lower_subquery(value, expr));
      break;
    case Kind::Window:
      CK(value.relation < bound.windows.size());
      OZ(lower_window(bound.windows[value.relation], expr));
      break;
    default:
      ret = lower_scalar_leaf(value, bound.literal_bytes, params, expr, &stmt);
      break;
  }
  return ret;
}

int BoundExpressions::lower_outer(binding::ExpressionBinding value, ObRawExpr *&expr)
{
  using Kind = binding::ExpressionKind;
  int ret = OB_SUCCESS;
  const OuterScope *scope = outer;
  for (uint8_t levels = 1; scope != nullptr && levels < value.levels; ++levels) {
    scope = scope->parent.outer;
  }
  CK(value.levels > 0, OB_NOT_NULL(scope));
  value.kind = value.kind == Kind::OuterColumn ? Kind::Column
      : value.kind == Kind::OuterCoalesced ? Kind::Coalesced : Kind::OutputColumn;
  ObRawExpr *column = nullptr;
  ObRawExpr *parameter = nullptr;
  OZ(scope->parent.lower(value, column));
  OZ(ObRawExprUtils::get_exec_param_expr(*params.expr_factory_,
      &scope->parameters, column, parameter));
  OZ(parameter->formalize(params.session_info_));
  OX(expr = parameter);
  return ret;
}

int BoundExpressions::lower_subquery(const binding::ExpressionBinding &value, ObRawExpr *&expr)
{
  int ret = OB_SUCCESS;
  CK(value.relation < bound.subqueries.size());
  if (OB_SUCC(ret) && subquery_refs.empty()) {
    for (size_t i = 0; OB_SUCC(ret) && i < bound.subqueries.size(); ++i) {
      OZ(subquery_refs.push_back(nullptr));
    }
  }
  ObQueryRefRawExpr *reference = OB_SUCC(ret) ? subquery_refs.at(value.relation) : nullptr;
  if (OB_SUCC(ret) && reference == nullptr) {
    OZ(params.expr_factory_->create_raw_expr(T_REF_QUERY, reference));
    CK(OB_NOT_NULL(reference));
    if (OB_SUCC(ret)) {
      reference->set_is_set(value.integer != 0);
      const OuterScope scope{*this, reference->get_exec_params()};
      ObSelectResolver child(params);
      child.set_current_level(resolver.get_current_level() + 1);
      child.set_current_view_level(resolver.get_current_view_level());
      child.set_view_ref_id(resolver.get_view_ref_id());
      child.set_parent_namespace_resolver(&resolver);
      child.set_is_sub_stmt(true);
      ObSelectStmt *query = child.create_stmt<ObSelectStmt>();
      CK(OB_NOT_NULL(query));
      OZ(child.resolve_outline_data_hints());
      const CteScope write_ctes{&stmt.get_cte_definitions(), nullptr};
      const CteScope *visible_ctes = !stmt.is_select_stmt() && !stmt.get_cte_definitions().empty()
          ? &write_ctes : ctes;
      OZ(SMART_CALL(child.lower_bound_query(bound.subqueries[value.relation], catalog, false, &scope, visible_ctes)));
      OZ(resolver.attach_subquery(*reference, *query));
      OX(subquery_refs.at(value.relation) = reference);
    }
  }
  OX(expr = reference);
  return ret;
}

int BoundExpressions::share(ObRawExpr *&expr)
{
  int ret = OB_SUCCESS;
  OZ(expr->extract_info());
  OZ(expr->calc_hash());
  OZ(resolver.share_resolved_expr(expr));
  return ret;
}

static ObDateUnitType frame_date_unit(peg::FrameIntervalUnit unit)
{
  using Unit = peg::FrameIntervalUnit;
  switch (unit) {
    case Unit::Microsecond: return DATE_UNIT_MICROSECOND;
    case Unit::Second: return DATE_UNIT_SECOND;
    case Unit::Minute: return DATE_UNIT_MINUTE;
    case Unit::Hour: return DATE_UNIT_HOUR;
    case Unit::Day: return DATE_UNIT_DAY;
    case Unit::Week: return DATE_UNIT_WEEK;
    case Unit::Month: return DATE_UNIT_MONTH;
    case Unit::Quarter: return DATE_UNIT_QUARTER;
    case Unit::Year: return DATE_UNIT_YEAR;
    case Unit::SecondMicrosecond: return DATE_UNIT_SECOND_MICROSECOND;
    case Unit::MinuteMicrosecond: return DATE_UNIT_MINUTE_MICROSECOND;
    case Unit::MinuteSecond: return DATE_UNIT_MINUTE_SECOND;
    case Unit::HourMicrosecond: return DATE_UNIT_HOUR_MICROSECOND;
    case Unit::HourSecond: return DATE_UNIT_HOUR_SECOND;
    case Unit::HourMinute: return DATE_UNIT_HOUR_MINUTE;
    case Unit::DayMicrosecond: return DATE_UNIT_DAY_MICROSECOND;
    case Unit::DaySecond: return DATE_UNIT_DAY_SECOND;
    case Unit::DayMinute: return DATE_UNIT_DAY_MINUTE;
    case Unit::DayHour: return DATE_UNIT_DAY_HOUR;
    case Unit::YearMonth: return DATE_UNIT_YEAR_MONTH;
    case Unit::Absent: return DATE_UNIT_MAX;
  }
  return DATE_UNIT_MAX;
}

ObItemType bound_operation_type(binding::OperationKind kind);

int BoundExpressions::lower_window(const binding::WindowBinding &window, ObRawExpr *&expr)
{
  int ret = OB_SUCCESS;
  const ObItemType type = bound_operation_type(window.function);
  CK(stmt.is_select_stmt(), type != T_INVALID);
  ObWinFunRawExpr *result = nullptr;
  OZ(params.expr_factory_->create_raw_expr(T_WINDOW_FUNCTION, result));
  if (OB_SUCC(ret)) {
    result->set_func_type(type);
    result->set_is_from_first(window.from_first);
    result->set_is_ignore_null(window.ignore_nulls);
    binding::lower_window_frame(window.frame, *result);
    result->set_has_frame_orig(window.frame_written);
  }
  const size_t first = window.first_argument;
  CK(first <= bound.operands.size(), window.argument_count <= bound.operands.size() - first);
  if (window.aggregation != binding::Aggregation::None) {
    ObAggFunRawExpr *aggregate = nullptr;
    OZ(create_aggregate(type, first, window.argument_count,
                        window.aggregation == binding::Aggregation::Distinct, aggregate));
    OX(result->set_agg_expr(aggregate));
  } else {
    for (size_t i = 0; OB_SUCC(ret) && i < window.argument_count; ++i) {
      ObRawExpr *argument = nullptr;
      OZ(lower(bound.operands[first + i], argument));
      OZ(result->get_func_params().push_back(argument));
    }
  }
  for (const auto &key : window.partition) {
    if (OB_FAIL(ret)) { break; }
    ObRawExpr *value = nullptr;
    OZ(lower(key, value));
    OZ(result->get_partition_exprs().push_back(value));
  }
  for (const auto &key : window.order) {
    if (OB_FAIL(ret)) { break; }
    OrderItem item;
    OZ(lower_order(key, item));
    OZ(result->get_order_items().push_back(item));
  }
  size_t offset_index = first + window.argument_count;
  if (OB_SUCC(ret)) {
    Bound *ends[] = {&result->get_upper(), &result->get_lower()};
    const peg::FrameIntervalUnit units[] = {window.start_interval_unit, window.end_interval_unit};
    for (size_t i = 0; OB_SUCC(ret) && i < ARRAYSIZEOF(ends); ++i) {
      auto &end = *ends[i];
      if (end.type_ == BOUND_INTERVAL) {
        CK(offset_index < bound.operands.size());
        OZ(lower(bound.operands[offset_index], end.interval_expr_));
        ++offset_index;
        OX(end.is_nmb_literal_ = units[i] == peg::FrameIntervalUnit::Absent);
        if (OB_SUCC(ret) && !end.is_nmb_literal_) {
          const ObDateUnitType unit = frame_date_unit(units[i]);
          ObConstRawExpr *unit_expr = nullptr;
          ObString spelling;
          CK(unit != DATE_UNIT_MAX, offset_index < bound.operands.size());
          if (OB_SUCC(ret)) {
            const auto &source = bound.operands[offset_index++];
            CK(source.kind == binding::ExpressionKind::DateUnit,
               source.relation <= bound.literal_bytes.size(),
               source.integer <= bound.literal_bytes.size() - source.relation,
               source.integer <= INT32_MAX);
            if (OB_SUCC(ret)) {
              const auto *text = reinterpret_cast<const char *>(bound.literal_bytes.data() + source.relation);
              OZ(ob_write_string(*params.allocator_, ObString(static_cast<int32_t>(source.integer), text),
                                 spelling));
            }
          }
          OZ(ObRawExprUtils::build_const_int_expr(*params.expr_factory_, ObIntType, unit, unit_expr));
          OX(unit_expr->set_is_date_unit());
          OX(unit_expr->set_literal_prefix(spelling));
          OX(end.date_unit_expr_ = unit_expr);
        }
      }
    }
  }
  OZ(binding::lower_window_offsets(*params.expr_factory_, *result));
  OZ(ob_write_string(*params.allocator_, syntax_text(window.sort_text), result->sort_str_));
  ObSEArray<ObWinFunRawExpr *, 1> windows;
  OZ(windows.push_back(result));
  OX(expr = result);
  OZ(static_cast<ObSelectResolver &>(resolver).resolve_win_func_exprs(expr, windows));
  return ret;
}

int BoundExpressions::lower_order(const binding::OrderBinding &key, OrderItem &item, ObStmtScope scope)
{
  int ret = OB_SUCCESS;
  item.order_type_ = key.descending
      ? (key.nulls_first ? NULLS_FIRST_DESC : NULLS_LAST_DESC)
      : (key.nulls_first ? NULLS_FIRST_ASC : NULLS_LAST_ASC);
  OZ(lower(key.expression, item.expr_));
  OZ(resolve_matches(item.expr_, scope));
  if (key.expression.kind != binding::ExpressionKind::OutputColumn) {
    OZ(share(item.expr_));
  }
  return ret;
}

int BoundExpressions::lower_limit()
{
  int ret = OB_SUCCESS;
  if (bound.limit.empty()) {
    return ret;
  }
  ObRawExpr *values[2]{nullptr, nullptr};
  CK(bound.limit.size() <= ARRAYSIZEOF(values));
  for (size_t i = 0; OB_SUCC(ret) && i < bound.limit.size(); ++i) {
    const auto &value = bound.limit[i];
    OZ(lower(value.expression, values[i]));
    OZ(values[i]->formalize(params.session_info_));
    if (value.cast_signed) {
      ObRawExprResType target;
      target.set_int();
      ObSysFunRawExpr *cast = nullptr;
      OZ(ObRawExprUtils::create_cast_expr(*params.expr_factory_, values[i], target, cast, params.session_info_));
      CK(OB_NOT_NULL(cast));
      OX(values[i] = cast);
    }
  }
  OX(stmt.set_limit_offset(values[0], values[1]));
  return ret;
}

static std::pair<ObItemType, const char *> bound_system_function(binding::OperationKind kind)
{
  using Kind = binding::OperationKind;
  switch (kind) {
    case Kind::Substring: return {T_FUN_SYS_SUBSTR, N_SUBSTR};
    case Kind::Abs: return {T_OP_ABS, N_ABS};
    case Kind::Sign: return {T_OP_SIGN, N_SIGN};
    case Kind::Ceil: return {T_FUN_SYS_CEIL, "ceil"};
    case Kind::Ceiling: return {T_FUN_SYS_CEILING, "ceiling"};
    case Kind::Floor: return {T_FUN_SYS_FLOOR, "floor"};
    case Kind::Sqrt: return {T_FUN_SYS_SQRT, N_SQRT};
    case Kind::Exp: return {T_FUN_SYS_EXP, N_EXP};
    case Kind::Log2: return {T_FUN_SYS_LOG_TWO, N_LOG2};
    case Kind::Log10: return {T_FUN_SYS_LOG_TEN, N_LOG10};
    case Kind::Sin: return {T_FUN_SYS_SIN, N_SIN};
    case Kind::Cos: return {T_FUN_SYS_COS, N_COS};
    case Kind::Tan: return {T_FUN_SYS_TAN, N_TAN};
    case Kind::Cot: return {T_FUN_SYS_COT, N_COT};
    case Kind::Asin: return {T_FUN_SYS_ASIN, N_ASIN};
    case Kind::Acos: return {T_FUN_SYS_ACOS, N_ACOS};
    case Kind::Atan: return {T_FUN_SYS_ATAN, N_ATAN};
    case Kind::Atan2: return {T_FUN_SYS_ATAN2, N_ATAN2};
    case Kind::Degrees: return {T_FUN_SYS_DEGREES, N_DEGREES};
    case Kind::Radians: return {T_FUN_SYS_RADIANS, N_RADIANS};
    case Kind::Pi: return {T_FUN_SYS_PI, N_PI};
    case Kind::Round: return {T_FUN_SYS_ROUND, N_ROUND};
    case Kind::Truncate: return {T_FUN_SYS_TRUNCATE, N_TRUNCATE};
    case Kind::Power: return {T_OP_POW, N_POW};
    case Kind::Logarithm: return {T_FUN_SYS_LOG, N_LOG};
    case Kind::Concat: return {T_OP_CNN, N_CONCAT};
    case Kind::ConcatWs: return {T_FUN_CNN_WS, N_CONCAT_WS};
    case Kind::Lower: return {T_FUN_SYS_LOWER, N_LOWER};
    case Kind::Upper: return {T_FUN_SYS_UPPER, N_UPPER};
    case Kind::Length: return {T_FUN_SYS_LENGTH, N_LENGTH};
    case Kind::CharLength: return {T_FUN_SYS_CHAR_LENGTH, N_CHAR_LENGTH};
    case Kind::BitLength: return {T_FUN_SYS_BIT_LENGTH, N_BIT_LENGTH};
    case Kind::Locate: return {T_FUN_SYS_LOCATE, N_LOCATE};
    case Kind::Instr: return {T_FUN_SYS_INSTR, N_INSTR};
    case Kind::Position: return {T_FUN_SYS_POSITION, N_POSITION};
    case Kind::FindInSet: return {T_FUN_SYS_FIND_IN_SET, "find_in_set"};
    case Kind::Field: return {T_FUN_SYS_FIELD, N_FIELD};
    case Kind::Strcmp: return {T_FUN_SYS_STRCMP, N_STRCMP};
    case Kind::Ascii: return {T_FUN_SYS_ASCII, N_ASCII};
    case Kind::Ord: return {T_FUN_SYS_ORD, N_ORD};
    case Kind::Coercibility: return {T_FUN_SYS_COERCIBILITY, N_COERCIBILITY};
    case Kind::JsonValid: return {T_FUN_SYS_JSON_VALID, N_JSON_VALID};
    case Kind::JsonLength: return {T_FUN_SYS_JSON_LENGTH, N_JSON_LENGTH};
    case Kind::JsonType: return {T_FUN_SYS_JSON_TYPE, N_JSON_TYPE};
    case Kind::JsonExtract: return {T_FUN_SYS_JSON_EXTRACT, N_JSON_EXTRACT};
    case Kind::JsonUnquote: return {T_FUN_SYS_JSON_UNQUOTE, N_JSON_UNQUOTE};
    case Kind::JsonSet: return {T_FUN_SYS_JSON_SET, N_JSON_SET};
    case Kind::JsonInsert: return {T_FUN_SYS_JSON_INSERT, N_JSON_INSERT};
    case Kind::JsonReplace: return {T_FUN_SYS_JSON_REPLACE, N_JSON_REPLACE};
    case Kind::JsonRemove: return {T_FUN_SYS_JSON_REMOVE, N_JSON_REMOVE};
    case Kind::JsonContains: return {T_FUN_SYS_JSON_CONTAINS, N_JSON_CONTAINS};
    case Kind::JsonContainsPath: return {T_FUN_SYS_JSON_CONTAINS_PATH, N_JSON_CONTAINS_PATH};
    case Kind::JsonKeys: return {T_FUN_SYS_JSON_KEYS, N_JSON_KEYS};
    case Kind::JsonOverlaps: return {T_FUN_SYS_JSON_OVERLAPS, N_JSON_OVERLAPS};
    case Kind::JsonMemberOf: return {T_FUN_SYS_JSON_MEMBER_OF, N_JSON_MEMBER_OF};
    case Kind::JsonArray: return {T_FUN_SYS_JSON_ARRAY, N_JSON_ARRAY};
    case Kind::JsonObject: return {T_FUN_SYS_JSON_OBJECT, N_JSON_OBJECT};
    case Kind::JsonArrayAppend: return {T_FUN_SYS_JSON_ARRAY_APPEND, N_JSON_ARRAY_APPEND};
    case Kind::JsonArrayInsert: return {T_FUN_SYS_JSON_ARRAY_INSERT, N_JSON_ARRAY_INSERT};
    case Kind::JsonDepth: return {T_FUN_SYS_JSON_DEPTH, N_JSON_DEPTH};
    case Kind::JsonStorageSize: return {T_FUN_SYS_JSON_STORAGE_SIZE, N_JSON_STORAGE_SIZE};
    case Kind::JsonStorageFree: return {T_FUN_SYS_JSON_STORAGE_FREE, N_JSON_STORAGE_FREE};
    case Kind::JsonPretty: return {T_FUN_SYS_JSON_PRETTY, N_JSON_PRETTY};
    case Kind::JsonQuote: return {T_FUN_SYS_JSON_QUOTE, N_JSON_QUOTE};
    case Kind::JsonMerge: return {T_FUN_SYS_JSON_MERGE, N_JSON_MERGE};
    case Kind::JsonMergePatch: return {T_FUN_SYS_JSON_MERGE_PATCH, N_JSON_MERGE_PATCH};
    case Kind::JsonMergePreserve: return {T_FUN_SYS_JSON_MERGE_PRESERVE, N_JSON_MERGE_PRESERVE};
    case Kind::JsonSearch: return {T_FUN_SYS_JSON_SEARCH, N_JSON_SEARCH};
    case Kind::Trim: return {T_FUN_SYS_TRIM, N_TRIM};
    case Kind::Ltrim: return {T_FUN_SYS_LTRIM, N_LTRIM};
    case Kind::Rtrim: return {T_FUN_SYS_RTRIM, N_RTRIM};
    case Kind::StringReplace: return {T_FUN_SYS_REPLACE, N_REPLACE};
    case Kind::StringInsert: return {T_FUN_SYS_INSERT, N_INSERT};
    case Kind::StringRepeat: return {T_FUN_SYS_REPEAT, N_REPEAT};
    case Kind::StringSpace: return {T_FUN_SYS_SPACE, N_SPACE};
    case Kind::Lpad: return {T_FUN_SYS_LPAD, N_LPAD};
    case Kind::Rpad: return {T_FUN_SYS_RPAD, N_RPAD};
    case Kind::StringLeft: return {T_FUN_SYS_LEFT, "left"};
    case Kind::StringRight: return {T_FUN_SYS_RIGHT, "right"};
    case Kind::StringReverse: return {T_FUN_SYS_REVERSE, "reverse"};
    case Kind::SubstringIndex: return {T_FUN_SYS_SUBSTRING_INDEX, N_SUBSTRING_INDEX};
    case Kind::Elt: return {T_FUN_SYS_ELT, N_ELT};
    case Kind::MakeSet: return {T_FUN_SYS_MAKE_SET, "make_set"};
    case Kind::ExportSet: return {T_FUN_SYS_EXPORT_SET, N_EXPORT_SET};
    case Kind::Hex: return {T_FUN_SYS_HEX, N_HEX};
    case Kind::Unhex: return {T_FUN_SYS_UNHEX, N_UNHEX};
    case Kind::ConvertBase: return {T_OP_CONV, N_CONV};
    case Kind::ToBase64: return {T_FUN_SYS_TO_BASE64, N_TO_BASE64};
    case Kind::FromBase64: return {T_FUN_SYS_FROM_BASE64, N_FROM_BASE64};
    case Kind::Charset: return {T_FUN_SYS_CHARSET, N_CHARSET};
    case Kind::CollationName: return {T_FUN_SYS_COLLATION, N_COLLATION};
    case Kind::CharacterCodes: return {T_FUN_SYS_CHAR, N_CHAR};
    case Kind::ConvertCharset: return {T_FUN_SYS_CONVERT, N_CONVERT};
    case Kind::WeightString: return {T_FUN_SYS_WEIGHT_STRING, N_WEIGHT_STRING};
    case Kind::IfNull: return {T_FUN_SYS_IFNULL, N_IFNULL};
    case Kind::Coalesce: return {T_FUN_SYS_COALESCE, N_COALESCE};
    case Kind::NullIf: return {T_FUN_SYS_NULLIF, N_NULLIF};
    case Kind::ArrayConstruct: return {T_FUN_SYS_ARRAY, N_ARRAY};
    case Kind::MapConstruct: return {T_FUN_SYS_MAP, N_MAP};
    case Kind::MapKeys: return {T_FUN_SYS_MAP_KEYS, N_MAP_KEYS};
    case Kind::MapValues: return {T_FUN_SYS_MAP_VALUES, N_MAP_VALUES};
    case Kind::ArrayLength: return {T_FUNC_SYS_ARRAY_LENGTH, N_ARRAY_LENGTH};
    case Kind::ArrayCardinality: return {T_FUNC_SYS_ARRAY_CARDINALITY, N_ARRAY_CARDINALITY};
    case Kind::ArraySum: return {T_FUNC_SYS_ARRAY_SUM, N_ARRAY_SUM};
    case Kind::ArrayAverage: return {T_FUNC_SYS_ARRAY_AVG, N_ARRAY_AVG};
    case Kind::ArrayMin: return {T_FUNC_SYS_ARRAY_MIN, N_ARRAY_MIN};
    case Kind::ArrayMax: return {T_FUNC_SYS_ARRAY_MAX, N_ARRAY_MAX};
    case Kind::ArrayContains:
    case Kind::ArrayMembership: return {T_FUNC_SYS_ARRAY_CONTAINS, N_ARRAY_CONTAINS};
    case Kind::ArrayElementAt: return {T_FUNC_SYS_ELEMENT_AT, N_ELEMENT_AT};
    case Kind::ArrayPosition: return {T_FUNC_SYS_ARRAY_POSITION, N_ARRAY_POSITION};
    case Kind::ArrayToString: return {T_FUNC_SYS_ARRAY_TO_STRING, N_ARRAY_TO_STRING};
    case Kind::ArrayConcat: return {T_FUNC_SYS_ARRAY_CONCAT, N_ARRAY_CONCAT};
    case Kind::ArrayDistinct: return {T_FUNC_SYS_ARRAY_DISTINCT, N_ARRAY_DISTINCT};
    case Kind::ArrayCompact: return {T_FUNC_SYS_ARRAY_COMPACT, N_ARRAY_COMPACT};
    case Kind::ArraySort: return {T_FUNC_SYS_ARRAY_SORT, N_ARRAY_SORT};
    case Kind::ArraySlice: return {T_FUNC_SYS_ARRAY_SLICE, N_ARRAY_SLICE};
    case Kind::ArrayAppend: return {T_FUNC_SYS_ARRAY_APPEND, N_ARRAY_APPEND};
    case Kind::ArrayPrepend: return {T_FUNC_SYS_ARRAY_PREPEND, N_ARRAY_PREPEND};
    case Kind::ArrayRemove: return {T_FUNC_SYS_ARRAY_REMOVE, N_ARRAY_REMOVE};
    case Kind::ArrayOverlaps: return {T_FUNC_SYS_ARRAY_OVERLAPS, N_ARRAY_OVERLAPS};
    case Kind::ArrayContainsAll: return {T_FUNC_SYS_ARRAY_CONTAINS_ALL, N_ARRAY_CONTAINS_ALL};
    case Kind::ArrayDifference: return {T_FUNC_SYS_ARRAY_DIFFERENCE, N_ARRAY_DIFFERENCE};
    case Kind::ArrayRange: return {T_FUNC_SYS_ARRAY_RANGE, N_ARRAY_RANGE};
    case Kind::ArrayUnion: return {T_FUNC_SYS_ARRAY_UNION, N_ARRAY_UNION};
    case Kind::ArrayIntersect: return {T_FUNC_SYS_ARRAY_INTERSECT, N_ARRAY_INTERSECT};
    case Kind::ArrayExcept: return {T_FUNC_SYS_ARRAY_EXCEPT, N_ARRAY_EXCEPT};
    case Kind::VectorL1Distance: return {T_FUN_SYS_L1_DISTANCE, N_VECTOR_L1_DISTANCE};
    case Kind::VectorL2Distance: return {T_FUN_SYS_L2_DISTANCE, N_VECTOR_L2_DISTANCE};
    case Kind::VectorL2Squared: return {T_FUN_SYS_L2_SQUARED, N_VECTOR_L2_SQUARED};
    case Kind::VectorCosineDistance: return {T_FUN_SYS_COSINE_DISTANCE, N_VECTOR_COS_DISTANCE};
    case Kind::VectorInnerProduct: return {T_FUN_SYS_INNER_PRODUCT, N_VECTOR_INNER_PRODUCT};
    case Kind::VectorNegativeInnerProduct: return {T_FUN_SYS_NEGATIVE_INNER_PRODUCT, N_VECTOR_NEGATIVE_INNER_PRODUCT};
    case Kind::VectorL2Similarity: return {T_FUN_SYS_VECTOR_L2_SIMILARITY, N_VECTOR_L2_SIMILARITY};
    case Kind::VectorCosineSimilarity: return {T_FUN_SYS_VECTOR_COS_SIMILARITY, N_VECTOR_COS_SIMILARITY};
    case Kind::VectorInnerProductSimilarity: return {T_FUN_SYS_VECTOR_IP_SIMILARITY, N_VECTOR_INNER_PRODUCT_SIMILARITY};
    case Kind::VectorDistance: return {T_FUN_SYS_VECTOR_DISTANCE, N_VECTOR_DISTANCE};
    case Kind::VectorSimilarity: return {T_FUN_SYS_VECTOR_SIMILARITY, N_VECTOR_SIMILARITY};
    case Kind::VectorDimensions: return {T_FUN_SYS_VECTOR_DIMS, N_VECTOR_DIMS};
    case Kind::VectorNorm: return {T_FUN_SYS_VECTOR_NORM, N_VECTOR_NORM};
    default: return {T_INVALID, nullptr};
  }
}

ObItemType bound_operation_type(binding::OperationKind kind)
{
  using Kind = binding::OperationKind;
  switch (kind) {
    case Kind::ConcatOperator: return T_OP_CNN;
    case Kind::Add: return T_OP_ADD;
    case Kind::Subtract: return T_OP_MINUS;
    case Kind::Multiply: return T_OP_MUL;
    case Kind::Divide: return T_OP_DIV;
    case Kind::IntegerDivide: return T_OP_INT_DIV;
    case Kind::Modulo: return T_OP_MOD;
    case Kind::Equal: return T_OP_EQ;
    case Kind::NullSafeEqual: return T_OP_NSEQ;
    case Kind::NotEqual: return T_OP_NE;
    case Kind::Less: return T_OP_LT;
    case Kind::LessEqual: return T_OP_LE;
    case Kind::Greater: return T_OP_GT;
    case Kind::GreaterEqual: return T_OP_GE;
    case Kind::And: return T_OP_AND;
    case Kind::Or: return T_OP_OR;
    case Kind::Xor: return T_OP_XOR;
    case Kind::Not: return T_OP_NOT;
    case Kind::CastSigned:
    case Kind::CastUnsigned:
    case Kind::CastDecimal:
    case Kind::CastDate:
    case Kind::CastDateTime:
    case Kind::CastTime:
    case Kind::CastYear:
    case Kind::CastFloat:
    case Kind::CastDouble:
    case Kind::CastString:
    case Kind::CastBinaryOperator:
    case Kind::CastJson: return T_FUN_SYS_CAST;
    case Kind::BitAnd: return T_OP_BIT_AND;
    case Kind::BitOr: return T_OP_BIT_OR;
    case Kind::BitXor: return T_OP_BIT_XOR;
    case Kind::BitShiftLeft: return T_OP_BIT_LEFT_SHIFT;
    case Kind::BitShiftRight: return T_OP_BIT_RIGHT_SHIFT;
    case Kind::BitNot: return T_OP_BIT_NEG;
    case Kind::Negate: return T_OP_NEG;
    case Kind::Between: return T_OP_BTW;
    case Kind::Like: return T_OP_LIKE;
    case Kind::NotBetween: return T_OP_NOT_BTW;
    case Kind::In: return T_OP_IN;
    case Kind::NotIn: return T_OP_NOT_IN;
    case Kind::Row: return T_OP_ROW;
    case Kind::Exists: return T_OP_EXISTS;
    case Kind::NotExists: return T_OP_NOT_EXISTS;
    case Kind::Any: return T_ANY;
    case Kind::All: return T_ALL;
    case Kind::RowNumber: return T_WIN_FUN_ROW_NUMBER;
    case Kind::Rank: return T_WIN_FUN_RANK;
    case Kind::DenseRank: return T_WIN_FUN_DENSE_RANK;
    case Kind::PercentRank: return T_WIN_FUN_PERCENT_RANK;
    case Kind::CumeDist: return T_WIN_FUN_CUME_DIST;
    case Kind::Ntile: return T_WIN_FUN_NTILE;
    case Kind::NthValue: return T_WIN_FUN_NTH_VALUE;
    case Kind::Lead: return T_WIN_FUN_LEAD;
    case Kind::Lag: return T_WIN_FUN_LAG;
    case Kind::Stddev: return T_FUN_STDDEV;
    case Kind::StddevPop: return T_FUN_STDDEV_POP;
    case Kind::StddevSamp: return T_FUN_STDDEV_SAMP;
    case Kind::Variance: return T_FUN_VARIANCE;
    case Kind::VarPop: return T_FUN_VAR_POP;
    case Kind::VarSamp: return T_FUN_VAR_SAMP;
    case Kind::AggregateBitAnd: return T_FUN_SYS_BIT_AND;
    case Kind::AggregateBitOr: return T_FUN_SYS_BIT_OR;
    case Kind::AggregateBitXor: return T_FUN_SYS_BIT_XOR;
    case Kind::Count: return T_FUN_COUNT;
    case Kind::ArrayMap: return T_FUNC_SYS_ARRAY_MAP;
    case Kind::ArrayFilter: return T_FUNC_SYS_ARRAY_FILTER;
    case Kind::ArrayFirst: return T_FUNC_SYS_ARRAY_FIRST;
    case Kind::ArraySortBy: return T_FUNC_SYS_ARRAY_SORTBY;
    case Kind::ArrayAgg: return T_FUNC_SYS_ARRAY_AGG;
    case Kind::Sum: return T_FUN_SUM;
    case Kind::Avg: return T_FUN_AVG;
    case Kind::Min: return T_FUN_MIN;
    case Kind::Max: return T_FUN_MAX;
    case Kind::Case: return T_OP_CASE;
    case Kind::ArgumentCase: return T_OP_ARG_CASE;
    default: return T_INVALID;
  }
}

template <typename LowerValue>
static int append_operation_operands(const OperationBinding &operation,
                                     const rust::Vec<ExpressionBinding> &operands,
                                     const LowerValue &lower_value, ObOpRawExpr &expr)
{
  int ret = OB_SUCCESS;
  const size_t first = operation.first_operand;
  const size_t count = operation.operand_count;
  CK(first <= operands.size(), count <= operands.size() - first);
  for (size_t i = 0; OB_SUCC(ret) && i < count; ++i) {
    ObRawExpr *operand = nullptr;
    OZ(lower_value(operands[first + i], operand));
    OZ(expr.add_param_expr(operand));
  }
  return ret;
}

static ObObjType bound_cast_target(OperationKind kind)
{
  using Kind = OperationKind;
  switch (kind) {
    case Kind::CastSigned: return ObIntType;
    case Kind::CastUnsigned: return ObUInt64Type;
    case Kind::CastDecimal: return ObNumberType;
    case Kind::CastDate: return ObDateType;
    case Kind::CastDateTime: return ObDateTimeType;
    case Kind::CastTime: return ObTimeType;
    case Kind::CastYear: return ObYearType;
    case Kind::CastFloat: return ObFloatType;
    case Kind::CastDouble: return ObDoubleType;
    case Kind::CastString: return ObCharType;
    case Kind::CastBinaryOperator: return ObVarcharType;
    case Kind::CastJson: return ObJsonType;
    default: return ObMaxType;
  }
}

template <typename LowerValue>
static int lower_scalar_cast(const OperationBinding &operation, ObResolverParams &params,
                             LowerValue lower_value, ObRawExpr *&expr)
{
  using Kind = binding::OperationKind;
  int ret = OB_SUCCESS;
  const ObObjType type = bound_cast_target(operation.kind);
  CK(type != ObMaxType);
  ObRawExpr *value = nullptr;
  ObConstRawExpr *descriptor = nullptr;
  ObSysFunRawExpr *cast = nullptr;
  ObCollationType collation = CS_TYPE_INVALID;
  const bool string_target = operation.kind == Kind::CastString || operation.kind == Kind::CastBinaryOperator;
  if (string_target) {
    collation = static_cast<ObCollationType>(operation.target_collation);
  } else if (params.is_in_sys_view_) {
    collation = ObCharset::get_system_collation();
  } else {
    OZ(params.session_info_->get_collation_connection(collation));
  }
  ObRawExprResType target;
  target.set_type(type);
  target.set_collation_type(collation);
  const CastTypeDescriptor accuracy(static_cast<int64_t>(uint64_t{operation.cast_accuracy} << 32));
  if (string_target) {
    target.set_length(accuracy.length());
  } else {
    target.set_precision(accuracy.precision());
    target.set_scale(accuracy.scale());
  }
  OZ(lower_value(operation.left, value));
  OZ(ObRawExprUtils::create_type_expr(*params.expr_factory_, descriptor, target));
  OZ(params.expr_factory_->create_raw_expr(T_FUN_SYS_CAST, cast));
  OX(cast->set_func_name(ObString::make_string("cast")));
  OX(cast->set_cast_mode(CM_EXPLICIT_CAST));
  OZ(cast->set_param_exprs(value, descriptor));
  OZ(cast->check_param_num());
  OX(expr = cast);
  return ret;
}

int binding::lower_collation_literal(ObRawExprFactory &factory, ObCollationType collation, ObRawExpr *&expression)
{
  int ret = OB_SUCCESS;
  ObConstRawExpr *constant = nullptr;
  ObObj value;
  value.set_int(static_cast<int64_t>(collation));
  value.set_collation_type(collation);
  value.set_collation_level(CS_LEVEL_IGNORABLE);
  OZ(factory.create_raw_expr(T_INT, constant));
  CK(OB_NOT_NULL(constant));
  OX(constant->set_value(value));
  OX(expression = constant);
  return ret;
}

template <typename LowerValue>
static int lower_explicit_collation(const OperationBinding &operation, ObRawExprFactory &factory,
                                    const LowerValue &lower_value, ObRawExpr *&expression)
{
  int ret = OB_SUCCESS;
  ObRawExpr *value = nullptr;
  ObRawExpr *collation = nullptr;
  ObSysFunRawExpr *function = nullptr;
  const auto target_collation = static_cast<ObCollationType>(operation.target_collation);
  OZ(lower_value(operation.left, value));
  OZ(binding::lower_collation_literal(factory, target_collation, collation));
  OZ(factory.create_raw_expr(T_FUN_SYS_SET_COLLATION, function));
  OX(function->set_func_name(ObString::make_string(N_SET_COLLATION)));
  OZ(function->set_param_exprs(value, collation));
  OX(expression = function);
  return ret;
}

static int build_unary_operation(ObRawExprFactory &factory, ObItemType type,
                                 ObRawExpr *operand, ObRawExpr *&expression)
{
  int ret = OB_SUCCESS;
  if (type == T_OP_NEG) {
    expression = operand;
    OZ(lower_numeric_signs(factory, 1, expression));
  } else {
    ObOpRawExpr *node = nullptr;
    OZ(factory.create_raw_expr(type, node));
    OZ(node->set_param_expr(operand));
    if (type == T_OP_NOT) {
      OZ(ObRawExprUtils::try_add_bool_expr(node, factory));
    }
    OX(expression = node);
  }
  return ret;
}

template <typename LowerValue>
static int lower_nary_operation(const OperationBinding &operation,
                                const rust::Vec<ExpressionBinding> &operands,
                                ObItemType type, ObRawExprFactory &factory,
                                const LowerValue &lower_value, ObRawExpr *&expr)
{
  int ret = OB_SUCCESS;
  ObOpRawExpr *node = nullptr;
  OZ(factory.create_raw_expr(type, node));
  OZ(node->init_param_exprs(operation.operand_count));
  OZ(append_operation_operands(operation, operands, lower_value, *node));
  if (type != T_OP_ROW && type != T_OP_LIKE) {
    OZ(ObRawExprUtils::try_add_bool_expr(node, factory));
  }
  OX(expr = node);
  return ret;
}

template <typename LowerValue>
static int lower_json_returning(const OperationBinding &operation,
                                const rust::Vec<ExpressionBinding> &operands, ObResolverParams &params,
                                const LowerValue &lower_value, ObRawExpr *&expr)
{
  int ret = OB_SUCCESS;
  ObRawExpr *document = nullptr;
  ObRawExpr *path = nullptr;
  ObConstRawExpr *returning = nullptr;
  ObSysFunRawExpr *function = nullptr;
  auto &factory = *params.expr_factory_;
  const bool query = operation.kind == binding::OperationKind::JsonQuery;
  const int64_t argument_count = query ? 13 : 11;
  const ObObjType type = bound_cast_target(operation.cast_target_kind);
  const bool string_target = operation.cast_target_kind == OperationKind::CastString;
  ObCollationType collation = ObCharset::get_system_collation();
  if (string_target && operation.target_collation != CS_TYPE_INVALID) {
    collation = static_cast<ObCollationType>(operation.target_collation);
  } else if (!params.is_in_sys_view_) {
    OZ(params.session_info_->get_collation_connection(collation));
  }
  CK(type != ObMaxType, operation.operand_count == static_cast<size_t>(argument_count - 3));
  OZ(lower_value(operation.left, document));
  OZ(lower_value(operation.right, path));
  OZ(factory.create_raw_expr(T_INT, returning));
  if (OB_SUCC(ret)) {
    CastTypeDescriptor descriptor;
    descriptor.set_type(type);
    descriptor.set_collation(collation);
    const CastTypeDescriptor accuracy(static_cast<int64_t>(uint64_t{operation.cast_accuracy} << 32));
    if (string_target) {
      descriptor.set_length(accuracy.length());
    } else {
      descriptor.set_precision(accuracy.precision());
      descriptor.set_scale(accuracy.scale());
    }
    ObObj value;
    value.set_int(descriptor.value());
    returning->set_value(value);
  }
  OZ(factory.create_raw_expr(query ? T_FUN_SYS_JSON_QUERY : T_FUN_SYS_JSON_VALUE, function));
  OX(function->set_func_name(ObString::make_string(query ? "json_query" : "json_value")));
  OZ(function->init_param_exprs(argument_count));
  OZ(function->add_param_expr(document));
  OZ(function->add_param_expr(path));
  OZ(function->add_param_expr(returning));
  OZ(append_operation_operands(operation, operands, lower_value, *function));
  OX(expr = function);
  return ret;
}

template <typename LowerValue>
static int lower_system_function(const OperationBinding &operation,
                                 const rust::Vec<ExpressionBinding> &operands,
                                 const rust::Vec<uint8_t> &literal_bytes,
                                 const std::pair<ObItemType, const char *> &function_spec,
                                 ObRawExprFactory &factory,
                                 const LowerValue &lower_value, ObRawExpr *&expr)
{
  int ret = OB_SUCCESS;
  ObSysFunRawExpr *function = nullptr;
  ObString name = ObString::make_string(function_spec.second);
  if (operation.function_name_length != 0) {
    const auto offset = operation.function_name_offset;
    const auto length = operation.function_name_length;
    CK(offset <= literal_bytes.size(), length <= literal_bytes.size() - offset);
    if (OB_SUCC(ret)) {
      const auto *text = reinterpret_cast<const char *>(literal_bytes.data() + offset);
      OZ(ob_write_string(factory.get_allocator(), ObString(length, text), name));
    }
  }
  OZ(factory.create_raw_expr(function_spec.first, function));
  OX(function->set_func_name(name));
  if (operation.kind == OperationKind::ArrayMembership) {
    OX(function->set_reverse_param_order(true));
  }
  OZ(function->init_param_exprs(operation.operand_count));
  OZ(append_operation_operands(operation, operands, lower_value, *function));
  OX(expr = function);
  return ret;
}

template <typename LowerValue>
static int lower_case_operation(const OperationBinding &operation,
                                const rust::Vec<ExpressionBinding> &operands,
                                ObItemType type, ObRawExprFactory &factory,
                                const LowerValue &lower_value, ObRawExpr *&expr)
{
  int ret = OB_SUCCESS;
  const size_t first = operation.first_operand;
  const size_t count = operation.operand_count;
  CK(first <= operands.size(), count <= operands.size() - first,
     count >= 2 && count % 2 == 0);
  ObCaseOpRawExpr *result = nullptr;
  OZ(factory.create_raw_expr(type, result));
  if (OB_SUCC(ret) && type == T_OP_ARG_CASE) {
    ObRawExpr *operand = nullptr;
    OZ(lower_value(operation.left, operand));
    OX(result->set_arg_param_expr(operand));
  }
  for (size_t i = 0; OB_SUCC(ret) && i < count; i += 2) {
    ObRawExpr *condition = nullptr;
    ObRawExpr *value = nullptr;
    OZ(lower_value(operands[first + i], condition));
    OZ(lower_value(operands[first + i + 1], value));
    OZ(result->add_when_param_expr(condition));
    OZ(result->add_then_param_expr(value));
  }
  ObRawExpr *otherwise = nullptr;
  OZ(lower_value(operation.right, otherwise));
  OX(result->set_default_param_expr(otherwise));
  OZ(ObRawExprUtils::try_add_bool_expr(result, factory));
  OX(expr = result);
  return ret;
}

template <typename LowerValue>
static int lower_membership(const OperationBinding &operation,
                            const rust::Vec<ExpressionBinding> &operands,
                            ObItemType type, ObRawExprFactory &factory,
                            const LowerValue &lower_value, ObRawExpr *left, ObRawExpr *&expr)
{
  int ret = OB_SUCCESS;
  ObRawExpr *row = nullptr;
  OZ(lower_nary_operation(operation, operands, T_OP_ROW, factory, lower_value, row));
  OZ(ObRawExprUtils::build_common_binary_op_expr(factory, type, left, row, expr));
  return ret;
}

template <typename LowerValue>
static int lower_between(const OperationBinding &operation,
                         const rust::Vec<ExpressionBinding> &operands,
                         ObItemType type, ObRawExprFactory &factory,
                         const LowerValue &lower_value, ObRawExpr *subject, ObRawExpr *&expr)
{
  int ret = OB_SUCCESS;
  ObRawExpr *lower = nullptr;
  ObOpRawExpr *node = nullptr;
  OZ(lower_value(operation.right, lower));
  OZ(factory.create_raw_expr(type, node));
  OZ(node->init_param_exprs(3));
  OZ(node->add_param_expr(subject));
  OZ(node->add_param_expr(lower));
  OZ(append_operation_operands(operation, operands, lower_value, *node));
  OX(expr = node);
  return ret;
}

int BoundExpressions::lower_match_against(const binding::OperationBinding &operation, ObRawExpr *&expr)
{
  int ret = OB_SUCCESS;
  using Kind = binding::OperationKind;
  ObMatchFunRawExpr *match = nullptr;
  const bool elastic = operation.kind == Kind::ElasticMatch;
  const size_t stride = elastic ? 2 : 1;
  CK(operation.first_operand <= bound.operands.size(),
     operation.operand_count > 0,
     operation.operand_count % stride == 0,
     operation.operand_count <= bound.operands.size() - operation.first_operand);
  OZ(params.expr_factory_->create_raw_expr(elastic ? T_FUN_ES_MATCH : T_FUN_MATCH_AGAINST, match));
  for (size_t i = 0; OB_SUCC(ret) && i < operation.operand_count; i += stride) {
    ObRawExpr *column = nullptr;
    OZ(lower(bound.operands[operation.first_operand + i], column));
    OZ(match->get_match_columns().push_back(column));
    if (OB_SUCC(ret) && elastic) {
      ObRawExpr *boost = nullptr;
      OZ(lower(bound.operands[operation.first_operand + i + 1], boost));
      OZ(boost->extract_info());
      OZ(match->get_columns_boosts().push_back(boost));
    }
  }
  ObRawExpr *search = nullptr;
  OZ(lower(operation.left, search));
  OZ(search->extract_info());
  if (OB_SUCC(ret) && !search->is_static_const_expr()) {
    ret = OB_NOT_SUPPORTED;
    LOG_USER_ERROR(OB_NOT_SUPPORTED, "non-const search query");
  }
  OX(match->set_search_key(search));
  if (OB_SUCC(ret) && elastic) {
    ObRawExpr *options = nullptr;
    OZ(lower(operation.right, options));
    OX(match->set_param_text_expr(options));
  } else if (OB_SUCC(ret)) {
    const auto mode = operation.kind == Kind::MatchAgainstBoolean ? ObMatchAgainstMode::BOOLEAN_MODE
        : operation.kind == Kind::MatchAgainstPhrase ? ObMatchAgainstMode::MATCH_PHRASE_MODE
        : ObMatchAgainstMode::NATURAL_LANGUAGE_MODE;
    match->set_mode_flag(mode);
    OZ(match->extract_info());
  }
  OZ(match_exprs.push_back(match));
  OX(expr = match);
  return ret;
}

int BoundExpressions::resolve_matches(ObRawExpr *&expr, ObStmtScope scope)
{
  if (match_exprs.empty()) {
    return OB_SUCCESS;
  }
  const int ret = resolver.resolve_match_against_exprs(expr, match_exprs, scope);
  match_exprs.reuse();
  return ret;
}

int BoundExpressions::lower_operation(const binding::OperationBinding &operation, ObRawExpr *&expr, size_t index)
{
  using Kind = binding::OperationKind;
  int ret = OB_SUCCESS;
  ObRawExpr *left = nullptr;
  ObRawExpr *right = nullptr;
  const Kind kind = operation.kind;
  const ObItemType type = bound_operation_type(kind);
  const auto lower_value = [this](const ExpressionBinding &value, ObRawExpr *&result) {
    return lower(value, result);
  };
  if (kind == Kind::MatchAgainst || kind == Kind::MatchAgainstBoolean
      || kind == Kind::MatchAgainstPhrase || kind == Kind::ElasticMatch) {
    OZ(lower_match_against(operation, expr));
  } else if (kind == Kind::MatchScore) {
    OZ(ObRawExprUtils::build_match_score(*params.expr_factory_, &stmt.get_match_exprs(), expr));
  } else if (type == T_FUN_SYS_CAST) {
    OZ(lower_scalar_cast(operation, params, lower_value, expr));
  } else if (kind == Kind::SetCollation) {
    OZ(lower_explicit_collation(operation, *params.expr_factory_, lower_value, expr));
  } else if (kind == Kind::Case || kind == Kind::ArgumentCase) {
    OZ(lower_case_operation(operation, bound.operands, type, *params.expr_factory_, lower_value, expr));
  } else if (kind == Kind::JsonQuery || kind == Kind::JsonValue) {
    OZ(lower_json_returning(operation, bound.operands, params, lower_value, expr));
  } else if (const auto function_spec = bound_system_function(kind); function_spec.second != nullptr) {
    OZ(lower_system_function(operation, bound.operands, bound.literal_bytes, function_spec,
                             *params.expr_factory_, lower_value, expr));
  } else if (IS_ARRAY_MAP_OP(type)) {
    OZ(lower_array_lambda(operation, type, expr));
  } else if (operation.aggregation != binding::Aggregation::None) {
    OZ(lower_aggregate(index, operation, type, expr));
  } else if (kind == Kind::And || kind == Kind::Or || kind == Kind::Xor
             || kind == Kind::Row || kind == Kind::Like) {
    OZ(lower_nary_operation(operation, bound.operands, type, *params.expr_factory_, lower_value, expr));
  } else {
    OZ(lower(operation.left, left));
    if (kind == Kind::Truth) {
      OX(expr = left);
    } else if (kind == Kind::DefaultColumn) {
      ObSysFunRawExpr *function = nullptr;
      OZ(params.expr_factory_->create_raw_expr(T_FUN_SYS_DEFAULT, function));
      OX(function->set_func_name(ObString::make_string(N_DEFAULT)));
      OZ(function->init_param_exprs(5));
      OZ(function->add_param_expr(left));
      for (int i = 0; OB_SUCC(ret) && i < 4; ++i) {
        ObRawExpr *placeholder = nullptr;
        OZ(ObRawExprUtils::build_null_expr(*params.expr_factory_, placeholder));
        OZ(function->add_param_expr(placeholder));
      }
      OX(expr = function);
      ObDefaultValueUtils defaults(&stmt, &params, &resolver);
      OZ(defaults.resolve_default_function(expr));
    } else if (kind == Kind::IsNull || kind == Kind::IsNotNull) {
      OZ(ObRawExprUtils::build_is_not_null_expr(
          *params.expr_factory_, left, kind == Kind::IsNotNull, expr));
    } else if (kind == Kind::AutoIncrementIsNull || kind == Kind::EqualLastInsertId) {
      OZ(ObRawExprUtils::build_is_not_null_expr(*params.expr_factory_, left, false, expr));
      if (kind == Kind::EqualLastInsertId) {
        OZ(ObRawExprUtils::build_equal_last_insert_id_expr(*params.expr_factory_, expr, params.session_info_));
      }
      OX(stmt.set_affected_last_insert_id(true));
    } else if (kind == Kind::Not || kind == Kind::BitNot || kind == Kind::Negate || kind == Kind::Exists
               || kind == Kind::NotExists || kind == Kind::Any || kind == Kind::All) {
      OZ(build_unary_operation(*params.expr_factory_, type, left, expr));
    } else if (kind == Kind::In || kind == Kind::NotIn) {
      OZ(lower_membership(operation, bound.operands, type,
                          *params.expr_factory_, lower_value, left, expr));
    } else if (kind == Kind::Between || kind == Kind::NotBetween) {
      OZ(lower_between(operation, bound.operands, type,
                       *params.expr_factory_, lower_value, left, expr));
    } else {
      CK(type != T_INVALID);
      OZ(lower(operation.right, right));
      if (OB_SUCC(ret) && type >= T_OP_EQ && type <= T_OP_NE && left->is_exec_param_expr()
          && right->is_column_ref_expr()) {
        // The correlated parameter represents a column when the comparison is formed.
        // set_param_exprs would commute it as a constant after materialization.
        ObOpRawExpr *comparison = nullptr;
        OZ(params.expr_factory_->create_raw_expr(type, comparison));
        OZ(comparison->init_param_exprs(2));
        OZ(comparison->add_param_expr(left));
        OZ(comparison->add_param_expr(right));
        OX(expr = comparison);
      } else {
        OZ(ObRawExprUtils::build_common_binary_op_expr(*params.expr_factory_, type, left, right, expr));
      }
    }
  }
  return ret;
}

static int lower_load_value(const ExpressionBinding &value, const ScalarBinding &program,
                            ObResolverParams &params, ObRawExpr *&expression)
{
  if (value.kind != ExpressionKind::Operation) {
    return lower_scalar_leaf(value, program.literal_bytes, params, expression);
  }
  int ret = OB_SUCCESS;
  CK(value.relation < program.operations.size());
  if (OB_SUCC(ret)) {
    const auto &operation = program.operations[value.relation];
    const ObItemType type = bound_operation_type(operation.kind);
    const auto lower_value = [&program, &params](const ExpressionBinding &operand,
                                                 ObRawExpr *&result) {
      return lower_load_value(operand, program, params, result);
    };
    using Kind = OperationKind;
    const Kind kind = operation.kind;
    if (type == T_FUN_SYS_CAST) {
      OZ(lower_scalar_cast(operation, params, lower_value, expression));
    } else if (kind == Kind::SetCollation) {
      OZ(lower_explicit_collation(operation, *params.expr_factory_, lower_value, expression));
    } else if (kind == Kind::Case || kind == Kind::ArgumentCase) {
      OZ(lower_case_operation(operation, program.operands, type,
                              *params.expr_factory_, lower_value, expression));
    } else if (kind == Kind::JsonQuery || kind == Kind::JsonValue) {
      OZ(lower_json_returning(operation, program.operands, params, lower_value, expression));
    } else if (const auto function_spec = bound_system_function(kind); function_spec.second != nullptr) {
      OZ(lower_system_function(operation, program.operands, program.literal_bytes, function_spec,
                               *params.expr_factory_, lower_value, expression));
    } else if (kind == Kind::And || kind == Kind::Or || kind == Kind::Xor || kind == Kind::Like) {
      OZ(lower_nary_operation(operation, program.operands, type,
                              *params.expr_factory_, lower_value, expression));
    } else {
      ObRawExpr *left = nullptr;
      OZ(lower_value(operation.left, left));
      if (kind == Kind::IsNull || kind == Kind::IsNotNull) {
        OZ(ObRawExprUtils::build_is_not_null_expr(
            *params.expr_factory_, left, kind == Kind::IsNotNull, expression));
      } else if (kind == Kind::In || kind == Kind::NotIn) {
        OZ(lower_membership(operation, program.operands, type,
                            *params.expr_factory_, lower_value, left, expression));
      } else if (kind == Kind::Between || kind == Kind::NotBetween) {
        OZ(lower_between(operation, program.operands, type,
                         *params.expr_factory_, lower_value, left, expression));
      } else if (kind == Kind::Not || kind == Kind::BitNot || kind == Kind::Negate) {
        OZ(build_unary_operation(*params.expr_factory_, type, left, expression));
      } else {
        CK(type != T_INVALID);
        ObRawExpr *right = nullptr;
        OZ(lower_value(operation.right, right));
        OZ(ObRawExprUtils::build_common_binary_op_expr(
            *params.expr_factory_, type, left, right, expression));
      }
    }
  }
  return ret;
}

int try_lower_load_value(const peg::Node &syntax, ObResolverParams &params, bool case_sensitive_table_names,
                        ObRawExpr *&expression, bool &bound)
{
  int ret = OB_SUCCESS;
  bool decimal_literals = false;
  bool mysql_dates = false;
  bool no_backslash_escapes = false;
  ObCollationType collation = CS_TYPE_INVALID;
  IS_NO_BACKSLASH_ESCAPES(params.session_info_->get_sql_mode(), no_backslash_escapes);
  OZ(ObSQLUtils::check_enable_decimalint(params.session_info_, decimal_literals));
  OZ(ObSQLUtils::check_enable_mysql_compatible_dates(params.session_info_, false, mysql_dates));
  OZ(params.session_info_->get_collation_connection(collation));
  if (OB_SUCC(ret)) {
    ObSEArray<const ObTableSchema *, 1> tables;
    CatalogReader catalog(params, tables);
    const auto value = bind_load_rhs(syntax, LoadValueContext{decimal_literals, mysql_dates,
        ObCharset::charset_type_by_coll(collation) == CHARSET_UTF8MB4,
        case_sensitive_table_names,
        static_cast<uint16_t>(collation), params.session_info_->get_min_const_integer_precision(),
        params.session_info_->get_sql_mode(), no_backslash_escapes}, catalog);
    bound = value.diagnostic.status != BindStatus::Unsupported;
    if (bound) {
      ret = value.diagnostic.status == BindStatus::Bound
          ? lower_load_value(value.expression, value, params, expression)
          : report_error(value.diagnostic);
    }
  }
  return ret;
}

int BoundExpressions::lower_array_lambda(const binding::OperationBinding &operation,
                                         ObItemType type, ObRawExpr *&expr)
{
  int ret = OB_SUCCESS;
  const size_t first = operation.first_operand;
  const size_t count = operation.operand_count;
  CK(first <= bound.operands.size(), count <= bound.operands.size() - first);
  ObSEArray<ObRawExpr *, 4> arrays;
  for (size_t i = 0; OB_SUCC(ret) && i < count; ++i) {
    ObRawExpr *array = nullptr;
    OZ(lower(bound.operands[first + i], array));
    OZ(arrays.push_back(array));
  }
  ObRawExpr *body = nullptr;
  if (OB_SUCC(ret)) {
    const auto *outer = lambda_inputs;
    lambda_inputs = &arrays;
    ret = lower(operation.left, body);
    lambda_inputs = outer;
  }
  ObSysFunRawExpr *function = nullptr;
  OZ(params.expr_factory_->create_raw_expr(type, function));
  // The raw expression printer uses this spelling for the collection lambda family.
  OX(function->set_func_name(ObString::make_string("array_map")));
  OZ(function->init_param_exprs(count + 1));
  OZ(function->add_param_expr(body));
  for (auto *array : arrays) {
    OZ(function->add_param_expr(array));
  }
  OX(expr = function);
  return ret;
}

int BoundExpressions::lower_aggregate(size_t index, const binding::OperationBinding &operation,
                                     ObItemType type, ObRawExpr *&expr)
{
  int ret = OB_SUCCESS;
  ObAggFunRawExpr *aggregate = nullptr;
  CK(stmt.is_select_stmt());
  OZ(create_aggregate(type, operation.first_operand, operation.operand_count,
                      operation.aggregation == binding::Aggregation::Distinct, aggregate));
  if (OB_SUCC(ret) && type == T_FUNC_SYS_ARRAY_AGG) {
    for (const auto &order : bound.aggregate_order) {
      if (order.operation == index) {
        for (const auto &key : order.keys) {
          if (OB_FAIL(ret)) { break; }
          OrderItem item;
          OZ(lower_order(key, item));
          OZ(aggregate->add_order_item(item));
        }
        break;
      }
    }
  }
  OZ(static_cast<ObSelectResolver &>(resolver).add_aggr_expr(aggregate));
  OX(expr = aggregate);
  return ret;
}

int BoundExpressions::create_aggregate(ObItemType type, size_t first, size_t count,
                                       bool distinct, ObAggFunRawExpr *&aggregate)
{
  int ret = OB_SUCCESS;
  CK(first <= bound.operands.size(), count <= bound.operands.size() - first);
  OZ(params.expr_factory_->create_raw_expr(type, aggregate));
  for (size_t i = 0; OB_SUCC(ret) && i < count; ++i) {
    ObRawExpr *argument = nullptr;
    OZ(lower(bound.operands[first + i], argument));
    OZ(aggregate->add_real_param_expr(argument));
  }
  OX(aggregate->set_param_distinct(distinct));
  OZ(aggregate->get_relation_ids().add_member(0));
  return ret;
}

int BoundExpressions::lower_condition_subqueries(const binding::ExpressionBinding &value)
{
  int ret = OB_SUCCESS;
  if (value.kind == ExpressionKind::Subquery) {
    ObRawExpr *reference = nullptr;
    OZ(lower_subquery(value, reference));
  } else if (value.kind == ExpressionKind::Operation) {
    CK(value.relation < bound.operations.size());
    OZ(SMART_CALL(lower_condition_subqueries(bound.operations[value.relation])));
  }
  return ret;
}

int BoundExpressions::lower_condition_subqueries(const binding::OperationBinding &operation)
{
  int ret = OB_SUCCESS;
  OZ(lower_condition_subqueries(operation.left));
  OZ(lower_condition_subqueries(operation.right));
  CK(operation.first_operand <= bound.operands.size());
  CK(operation.operand_count <= bound.operands.size() - operation.first_operand);
  for (size_t i = 0; OB_SUCC(ret) && i < operation.operand_count; ++i) {
    OZ(lower_condition_subqueries(bound.operands[operation.first_operand + i]));
  }
  return ret;
}

int BoundExpressions::predicates(const rust::Vec<binding::OperationBinding> &predicates,
                                 ObIArray<ObRawExpr *> &conditions, ObStmtScope scope)
{
  int ret = OB_SUCCESS;
  // Correlations register outer columns before the condition registers its own columns.
  if (!bound.subqueries.empty()) {
    for (const auto &test : predicates) {
      OZ(lower_condition_subqueries(test));
      if (OB_FAIL(ret)) { break; }
    }
  }
  for (const auto &test : predicates) {
    ObRawExpr *predicate = nullptr;
    ObRawExpr *condition = nullptr;
    OZ(lower_operation(test, predicate, bound.operations.size()));
    OZ(resolve_matches(predicate, scope));
    OZ(share(predicate));
    OZ(predicate->formalize(params.session_info_));
    OZ(ObRawExprUtils::try_create_bool_expr(predicate, condition, *params.expr_factory_));
    OZ(condition->formalize(params.session_info_));
    OZ(conditions.push_back(condition));
    if (OB_FAIL(ret)) { break; }
  }
  return ret;
}

int BoundExpressions::join_keys(const rust::Vec<binding::JoinKeyBinding> &keys,
                                ResolverJoinInfo *compatibility)
{
  int ret = OB_SUCCESS;
  for (const auto &key : keys) {
    if (OB_FAIL(ret)) { break; }
    if (compatibility != nullptr) {
      ObString name;
      OZ(ob_write_string(*params.allocator_, syntax_text(key.name), name));
      OZ(compatibility->using_columns_.push_back(name));
    }
    if (key.coalesced && OB_SUCC(ret)) {
      ObRawExpr *left = nullptr;
      ObRawExpr *right = nullptr;
      ObSysFunRawExpr *value = nullptr;
      CK(key.index == static_cast<size_t>(coalesced.count()));
      OZ(lower(key.left, left));
      OZ(lower(key.right, right));
      OZ(params.expr_factory_->create_raw_expr(T_FUN_SYS_COALESCE, value));
      OZ(value->set_param_exprs(left, right));
      OZ(value->formalize(params.session_info_));
      OZ(coalesced.push_back(value));
      if (compatibility != nullptr) {
        OZ(compatibility->coalesce_expr_.push_back(value));
      }
    }
  }
  return ret;
}

int lower_join(const binding::SourceBinding &source, uint64_t id,
               const ObIArray<TableItem *> &items, BoundExpressions &expressions,
               TableItem *&item, ResolverJoinInfo *compatibility)
{
  using Kind = binding::SourceKind;
  int ret = OB_SUCCESS;
  JoinedTable *joined = expressions.stmt.create_joined_table(*expressions.params.allocator_);
  if (OB_ISNULL(joined)) {
    return OB_ALLOCATE_MEMORY_FAILED;
  }
  CK(source.left < static_cast<size_t>(items.count()),
     source.right < static_cast<size_t>(items.count()));
  if (OB_SUCC(ret)) {
    joined->table_id_ = id;
    joined->left_table_ = items.at(source.left);
    joined->right_table_ = items.at(source.right);
    CK(OB_NOT_NULL(joined->left_table_), OB_NOT_NULL(joined->right_table_));
  }
  switch (source.kind) {
    case Kind::Inner:
    case Kind::Straight: joined->joined_type_ = INNER_JOIN; break;
    case Kind::Left: joined->joined_type_ = LEFT_OUTER_JOIN; break;
    case Kind::Right: joined->joined_type_ = RIGHT_OUTER_JOIN; break;
    case Kind::Full: joined->joined_type_ = FULL_OUTER_JOIN; break;
    default: ret = OB_ERR_UNEXPECTED; break;
  }
  joined->is_straight_join_ = source.kind == Kind::Straight;
  for (const TableItem *child : {joined->left_table_, joined->right_table_}) {
    if (OB_FAIL(ret)) { break; }
    if (child->is_joined_table()) {
      OZ(append(joined->single_table_ids_, static_cast<const JoinedTable *>(child)->single_table_ids_));
    } else {
      OZ(joined->single_table_ids_.push_back(child->table_id_));
    }
  }
  OZ(expressions.predicates(source.conditions, joined->join_conditions_, T_ON_SCOPE));
  OZ(expressions.join_keys(source.keys, compatibility));
  item = joined;
  return ret;
}

} // namespace binding

using binding::BoundExpressions;
using binding::apply_group_ordering;
using binding::lower_join;

int ObInsertResolver::lower_bound_insert_rows(const binding::StatementBinding &bound,
                                               const binding::CatalogReader &catalog)
{
  int ret = OB_SUCCESS;
  auto *stmt = get_insert_stmt();
  CK(OB_NOT_NULL(stmt), bound.insert_source.size() == 1,
     bound.insert_source[0].kind == binding::InsertSourceKind::Rows);
  if (OB_FAIL(ret)) {
    return ret;
  }
  const auto &source = bound.insert_source[0];
  auto &table = stmt->get_insert_table_info();
  const size_t width = table.values_desc_.count();
  CK(source.column_order.size() == width);
  OZ(prepare_insert_rows(source.row_ends.size(), table));
  ObSEArray<ObColumnRefRawExpr *, 8> reordered;
  for (const auto position : source.column_order) {
    if (OB_FAIL(ret)) { break; }
    CK(position < width, OB_NOT_NULL(table.values_desc_.at(position)));
    OZ(reordered.push_back(table.values_desc_.at(position)));
  }
  if (OB_SUCC(ret)) {
    table.values_desc_.reuse();
    OZ(append(table.values_desc_, reordered));
  }

  BoundExpressions expressions{catalog, *stmt, params_, bound, *this, {}};
  ObArray<ObRawExpr *> row;
  size_t begin = 0;
  for (size_t index = 0; OB_SUCC(ret) && index < source.row_ends.size(); ++index) {
    const size_t end = source.row_ends[index];
    const bool error = index + 1 == source.row_ends.size()
        && source.diagnostic.status != binding::BindStatus::Bound;
    CK(end >= begin && end <= source.values.size() && end - begin <= width);
    OZ(row.reserve(end - begin));
    for (size_t i = begin; OB_SUCC(ret) && i < end; ++i) {
      ObRawExpr *expr = nullptr;
      OZ(expressions.lower(source.values[i], expr));
      CK(OB_NOT_NULL(expr));
      OZ(expr->extract_info());
      OZ(materialize_insert_value(expr, *table.values_desc_.at(i - begin), table, row));
    }
    if (OB_SUCC(ret) && error) {
      ret = binding::report_error(source.diagnostic);
    }
    if (OB_SUCC(ret) && begin == end) {
      OZ(build_row_for_empty_brackets(row, table));
    }
    OZ(append(table.values_vector_, row));
    row.reset();
    begin = end;
  }
  return ret;
}

int binding::lower_filter(const StatementBinding &result, const CatalogReader &catalog,
                          ObDMLStmt &stmt, ObResolverParams &params,
                          ObDMLResolver &resolver, const ObIArray<ObRawExpr *> *coalesced)
{
  BoundExpressions expressions{catalog, stmt, params, result, resolver, {}};
  expressions.write_coalesced = coalesced;
  return expressions.predicates(result.filter, stmt.get_condition_exprs(), T_WHERE_SCOPE);
}

int binding::lower_write_tail(const StatementBinding &result, const CatalogReader &catalog,
                              ObDMLStmt &stmt, ObResolverParams &params, ObDMLResolver &resolver, const ObIArray<ObRawExpr *> *coalesced)
{
  int ret = OB_SUCCESS;
  BoundExpressions expressions{catalog, stmt, params, result, resolver, {}};
  expressions.write_coalesced = coalesced;
  for (const auto &key : result.order) {
    if (OB_FAIL(ret)) { break; }
    OrderItem item;
    OZ(expressions.lower_order(key, item));
    OZ(item.expr_->formalize(params.session_info_));
    OZ(stmt.add_order_item(item));
  }
  OZ(expressions.lower_limit());
  return ret;
}

int binding::lower_assignments(const StatementBinding &result, const rust::Vec<AssignmentBinding> &assignments,
                               const CatalogReader &catalog,
                               ObDMLStmt &stmt, ObResolverParams &params, ObDMLResolver &resolver,
                               ObIArray<ObColumnRefRawExpr *> &targets, ObIArray<ObRawExpr *> &values,
                               const ObIArray<ObRawExpr *> *source_columns,
                               const ObIArray<ObRawExpr *> *coalesced)
{
  int ret = OB_SUCCESS;
  BoundExpressions expressions{catalog, stmt, params, result, resolver, {}};
  expressions.write_coalesced = coalesced;
  expressions.insert_source_columns = source_columns;
  for (const auto &assignment : assignments) {
    ObRawExpr *target = nullptr;
    ObRawExpr *value = nullptr;
    CK(assignment.target.kind == binding::ExpressionKind::Column);
    OZ(expressions.lower(assignment.target, target));
    OZ(expressions.lower(assignment.value, value));
    OZ(expressions.resolve_matches(value, stmt.is_insert_stmt() ? T_INSERT_SCOPE : T_UPDATE_SCOPE));
    if (stmt.is_insert_stmt() || assignment.value.kind == binding::ExpressionKind::Operation) {
      OZ(expressions.share(value));
    }
    if (!stmt.is_insert_stmt()) {
      OZ(value->formalize(params.session_info_));
    }
    OZ(targets.push_back(static_cast<ObColumnRefRawExpr *>(target)));
    OZ(values.push_back(value));
    if (OB_FAIL(ret)) { break; }
  }
  return ret;
}

void binding::apply_scalar_parameter(const ObObjParam &param, bool binary_protocol,
                                     const ObSQLSessionInfo &session, ObConstRawExpr &expr)
{
  const ObObjMeta &meta = param.get_param_meta();
  expr.set_is_literal_bool(param.is_boolean());
  expr.set_meta_type(binary_protocol && !param.is_null() ? param.get_meta() : meta);
  expr.set_expr_obj_meta(meta);
  expr.set_accuracy(param.get_accuracy());
  expr.set_result_flag(param.get_result_flag());
  expr.set_obj_param(param);
  if (binary_protocol) {
    ObRawExprResType type = expr.get_result_type();
    if (type.get_length() == -1) {
      if (type.is_varchar()) {
        type.set_length(OB_MAX_EXTENDED_VARCHAR_LENGTH);
      } else if (type.is_char()) {
        type.set_length(OB_MAX_EXTENDED_CHAR_LENGTH_BYTE);
      }
    }
    if (type.get_length_semantics() == -1 && param.is_null() && ob_is_string_tc(meta.get_type())) {
      type.set_length_semantics(session.get_actual_length_semantics());
    }
    expr.set_result_type(type);
  }
}

namespace binding {

int lower_bound_parameter(const binding::ExpressionBinding &expression, ObResolverParams &params,
                          ObRawExpr *&output)
{
  int ret = OB_SUCCESS;
  ObConstRawExpr *expr = nullptr;
  OZ(params.expr_factory_->create_raw_expr(T_QUESTIONMARK, expr));
  CK(OB_NOT_NULL(expr));
  if (OB_FAIL(ret)) {
    return ret;
  }
  const auto index = expression.integer;
  ObObjParam value;
  value.set_unknown(index);
  value.set_param_meta(value.get_meta());
  expr->set_value(value);
  expr->set_expr_obj_meta(value.get_param_meta());
  output = expr;
  if (expression.kind == binding::ExpressionKind::PrepareParameter) {
    ObObjMeta meta;
    meta.set_varbinary();
    meta.set_collation_level(CS_LEVEL_IMPLICIT);
    expr->set_meta_type(meta);
    expr->set_expr_obj_meta(meta);
    if (!params.external_param_info_.need_clear_) {
      if (params.is_dynamic_sql_ && params.session_info_->get_pl_context() != nullptr) {
        OZ(ObResolverUtils::register_dynamic_sql_parameter(
            params.external_param_info_, *expr, params.prepare_param_count_));
      } else {
        OZ(ObResolverUtils::resolve_external_param_info(params.external_param_info_,
            *params.session_info_, *params.expr_factory_, params.prepare_param_count_, output));
      }
    }
  } else {
    CK(OB_NOT_NULL(params.param_list_), index < static_cast<uint64_t>(params.param_list_->count()));
    OX(binding::apply_scalar_parameter(params.param_list_->at(index), params.is_prepare_protocol_,
                                       *params.session_info_, *expr));
  }
  OZ(output->calc_hash());
  return ret;
}

int lower_bound_constant(const binding::ExpressionBinding &expression, ObResolverParams &params,
                         ObRawExpr *&output)
{
  int ret = OB_SUCCESS;
  ObObjParam value;
  ObItemType type = T_NULL;
  if (expression.kind == binding::ExpressionKind::Null) {
    value.set_null();
    value.unset_result_flag(NOT_NULL_FLAG);
  } else {
    if (expression.kind == binding::ExpressionKind::Boolean) {
      type = T_BOOL;
      value.set_bool(expression.integer != 0);
      value.set_is_boolean(true);
    } else if (expression.kind == binding::ExpressionKind::SignedInteger) {
      type = T_INT;
      value.set_int(static_cast<int64_t>(expression.integer));
    } else {
      type = T_UINT64;
      value.set_uint64(expression.integer);
    }
    value.set_result_flag(NOT_NULL_FLAG);
    value.set_scale(0);
    value.set_precision(expression.precision);
  }
  value.set_length(expression.length);
  value.set_param_meta(value.get_meta());

  ObConstRawExpr *expr = nullptr;
  OZ(params.expr_factory_->create_raw_expr(type, expr));
  CK(OB_NOT_NULL(expr));
  if (OB_SUCC(ret)) {
    expr->set_value(value);
    expr->set_is_literal_bool(type == T_BOOL);
    expr->set_expr_obj_meta(value.get_param_meta());
    expr->set_meta_type(value.get_param_meta());
    expr->set_accuracy(value.get_accuracy());
    expr->set_result_flag(value.get_result_flag());
    output = expr;
  }
  OZ(expr->calc_hash());
  return ret;
}

int lower_bound_temporal_literal(const binding::ExpressionBinding &literal, ObResolverParams &params,
                                 ObRawExpr *&output)
{
  int ret = OB_SUCCESS;
  ObObjParam value;
  set_temporal_value(value, temporal_value_type(literal.temporal_kind), static_cast<int64_t>(literal.integer));
  value.set_result_flag(NOT_NULL_FLAG);
  value.set_scale(literal.temporal_scale);
  value.set_param_meta(value.get_meta());
  ObItemType type = T_TIMESTAMP;
  const char *prefix = LITERAL_PREFIX_TIMESTAMP;
  switch (temporal_token_kind(literal.temporal_kind)) {
    case peg::LiteralKind::Date:
      type = T_DATE;
      prefix = LITERAL_PREFIX_DATE;
      break;
    case peg::LiteralKind::Time:
      type = T_TIME;
      prefix = MYSQL_LITERAL_PREFIX_TIME;
      break;
    default:
      break;
  }
  ObConstRawExpr *expr = nullptr;
  OZ(params.expr_factory_->create_raw_expr(type, expr));
  CK(OB_NOT_NULL(expr));
  if (OB_SUCC(ret)) {
    expr->set_value(value);
    expr->set_expr_obj_meta(value.get_param_meta());
    expr->set_literal_prefix(ObString::make_string(prefix));
    expr->set_accuracy(value.get_accuracy());
    expr->set_result_flag(value.get_result_flag());
    output = expr;
  }
  OZ(expr->calc_hash());
  return ret;
}

int lower_bound_literal(binding::ExpressionKind kind, const ObString &text, uint16_t collation, ObResolverParams &params,
                        ObRawExpr *&output)
{
  int ret = OB_SUCCESS;
  const bool is_text = kind == binding::ExpressionKind::TextLiteral;
  const bool is_hex = kind == binding::ExpressionKind::HexLiteral;
  const bool introduced_hex = kind == binding::ExpressionKind::IntroducedHexLiteral;
  const bool is_double = kind == binding::ExpressionKind::DoubleLiteral;
  ObObjParam value;
  ObString literal_prefix;
  auto &allocator = params.expr_factory_->get_allocator();
  if (is_hex) {
    ObString owned;
    OZ(ob_write_string(allocator, text, owned));
    const LiteralToken literal{peg::LiteralKind::Binary, 0, owned, {}, false, 0};
    OZ(ObResolverUtils::resolve_literal(literal, LiteralDecodeOptions{}, allocator, value, literal_prefix));
  } else if (is_text || introduced_hex) {
    ObString owned;
    value.set_result_flag(NOT_NULL_FLAG);
    // Literal width inference distinguishes a zero-length value from an absent buffer.
    if (is_text && text.empty()) {
      owned = ObString::make_string("");
    } else {
      OZ(ob_write_string(allocator, text, owned));
    }
    OZ(ObResolverUtils::resolve_string_literal(owned, ObVarcharType, static_cast<ObCollationType>(collation), nullptr,
                                               false, allocator, value));
  } else {
    bool decimal_integers = false;
    OZ(ObSQLUtils::check_enable_decimalint(params.session_info_, decimal_integers));
    const NumericLiteral literal{is_double ? NumericKind::Double : NumericKind::Decimal, 0, text};
    const NumericLiteralOptions options{params.session_info_->get_stmt_type(), decimal_integers,
        params.secondary_namespace_ != nullptr, false, params.session_info_->get_min_const_integer_precision()};
    OZ(ObResolverUtils::resolve_numeric_literal(literal, options, allocator, value, literal_prefix));
  }

  ObConstRawExpr *expr = nullptr;
  OZ(params.expr_factory_->create_raw_expr(is_hex || introduced_hex ? T_HEX_STRING : is_text ? T_VARCHAR : is_double ? T_DOUBLE : T_NUMBER, expr));
  CK(OB_NOT_NULL(expr));
  if (OB_SUCC(ret)) {
    expr->set_value(value);
    expr->set_expr_obj_meta(value.get_param_meta());
    expr->set_meta_type(value.get_param_meta());
    expr->set_accuracy(value.get_accuracy());
    expr->set_result_flag(value.get_result_flag());
    output = expr;
  }
  OZ(expr->calc_hash());
  return ret;
}

int lower_projection_names(const binding::Projection &column,
                           const rust::Vec<binding::ProjectionTemplateBinding> &templates,
                           ObResolverParams &params,
                           SelectItem &item)
{
  int ret = OB_SUCCESS;
  item.is_real_alias_ = column.explicit_alias;
  ObIAllocator &allocator = *params.allocator_;
  const auto &dtc_params = params.session_info_->get_dtc_params();
  OZ(ob_write_string(allocator, syntax_text(column.source_name), item.expr_name_));
  if (!column.from_star) {
    OZ(ObSQLUtils::convert_sql_text_to_schema_for_storing(allocator, dtc_params,
        item.expr_name_, ObCharset::REPLACE_UNKNOWN_CHARACTER));
  }
  OZ(ob_write_string(allocator, syntax_text(column.display_name), item.alias_name_));
  if (!column.explicit_alias && column.expression.kind != binding::ExpressionKind::Column) {
    OZ(ObSQLUtils::convert_sql_text_to_schema_for_storing(allocator, dtc_params,
        item.alias_name_, ObCharset::REPLACE_UNKNOWN_CHARACTER));
  }
  if (OB_SUCC(ret) && column.template_index > 0 && !column.explicit_alias) {
    if (column.template_index > templates.size()) {
      return OB_ERR_UNEXPECTED;
    }
    const auto &name = templates[column.template_index - 1];
    OZ(ob_write_string(allocator, syntax_text(name.name), item.paramed_alias_name_));
    for (const auto offset : name.questions) {
      OZ(item.questions_pos_.push_back(offset));
    }
    for (const auto index : name.parameters) {
      OZ(item.params_idx_.push_back(index));
    }
    for (const auto index : name.negative_parameters) {
      OZ(item.neg_param_idx_.add_member(index));
    }
    item.esc_str_flag_ = name.escaped_string;
  }
  return ret;
}

void inherit_projection_template(const SelectItem &source, SelectItem &output)
{
  output.questions_pos_ = source.questions_pos_;
  output.params_idx_ = source.params_idx_;
  output.neg_param_idx_ = source.neg_param_idx_;
  output.esc_str_flag_ = source.esc_str_flag_;
  output.paramed_alias_name_ = source.paramed_alias_name_;
  output.need_check_dup_name_ = source.need_check_dup_name_;
}

} // namespace binding

using binding::inherit_projection_template;
using binding::lower_projection_names;

int ObDMLResolver::lower_bound_query_relation(const binding::DerivedBinding &bound,
                                                 const binding::CatalogReader &catalog,
                                                 const binding::OuterScope *outer,
                                                 const binding::CteScope *ctes,
                                                 const ObString *cte_name, ObSelectStmt *&query, bool lateral)
{
  int ret = OB_SUCCESS;
  const bool is_cte = cte_name != nullptr;
  ObSelectResolver child(params_);
  child.set_current_level(current_level_ + (lateral ? 1 : 0));
  child.set_current_view_level(current_view_level_);
  child.set_view_ref_id(get_view_ref_id());
  child.set_parent_namespace_resolver(lateral ? this : get_parent_namespace_resolver());
  child.set_is_sub_stmt(!is_cte);
  query = child.create_stmt<ObSelectStmt>();
  CK(OB_NOT_NULL(query));
  OZ(child.resolve_outline_data_hints());
  if (is_cte) {
    const binding::CteDeclaration cte{*cte_name, bound.column_aliases};
    OZ(SMART_CALL(child.lower_bound_query(bound.query, catalog, false, outer, ctes, &cte)));
  } else {
    OZ(SMART_CALL(child.lower_bound_query(bound.query, catalog, false, outer, ctes)));
  }
  CK(bound.column_aliases.empty()
     || bound.column_aliases.size() == static_cast<size_t>(query->get_select_item_size()));
  for (size_t i = 0; OB_SUCC(ret) && i < bound.column_aliases.size(); ++i) {
    SelectItem &column = query->get_select_item(i);
    OZ(ob_write_string(*allocator_, syntax_text(bound.column_aliases[i].name), column.alias_name_));
    OX(column.is_real_alias_ = true);
    if (is_cte) {
      OX(column.reset_param_const_infos());
    }
  }
  // Rust checked the output names. The optimizer still needs parameterized name constraints.
  if (!is_cte || bound.column_aliases.empty()) {
    OZ(ObResolverUtils::check_duplicated_column(*query, true));
  }
  return ret;
}

int ObDMLResolver::lower_bound_view_relation(const binding::TableBinding &relation,
                                             const binding::StatementBinding &bound,
                                             const binding::CatalogReader &catalog,
                                             uint64_t occurrence_id, TableItem *&item)
{
  int ret = OB_SUCCESS;
  const ObTableSchema *schema = catalog.table_by_id(relation.id, 0);
  ObDMLStmt *stmt = get_stmt();
  CK(OB_NOT_NULL(schema), OB_NOT_NULL(stmt), schema->is_view_table(),
     schema->get_schema_version() == relation.version);
  OX(item = stmt->create_table_item(*allocator_));
  CK(OB_NOT_NULL(item));
  if (OB_SUCC(ret)) {
    item->ref_id_ = relation.id;
    item->table_id_ = occurrence_id;
    item->ddl_schema_version_ = relation.version;
    item->table_type_ = schema->get_table_type();
    item->is_view_table_ = true;
    OZ(write_bound_database_name(*schema, params_, *allocator_, item->database_name_));
    OZ(ob_write_string(*allocator_, syntax_text(relation.name), item->table_name_));
    OZ(ob_write_string(*allocator_, syntax_text(relation.alias), item->alias_name_));
    ObSchemaObjVersion dependency;
    dependency.object_id_ = relation.id;
    dependency.object_type_ = DEPENDENCY_VIEW;
    dependency.version_ = relation.version;
    dependency.is_db_explicit_ = params_.is_in_view_ || relation.database_explicit;
    OZ(stmt->add_global_dependency_table(dependency));
    OZ(stmt->add_ref_obj_version(get_view_ref_id(), schema->get_database_id(), ObObjectType::VIEW,
                                 dependency, *allocator_));
    OZ(binding::register_view_version(*stmt, *schema, *allocator_));
    OZ(stmt->add_bound_table_item(*item));
  }
  if (!relation.index_hints.empty()) {
    OZ(lower_table_index_hints(*item, relation.index_hints));
  }
  if (OB_SUCC(ret)) {
    PersistentCatalogScope visibility(params_.schema_checker_->get_schema_guard());
    ObViewStateGuard view_state(params_);
    ObViewTableResolver child(params_, get_view_db_name(), get_view_name());
    child.set_current_level(current_level_);
    child.set_current_view_level(current_view_level_ + 1);
    child.set_view_ref_id(item->ref_id_);
    child.set_current_view_item(*item);
    ObSelectStmt *query = child.create_stmt<ObSelectStmt>();
    CK(OB_NOT_NULL(query));
    OZ(child.resolve_outline_data_hints());
    OZ(SMART_CALL(child.lower_bound_query(bound, catalog, false)));
    OZ(binding::finish_expanded_view(*item, *query, *schema, params_));
  }
  if (relation.sampling.status != binding::SamplingStatus::Absent) {
    OZ(lower_sampling(relation.sampling, *item));
  }
  return ret;
}

const binding::StatementBinding *binding::view_definition(const StatementBinding &bound, size_t relation)
{
  if (relation >= bound.relations.size()) {
    return nullptr;
  }
  const auto &table = bound.relations[relation];
  return table.view && table.derived_index > 0 && table.derived_index <= bound.derived.size()
      ? &bound.derived[table.derived_index - 1].query : nullptr;
}

int ObDMLResolver::try_lower_stored_check(const peg::Node &node, const TableItem &table,
                                         const ObTableSchema &schema, ObRawExpr *&expr, bool &handled)
{
  int ret = OB_SUCCESS;
  handled = false;
  ObDMLStmt *stmt = get_stmt();
  if (stmt == nullptr) {
    return ret;
  }
  const auto *session = params_.session_info_;
  ObCollationType collation = CS_TYPE_INVALID;
  OZ(session->get_collation_connection(collation));
  binding::StoredExpressionContext mode{};
  mode.kind = binding::StoredExpressionKind::Check;
  mode.no_unsigned_subtraction = is_no_unsigned_subtraction(session->get_sql_mode());
  IS_NO_BACKSLASH_ESCAPES(session->get_sql_mode(), mode.no_backslash_escapes);
  mode.collation = static_cast<uint16_t>(collation);
  OZ(try_lower_stored_expression(node, table, schema, *stmt, mode, expr, handled));
  if (OB_SUCC(ret) && handled) {
    OZ(expr->formalize(session_info_));
  }
  return ret;
}

int ObDMLResolver::try_lower_stored_expression(const peg::Node &node, const TableItem &table,
                                              const ObTableSchema &schema, ObDMLStmt &stmt,
                                              binding::StoredExpressionContext mode,
                                              ObRawExpr *&expr, bool &handled)
{
  int ret = OB_SUCCESS;
  handled = false;
  if (!table.is_basic_table() || table.ref_id_ != schema.get_table_id()) {
    return ret;
  }
  int64_t index = 0;
  while (index < stmt.get_table_size() && stmt.get_table_item(index) != &table) {
    ++index;
  }
  if (index == stmt.get_table_size()) {
    return ret;
  }
  int64_t div_precision_increment = 0;
  const auto *session = params_.session_info_;
  OZ(ObSQLUtils::check_enable_decimalint(session, mode.decimal_literals));
  OZ(session->get_div_precision_increment(div_precision_increment));
  ObSEArray<const ObTableSchema *, 1> tables;
  OZ(tables.push_back(&schema));
  if (OB_SUCC(ret)) {
    binding::CatalogReader catalog(params_, tables);
    mode.relation = static_cast<size_t>(index);
    const auto statement_type = session->get_stmt_type();
    mode.infer_decimal_integer = mode.decimal_literals
        && !ObStmt::is_ddl_stmt(statement_type, true) && !ObStmt::is_show_stmt(statement_type);
    mode.min_integer_precision = session->get_min_const_integer_precision();
    mode.div_precision_increment = static_cast<int16_t>(div_precision_increment);
    mode.utf8_connection = ObCharset::charset_type_by_coll(static_cast<ObCollationType>(mode.collation)) == CHARSET_UTF8MB4;
    const bool is_default = mode.kind == binding::StoredExpressionKind::DefaultInteger
        || mode.kind == binding::StoredExpressionKind::DefaultText;
    auto facts = is_default ? binding::TableFacts{} : catalog.write_target_facts();
    auto value = binding::bind_stored_expression(node, std::move(facts), mode, catalog);
    if (value.diagnostic.status == binding::BindStatus::Bound) {
      binding::StatementBinding bound;
      bound.operations = std::move(value.operations);
      bound.operands = std::move(value.operands);
      bound.literal_bytes = std::move(value.literal_bytes);
      binding::BoundExpressions expressions{catalog, stmt, params_, bound, *this, {}};
      OZ(expressions.lower(value.expression, expr));
      CK(OB_NOT_NULL(expr));
      OX(handled = true);
    }
  }
  return ret;
}

int binding::lower_write_relation(const StatementBinding &bound, const CatalogReader &catalog,
                                  uint64_t occurrence_id, ObDMLStmt &stmt, ObResolverParams &params,
                                  ObDMLResolver &resolver, TableItem *&item)
{
  int ret = OB_SUCCESS;
  CK(bound.relations.size() == 1);
  if (OB_SUCC(ret)) {
    const auto &relation = bound.relations[0];
    if (relation.view) {
      const auto *query = view_definition(bound, 0);
      CK(OB_NOT_NULL(query));
      OZ(resolver.lower_bound_view_relation(relation, *query, catalog, occurrence_id, item));
    } else {
      const auto *schema = catalog.table(0);
      CK(OB_NOT_NULL(schema));
      OZ(resolver.lower_bound_table(relation, *schema, occurrence_id, stmt, item));
      if (!relation.partitions.names.empty()) {
        OZ(lower_partitions(relation.partitions, *schema, *params.allocator_,
                            item->part_ids_, item->part_names_));
      }
    }
  }
  return ret;
}

int ObSelectResolver::lower_bound_values(binding::BoundExpressions &expressions)
{
  int ret = OB_SUCCESS;
  const auto &bound = expressions.bound;
  auto &statement = static_cast<ObSelectStmt &>(expressions.stmt);
  const size_t width = bound.projection.size();
  CK(width > 0 && bound.values_count <= bound.operands.size()
     && bound.values_count % width == 0 && bound.values_count / width >= 2);
  void *buf = nullptr;
  OX(buf = allocator_->alloc(sizeof(ObValuesTableDef)));
  if (OB_SUCC(ret) && OB_ISNULL(buf)) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  }
  if (OB_SUCC(ret)) {
    auto *table = new (buf) ObValuesTableDef();
    table->row_cnt_ = bound.values_count / width;
    table->column_cnt_ = width;
    table->access_type_ = ObValuesTableDef::ACCESS_EXPR;
    table->is_const_ = true;
    current_scope_ = T_FIELD_LIST_SCOPE;
    const size_t start = bound.operands.size() - bound.values_count;
    for (size_t i = 0; OB_SUCC(ret) && i < bound.values_count; ++i) {
      const auto &value = bound.operands[start + i];
      ObRawExpr *expr = nullptr;
      OZ(expressions.lower(value, expr));
      if (value.kind == binding::ExpressionKind::Operation) {
        OZ(expr->formalize(session_info_));
      }
      if (i < width) {
        const auto &column = bound.projection[i];
        SelectItem item;
        item.expr_ = expr;
        OZ(lower_projection_names(column, bound.projection_templates, params_, item));
        OZ(set_select_item(item, !column.explicit_alias));
      }
      OZ(table->access_exprs_.push_back(expr));
    }
    OZ(ObOptimizerUtil::try_add_cast_to_select_list(allocator_, session_info_, params_.expr_factory_,
        table->column_cnt_, statement.is_set_distinct(), table->access_exprs_, &table->column_types_));
    OZ(estimate_values_table_stats(*table));
    ObString generated_name;
    if (OB_SUCC(ret) && !bound.set_values_name.empty()) {
      OZ(ob_write_string(*allocator_, syntax_text(bound.set_values_name), generated_name));
    }
    OZ(ObResolverUtils::create_values_table_query(session_info_, allocator_, params_.expr_factory_,
                                                 params_.query_ctx_, &statement, table, generated_name));
    if (OB_SUCC(ret) && !generated_name.empty()) {
      auto &last_id = params_.query_ctx_->subquery_count_;
      last_id = std::max(last_id, bound.set_values_id);
    }
  }
  return ret;
}

int ObSelectResolver::lower_bound_set(const binding::StatementBinding &bound,
                                      const binding::CatalogReader &catalog,
                                      const binding::OuterScope *outer,
                                      const binding::CteScope *ctes,
                                      const binding::CteDeclaration *cte)
{
  int ret = OB_SUCCESS;
  ObSelectStmt *statement = get_select_stmt();
  if (OB_ISNULL(statement)) {
    return OB_ERR_UNEXPECTED;
  }
  CK(!bound.recursive_set || (OB_NOT_NULL(cte) && bound.set_branches.size() == 2));
  const bool values = bound.values_count != 0;
  BoundExpressions expressions{catalog, *statement, params_, bound, *this, {}, outer, {}, ctes};
  if (values) {
    OZ(apply_select_options(bound.select_options));
    OZ(lower_bound_values(expressions));
  }
  ObSEArray<ObString, 4> column_names;
  for (size_t i = 0; OB_SUCC(ret) && i < bound.set_branches.size(); ++i) {
    const auto &branch = bound.set_branches[i];
    ObSelectResolver child(params_);
    child.set_current_level(current_level_);
    child.set_current_view_level(current_view_level_);
    child.set_view_ref_id(get_view_ref_id());
    child.set_in_set_query(true);
    child.set_is_left_child(i == 0);
    child.set_parent_namespace_resolver(get_parent_namespace_resolver());
    ObSelectStmt *query = child.create_stmt<ObSelectStmt>();
    CK(OB_NOT_NULL(query));
    OZ(child.resolve_outline_data_hints());
    if (bound.recursive_set && i == 1) {
      CK(cte->column_aliases.empty() || cte->column_aliases.size() == bound.projection.size());
      for (size_t pos = 0; OB_SUCC(ret) && pos < bound.projection.size(); ++pos) {
        const auto &text = cte->column_aliases.empty() ? bound.projection[pos].display_name
                                                      : cte->column_aliases[pos].name;
        ObString name;
        OZ(ob_write_string(*allocator_, syntax_text(text), name));
        OZ(column_names.push_back(name));
      }
      ObTableSchema *schema = nullptr;
      OZ(make_recursive_cte_schema(cte->name, *statement->get_set_query(0), column_names, schema));
      const binding::CteScope working{nullptr, ctes, schema};
      OZ(SMART_CALL(child.lower_bound_query(branch.query, catalog, false, outer, &working)));
      OZ(ObOptimizerUtil::try_add_cast_to_set_child_list(allocator_, session_info_,
          params_.expr_factory_, statement->is_set_distinct(),
          statement->get_set_query(), query, true, &column_names));
      OZ(statement->add_set_query(query));
    } else {
      OZ(SMART_CALL(child.lower_bound_query(branch.query, catalog, false, outer, ctes)));
      if (bound.recursive_set) {
        OZ(ObRawExprUtils::wrap_enum_set_for_stmt(*params_.expr_factory_, query, session_info_));
      }
      OZ(append_set_branch(*statement, *query, branch.pull_up));
    }
  }
  if (!values) {
    OZ(ObOptimizerUtil::gen_set_target_list(allocator_, session_info_, params_.expr_factory_, statement));
    OX(statement->set_recursive_union(bound.recursive_set));
    OX(statement->set_calc_found_rows(statement->get_set_query(0)->is_calc_found_rows()));
  }
  if (bound.recursive_set) {
    OZ(lower_bound_output_target(bound));
  }
  current_scope_ = T_ORDER_SCOPE;
  for (const auto &key : bound.order) {
    if (OB_FAIL(ret)) { break; }
    OrderItem item;
    OZ(expressions.lower_order(key, item));
    OZ(statement->add_order_item(item));
  }
  OZ(expressions.lower_limit());
  if (!values) {
    OZ(resolve_set_query_hint());
  }
  OZ(statement->formalize_stmt(session_info_));
  if (has_top_limit_) {
    OX(statement->set_has_top_limit(!bound.limit.empty()));
    has_top_limit_ = false;
  }
  if (OB_SUCC(ret) && values) {
    if (statement->is_set_distinct()) {
      statement->assign_distinct();
    } else {
      statement->assign_all();
    }
    statement->assign_set_all();
    statement->assign_set_op(ObSelectStmt::NONE);
  }
  return ret;
}

int ObDMLResolver::lower_bound_values_table(const binding::ValuesTableBinding &source,
                                           binding::BoundExpressions &expressions,
                                           uint64_t table_id, TableItem *&item)
{
  int ret = OB_SUCCESS;
  auto &stmt = expressions.stmt;
  ObValuesTableDef *table = nullptr;
  const size_t width = source.columns.size();
  CK(width > 0, source.cells.size() >= width);
  if (OB_SUCC(ret) && OB_ISNULL(item = stmt.create_table_item(*allocator_))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  }
  if (source.generated_name.empty()) {
    OZ(stmt.generate_values_table_name(*allocator_, item->table_name_));
  } else {
    OZ(ob_write_string(*allocator_, syntax_text(source.generated_name), item->table_name_));
    if (OB_SUCC(ret)) {
      auto &last_id = stmt.get_query_ctx()->subquery_count_;
      last_id = std::max(last_id, source.generated_id);
    }
  }
  if (OB_SUCC(ret)) {
    void *buffer = allocator_->alloc(sizeof(ObValuesTableDef));
    if (OB_ISNULL(buffer)) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else {
      table = new (buffer) ObValuesTableDef();
      table->column_cnt_ = width;
      item->table_id_ = table_id;
      item->alias_name_ = item->table_name_;
      item->type_ = TableItem::VALUES_TABLE;
      item->values_table_def_ = table;
    }
  }
  for (size_t i = 0; OB_SUCC(ret) && i < source.cells.size(); ++i) {
    ObRawExpr *cell = nullptr;
    OZ(expressions.lower(source.cells[i], cell));
    OZ(cell->formalize(session_info_));
    OZ(table->access_exprs_.push_back(cell));
  }
  for (size_t i = 0; OB_SUCC(ret) && i < width; ++i) {
    const auto &column = source.columns[i];
    CK(column.type_cell < source.cells.size());
    if (OB_SUCC(ret)) {
      ObRawExprResType type = table->access_exprs_.at(column.type_cell)->get_result_type();
      if (column.nullable) {
        type.unset_result_flag(NOT_NULL_FLAG);
      }
      if (source.cells.size() > width) {
        if (type.is_string_type()) {
          type.set_length(column.length);
        } else {
          type.set_precision(column.precision);
        }
      }
      OZ(table->column_types_.push_back(type));
    }
  }
  OZ(try_add_cast_to_values(table->column_types_, table->access_exprs_));
  OZ(compute_values_table_row_count(*table));
  OZ(estimate_values_table_stats(*table));
  OZ(stmt.add_table_item(session_info_, item));
  OZ(gen_values_table_column_items(table->column_cnt_, table->column_types_, *item));
  return ret;
}

int ObDMLResolver::lower_bound_generator(const ObString &alias, const ObString &name,
                                         ObRawExpr &argument, uint64_t table_id, TableItem *&item)
{
  int ret = OB_SUCCESS;
  ObSysFunRawExpr *generator = nullptr;
  ColumnItem *value_column = nullptr;
  ObString owned_name;
  OZ(ob_write_string(*allocator_, name, owned_name));
  OZ(params_.expr_factory_->create_raw_expr(T_FUN_SYS_GENERATOR, generator));
  OX(generator->set_func_name(owned_name));
  OZ(generator->init_param_exprs(1));
  OZ(generator->add_param_expr(&argument));
  OZ(generator->deduce_type(session_info_));
  if (OB_SUCC(ret) && OB_ISNULL(item = get_stmt()->create_table_item(*allocator_))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  }
  if (OB_SUCC(ret)) {
    item->table_name_ = alias;
    item->alias_name_ = alias;
    item->table_id_ = table_id;
    item->type_ = TableItem::FUNCTION_TABLE;
    item->function_table_expr_ = generator;
  }
  OZ(get_stmt()->add_table_item(session_info_, item));
  OZ(resolve_function_table_column_item(*item, generator->get_result_meta(), generator->get_accuracy(),
      ObString::make_string("COLUMN_VALUE"), OB_APP_MIN_COLUMN_ID, value_column));
  return ret;
}

int ObDMLResolver::lower_bound_unnest(const binding::UnnestSourceBinding &source,
                                     const ObString &table_name, uint64_t table_id,
                                     binding::BoundExpressions &expressions, TableItem *&item)
{
  int ret = OB_SUCCESS;
  for (const auto &column : source.columns) {
    if (OB_FAIL(ret)) { break; }
    ObRawExpr *argument = nullptr;
    ObString name;
    OZ(expressions.lower(column.argument, argument));
    CK(OB_NOT_NULL(argument));
    OZ(argument->deduce_type(session_info_));
    OZ(ob_write_string(*allocator_, syntax_text(column.name), name));
    if (OB_SUCC(ret) && OB_ISNULL(item)) {
      OZ(create_unnest_table(item, table_name, table_id));
    }
    OZ(item->json_table_def_->doc_exprs_.push_back(argument));
    OZ(add_unnest_column(*item, name));
  }
  return ret;
}

int ObDMLResolver::lower_bound_json_table(const binding::JsonTableSourceBinding &source,
                                         const ObString &alias, uint64_t table_id,
                                         binding::BoundExpressions &expressions, TableItem *&item)
{
  int ret = OB_SUCCESS;
  ObRawExpr *document = nullptr;
  OZ(expressions.lower(source.document, document));
  CK(OB_NOT_NULL(document));
  OZ(document->deduce_type(session_info_));
  if (OB_SUCC(ret)) {
    const auto layout = binding::bound_json_table_columns(*source.definition);
    OZ(materialize_json_table(*document, alias, table_id, binding::bound_json_table_path(*source.definition),
                               {layout.data(), layout.size()}, item));
  }
  return ret;
}

int ObDMLResolver::lower_bound_sources(binding::BoundExpressions &expressions, bool register_namespace)
{
  int ret = OB_SUCCESS;
  const auto &result = expressions.bound;
  const auto &catalog = expressions.catalog;
  const auto *ctes = expressions.ctes;
  ObDMLStmt &stmt = expressions.stmt;
  ObSEArray<uint64_t, 8> occurrence_ids;
  ObSEArray<TableItem *, 8> sources;
  for (size_t i = 0; OB_SUCC(ret) && i < result.sources.size(); ++i) {
    OZ(occurrence_ids.push_back(generate_table_id()));
    OZ(sources.push_back(nullptr));
  }
  for (const auto &source : result.sources) {
    if (OB_FAIL(ret)) { break; }
    CK(source.id < static_cast<size_t>(sources.count()));
    TableItem *item = nullptr;
    if (source.kind == binding::SourceKind::Table) {
      CK(source.table < result.relations.size());
      if (OB_SUCC(ret)) {
        const auto &relation = result.relations[source.table];
        const uint64_t table_id = occurrence_ids.at(source.id);
        if (relation.values_table_index != 0) {
          CK(relation.values_table_index <= result.value_tables.size());
          OZ(lower_bound_values_table(result.value_tables[relation.values_table_index - 1], expressions, table_id, item));
        } else if (relation.json_table_index != 0) {
          CK(relation.json_table_index <= result.json_tables.size());
          ObString alias;
          OZ(ob_write_string(*allocator_, syntax_text(relation.alias), alias));
          OZ(lower_bound_json_table(result.json_tables[relation.json_table_index - 1],
                                    alias, table_id, expressions, item));
        } else if (relation.unnest_index != 0) {
          CK(relation.unnest_index <= result.unnest_sources.size());
          ObString alias;
          OZ(ob_write_string(*allocator_, syntax_text(relation.alias), alias));
          OZ(lower_bound_unnest(result.unnest_sources[relation.unnest_index - 1],
                                alias, table_id, expressions, item));
        } else if (relation.generator_index != 0) {
          CK(relation.generator_index <= result.generators.size());
          ObString alias;
          ObRawExpr *argument = nullptr;
          OZ(ob_write_string(*allocator_, syntax_text(relation.alias), alias));
          if (OB_SUCC(ret)) {
            const auto &generator = result.generators[relation.generator_index - 1];
            OZ(expressions.lower(generator.argument, argument));
            CK(OB_NOT_NULL(argument));
            OZ(lower_bound_generator(alias, syntax_text(generator.name), *argument, table_id, item));
            if (OB_SUCC(ret) && generator.generated_id > 0) {
              auto &last_id = stmt.get_query_ctx()->subquery_count_;
              last_id = std::max(last_id, generator.generated_id);
            }
          }
        } else if (relation.view) {
          CK(relation.derived_index > 0, relation.derived_index <= result.derived.size());
          OZ(lower_bound_view_relation(relation, result.derived[relation.derived_index - 1].query,
                                      catalog, table_id, item));
        } else if (relation.derived_index != 0) {
          CK(relation.derived_index <= result.derived.size());
          if (relation.hybrid_search) {
            OZ(binding::enable_hybrid_search_rowid(*stmt.get_query_ctx()));
          }
          ObSelectStmt *query = nullptr;
          ObSEArray<ObExecParamRawExpr *, 4> lateral_parameters;
          const binding::OuterScope lateral_scope{expressions, lateral_parameters};
          OZ(lower_bound_query_relation(result.derived[relation.derived_index - 1],
                                        catalog, relation.lateral ? &lateral_scope : expressions.outer,
                                        ctes, nullptr, query, relation.lateral));
          ObString alias;
          OZ(ob_write_string(*allocator_, syntax_text(relation.alias), alias));
          OZ(resolve_generate_table_item(query, alias, item, table_id));
          if (OB_SUCC(ret) && relation.lateral) {
            item->type_ = TableItem::LATERAL_TABLE;
            OZ(item->exec_params_.assign(lateral_parameters));
          }
          if (OB_SUCC(ret) && relation.anonymous_id > 0) {
            auto &last_id = stmt.get_query_ctx()->anonymous_view_count_;
            last_id = std::max(last_id, relation.anonymous_id);
          }
          if (OB_SUCC(ret) && relation.hybrid_search) {
            stmt.get_query_ctx()->has_hybrid_search_ = true;
          }
        } else if (relation.cte_index != 0) {
          const TableItem *definition = ctes == nullptr ? nullptr
              : ctes->definition(relation.cte_level, relation.cte_index - 1);
          CK(OB_NOT_NULL(definition));
          OX(item = stmt.create_table_item(*allocator_));
          CK(OB_NOT_NULL(item));
          OZ(ob_write_string(*allocator_, syntax_text(relation.name), item->table_name_));
          OZ(ob_write_string(*allocator_, syntax_text(relation.alias), item->alias_name_));
          if (OB_SUCC(ret)) {
            item->table_id_ = table_id;
            item->type_ = TableItem::TEMP_TABLE;
            item->ref_query_ = definition->ref_query_;
            item->cte_type_ = definition->cte_type_;
            item->has_cte_column_aliases_ = definition->has_cte_column_aliases_;
            OZ(stmt.add_bound_table_item(*item));
          }
        } else if (relation.working_table) {
          const ObTableSchema *schema = ctes == nullptr ? nullptr : ctes->working_schema();
          CK(OB_NOT_NULL(schema));
          OX(item = stmt.create_table_item(*allocator_));
          CK(OB_NOT_NULL(item));
          OZ(ob_write_string(*allocator_, syntax_text(relation.database), item->database_name_));
          OZ(ob_write_string(*allocator_, syntax_text(relation.name), item->table_name_));
          OZ(ob_write_string(*allocator_, syntax_text(relation.alias), item->alias_name_));
          if (OB_SUCC(ret)) {
            item->table_id_ = table_id;
            item->ref_id_ = schema->get_table_id();
            item->table_type_ = schema->get_table_type();
            item->type_ = TableItem::CTE_TABLE;
            item->cte_type_ = TableItem::FAKE_CTE;
            item->is_recursive_union_fake_table_ = true;
            OZ(stmt.add_bound_table_item(*item));
          }
        } else {
          const ObTableSchema *schema = catalog.table_by_id(relation.id, source.table);
          CK(OB_NOT_NULL(schema));
          OZ(lower_bound_table(relation, *schema, table_id, stmt, item));
          if (!relation.index_hints.empty()) {
            OZ(lower_table_index_hints(*item, relation.index_hints));
          }
          if (!relation.partitions.names.empty()) {
            OZ(binding::lower_partitions(relation.partitions, *schema, *allocator_,
                                         item->part_ids_, item->part_names_));
          }
          if (relation.sampling.status != binding::SamplingStatus::Absent) {
            OZ(lower_sampling(relation.sampling, *item));
          }
        }
        if (!relation.snapshot.empty()) {
          ObRawExpr *snapshot = nullptr;
          CK(OB_NOT_NULL(item));
          OZ(expressions.lower(relation.snapshot[0], snapshot));
          CK(OB_NOT_NULL(snapshot));
          OZ(lower_snapshot(*snapshot, *item));
          if (OB_SUCC(ret) && (relation.view || relation.derived_index != 0)) {
            OZ(set_snapshot_info_for_view(item->ref_query_, item));
            OX(item->snapshot_query_expr_ = nullptr);
            OX(item->snapshot_query_type_ = TableItem::NOT_USING);
          }
        }
      }
    } else {
      ResolverJoinInfo compatibility;
      OX(compatibility.table_id_ = occurrence_ids.at(source.id));
      OZ(lower_join(source, compatibility.table_id_, sources, expressions, item,
                    register_namespace ? &compatibility : nullptr));
      if (register_namespace) {
        OZ(join_infos_.push_back(compatibility));
      }
    }
    OX(sources.at(source.id) = item);
  }
  for (const size_t root : result.from) {
    if (OB_FAIL(ret)) { break; }
    CK(root < static_cast<size_t>(sources.count()));
    TableItem *item = OB_SUCC(ret) ? sources.at(root) : nullptr;
    CK(OB_NOT_NULL(item));
    if (OB_SUCC(ret) && item->is_joined_table()) {
      OZ(stmt.add_joined_table(static_cast<JoinedTable *>(item)));
    }
    OZ(stmt.add_from_item(item->table_id_, item->is_joined_table()));
    if (register_namespace) {
      // Duplicate-key assignments can reference source columns outside the projection.
      OZ(column_namespace_checker_.add_reference_table(item));
    }
  }
  return ret;
}

int ObDMLResolver::lower_bound_common_tables(const binding::StatementBinding &result,
                                             const binding::CatalogReader &catalog,
                                             const binding::OuterScope *outer,
                                             const binding::CteScope &local_ctes,
                                             ObDMLStmt &stmt)
{
  int ret = OB_SUCCESS;
  const binding::CteScope *ctes = local_ctes.parent;
  for (const auto &definition : result.common_tables) {
    if (OB_FAIL(ret)) { break; }
    ObSelectStmt *query = nullptr;
    const ObString name = syntax_text(definition.name);
    OZ(lower_bound_query_relation(definition.query, catalog, outer, ctes, &name, query));
    TableItem *item = nullptr;
    OX(item = stmt.create_table_item(*allocator_));
    CK(OB_NOT_NULL(item));
    OZ(ob_write_string(*allocator_, name, item->table_name_));
    if (OB_SUCC(ret)) {
      item->alias_name_ = item->table_name_;
      item->ref_query_ = query;
      item->table_id_ = generate_table_id();
      item->type_ = TableItem::GENERATED_TABLE;
      item->cte_type_ = query->is_recursive_union() ? TableItem::RECURSIVE_CTE : TableItem::NORMAL_CTE;
      item->has_cte_column_aliases_ = !definition.query.column_aliases.empty();
      OZ(stmt.add_cte_definition(item));
    }
    ctes = &local_ctes;
  }
  return ret;
}

int ObDMLResolver::lower_write_sources(const binding::StatementBinding &bound,
                                      const binding::CatalogReader &catalog,
                                      ObIArray<ObRawExpr *> &coalesced)
{
  int ret = OB_SUCCESS;
  auto *stmt = get_stmt();
  CK(OB_NOT_NULL(stmt));
  if (OB_SUCC(ret)) {
    const binding::CteScope local{&stmt->get_cte_definitions(), nullptr};
    OZ(lower_bound_common_tables(bound, catalog, nullptr, local, *stmt));
    binding::BoundExpressions expressions{catalog, *stmt, params_, bound, *this, {}, nullptr, {},
                                          bound.common_tables.empty() ? nullptr : &local};
    OZ(lower_bound_sources(expressions, true));
    OZ(append(coalesced, expressions.coalesced));
  }
  return ret;
}

int ObSelectResolver::lower_bound_query(const binding::StatementBinding &result,
                                        const binding::CatalogReader &catalog,
                                        bool insert_source, const binding::OuterScope *outer,
                                        const binding::CteScope *ctes,
                                        const binding::CteDeclaration *cte,
                                        binding::InsertSelectUpdate *insert_update)
{
  int ret = OB_SUCCESS;
  ObSelectStmt *select_stmt = get_select_stmt();
  if (OB_ISNULL(select_stmt)) {
    return OB_ERR_UNEXPECTED;
  }
  select_stmt->assign_set_op(ObSelectStmt::NONE);
  select_stmt->assign_all();
  const bool grouped = result.has_aggregate || !result.grouping.empty();
  const bool strict_group = grouped && is_only_full_group_by_on(session_info_->get_sql_mode());
  const bool has_bound_hints =
      !result.query_block_name.empty() || !result.query_hints.empty() || result.enable_hidden_rowid;
  if (strict_group) {
    OZ(standard_group_checker_.init(select_stmt, session_info_, params_.schema_checker_));
  }
  if (result.set_operator == peg::SetOperator::None) {
    if (!has_bound_hints) {
      OZ(resolve_hints({}));
    }
  } else {
    OZ(set_stmt_set_type(select_stmt, result.set_operator));
    if (!result.recursive_set) {
      OZ(lower_bound_output_target(result));
    }
  }
  const binding::CteScope local_ctes{&select_stmt->get_cte_definitions(), ctes};
  OZ(lower_bound_common_tables(result, catalog, outer, local_ctes, *select_stmt));
  if (!result.common_tables.empty()) {
    ctes = &local_ctes;
  }
  if (result.set_operator != peg::SetOperator::None) {
    OZ(lower_bound_set(result, catalog, outer, ctes, cte));
    return ret;
  }
  OZ(apply_select_options(result.select_options));
  if (OB_SUCC(ret) && has_bound_hints) {
    auto &query_hint = select_stmt->get_query_ctx()->get_query_hint_for_update();
    if (!query_hint.has_outline_data() && !query_hint.has_user_def_outline()) {
      ObGlobalHint global;
      ObSEArray<ObHint*, 8> hints;
      for (const auto &bound : result.query_hints) {
        if (OB_FAIL(ret)) { break; }
        if (bound.is_timeout) {
          global.merge_query_timeout_hint(bound.timeout);
        } else {
          ObOptHint *hint = nullptr;
          OZ(lower_access_path_hint(bound.access_path, hint));
          OZ(hints.push_back(hint));
        }
      }
      OZ(query_hint.get_global_hint().merge_global_hint(global));
      if (result.enable_hidden_rowid) {
        OZ(binding::enable_hybrid_search_rowid(*select_stmt->get_query_ctx()));
      }
      OZ(query_hint.append_hints(select_stmt->get_stmt_id(), hints));
    }
    ObString name;
    if (!result.query_block_name.empty()) {
      OZ(ob_write_string(*allocator_, syntax_text(result.query_block_name), name));
    }
    OZ(query_hint.set_stmt_id_map_info(*select_stmt, name));
  }
  BoundExpressions expressions{catalog, *select_stmt, params_, result, *this, {}, outer, {}, ctes};
  OZ(lower_bound_sources(expressions, insert_source));
  OZ(expressions.predicates(result.filter, select_stmt->get_condition_exprs(), T_WHERE_SCOPE));
  CK(result.named_window_column_count <= result.operands.size());
  for (size_t i = 0; OB_SUCC(ret) && i < result.named_window_column_count; ++i) {
    ObRawExpr *column = nullptr;
    OZ(expressions.lower(result.operands[i], column));
  }
  current_scope_ = T_FIELD_LIST_SCOPE;
  if (!result.grouping.empty() && result.grouping[0].rollup) {
    expr_resv_ctx_.set_new_scope();
  }
  bool formalize_projections = false;
  for (const auto &column : result.projection) {
    if (OB_FAIL(ret)) { break; }
    SelectItem item;
    OZ(expressions.lower(column.expression, item.expr_));
    OZ(expressions.resolve_matches(item.expr_, T_FIELD_LIST_SCOPE));
    if (column.expression.kind == binding::ExpressionKind::Operation
        || column.expression.kind == binding::ExpressionKind::Subquery
        || column.expression.kind == binding::ExpressionKind::Window) {
      OZ(expressions.share(item.expr_));
      formalize_projections = true;
    }
    OZ(lower_projection_names(column, result.projection_templates, params_, item));
    if (OB_SUCC(ret) && column.from_star
        && column.expression.kind == binding::ExpressionKind::Column) {
      const auto &expression = column.expression;
      CK(expression.relation < static_cast<size_t>(select_stmt->get_table_size()));
      const TableItem *table = OB_SUCC(ret) ? select_stmt->get_table_item(expression.relation) : nullptr;
      CK(OB_NOT_NULL(table));
      if (OB_SUCC(ret) && (table->is_generated_table() || table->is_temp_table())) {
        CK(OB_NOT_NULL(table->ref_query_));
        CK(expression.integer < static_cast<uint64_t>(table->ref_query_->get_select_item_size()));
        OX(inherit_projection_template(table->ref_query_->get_select_item(expression.integer), item));
      }
    }
    OZ(set_select_item(item, !column.explicit_alias));
    if (strict_group) {
      OZ(standard_group_checker_.add_unsettled_expr(item.expr_));
    }
    OZ(item.expr_->fast_check_status());
  }
  for (const auto &group : result.grouping) {
    if (OB_FAIL(ret)) { break; }
    if (group.present) {
      set_has_group_by_clause();
      current_scope_ = T_GROUP_SCOPE;
      ObSEArray<OrderItem, 4> group_order;
      for (const auto &key : group.keys) {
        if (OB_FAIL(ret)) { break; }
        OrderItem item;
        OZ(expressions.lower_order(key, item, T_GROUP_SCOPE));
        OZ((group.rollup ? select_stmt->get_rollup_exprs()
                         : select_stmt->get_group_exprs()).push_back(item.expr_));
        if (strict_group) {
          OZ(standard_group_checker_.add_group_by_expr(item.expr_));
        }
        if (group.explicit_direction) {
          OZ(group_order.push_back(item));
        }
      }
      if (group.explicit_direction) {
        OZ(apply_group_ordering(*select_stmt, group_order));
      }
    }
    for (const auto &warning : group.warnings) {
      if (OB_FAIL(ret)) { break; }
      const ObString name = syntax_text(warning.column);
      const ObString scope = ObString::make_string(get_scope_name(binding_column_scope(warning.scope)));
      LOG_USER_WARN(OB_NON_UNIQ_ERROR, name.length(), name.ptr(), scope.length(), scope.ptr());
    }
    if (!group.having.empty()) {
      current_scope_ = T_HAVING_SCOPE;
      OZ(expressions.predicates(group.having, select_stmt->get_having_exprs(), T_HAVING_SCOPE));
    }
  }
  if (!result.order.empty()) {
    current_scope_ = T_ORDER_SCOPE;
    select_stmt->get_order_items().reset();
  }
  for (const auto &key : result.order) {
    if (OB_FAIL(ret)) { break; }
    OrderItem item;
    OZ(expressions.lower_order(key, item));
    if (key.expression.kind != binding::ExpressionKind::OutputColumn) {
      OZ(resolve_shared_order_item(item, select_stmt));
    }
    if (strict_group) {
      OZ(standard_group_checker_.add_unsettled_expr(item.expr_));
    }
    OZ(select_stmt->add_order_item(item));
  }
  if (OB_SUCC(ret) && result.approximate.enabled) {
    for (int64_t i = 0; OB_SUCC(ret) && i < select_stmt->get_order_item_size(); ++i) {
      OZ(select_stmt->get_order_item(i).expr_->formalize(session_info_));
    }
    OZ(resolve_approx_clause(&result.approximate.sort));
  }
  OZ(expressions.lower_limit());
  if (OB_SUCC(ret) && result.approximate.enabled) {
    OZ(apply_vector_index_params(result.approximate.options));
  }
  if (has_top_limit_) {
    OX(select_stmt->set_has_top_limit(!result.limit.empty()));
    has_top_limit_ = false;
  }
  OZ(lower_bound_output_target(result));
  OZ(apply_query_lock(result.query_lock));
  if (OB_SUCC(ret) && select_stmt->has_for_update()) {
    bool has_snapshot = false;
    OZ(check_stmt_has_snapshot_query(select_stmt, true, has_snapshot));
    if (OB_SUCC(ret) && has_snapshot) {
      ret = OB_ERR_SNAPSHOT_QUERY_WITH_UPDATE;
    }
  }
  if (grouped) {
    OZ(select_stmt->formalize_stmt(session_info_));
    OZ(check_group_by());
  } else if (formalize_projections) {
    for (size_t i = 0; OB_SUCC(ret) && i < result.projection.size(); ++i) {
      if (result.projection[i].expression.kind == binding::ExpressionKind::Operation
          || result.projection[i].expression.kind == binding::ExpressionKind::Subquery
          || result.projection[i].expression.kind == binding::ExpressionKind::Window) {
        OZ(select_stmt->get_select_item(i).expr_->formalize(session_info_));
      }
    }
  }
  if (!grouped) {
    if (!result.approximate.enabled) {
      for (size_t i = 0; OB_SUCC(ret) && i < result.order.size(); ++i) {
        // An output reference shares the projection, whose implicit casts are already installed.
        if (result.order[i].expression.kind != binding::ExpressionKind::OutputColumn) {
          OZ(select_stmt->get_order_items().at(i).expr_->formalize(session_info_));
        }
      }
    }
    OZ(select_stmt->formalize_stmt(session_info_, false));
  }
  if (!result.windows.empty()) {
    OZ(check_window_exprs());
  }
  if (OB_SUCC(ret) && insert_update != nullptr && !result.insert_source.empty()) {
    for (const auto &column : result.insert_source[0].query_columns) {
      ObRawExpr *expr = nullptr;
      OZ(expressions.lower(column, expr));
      OZ(insert_update->columns.push_back(expr));
      if (OB_FAIL(ret)) { break; }
    }
  }
  return ret;
}

int ObSelectResolver::try_bind_query(const peg::Node &parse_tree, bool &handled,
                                    binding::InsertSelectUpdate *insert_update)
{
  int ret = OB_SUCCESS;
  handled = false;
  // INSERT SELECT has a separate source namespace with no outer tables.
  const bool insert_source = upper_insert_resolver_ != nullptr;
  const bool stored_view = params_.is_in_view_ && !params_.is_in_sys_view_
      && get_view_ref_id() != OB_INVALID_ID && session_info_ != nullptr
      && !session_info_->is_table_name_hidden();
  if (OB_SUCC(ret) && (has_top_limit_ || insert_source || stored_view || is_hybrid_search_subquery_
                      || params_.is_from_create_table_ || params_.is_from_create_view_)
      && binding::is_candidate(parse_tree, params_, insert_source, is_hybrid_search_subquery_)) {
    ObSEArray<const ObTableSchema *, 4> schemas;
    const binding::TableRequest creating_view = params_.is_from_create_view_
        ? binding::TableRequest{sql_bytes(get_view_db_name()), sql_bytes(get_view_name())}
        : binding::TableRequest{};
    const bool allow_views = (!params_.is_from_create_view_ || !creating_view.name.empty()) && !params_.is_in_view_
        && !session_info_->is_table_name_hidden();
    bool hidden_rowid = false;
    if (is_hybrid_search_subquery_) {
      OZ(get_stmt()->get_query_ctx()->get_global_hint().opt_params_.has_enable_opt_param(
          ObOptParamHint::OptParamType::HIDDEN_COLUMN_VISIBLE, hidden_rowid));
    }
    binding::CatalogReader catalog(params_, schemas, binding::CatalogUse::Query, allow_views, hidden_rowid);
    binding::StatementBinding result;
    ObSEArray<binding::ValuesTargetColumn, 4> values_target;
    const auto operation = peg::query_set_operator(parse_tree);
    if (insert_source && !is_prepare_stage_
        && (operation == peg::SetOperator::Union || operation == peg::SetOperator::UnionAll)) {
      const ObInsertStmt *insert = upper_insert_resolver_->get_insert_stmt();
      CK(OB_NOT_NULL(insert));
      if (OB_SUCC(ret)) {
        const auto &target = insert->get_insert_table_info();
        for (int64_t i = 0; OB_SUCC(ret) && i < target.values_desc_.count(); ++i) {
          const auto *value = target.values_desc_.at(i);
          const bool generated = value != nullptr && value->is_generated_column();
          ObString table_name;
          ObString column_name;
          if (generated) {
            const auto *column = insert->get_column_item_by_id(target.table_id_, value->get_column_id());
            if (column != nullptr && column->expr_ != nullptr) {
              table_name = column->expr_->get_table_name();
              column_name = column->expr_->get_column_name();
            }
          }
          OZ(values_target.push_back(binding::ValuesTargetColumn{
              sql_bytes(table_name), sql_bytes(column_name), generated}));
        }
      }
    }
    OZ(binding::bind(parse_tree, params_, false, catalog, result,
        rust::Slice<const binding::ValuesTargetColumn>(
            values_target.get_data(), static_cast<size_t>(values_target.count())),
        insert_update, has_calc_found_rows_, creating_view, is_hybrid_search_subquery_));
    if (OB_FAIL(ret)) {
      return ret;
    }
    if (result.diagnostic.status == binding::BindStatus::Bound) {
      handled = true;
      OZ(lower_bound_query(result, catalog, insert_source, nullptr, nullptr, nullptr, insert_update));
      if (OB_SUCC(ret) && insert_update != nullptr && !result.insert_source.empty()) {
        insert_update->binding.emplace(std::move(result));
      }
    } else if (result.diagnostic.status != binding::BindStatus::Unsupported && !is_hybrid_search_subquery_) {
      return binding::report_error(result.diagnostic);
    }
  }
  return ret;
}

int ObSelectResolver::resolve_normal_query(const peg::Node &parse_tree)
{
  int ret = OB_SUCCESS;
  // used to record name win expr count
  int64_t count_name_win_expr = 0;
  const peg::Node *group_by = nullptr;
  const peg::Node *having = nullptr;
  ObSelectStmt *select_stmt = get_select_stmt();
  bool has_rollup = false;
  CK(OB_NOT_NULL(select_stmt),
     OB_NOT_NULL(session_info_),
     OB_NOT_NULL(select_stmt->get_query_ctx()));

  /**
   * @muhang.zb
   * Define a cte, regardless of whether it is ultimately used in the main clause, it must be parsed
   */
  OZ( resolve_with_clause(parse_tree) );

  /* normal select */
  if (OB_SUCC(ret)) {
    select_stmt->assign_set_op(ObSelectStmt::NONE);
  }
  OZ( resolve_query_options(peg::query_options(parse_tree)) );
  if (OB_SUCC(ret) && is_only_full_group_by_on(session_info_->get_sql_mode())) {
    OZ( standard_group_checker_.init(select_stmt, session_info_, params_.schema_checker_) );
  }
  if (OB_SUCC(ret)) {
    group_by = peg::query_has_grouping(parse_tree) ? &peg::query_grouping(parse_tree) : nullptr;
    having = peg::query_has_having(parse_tree) ? &peg::query_having(parse_tree) : nullptr;
  }
  if (OB_SUCC(ret) && OB_NOT_NULL(group_by)) {
    set_has_group_by_clause();
    has_rollup = peg::grouping_with_rollup(*group_by);
  }
  OZ( resolve_hints(peg::query_hints(parse_tree)) );
  /* resolve from clause */
  OZ( resolve_from_clause(peg::query_sources(parse_tree)) );
  /* resolve where clause */
  OZ( resolve_where_clause((peg::query_has_filter(parse_tree) ? &peg::query_filter(parse_tree) : nullptr)) );

  if (OB_SUCC(ret)) {
    /* resolve named window clause */
    OZ( resolve_named_windows_clause(peg::query_windows(parse_tree)) );
  }
  /* resolve select clause */
    // mysql resolve: from->where->select_item->group by->having->order by
  count_name_win_expr = select_stmt->get_window_func_count();
  if (has_rollup) {
    expr_resv_ctx_.set_new_scope();
  }
  OZ( resolve_field_list(peg::query_projection(parse_tree)));

  /* resolve group by clause */
  OZ( resolve_group_clause(group_by) );

  /* resolve having clause */
  OZ( resolve_having_clause(having) );

  OZ( resolve_order_clause(peg::query_order(parse_tree)) );
  if (OB_SUCC(ret) && peg::query_approximate(parse_tree)) {
    OZ(resolve_approx_clause());
  }
  OZ( resolve_limit_clause((peg::query_has_limit(parse_tree) ? &peg::query_limit(parse_tree) : nullptr)) );
  if (OB_SUCC(ret) && !peg::query_vector_parameters(parse_tree).empty()) {
    OZ(apply_vector_index_params(binding::bind_vector_query_options(parse_tree)));
  }
  OZ( resolve_into_clause(parse_tree) );
  if (OB_SUCC(ret) && peg::query_has_lock(parse_tree)) {
    OZ(apply_query_lock(binding::bind_query_lock(parse_tree)));
  }

  if (OB_SUCC(ret)) {
    bool has_snapshot_query = false;
    //select for update requires that no snapshot query related attributes appear anywhere in stmt
    if (select_stmt->has_for_update() &&
        OB_FAIL(check_stmt_has_snapshot_query(select_stmt, true, has_snapshot_query))) {
    } else if (has_snapshot_query) {
      ret = OB_ERR_SNAPSHOT_QUERY_WITH_UPDATE;
    }
  }

  if (OB_SUCC(ret) && has_top_limit_) {
    has_top_limit_ = false;
    select_stmt->set_has_top_limit(peg::query_has_limit(parse_tree));
  }

  //bug:
  // Due to support for name window in mysql mode, it is necessary to parse the name window in advance and save it, then parse the expression of the referenced win expr, current implementation
  // The way is saved in select stmt, but after all parsing is done, those name window's corresponding win_expr are not removed, leading to issues with the generated plan
  // Therefore, here after parsing all parts of stmt, we need to remove unused name win expr from stmt based on the previously recorded count of name winexpr
  if (OB_SUCC(ret) && count_name_win_expr > 0) {
    ObSEArray<ObWinFunRawExpr*, 4> new_win_func_exprs;
    for (int64_t i = count_name_win_expr;
          OB_SUCC(ret) && i < select_stmt->get_window_func_count();
          ++i) {
      if (OB_FAIL(new_win_func_exprs.push_back(select_stmt->get_window_func_expr(i)))) {
      } else {/*do nothing*/}
    }
    if (OB_SUCC(ret)) {
      if (OB_FAIL(select_stmt->get_window_func_exprs().assign(new_win_func_exprs))) {
      } else { /*do nothing*/ }
    }
  }

  OZ( select_stmt->formalize_stmt(session_info_) );

  if (OB_SUCC(ret) && has_nested_aggr_) {
    if (OB_FAIL(check_aggr_in_select_scope(select_stmt))) {
    } else if (OB_FAIL(check_and_mark_aggr_in_having_scope(select_stmt))) {
    } else if (OB_FAIL(mark_aggr_in_select_scope(select_stmt))) {
    } else if (OB_FAIL(mark_aggr_in_order_by_scope(select_stmt))) {
    }
  }
  // Unify the only full group by validation for expressions at this layer to avoidscattered the logic of checks
  OZ( check_group_by() );
  OZ( check_window_exprs() );
  OZ( check_unsupported_operation_in_recursive_branch() );
  if (OB_SUCC(ret)) {
    //for topk, here we need to indicate whether the select statement meets the requirements for using approximate computation, has group by, has order by and has limit
    // and used the topk hint and is not a select for update statement, and from base table and does not need calc found rows.
    // Query statement does not contain distinct and query does not involve subqueries
    // Due to the fetch clause utilizing limit design, while considering the need to support percentage and with ties functionality, therefore here the allocation of topn needs to consider this scenario
    if (select_stmt->get_query_ctx()->get_global_hint().is_topk_specified()
        && (1 == select_stmt->get_from_item_size() && !select_stmt->get_from_item(0).is_joined_)
        && (!select_stmt->is_calc_found_rows())
        && select_stmt->get_group_expr_size() > 0
        && !select_stmt->has_rollup()
        && select_stmt->get_window_func_exprs().empty()
        && select_stmt->has_order_by()
        && !select_stmt->has_select_into()
        && (select_stmt->has_limit() && !select_stmt->is_fetch_with_ties() &&
            select_stmt->get_limit_percent_expr() == NULL)
        && (!select_stmt->has_distinct())
        && (!select_stmt->has_subquery())) {
      const FromItem from_item = select_stmt->get_from_item(0);
      TableItem *table_item = select_stmt->get_table_item_by_id(from_item.table_id_);
      if (OB_ISNULL(table_item)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (table_item->is_basic_table() && (!table_item->for_update_)) {
        select_stmt->set_match_topk(true);
      } else {
        select_stmt->set_match_topk(false);
      }
    }
  }
  // rowscn pseudo-column cannot be used in snapshot query and view
  if (OB_SUCC(ret)) {
    bool has_ora_rowscn = false;
    const common::ObIArray<SelectItem> &items = select_stmt->get_select_items();
    for (int64_t i = 0; i < items.count(); i++) {
      const SelectItem item = items.at(i);
      if (nullptr != item.expr_
          && (item.expr_->has_flag(IS_ORA_ROWSCN_EXPR)
              || item.expr_->has_flag(CNT_ORA_ROWSCN_EXPR))) {
        has_ora_rowscn = true;
      }
    }

    if (has_ora_rowscn) {
      bool has_snapshot_query = false;
      if (OB_FAIL(check_stmt_has_snapshot_query(select_stmt, false, has_snapshot_query))) {
      } else if (has_snapshot_query) {
        ret = OB_NOT_SUPPORTED;
        LOG_USER_ERROR(OB_NOT_SUPPORTED, "rowscn used with snapshot query");
      }
    }
  }

  return ret;
}

int ObSelectResolver::resolve(const peg::Node &parse_tree)
{
  return resolve(parse_tree, nullptr);
}

int ObSelectResolver::resolve(const peg::Node &parse_tree, binding::InsertSelectUpdate *insert_update)
{
  int ret = OB_SUCCESS;
  ObSelectStmt *select_stmt = NULL;
  bool is_stack_overflow = false;
  const int64_t check_try_times = 32;
  if (OB_UNLIKELY((OB_SUCCESS != (ret = TRY_CHECK_MEM_STATUS(check_try_times))))) {
  } else if (!binding::approximate_query_has_valid_shape(parse_tree)) {
    ret = OB_INVALID_ARGUMENT;
    LOG_USER_ERROR(OB_INVALID_ARGUMENT, "APPROX requires a simple table query with ORDER BY and LIMIT");
  } else if (NULL == (select_stmt = create_stmt<ObSelectStmt>())) {
    ret = OB_SQL_RESOLVER_NO_MEMORY;
    LOG_WARN("failed to create select stmt");
  } else if (OB_FAIL(check_stack_overflow(is_stack_overflow))) {
  } else if (OB_UNLIKELY(is_stack_overflow)) {
    ret = OB_SIZE_OVERFLOW;
  } else {
    {
      
    }
    /* -----------------------------------------------------------------
     * The later resolve may need some information resolved by the former one,
     * so please follow the resolving orders:
     *
     * 0. with clause
     * 1. set clause
     * 2. from clause
     * 3. start with clause
     * 4. connect by clause
     * 5. where clause
     * 6. select clause
     * 7. group by clause
     * 8. having clause
     * 9. order by clause
     * 10.limit clause
     * 11.fetch clause
     * -----------------------------------------------------------------
     */

    bool bound = false;
    // resolve outline data hint first
    if (OB_FAIL(resolve_outline_data_hints())) {
    } else if (OB_FAIL(try_bind_query(parse_tree, bound, insert_update))) {
    } else if (bound) {
    } else if (peg::query_set_operator(parse_tree) != peg::SetOperator::None) {
      /* resolve set clause */
      if (OB_FAIL(SMART_CALL(resolve_set_query(parse_tree)))) {
      }
    } else {
      if (OB_FAIL(SMART_CALL(resolve_normal_query(parse_tree)))) {
      }
    }
  }
  if (OB_SUCC(ret) && !cte_ctx_.has_cte_param_list_) {
    cte_ctx_.cte_col_names_.reuse();
    for (int64_t i = 0; OB_SUCC(ret) && i < select_stmt->get_select_item_size(); i++) {
      if (OB_FAIL(cte_ctx_.cte_col_names_.push_back(select_stmt->get_select_item(i).alias_name_))) {
      }
    }
  }

  return ret;
}

int ObSelectResolver::resolve_query_options(rust::Slice<const peg::Node> options)
{
  const auto bound = binding::bind_query_options(options, has_calc_found_rows_);
  if (bound.status != binding::BindStatus::Bound) {
    return report_select_options_error(bound.status);
  }
  return apply_select_options(bound.options);
}

int ObSelectResolver::apply_select_options(const binding::SelectOptionsBinding &options)
{
  int ret = OB_SUCCESS;
  ObSelectStmt *select_stmt = get_select_stmt();
  if (OB_ISNULL(select_stmt)) {
    ret = OB_NOT_INIT;
  } else {
    if (options.straight_join) {
      select_stmt->set_select_straight_join(true);
    }
    if (options.calc_found_rows) {
      has_calc_found_rows_ = false;
      select_stmt->set_calc_found_rows(true);
    }
    if (options.distinct) {
      select_stmt->assign_distinct();
    } else {
      select_stmt->assign_all();
    }
  }
  return ret;
}

int ObSelectResolver::apply_query_lock(const binding::QueryLockBinding &lock)
{
  using Mode = binding::QueryLockMode;
  switch (lock.mode) {
    case Mode::Absent:
      return OB_SUCCESS;
    case Mode::Wait:
    case Mode::SkipLocked: {
      auto *statement = get_select_stmt();
      return statement == nullptr ? OB_ERR_UNEXPECTED
          : set_for_update_mysql(*statement, lock.wait_us, lock.mode == Mode::SkipLocked);
    }
    case Mode::InvalidFraction:
      LOG_USER_ERROR(OB_INVALID_ARGUMENT, "extract usec from string");
      return OB_INVALID_ARGUMENT;
    case Mode::DurationOverflow:
      _LOG_USER_MSG(USER_ERROR, OB_INVALID_ARGUMENT, "WAIT duration exceeds the supported range");
      return OB_INVALID_ARGUMENT;
  }
  return OB_ERR_UNEXPECTED;
}

int ObSelectResolver::set_for_update_mysql(ObSelectStmt &stmt, const int64_t wait_us, bool skip_locked)
{
  int ret = OB_SUCCESS;
  TableItem *table_item = NULL;
  if (stmt.has_vec_approx()) {
    ret = OB_NOT_SUPPORTED;
    LOG_USER_ERROR(OB_NOT_SUPPORTED, "FOR UPDATE with APPROXIMATE vector search is");
  }
  for (int64_t idx = 0; OB_SUCC(ret) && idx < stmt.get_table_size(); ++idx) {
    if (OB_ISNULL(table_item = stmt.get_table_item(idx))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (table_item->is_basic_table()) {
      table_item->for_update_ = true;
      table_item->for_update_wait_us_ = wait_us;
      table_item->skip_locked_ = skip_locked;
    }
  }
  return ret;
}

int ObSelectResolver::resolve_order_item_by_pos(int64_t pos, OrderItem &order_item, ObSelectStmt *select_stmt)
{
  int ret = OB_SUCCESS;
  if (pos <= 0 || pos > select_stmt->get_select_item_size()) {
    // for SELECT statement, we need to make sure the column positions are valid
    ret = OB_ERR_BAD_FIELD_ERROR;
    char buff[OB_MAX_ERROR_MSG_LEN];
    snprintf(buff, OB_MAX_ERROR_MSG_LEN, "%d", static_cast<int32_t>(pos));
    ObString scope_name = ObString::make_string(get_scope_name(current_scope_));
    LOG_USER_ERROR(OB_ERR_BAD_FIELD_ERROR, (int)strlen(buff), buff, scope_name.length(), scope_name.ptr());
  } else {
    // create expression
    const SelectItem &select_item = select_stmt->get_select_item(pos - 1);
    order_item.expr_ = select_item.expr_;
  }
  return ret;
}

int ObSelectResolver::resolve_order_item(const peg::Node &sort_node, OrderItem &order_item)
{
  int ret = OB_SUCCESS;
  ObSelectStmt *select_stmt = NULL;
  const peg::Node *expression = &peg::sort_expression(sort_node);
  while (expression->kind() == peg::NodeKind::Parenthesized) {
    expression = &peg::parenthesized_expression(*expression);
  }
  const auto &syntax = *expression;
  if (OB_ISNULL(select_stmt = get_select_stmt())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(ObResolverUtils::set_direction_by_mode(sort_node, order_item))) {
  } else if (OB_UNLIKELY(syntax.kind() == peg::NodeKind::Int)) {
    // The order-by item is specified using column position
    // ie. ORDER BY 1 DESC
    int32_t pos = static_cast<int32_t>(peg::integer_literal_value(syntax));
    if (OB_FAIL(resolve_order_item_by_pos(pos, order_item, select_stmt))) {
    }
  } else if (params_.is_prepare_protocol_
             && !params_.is_prepare_stage_
             && syntax.kind() == peg::NodeKind::Parameter) {
    ObRawExpr *null_expr = NULL;
    if (OB_ISNULL(params_.expr_factory_)) {
      ret = OB_ERR_UNEXPECTED;
      LOG_WARN("params is invalid", K(params_.expr_factory_));
    } else if (OB_FAIL(ObRawExprUtils::build_null_expr(*params_.expr_factory_, null_expr))) {
    } else {
      order_item.expr_ = null_expr;
    }
  } else if (syntax.kind() == peg::NodeKind::Parameter && !params_.is_prepare_protocol_) {
    ret = OB_ERR_PARSE_SQL;
  } else {
    if (OB_FAIL(resolve_sql_expr(syntax, order_item.expr_))) {
    } else if (OB_FAIL(resolve_shared_order_item(order_item, select_stmt))) {
    } else { }
  }
  if (OB_SUCC(ret) && is_only_full_group_by_on(session_info_->get_sql_mode())) {
    if (OB_FAIL(standard_group_checker_.add_unsettled_expr(order_item.expr_))) {
    }
  }

  if (OB_SUCC(ret) && OB_NOT_NULL(order_item.expr_) && order_item.expr_->has_flag(CNT_ASSIGN_EXPR)) {
    LOG_USER_WARN(OB_ERR_DEPRECATED_SYNTAX, "Setting user variables within expressions",
      "SET variable=expression, ... or SELECT expression(s) INTO variables(s)");
  }
  return ret;
}

int ObSelectResolver::resolve_field_list(rust::Slice<const peg::Node> projections)
{
  int ret = OB_SUCCESS;
  bool is_bald_star = false;
  ObSelectStmt *select_stmt = NULL;
  ObExecContext *exec_ctx = NULL;
  //LOG_INFO("resolve_select_1", "usec", ObSQLUtils::get_usec());
  current_scope_ = T_FIELD_LIST_SCOPE;
  if (OB_ISNULL(session_info_) || OB_ISNULL(select_stmt = get_select_stmt())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    exec_ctx = session_info_->get_cur_exec_ctx();
  }
  for (const peg::Node &projection : projections) {
    if (OB_FAIL(ret)) { break; }
    const peg::Node &project_node = peg::projection_expression(projection);
    SelectItem select_item;
    const SelectItemParamInfo *param_info = params_.select_item_param_infos_ != nullptr
        && params_.select_item_param_infos_->created()
        ? params_.select_item_param_infos_->get(&projection) : nullptr;
    const ObString expression_source = params_.syntax_->original_source(project_node);
    const rust::Slice<const uint8_t> source{
        reinterpret_cast<const uint8_t *>(expression_source.ptr()),
        static_cast<size_t>(expression_source.length())};
    const auto *effects = params_.parameterization_ != nullptr ? params_.parameterization_->effects() : nullptr;
    const bool null_template = param_info != nullptr && param_info->null_literal_;
    const auto names = effects != nullptr
        ? peg::parameterized_projection_names(projection, source, *effects, null_template)
        : peg::projection_names(projection, source, null_template);
    const bool has_alias = names.has_alias;
    OZ(ob_write_string(*allocator_, ObString(names.expression.size(),
        reinterpret_cast<const char *>(names.expression.data())), select_item.expr_name_));
    OZ(ob_write_string(*allocator_, ObString(names.alias.size(),
        reinterpret_cast<const char *>(names.alias.data())), select_item.alias_name_));
    if (project_node.kind() == peg::NodeKind::Star
        || (project_node.kind() == peg::NodeKind::Column && peg::name_is_wildcard(project_node))) {
      if (project_node.kind() == peg::NodeKind::Star) {
        if (is_bald_star) {
          ret = OB_ERR_STAR_DUPLICATE;
          break;
        }
        is_bald_star = true;
      }
      // A star select item is ambiguous when base tables share the same name, for example:
      //select * from t1,t1 ==> NO
      //select 1 from t1,t1 ==> YES
      //select * from (select * from t1), (select * from t1) ==> YES
      if (OB_FAIL(ret)) {
      } else if (params_.have_same_table_name_) {
        ret = OB_NON_UNIQ_ERROR;
      } else if (OB_FAIL(resolve_star(project_node))) {
      }
      continue;
    }
    if (OB_SUCC(ret)) {
      if (OB_FAIL(ObSQLUtils::convert_sql_text_to_schema_for_storing(*allocator_,
                                             session_info_->get_dtc_params(),
                                             select_item.expr_name_,
                                             ObCharset::REPLACE_UNKNOWN_CHARACTER))) {
      } else if (OB_FAIL(ObSQLUtils::convert_sql_text_to_schema_for_storing(*allocator_,
                                             session_info_->get_dtc_params(),
                                             select_item.alias_name_,
                                             ObCharset::REPLACE_UNKNOWN_CHARACTER))) {
      }
    }
    bool is_auto_gen = false;
    if (OB_SUCC(ret) && has_alias) {
      select_item.is_real_alias_ = true;
      OZ(ob_write_string(*allocator_, ObString(names.explicit_alias.size(),
          reinterpret_cast<const char *>(names.explicit_alias.data())), select_item.alias_name_));
    }

    if (OB_SUCC(ret)) {
      ObRawExpr *sel_expr = NULL;
      if (OB_FAIL(resolve_sql_expr(project_node, select_item.expr_))) {
      } else if (OB_ISNULL(sel_expr = select_item.expr_)) {
        ret = OB_NOT_INIT;
      } else if (sel_expr->is_exec_param_expr()) {
        sel_expr = static_cast<ObExecParamRawExpr *>(sel_expr)->get_ref_expr();
        if (OB_ISNULL(sel_expr)) {
          ret = OB_ERR_UNEXPECTED;
        }
      }

      if (OB_SUCC(ret) && !has_alias) {
        if (sel_expr->is_column_ref_expr()) {
          const peg::Node *column = &project_node;
          while (column->kind() == peg::NodeKind::Parenthesized) {
            column = &peg::parenthesized_expression(*column);
          }
          if (column->kind() == peg::NodeKind::Column && !peg::name_parts(*column).empty()) {
            const auto parts = peg::name_parts(*column);
            const peg::Node &name = parts[parts.size() - 1];
            const auto name_text = name.text();
            OZ(ob_write_string(*allocator_, syntax_text(name_text), select_item.alias_name_));
          } else {
            select_item.alias_name_ = static_cast<ObColumnRefRawExpr *>(sel_expr)->get_column_name();
          }
        } else if (T_FUN_SYS_NAME_CONST == sel_expr->get_expr_type()) {
          const auto arguments = peg::call_arguments(project_node);
          const ObRawExpr *name_expr = nullptr;
          if (arguments.size() != 2) {
            //do nothing
          } else if (OB_ISNULL(name_expr = sel_expr->get_param_expr(0))) {
            ret = OB_ERR_UNEXPECTED;
          } else if (name_expr->is_const_raw_expr() && T_QUESTIONMARK != name_expr->get_expr_type()) {
            char buf[OB_MAX_ALIAS_NAME_LENGTH + 1];
            int64_t pos = 0;
            const ObObj &value = static_cast<const ObConstRawExpr*>(name_expr)->get_value();
            const ObString argument_source = params_.syntax_->source(arguments[0]);
            if (value.is_numeric_type()) {
              if (!argument_source.empty() && argument_source.ptr()[0] == '-') {
                ret = OB_INVALID_ARGUMENT;
                LOG_USER_ERROR(OB_INVALID_ARGUMENT, N_NAME_CONST);
              } else if (OB_FAIL(value.print_sql_literal(buf, OB_MAX_ALIAS_NAME_LENGTH + 1, pos))) {
              }
            } else if (value.is_string_type()) {
              const ObString value_name = value.get_string();
              pos = std::min<int64_t>(value_name.length(), OB_MAX_ALIAS_NAME_LENGTH + 1);
              MEMCPY(buf, value_name.ptr(), pos);
            } else if (value.is_temporal_type()) {
              char time_buf[31];
              if (OB_FAIL(value.print_sql_literal(time_buf, OB_MAX_ALIAS_NAME_LENGTH + 1, pos))) {
              } else if (pos < 2 || pos > 31) {
                ret = OB_ERR_UNEXPECTED;
              } else {
                MEMCPY(buf, time_buf + 1, pos - 2);
                pos = pos - 2;
              }
            } else if (OB_FAIL(value.print_sql_literal(buf, OB_MAX_ALIAS_NAME_LENGTH + 1, pos))) {
            }
            if (OB_SUCC(ret)) {
              ObString name_str(pos, buf);
              if (OB_FAIL(ObSQLUtils::make_field_name(name_str.ptr(),
                                                      static_cast<const int64_t>(name_str.length()),
                                                      CS_TYPE_UTF8MB4_GENERAL_CI,
                                                      allocator_,
                                                      name_str))) {
              } else if (OB_FAIL(ob_write_string(*allocator_, name_str, select_item.alias_name_))) {
              }
            }
          } else if (T_FUN_SYS_VERSION == name_expr->get_expr_type()) {
            ObString version;
            if (OB_FAIL(session_info_->get_sys_variable(share::SYS_VAR_VERSION, version))) {
            } else if (OB_FAIL(ob_write_string(*allocator_, version, select_item.alias_name_))) {
            }
          } else if (T_FUN_SYS_OB_VERSION == name_expr->get_expr_type()) {
            if (OB_FAIL(ob_write_string(*allocator_, common::ObString(OB_COMPATIBILITY_VERSION), select_item.alias_name_))) {
            }
          } else {
            //invalid name, do nothing
          }
        } else if (T_FUN_SYS_JSON_QUERY == sel_expr->get_expr_type()
                   && OB_FAIL(add_alias_from_dot_notation(sel_expr, select_item))) {  // deal dot notation without alias
        } else {
          if (params_.is_prepare_protocol_
              || !session_info_->get_local_ob_enable_plan_cache()
              || param_info == nullptr) {
            // ps do not parameterize columns; plan cache disabled do not parameterize columns
            // do nothing
          } else {
            select_item.paramed_alias_name_.assign_ptr(param_info->paramed_field_name_, param_info->name_len_);
            if (OB_FAIL(select_item.questions_pos_.assign(param_info->questions_pos_))) {
            } else if (OB_FAIL(select_item.params_idx_.assign(param_info->params_idx_))) {
            } else {
              select_item.esc_str_flag_ = param_info->esc_str_flag_;
              select_item.neg_param_idx_ = param_info->neg_params_idx_;

              LOG_DEBUG("select item param info",
                        K(select_item.alias_name_), K(select_item.params_idx_),
                        K(select_item.paramed_alias_name_),
                        K(select_item.esc_str_flag_), K(select_item.questions_pos_),
                        K(select_item), K(((ObDMLStmt *)stmt_)->get_column_items()));
            }
          }
          is_auto_gen = true;
        }
      }
    }

    // for unqualified column, if current stmt exists joined table with using,
    // it's determined by join type.
    // select c1 from t1 left join t2 using(c1) right join t3 using(c1) => c1 is t3.c1
    // select t2.c1 from t1 left join t2 using(c1) right join t3 using(c1) => c1 is t2.c1
    // select c1 from t1 left join t2 using(c1) right join t3 using(c1),
    //                t3 t left join t4 using(c1) right join t5 using(c1); ==> ambiguious
    if (OB_FAIL(ret)) {
      /*do nothing*/
    } else if (OB_FAIL(set_select_item(select_item, is_auto_gen))) {
    } else if (is_only_full_group_by_on(session_info_->get_sql_mode())) {
      if (OB_FAIL(standard_group_checker_.add_unsettled_expr(select_item.expr_))) {
      }
    }

    if (OB_SUCC(ret) && OB_FAIL(select_item.expr_->fast_check_status())) {
    }
  } // end for

  return ret;
}

int ObSelectResolver::add_alias_from_dot_notation(ObRawExpr *sel_expr, SelectItem& select_item)
{
  INIT_SUCC(ret);
  int64_t pos = -1;
  int64_t len = 0;
  ObString path_str;
  ObConstRawExpr* path_expr = NULL;
  // whether is dot notation
  if (OB_NOT_NULL(sel_expr->get_param_expr(JSN_QUE_MISMATCH))
      && JSN_QUERY_MISMATCH_DOT == static_cast<ObConstRawExpr*>(sel_expr->get_param_expr(JSN_QUE_MISMATCH))->get_value().get_int()) {
    if (!select_item.alias_name_.empty()) {
      select_item.is_real_alias_ = true;
    } else if (OB_NOT_NULL(sel_expr->get_param_expr(JSN_QUE_PATH))
               && T_CHAR == sel_expr->get_param_expr(JSN_QUE_PATH)->get_expr_type()) {
      path_expr = static_cast<ObConstRawExpr*>(sel_expr->get_param_expr(JSN_QUE_PATH));
      path_str = path_expr->get_value().get_string();
      pos = path_str.length() - 1;
      len = 0;
      char *buf = NULL;
      while (pos >= 0 && path_str[pos] != '.') {
        pos --;
      }
      len = path_str.length() - (pos + 1);
      if (pos < 0) {
      } else if (OB_ISNULL(buf = static_cast<char*>(allocator_->alloc(len)))) {
        ret = common::OB_ALLOCATE_MEMORY_FAILED;
      } else {
        MEMCPY(buf, path_str.ptr() + (pos + 1), len);
        ObString alias_name(len, buf);
        select_item.alias_name_ = alias_name;
        select_item.is_real_alias_ = true;
      }
    }
  }
  return ret;
}

int ObSelectResolver::expand_target_list(
  const TableItem &table_item, ObIArray<SelectItem> &target_list)
{
  int ret = OB_SUCCESS;
  ObArray<ColumnItem> column_items;
  if (table_item.is_basic_table()) {
    if (OB_FAIL(resolve_all_basic_table_columns(table_item, false, &column_items))) {
    }
  } else if (table_item.is_generated_table() ||
             table_item.is_temp_table() ||
             table_item.is_lateral_table()) {
    if (OB_FAIL(resolve_all_generated_table_columns(table_item, &column_items))) {
    }
  } else if (table_item.is_fake_cte_table()) {
    if (OB_FAIL(resolve_all_fake_cte_table_columns(table_item, &column_items))) {
    }
  } else if (table_item.is_function_table()) {
    if (OB_FAIL(resolve_all_function_table_columns(table_item, &column_items))) {
    }
  } else if (table_item.is_json_table()) {
    if (OB_FAIL(resolve_all_json_table_columns(table_item, &column_items))) {
    }
  } else if (table_item.is_values_table()) {
    if (OB_ISNULL(get_stmt()) || OB_UNLIKELY(get_stmt()->get_column_size() == 0)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(append(column_items, get_stmt()->get_column_items()))) {
    }
  } else {
    ret = OB_ERR_UNEXPECTED;
  }

  for (int64_t i = 0; OB_SUCC(ret) && i < column_items.count(); ++i) {
    const ColumnItem &col_item = column_items.at(i);
    SelectItem tmp_select_item;
    if (table_item.is_generated_table() || table_item.is_temp_table()) {
      if (OB_ISNULL(table_item.ref_query_) || i >= table_item.ref_query_->get_select_item_size()) {
        ret = OB_INVALID_ARGUMENT;
      } else {
        inherit_projection_template(table_item.ref_query_->get_select_item(i), tmp_select_item);
      }
    }
    if (OB_SUCC(ret)) {
      tmp_select_item.alias_name_ = col_item.column_name_;
      tmp_select_item.expr_name_ = col_item.column_name_;
      tmp_select_item.is_real_alias_ = false;
      tmp_select_item.expr_ = col_item.expr_;
      if (OB_FAIL(target_list.push_back(tmp_select_item))) {
      }
    }
  }
  return ret;
}

// construct select item from select_expr
int ObSelectResolver::set_select_item(SelectItem &select_item, bool is_auto_gen)
{
  int ret = OB_SUCCESS;
  ObCollationType cs_type = CS_TYPE_INVALID;

  ObSelectStmt *select_stmt = get_select_stmt();
  if (OB_ISNULL(select_stmt) || OB_ISNULL(session_info_) || OB_ISNULL(select_item.expr_)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(session_info_->get_collation_connection(cs_type))) {
  } else if (!select_item.expr_->is_column_ref_expr()) {
    if (NULL != params_.secondary_namespace_ && !select_item.is_real_alias_ && is_auto_gen
        && select_item.alias_name_.length() > static_cast<size_t>(OB_MAX_COLUMN_NAME_LENGTH)) {
      ObString tmp_col_name;
      ObString col_name;
#define AILAS_NAME_LEN 100
      char temp_str_buf[AILAS_NAME_LEN] = { 0 };
      if (snprintf(temp_str_buf, sizeof(temp_str_buf), "Name_exp_%" PRIu64, auto_name_id_++) < 0) {
        ret = OB_SIZE_OVERFLOW;
        SQL_RESV_LOG(WARN, "failed to generate buffer for temp_str_buf", K(ret));
      }
#undef AILAS_NAME_LEN
      if (OB_SUCC(ret)) {
        tmp_col_name = ObString::make_string(temp_str_buf);
        if (OB_FAIL(ob_write_string(*allocator_, tmp_col_name, col_name))) {
        } else {
          select_item.alias_name_.assign_ptr(col_name.ptr(), col_name.length());
        }
      }
      if (OB_SUCC(ret) &&
          OB_FAIL(ObSQLUtils::check_column_name(cs_type, select_item.alias_name_))) {
      }
    } else if (OB_FAIL(ObSQLUtils::check_and_copy_column_alias_name(cs_type, is_auto_gen,
                                                                    allocator_,
                                                                    select_item.alias_name_))) {
    }
  }
  if (OB_SUCC(ret) && OB_FAIL(select_stmt->add_select_item(select_item))) {
  } else { /*do nothing.*/ }
  return ret;
}

// find matched table in ijoined table groups, set jointable_idx to the group index if found.
int ObSelectResolver::find_joined_table_group_for_table(
    const uint64_t table_id,
    int64_t &jointable_idx)
{
  int ret = OB_SUCCESS;
  ObSelectStmt *select_stmt = get_select_stmt();

  jointable_idx = -1;
  ObIArray<JoinedTable*> &joined_tables = select_stmt->get_joined_tables();
  for (int i = 0; i < joined_tables.count(); i++) {
    bool found = false;
    for (int j = 0; j < joined_tables.at(i)->single_table_ids_.count(); j++) {
      if (joined_tables.at(i)->single_table_ids_.at(j) == table_id) {
        found = true;
        break;
      }
    }

    if (found) {
      jointable_idx = i;
      break;
    }
  }

  return ret;
}

// background:
// Tables in table_items of select stmt is added by the executed sequence, either
// based table or generated table. For joined table of each group, join info is
// saved in joined_tables of current select stmt. As for joined table with using,
// columns will be coalesced based on using list and joined table.
//
// idea:
// For each table item in table_items:
//  - based table, add all olumns in table schema
//  - generated table, add all select column items
//  - joined table, find all rest joined tables from one joined_table group, and
//  coalesce columns for based/generated table, which based/generated table columns
//  are producted by the rule above. Skip tables in current joined group for looping.
//
// words:
// table group: separated by ','
// joined table group: tree of joined table in one table group
// join group: short of joined table group
//
int ObSelectResolver::resolve_star_for_table_groups()
{
  ObSelectStmt *select_stmt = get_select_stmt();
  int ret = OB_SUCCESS;
  int64_t num = 0;
  int64_t jointable_idx = -1;
  ObSEArray<int64_t, 4> visited_jointable_idx;
  if (OB_ISNULL(select_stmt)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    num = select_stmt->get_table_size();
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < num; i++) {
    ObArray<SelectItem> target_list;
    const TableItem *table_item = select_stmt->get_table_item(i);
    if (OB_ISNULL(table_item)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      if (OB_FAIL(find_joined_table_group_for_table(table_item->table_id_, jointable_idx))) {
      } else if (jointable_idx != -1) {
        // located in joined table with jointable_idx of joined_tables
        if (is_contain(visited_jointable_idx, jointable_idx)) {
          // skip table in visited joined group
        } else if (OB_FAIL(find_select_columns_for_join_group(jointable_idx, &target_list))) {
        } else if (OB_FAIL(visited_jointable_idx.push_back(jointable_idx))) {
        } else {
          // push back select items to select stmt
          for (int j = 0; OB_SUCC(ret) && j < target_list.count(); j++) {
            SelectItem &item = target_list.at(j);
            if (OB_FAIL(item.expr_->extract_info())) {
            } else if (OB_FAIL(item.expr_->deduce_type(session_info_))) {
            } else if (OB_FAIL(select_stmt->add_select_item(item))) {
            } else if (is_only_full_group_by_on(session_info_->get_sql_mode())) {
              // If it is only full group by, all columns in the target list must be checked to see if they satisfy the group constraint
              if (OB_FAIL(standard_group_checker_.add_unsettled_expr(item.expr_))) {
              }
              // For select * from t1 group by c1, c2; such statements, * expansion is column, so the expression and the columns referenced by the expression are all self
            }
          }
        }
      } else {
        // based table or alias table or generated table
        OZ( expand_target_list(*table_item, target_list), table_item );
        for (int64_t i = 0; OB_SUCC(ret) && i < target_list.count(); ++i) {
          if (OB_FAIL(select_stmt->add_select_item(target_list.at(i)))) {
          } else if (is_only_full_group_by_on(session_info_->get_sql_mode())) {
            // If it is only full group by, all columns in the target list must be checked to satisfy the group constraint
            OZ( standard_group_checker_.add_unsettled_expr(target_list.at(i).expr_) );
          }
        }
      }
    }
  }
  return ret;
}

int ObSelectResolver::resolve_all_json_table_columns(
  const TableItem &table_item, ObIArray<ColumnItem> *column_items)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(column_items)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(resolve_json_table_column_all_items(table_item, *column_items))) {
  }
  return ret;
}

int ObSelectResolver::resolve_all_function_table_columns(
  const TableItem &table_item, ObIArray<ColumnItem> *column_items)
{
  int ret = OB_SUCCESS;
  CK (OB_NOT_NULL(column_items));
  OZ (resolve_function_table_column_item(table_item, *column_items));
  return ret;
}

int ObSelectResolver::is_need_check_col_dup(const ObRawExpr *expr, bool &need_check)
{
  int ret = OB_SUCCESS;
  need_check = true;
  if (OB_ISNULL(expr)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (params_.need_check_col_dup_) {
    need_check = true;
  } else if (T_QUESTIONMARK == expr->get_expr_type()) {
    need_check = false;
  } else {
    for (int64_t j = 0; OB_SUCC(ret) && need_check && j < expr->get_param_count(); ++j) {
      const ObRawExpr *child = expr->get_param_expr(j);
      if (OB_ISNULL(child)) {
        ret = OB_ERR_UNEXPECTED;
        LOG_WARN("invalid child", K(child));
      } else if (OB_FAIL(SMART_CALL(is_need_check_col_dup(child, need_check)))) {
      }
    }
  }
  return ret;
}

int ObSelectResolver::resolve_all_generated_table_columns(
  const TableItem &table_item, ObIArray<ColumnItem> *column_items)
{
  int ret = OB_SUCCESS;
  ColumnItem *col_item = NULL;
  ObSelectStmt *table_ref = table_item.ref_query_;
  bool is_exists = false;
  if (OB_ISNULL(table_ref)) {
    ret = OB_ERR_UNEXPECTED;
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < table_ref->get_select_item_size(); ++i) {
    const SelectItem &select_item = table_ref->get_select_item(i);
    const bool is_joined_dup_column = select_item.expr_->is_column_ref_expr()?
        static_cast<ObColumnRefRawExpr *>(select_item.expr_)->is_joined_dup_column():false;
    bool need_check_col_dup = true;
    bool is_skip = false;
    if (OB_FAIL(resolve_generated_table_column_item(table_item,
                                                    select_item.alias_name_,
                                                    col_item,
                                                    NULL,
                                                    i + OB_APP_MIN_COLUMN_ID,
                                                    i,
                                                    is_skip))) {
    } else if (column_items != NULL) {
      if (OB_FAIL(column_items->push_back(*col_item))) {
      }
    }
  }
  return ret;
}

// rules:
// table name can not same in same level, including alias
// specified columns are ahead of star
// columns are append by table group, separated by ','.
// each group containers the mixtrue of based/joined/generated table.
int ObSelectResolver::resolve_star(const peg::Node &node)
{
  int ret = OB_SUCCESS;
  ObSelectStmt *select_stmt = get_select_stmt();
  const share::schema::ObTableSchema *table_schema = NULL;
  if (OB_ISNULL(session_info_)
      || OB_ISNULL(select_stmt) || OB_ISNULL(params_.expr_factory_)) {
    ret = OB_ERR_UNEXPECTED;
    LOG_WARN("invalid status", K_(session_info), K(select_stmt), K(params_.expr_factory_));
  }
  if (OB_FAIL(ret)) {
  } else if (node.kind() == peg::NodeKind::Star) {
    int64_t num = select_stmt->get_table_size();
    if (num <= 0) {
      // select *
      // select * from dual
      SelectItem select_item;
      ObConstRawExpr *c_expr = NULL;
      select_item.alias_name_ = "1";
      select_item.expr_name_ = "1";
      if (!is_in_exists_subquery()) {
        ret = OB_ERR_NO_TABLES_USED;
        LOG_WARN("No tables used");
      } else if (OB_FAIL(ObRawExprUtils::build_const_int_expr(*params_.expr_factory_,
                                                      ObIntType, 1, c_expr))) {
      } else if (OB_FALSE_IT(select_item.expr_ = c_expr)) {
      } else if (OB_FAIL(select_stmt->add_select_item(select_item))) {
      } else {/*do nothing*/}
    } else if (OB_FAIL(resolve_star_for_table_groups())) {
    }
  } else if (node.kind() == peg::NodeKind::Column && peg::name_is_wildcard(node)) {
    ObQualifiedName column_ref;
    bool is_json_wildcard_column = false;  // special input : tab_name.column_name.*
    bool is_column_name_equal = false;
    const TableItem* tab_item = NULL;
    ObNameCaseMode case_mode = OB_NAME_CASE_INVALID;
    if (is_in_exists_subquery()) {
      // Any qualified star can be used as an EXISTS subquery select item.
      // Consider SQL: SELECT ... FROM T1 WHERE EXISTS (SELECT T3.* FROM T2);
      // Even if T3 does not exist, this SQL statement can still be executed
      // successfully.
      // Here, we just simply resolve any.* in exists subquery as 1.
      SelectItem select_item;
      ObConstRawExpr *c_expr = NULL;
      select_item.alias_name_ = "1";
      select_item.expr_name_ = "1";
      if (OB_FAIL(ObRawExprUtils::build_const_int_expr(*params_.expr_factory_,
                                                       ObIntType, 1, c_expr))) {
      } else if (OB_FALSE_IT(select_item.expr_ = c_expr)) {
      } else if (OB_FAIL(select_stmt->add_select_item(select_item))) {
      }
    } else if (OB_FAIL(session_info_->get_name_case_mode(case_mode))) {
    } else if (OB_FAIL(ObResolverUtils::resolve_column_ref(node, case_mode, *allocator_, column_ref))) {
    } else {
      ObSEArray<const TableItem*, 8> table_items;
      ObArray<SelectItem> target_list;
      if (OB_FAIL(select_stmt->get_all_table_item_by_tname(session_info_, column_ref.database_name_,
                                                           column_ref.tbl_name_, table_items))) {
      } else if (table_items.count() <= 0) {
        ret = OB_ERR_BAD_TABLE;
        ObString table_name = concat_table_name(column_ref.database_name_, column_ref.tbl_name_);
        LOG_USER_ERROR(OB_ERR_BAD_TABLE, table_name.length(), table_name.ptr());
      }
      for (int64_t i = 0; OB_SUCC(ret) && i < table_items.count(); ++i) {
        target_list.reset();
        tab_item = table_items.at(i);
        if (OB_ISNULL(tab_item)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(expand_target_list(*tab_item, target_list))) {
        } else if (is_json_wildcard_column) {
          if (OB_FAIL(schema_checker_->get_table_schema( tab_item->ref_id_, table_schema))) {
            ret = OB_TABLE_NOT_EXIST;
          } else if (OB_ISNULL(table_schema)) {
            ret = OB_TABLE_NOT_EXIST;
          } else if (OB_NOT_NULL(table_schema->get_column_schema(column_ref.tbl_name_))
                      && !table_schema->get_column_schema(column_ref.tbl_name_)->is_json()) {
            ret = OB_ERR_TABLE_NAME_NOT_IN_LIST;
          }
        }
        for (int64_t j = 0; OB_SUCC(ret) && j < target_list.count(); ++j) {
          is_column_name_equal = is_json_wildcard_column & (0 != column_ref.tbl_name_.case_compare(target_list.at(j).alias_name_));
          if (!is_column_name_equal && OB_FAIL(select_stmt->add_select_item(target_list.at(j)))) {
          } else if (is_only_full_group_by_on(session_info_->get_sql_mode())) {
            // If it is only full group by, all columns in the target list must be checked to satisfy the group constraint
            if (is_column_name_equal) {    // target column not equal with current column without judge
            } else if (OB_FAIL(standard_group_checker_.add_unsettled_expr(target_list.at(j).expr_))) {
            }
          }
          if (OB_SUCC(ret) && !is_column_name_equal) {
            ret = column_namespace_checker_.check_column_existence_in_using_clause(
                    table_items.at(i)->table_id_, target_list.at(j).expr_name_);
          }
        }
      }
    }
  } else {
    /* won't be here */
  }
  return ret;
}


// coalesce columns from left and right columns for the given joined type,
// with or without using_columns
int ObSelectResolver::coalesce_select_columns_for_joined_table(
  const ObIArray<SelectItem> *left,
  const ObIArray<SelectItem> *right,
  const ObJoinType type,
  const ObIArray<ObString> &using_columns,
  ObIArray<SelectItem> *coalesced_columns)
{
  int ret = OB_SUCCESS;
  ObArray<int64_t> coalesced_column_ids;
  const ObIArray<SelectItem> *items = left;
  if (using_columns.count() > 0 && type == RIGHT_OUTER_JOIN) {
    items = right;
  }
  // 1. pick up matched using columns from select items
  for (int64_t j = 0; OB_SUCC(ret) && j < items->count(); j++) {
    const SelectItem *item = &items->at(j);
    for (int64_t i = 0; OB_SUCC(ret) && i < using_columns.count(); ++i) {
      if (ObCharset::case_insensitive_equal(item->alias_name_, using_columns.at(i))) {
        if (OB_FAIL(coalesced_columns->push_back(*item))) {
        }
        if (OB_FAIL(coalesced_column_ids.push_back(j))) {
        }
        break;
      }
    }
  }

  // 2. pick up rest columns
  if (using_columns.count() > 0) {
    if (coalesced_column_ids.count() <= 0) {
      ret = OB_ERR_BAD_FIELD_ERROR;
      SQL_RESV_LOG(WARN,"Column not exist", K(ret));
    }
  }
  if (OB_SUCC(ret)) {
    for (int64_t i = 0; OB_SUCC(ret) && i < items->count(); i++) {
      int64_t j = 0;
      for (j = 0; j < coalesced_column_ids.count(); j++) {
        if (coalesced_column_ids.at(j) == i) {
          break;
        }
      }
      if (j == coalesced_column_ids.count()) {
        if (OB_FAIL(coalesced_columns->push_back(items->at(i)))) {
        }
      }
    }

    // 3. pick up rest counts in other side
    items = right;
    if (using_columns.count() > 0 && type == RIGHT_OUTER_JOIN) {
      items = left;
    }
    if (coalesced_columns->count() <= 0) {
      ret = OB_ERR_BAD_FIELD_ERROR;
      SQL_RESV_LOG(WARN,"Column not exist", K(ret));
    }
    if (OB_SUCC(ret)) {
      // if we find a duplicated column name (exclude the using column), we need to set the hidden id
      // to distinguish them.
      int64_t left_column_num = coalesced_columns->count();
      for (int64_t i = 0; OB_SUCC(ret) && i < items->count(); i++) {
        const SelectItem *item = &items->at(i);
        bool found = false;
        bool duplicated = false;
        int64_t dup_col_index = 0;
        for (int64_t j = 0; OB_SUCC(ret) && j < using_columns.count(); ++j) {
          if (ObCharset::case_insensitive_equal(item->alias_name_, using_columns.at(j))) {
            found = true;
            break;
          }
        }
        for(dup_col_index = 0; dup_col_index < left_column_num; dup_col_index++ ) {
          if (ObCharset::case_insensitive_equal(item->alias_name_, coalesced_columns->at(dup_col_index).alias_name_)) {
            duplicated=true;
            break;
          }
        }
        if (!found) {
          if (OB_FAIL(coalesced_columns->push_back(*item))) {
          }
          // if found duplicated and the duplicated column is not the using column.
          // set the is_joined_dup_column flag; the i-th column in items (the last column in coalesced_columns) is
          // duplicated with the left_column_index-th column in coalesced_columns.
          if (OB_SUCC(ret) && duplicated) {
            static_cast<ObColumnRefRawExpr*>(coalesced_columns->at(dup_col_index).expr_)->set_joined_dup_column(true);
            static_cast<ObColumnRefRawExpr*>(coalesced_columns->at(coalesced_columns->count()-1).expr_)->set_joined_dup_column(true);
          }
        }
      }
    }
  }
  return ret;
}

// jointable will be the root node of joined table, if you want to loop the whole tree.
int ObSelectResolver::find_select_columns_for_joined_table_recursive(
  const JoinedTable *jointable,
  ObIArray<SelectItem> *sorted_select_items)
{
  int ret = OB_SUCCESS;
  ObArray<SelectItem> left_select_items;
  ObArray<SelectItem> right_select_items;

  if (jointable->left_table_->type_ == TableItem::JOINED_TABLE) {
    OC( (find_select_columns_for_joined_table_recursive)(
          static_cast<const JoinedTable*>(jointable->left_table_),
          &left_select_items));
  } else {
    OC( (expand_target_list)(*jointable->left_table_, left_select_items) );
  }

  if (OB_SUCC(ret)) {
    if (jointable->right_table_->type_ == TableItem::JOINED_TABLE) {
      OC( (find_select_columns_for_joined_table_recursive)(
            static_cast<const JoinedTable*>(jointable->right_table_),
            &right_select_items));
    } else {
      OC( (expand_target_list)(*jointable->right_table_, right_select_items) );
    }
  }

  ResolverJoinInfo *join_info = NULL;
  if (get_joininfo_by_id(jointable->table_id_, join_info)) {
    OC( (coalesce_select_columns_for_joined_table)(
         &left_select_items,
         &right_select_items,
         jointable->joined_type_,
         join_info->using_columns_,
         sorted_select_items));
  }

  return ret;
}

int ObSelectResolver::find_select_columns_for_join_group(
  const int64_t jointable_idx,
  ObArray<SelectItem> *sorted_select_items)
{
  int ret = OB_SUCCESS;
  const ObSelectStmt *select_stmt = get_select_stmt();
  const JoinedTable *jointable = select_stmt->get_joined_tables().at(jointable_idx);

  if (OB_FAIL(find_select_columns_for_joined_table_recursive(jointable, sorted_select_items))) {
  } else {
    const ObIArray<JoinedTable*> &joined_tables = select_stmt->get_joined_tables();
    int64_t n_select_count = sorted_select_items->count();
    for (int64_t i = 0; i < n_select_count; ++i) {
      ObRawExpr *coalesce_expr = NULL;
      for (int j = 0; j < joined_tables.count(); j++) {
        const JoinedTable* joined_table = joined_tables.at(j);
        OZ(recursive_find_coalesce_expr(joined_table,
                                        sorted_select_items->at(i).alias_name_,
                                        coalesce_expr));
        if (coalesce_expr != NULL) {
          sorted_select_items->at(i).expr_ = coalesce_expr;
        }
      }
    }
  }
  return ret;
}

int ObSelectResolver::validate_recursive_cte_reference(const ObSelectStmt &stmt)
{
  int ret = OB_SUCCESS;
  if (stmt.is_recursive_union()) {
    const ObSelectStmt *step = stmt.get_set_query(1);
    if (OB_ISNULL(step)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      int64_t working_tables = 0;
      for (int64_t i = 0; i < step->get_table_size(); ++i) {
        working_tables += step->get_table_item(i)->is_fake_cte_table() ? 1 : 0;
      }
      if (working_tables != 1) {
        ret = OB_ERR_UNEXPECTED;
      }
    }
  }
  return ret;
}

int ObSelectResolver::add_parent_cte_table_item(TableItem *table_item) {
  int ret = OB_SUCCESS;
  if (OB_FAIL(add_var_to_array_no_dup(parent_cte_tables_, table_item))) {
  }
  return ret;
}

int ObSelectResolver::resolve_from_clause(rust::Slice<const peg::Node> sources)
{
  int ret = OB_SUCCESS;
  if (!sources.empty()) {
    current_scope_ = T_FROM_SCOPE;
    ObSelectStmt *select_stmt = NULL;
    TableItem *table_item = NULL;
    CK(OB_NOT_NULL(select_stmt = get_select_stmt()));
    for (const peg::Node &table_node : sources) {
      if (OB_FAIL(ret)) { break; }
      const bool old_flag = session_info_->is_table_name_hidden();
      bool is_table_hidden = false;
      const ObSessionDDLInfo &ddl_info = session_info_->get_ddl_info();
      // add foreign key will use select xx from t1 minus select xx from t2, here t1 is source table, t2 is dest table
      if (ddl_info.is_ddl() || ddl_info.is_dummy_ddl_for_inner_visibility()) {
        if (in_set_query_) {
          is_table_hidden = is_left_child_ ? ddl_info.is_source_table_hidden() : ddl_info.is_dest_table_hidden();
        } else {
          is_table_hidden = ddl_info.is_source_table_hidden();
        }
      }
      // TODO@wenqu: wait flags from session info
      session_info_->set_table_name_hidden(is_table_hidden);
      OZ( resolve_table(table_node, table_item) );
      session_info_->set_table_name_hidden(old_flag);
      OZ( column_namespace_checker_.add_reference_table(table_item), table_item );
      OZ( select_stmt->add_from_item(table_item->table_id_, table_item->is_joined_table()) );
      if (OB_SUCC(ret)) {
      }
    }
    OZ( check_recursive_cte_usage(*select_stmt) );
  }
  return ret;
}

int ObSelectResolver::resolve_group_clause(const peg::Node *node)
{
  int ret = OB_SUCCESS;
  bool has_explicit_dir = false;
  ObSelectStmt *select_stmt = get_select_stmt();
  common::ObIArray<ObRawExpr*>& groupby_exprs = select_stmt->get_group_exprs();
  common::ObIArray<ObRawExpr*>& rollup_exprs = select_stmt->get_rollup_exprs();
  common::ObSEArray<OrderItem, 4> order_items;
  if (OB_ISNULL(node)) {//do nothing for has no groupby clause.
  } else if (OB_FAIL(resolve_group_by_list(node,
                                           groupby_exprs,
                                           rollup_exprs,
                                           order_items,
                                           has_explicit_dir))) {
  } else if (has_explicit_dir) {
    OZ(apply_group_ordering(*select_stmt, order_items));
  }

  //for mysql mode, check grouping here
  if (OB_FAIL(ret)) {
    /*do nothing*/
  } else if (rollup_exprs.count() <= 0 && has_grouping()) {
    ret = OB_ERR_WRONG_FIELD_WITH_GROUP;
  } else if (OB_FAIL(check_grouping_columns())) {
  } // do nothing

  return ret;
}

int ObSelectResolver::resolve_group_by_list(const peg::Node *grouping,
                                            ObIArray<ObRawExpr*> &groupby_exprs,
                                            ObIArray<ObRawExpr*> &rollup_exprs,
                                            ObIArray<OrderItem> &order_items,
                                            bool &has_explicit_dir)
{
  int ret = OB_SUCCESS;
  current_scope_ = T_GROUP_SCOPE;
  const bool is_groupby_expr = !peg::grouping_with_rollup(*grouping);
  for (const peg::Node &sort : peg::grouping_keys(*grouping)) {
    if (OB_FAIL(ret)) { break; }
    OZ(resolve_groupby_node(&peg::sort_expression(sort), &sort, groupby_exprs,
                           rollup_exprs, order_items, has_explicit_dir, is_groupby_expr, 0));
  }
  return ret;
}

int ObSelectResolver::resolve_group_by_sql_expr(const peg::Node *group_node,
                                                const peg::Node *group_sort_node,
                                                common::ObIArray<ObRawExpr*> &groupby_exprs,
                                                common::ObIArray<ObRawExpr*> &rollup_exprs,
                                                common::ObIArray<OrderItem> &order_items,
                                                ObSelectStmt *select_stmt,
                                                bool &has_explicit_dir,
                                                bool is_groupby_expr)
{
  int ret = OB_SUCCESS;
  ObRawExpr *expr = NULL;
  if (OB_ISNULL(group_node)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (group_node->kind() == peg::NodeKind::Int) {
    int64_t pos = peg::integer_literal_value(*group_node);
    if (pos <= 0 || pos > select_stmt->get_select_item_size()) {
      ret = OB_ERR_BAD_FIELD_ERROR;
      char buff[OB_MAX_ERROR_MSG_LEN];
      snprintf(buff, OB_MAX_ERROR_MSG_LEN, "%" PRId64, pos);
      ObString scope_name = ObString::make_string(get_scope_name(current_scope_));
      LOG_USER_ERROR(OB_ERR_BAD_FIELD_ERROR, (int)strlen(buff), buff, scope_name.length(), scope_name.ptr());
    }
    if (OB_SUCC(ret)) {
      expr = select_stmt->get_select_item(pos - 1).expr_;
      if (!expr) {
        ret = OB_ERR_ILLEGAL_ID;
      } else if (expr->has_flag(CNT_AGG) || expr->has_flag(CNT_WINDOW_FUNC)) {
        ret = OB_WRONG_GROUP_FIELD;
        const ObString &alias_name = select_stmt->get_select_item(pos-1).alias_name_;
        LOG_USER_ERROR(OB_WRONG_GROUP_FIELD, alias_name.length(), alias_name.ptr());
      } else { /*do nothing*/ }
    }
  } else if (OB_FAIL(resolve_sql_expr(*group_node, expr))) {
  }

  if (OB_SUCC(ret)) {
    OrderItem order_item;
    order_item.expr_ = expr;
    if (peg::sort_direction(*group_sort_node) != peg::SortDirection::Unspecified) {
      has_explicit_dir = true;
      if (OB_FAIL(ObResolverUtils::set_direction_by_mode(*group_sort_node, order_item))) {
      } else { /*do nothing.*/ }
    } else {
      order_item.order_type_ = default_asc_direction();
    }
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(order_items.push_back(order_item))) {
    }
  }

  if (OB_SUCC(ret)) {
    if (is_groupby_expr && OB_FAIL(groupby_exprs.push_back(expr))) {
    } else if(!is_groupby_expr && OB_FAIL(rollup_exprs.push_back(expr))) {
    } else if (is_only_full_group_by_on(session_info_->get_sql_mode())) {
      if (OB_FAIL(standard_group_checker_.add_group_by_expr(expr))) {
      }
    }
  }
  return ret;
}

int ObSelectResolver::resolve_groupby_node(const peg::Node *group_node,
                                           const peg::Node *group_sort_node,
                                           common::ObIArray<ObRawExpr*> &groupby_exprs,
                                           common::ObIArray<ObRawExpr*> &rollup_exprs,
                                           common::ObIArray<OrderItem> &order_items,
                                           bool &has_explicit_dir,
                                           bool is_groupby_expr,
                                           int group_expr_level)
{
  int ret = OB_SUCCESS;
  ObSelectStmt *select_stmt = get_select_stmt();
  bool is_stack_overflow = false;
  if (OB_ISNULL(group_node)) {
    ret = OB_INVALID_ARGUMENT; /* Won't be here */
  } else if (OB_FAIL(check_stack_overflow(is_stack_overflow))) {
  } else if (is_stack_overflow) {
    ret = OB_SIZE_OVERFLOW;
  } else if (group_node->kind() == peg::NodeKind::Parenthesized) {
    OZ(SMART_CALL(resolve_groupby_node(&peg::parenthesized_expression(*group_node), group_sort_node,
        groupby_exprs, rollup_exprs, order_items, has_explicit_dir, is_groupby_expr, group_expr_level)));
  } else if (group_node->kind() == peg::NodeKind::ExprList) {
    /****************************************************************************
    Support row-shaped group-by expressions such as:
    select c1 from t1 group by ((c1)); ==> select c1 from t1 group by c1;
    select c1,c2 from t1 group by (c1, c2); ==> select c1,c2 from t1 group by c1, c2;
    select c1,c2 from t1 group by (c1, c2), c3; ==> select c1,c2 from t1 group by c1, c2, c3;
    select c1,c2 from t1 group by ((c1)), (c2, c3); ==> select c1,c2 from t1 group by c1, c2, c3;
    ****************************************************************************/
    if (++group_expr_level > 1 && peg::row_elements(*group_node).size() > 1) {
      ret = OB_NOT_SUPPORTED;
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "group by nested row");
    } else {
      const peg::Node *expr_list_node = NULL;
      for (int64_t i = 0; OB_SUCC(ret) && i < peg::row_elements(*group_node).size(); i++) {
        expr_list_node = &peg::row_elements(*group_node)[i];
        if (OB_ISNULL(expr_list_node)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(SMART_CALL(resolve_groupby_node(expr_list_node,
                                                           group_sort_node,
                                                           groupby_exprs,
                                                           rollup_exprs,
                                                           order_items,
                                                           has_explicit_dir,
                                                           is_groupby_expr,
                                                           group_expr_level)))) {
        } else {
        } //do nothing.
      }
    }
  } else if (OB_FAIL(resolve_group_by_sql_expr(group_node,
                                               group_sort_node,
                                               groupby_exprs,
                                               rollup_exprs,
                                               order_items,
                                               select_stmt,
                                               has_explicit_dir,
                                               is_groupby_expr))) {
  } else {
  } // do nothing.

  return ret;
}

int ObSelectResolver::can_find_group_column(ObRawExpr *&col_expr,
                                            const common::ObIArray<ObRawExpr*> &exprs,
                                            bool &can_find,
                                            ObStmtCompareContext *check_context/*default = NULL*/)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(col_expr)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    can_find = false;
    for (int64_t i = 0 ; OB_SUCC(ret) && !can_find && i < exprs.count(); ++i) {
      ObRawExpr *raw_expr = NULL;
      if (OB_ISNULL(raw_expr = exprs.at(i))) {
        ret = OB_ERR_UNEXPECTED;
      } else if (col_expr->same_as(*raw_expr, check_context)) {
        can_find = true;
        col_expr = raw_expr;
      }
    }
  }
  return ret;
}

int ObSelectResolver::check_grouping_columns()
{
  int ret = OB_SUCCESS;
  ObSelectStmt *select_stmt = get_select_stmt();
  if (OB_ISNULL(select_stmt)) {
    ret = OB_NOT_INIT;
  } else {
    common::ObIArray<SelectItem> &select_items = select_stmt->get_select_items();
    for (int64_t i = 0; OB_SUCC(ret) && i < select_items.count(); ++i) {
      if (OB_ISNULL(select_items.at(i).expr_)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(recursive_check_grouping_columns(select_stmt, select_items.at(i).expr_, false))) {
      }
    }
  }
  return ret;
}

int ObSelectResolver::check_grouping_columns(ObSelectStmt &stmt, ObRawExpr *&expr)
{
  int ret = OB_SUCCESS;
  bool find = false;
  /*
   * bugfix:
   * for grouping/grouping_id:
   * select grouping(1+1) from t1 group by rollup(1+1).
   */
  ObStmtCompareContext questionmark_checker;
  questionmark_checker.reset();
  questionmark_checker.ignore_implicit_cast_ = true;
  questionmark_checker.override_const_compare_ = true;
  if (OB_ISNULL(params_.query_ctx_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (FALSE_IT(questionmark_checker.init(&params_.query_ctx_->calculable_items_))) {
    // skip
  } else if (OB_ISNULL(expr)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(can_find_group_column(expr,
                                           stmt.get_rollup_exprs(),
                                           find,
                                           &questionmark_checker))) {
  } else if (!find && OB_FAIL(can_find_group_column(expr,
                                                    stmt.get_group_exprs(),
                                                    find,
                                                    &questionmark_checker))) {
  } else if (!find) {
    ret = OB_ERR_WRONG_FIELD_WITH_GROUP;
  } else {
    // add constraints.
    for (int64_t i = 0; OB_SUCC(ret) && i < questionmark_checker.equal_param_info_.count(); i++) {
      if (OB_FAIL(params_.query_ctx_->all_equal_param_constraints_.push_back(
                                              questionmark_checker.equal_param_info_.at(i)))) {
      }
    }
  }
  return ret;
}

int ObSelectResolver::resolve_having_clause(const peg::Node *node)
{
  int ret = OB_SUCCESS;
  ObSelectStmt *select_stmt = get_select_stmt();
  if (node) {
    current_scope_ = T_HAVING_SCOPE;
    if (OB_FAIL(resolve_and_split_sql_expr_with_bool_expr(*node,
                                                  select_stmt->get_having_exprs()))) {
    } else { /*do nothing.*/ }
    for (int64_t i = 0; OB_SUCC(ret) && i < select_stmt->get_having_expr_size(); i++) {
      ObRawExpr* expr = select_stmt->get_having_exprs().at(i);
      if (OB_ISNULL(expr)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(recursive_check_grouping_columns(select_stmt, expr, false))) {
      } else { /*do nothing.*/ }
    }
  }
  return ret;
}

bool binding::identifier_names_equal(rust::Slice<const uint8_t> left, rust::Slice<const uint8_t> right)
{
  return ObCharset::case_insensitive_equal(syntax_text(left), syntax_text(right));
}

uint16_t binding::charset_collation(rust::Slice<const uint8_t> name)
{
  ObString charset_name = syntax_text(name);
  const ObCharsetType charset = ObCharset::charset_type(charset_name.trim());
  return charset == CHARSET_INVALID ? CS_TYPE_INVALID : ObCharset::get_default_collation(charset);
}

uint16_t binding::explicit_collation(rust::Slice<const uint8_t> name, uint16_t source_collation)
{
  const ObCollationType target = ObCharset::collation_type(syntax_text(name));
  if (target == CS_TYPE_INVALID || source_collation == CS_TYPE_INVALID) {
    return target;
  }
  const auto source_charset = ObCharset::charset_type_by_coll(static_cast<ObCollationType>(source_collation));
  return ObCharset::is_valid_collation(source_charset, target) ? target : CS_TYPE_INVALID;
}

int ObSelectResolver::resolve_named_windows_clause(rust::Slice<const peg::Node> windows)
{
  int ret = OB_SUCCESS;
  if (!windows.empty()) {
    current_scope_ = T_NAMED_WINDOWS_SCOPE;
    const auto plan = binding::plan_named_windows(windows);
    for (const size_t index : plan.order) {
      if (OB_FAIL(ret)) { break; }
      CK(index < windows.size());
      ObRawExpr *expression = nullptr;
      OZ(resolve_sql_expr(windows[index], expression));
    }
    if (OB_SUCC(ret) && plan.diagnostic.status != binding::BindStatus::Bound) {
      ret = binding::report_error(plan.diagnostic);
    }
  }
  return ret;
}

int ObSelectResolver::lower_bound_output_target(const binding::StatementBinding &bound)
{
  int ret = OB_SUCCESS;
  if (!bound.output_target.empty()) {
    const auto &target = bound.output_target[0];
    current_scope_ = T_INTO_SCOPE;
    if (target.diagnostic.status != binding::BindStatus::Bound) {
      return binding::report_error(target.diagnostic);
    }
    auto *select = get_select_stmt();
    CK(OB_NOT_NULL(select), OB_NOT_NULL(allocator_));
    void *buffer = nullptr;
    OX(buffer = allocator_->alloc(sizeof(ObSelectIntoItem)));
    if (OB_SUCC(ret) && buffer == nullptr) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    }
    if (OB_SUCC(ret)) {
      auto *item = new (buffer) ObSelectIntoItem();
      if (!target.file.empty()) {
        OZ(lower_bound_file_output(target.file[0], *item));
      } else {
        item->into_type_ = T_INTO_VARIABLES;
        for (const auto &variable : target.variables) {
          ObString owned;
          const auto bytes = rust::Slice<const uint8_t>(variable.name.data(), variable.name.size());
          OZ(ob_write_string(*allocator_, syntax_text(bytes), owned));
          OZ(item->user_vars_.push_back(owned));
          if (OB_FAIL(ret)) { break; }
        }
        OZ(apply_into_variable_casts(*select));
      }
      OX(select->set_select_into(item));
    }
  }
  return ret;
}

int ObSelectResolver::resolve_into_clause(const peg::Node &query)
{
  int ret = OB_SUCCESS;
  const auto kind = peg::query_into_kind(query);
  if (kind != peg::IntoKind::Absent) {
    current_scope_ = T_INTO_SCOPE;
    ObSelectIntoItem *into_item = NULL;
    ObSelectStmt *select_stmt = get_select_stmt();
    if (OB_ISNULL(allocator_)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_ISNULL(into_item = static_cast<ObSelectIntoItem *>
                         (allocator_->alloc(sizeof(ObSelectIntoItem))))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_ISNULL(select_stmt)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      const auto placement = binding::into_placement_error(
          is_sub_stmt_ || is_in_set_query(), params_.is_from_create_view_);
      if (placement.status != binding::BindStatus::Bound) {
        return binding::report_error(placement);
      }
      new(into_item) ObSelectIntoItem();
      if (kind == peg::IntoKind::Variables) {
        into_item->into_type_ = T_INTO_VARIABLES;
        OZ(resolve_into_variables(peg::query_into_variables(query),
            into_item->user_vars_, into_item->pl_vars_, select_stmt));
      } else {
        const auto *effects = params_.parameterization_ == nullptr ? nullptr : params_.parameterization_->effects();
        const auto output = binding::bind_file_destination(query, effects);
        CK(output.size() == 1);
        OZ(lower_bound_file_output(output[0], *into_item));
      }
      if (OB_SUCC(ret)) {
        select_stmt->set_select_into(into_item);
      }
    }
  }
  return ret;
}


int ObSelectResolver::resolve_column_ref_in_all_namespace(
  const ObQualifiedName &q_name,
  ObRawExpr *&real_ref_expr)
{
  int ret = OB_SUCCESS;
  //first, find column in current namespace
  // mysql5.6 alias name cannot appear in the where clause, but can appear in group by, having, order by clauses
  // If the ordinary column and alias name are duplicate, then prioritize the base column in the group by, having clause, and report WARNING
  //order by clause, prioritize using alias name
  if (OB_UNLIKELY(T_ORDER_SCOPE == current_scope_)) {
    if (params_.is_column_ref_) {
      // should raise an error
      // select id + 1 as data, data from test order by data
      // select id as data, data from test order by data
      if (OB_FAIL(resolve_column_ref_alias_first(q_name, real_ref_expr))) {
        LOG_WARN_IGNORE_COL_NOTFOUND(ret, "resolve column ref alias first failed", K(ret), K(q_name));
      }
    } else {
      // if the item behind order by is an expr in mysql mode, then we should resolve column
      // select id as data, data from test order by data + 1;
      // select id as data, data from test order by sum(data);
      // select id + 1 as data, data from test order by sum(data);
      if (OB_FAIL(resolve_column_ref_table_first(q_name, real_ref_expr, false))) {
        LOG_WARN_IGNORE_COL_NOTFOUND(ret, "resolve column ref table first failed", K(ret), K(q_name));
      }
    }
  } else if (OB_UNLIKELY(T_HAVING_SCOPE == current_scope_)) {
    if (OB_FAIL(resolve_column_ref_for_having(q_name, real_ref_expr))) {
      LOG_WARN_IGNORE_COL_NOTFOUND(ret, "resolve column ref for having failed", K(ret), K(q_name));
    }
  } else {
    //search column in table columns first
    if (OB_FAIL(resolve_column_ref_table_first(q_name, real_ref_expr))) {
      LOG_WARN_IGNORE_COL_NOTFOUND(ret, "resolve column ref table first failed", K(ret), K(q_name));
    }
  }
  ObQueryRefRawExpr *query_ref = NULL;
  for (ObDMLResolver *cur_resolver = get_parent_namespace_resolver();
      OB_ERR_BAD_FIELD_ERROR == ret && cur_resolver != NULL;
      cur_resolver = cur_resolver->get_parent_namespace_resolver()) {
    ObRawExpr *exec_param = NULL;
    ObIArray<ObExecParamRawExpr*> *query_ref_exec_params = NULL;
    //for insert into t1 values((select c1 from dual)) ==> can't check column c1 in t1;
    if (cur_resolver->get_basic_stmt() != NULL &&
        cur_resolver->get_basic_stmt()->is_insert_stmt()) {
    //INSERT INTO t0 values (1,10) ON DUPLICATE KEY UPDATE b = (SELECT y FROM t1 WHERE x = values(a));
    // ==> should check column a in duplicate key update;
      if (static_cast<ObDelUpdResolver*>(cur_resolver)->is_resolve_insert_update()) {
        if (OB_FAIL(cur_resolver->resolve_column_ref_expr(q_name, real_ref_expr))) {
          LOG_WARN_IGNORE_COL_NOTFOUND(ret, "resolve column ref failed", K(ret), K(q_name));
        }
      }
    } else if (OB_FAIL(cur_resolver->resolve_column_ref_for_subquery(q_name, real_ref_expr))) {
      LOG_WARN_IGNORE_COL_NOTFOUND(ret, "resolve column for subquery failed", K(ret), K(q_name));
    }
    if (OB_FAIL(ret)) {
      //do nothing
    } else if (OB_ISNULL(query_ref_exec_params = cur_resolver->get_query_ref_exec_params())) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(ObRawExprUtils::get_exec_param_expr(*params_.expr_factory_,
                                                           query_ref_exec_params,
                                                           real_ref_expr,
                                                           exec_param))) {
    } else if (OB_FAIL(exec_param->formalize(session_info_))) {
    } else {
      /// succeed to resolve the correlated column, do the replace here
      real_ref_expr = exec_param;
    }
  }
  return ret;
}

int ObSelectResolver::resolve_column_ref_expr(
  const ObQualifiedName &q_name, ObRawExpr *&real_ref_expr)
{
  int ret = OB_SUCCESS;
  // Set whether the resolve column exists in the aggregate functions of this layer, if it exists in the aggregate functions, the columns of this layer do not need to be constrained by only full group by
  if (OB_ISNULL(session_info_)) {
    ret = OB_NOT_INIT;
  } else  if (OB_FALSE_IT(const_cast<ObQualifiedName&>(q_name).current_resolve_level_ = current_level_)) {

  } else if (q_name.parents_expr_info_.has_member(IS_AGG) &&
             !q_name.parents_expr_info_.has_member(IS_WINDOW_FUNC)) {
    const_cast<ObQualifiedName&>(q_name).parent_aggr_level_ = current_level_;
  } else {
    const_cast<ObQualifiedName&>(q_name).parent_aggr_level_ = parent_aggr_level_;
  }
  if (OB_SUCC(ret) && OB_FAIL(resolve_column_ref_in_all_namespace(q_name, real_ref_expr))) {
    LOG_WARN_IGNORE_COL_NOTFOUND(ret, "resolve column ref in all namespace failed", K(ret));
  }
  return ret;
}

//resolve table column reference
//select stmt can access joined table column, generated table column or base table column
int ObSelectResolver::resolve_table_column_ref(const ObQualifiedName &q_name, ObRawExpr *&real_ref_expr)
{
  //search order
  //1. joined table column
  //2. basic table column or generated table column
  int ret = OB_SUCCESS;
  if (OB_FAIL(resolve_table_column_expr(q_name, real_ref_expr))) {
  }
  return ret;
}

int ObSelectResolver::resolve_alias_column_ref(
  const ObQualifiedName &q_name,
  ObRawExpr *&real_ref_expr)
{
  int ret = OB_SUCCESS;
  //resolve column in target list can't reference the alias column
  //such as select 1 as a, (select a) ->error
  //select 1 as a, a; ->error
  ObSelectStmt *select_stmt = get_select_stmt();
  real_ref_expr = NULL;
  if (OB_ISNULL(select_stmt) || OB_ISNULL(q_name.ref_expr_)) {
    ret = OB_NOT_INIT;
  } else if ((current_level_ < q_name.current_resolve_level_) ||current_scope_ != T_FIELD_LIST_SCOPE) {
    // mysql can use parent filed list, so test current_level_ < q_name.current_resolve_level_
    // such as create table t1(c1 int);create table t2(c1 int);select c1 as id /*(level=0)*/, (/*(level=1)*/select c1 from t1 where c1 = id) from t2;
    const SelectItem *cur_item = NULL;
    if (!q_name.tbl_name_.empty()) {
      //select t1.c1 from t1 having t1.c1 > 0   should check if t1 is correct
      //select t1.c1 from t1 having t2.c1 > 0
      //select c1, c2 as c1 from t1 having t1.c1 > 0 //should choose c1
      //select t1.c1 as cc from t1 having t1.c1 > 0; //should found c1
      //select t1.c1 as cc from t1 having t2.c1 > 0; //should not found c1
      for (int32_t i = 0; OB_SUCC(ret) && i < select_stmt->get_select_item_size(); ++i) {
        bool is_hit = false;
        cur_item = &select_stmt->get_select_item(i);
        if (cur_item->expr_ != NULL) {
          ObColumnRefRawExpr *col_expr = NULL;
          if (cur_item->expr_->is_column_ref_expr()) {
            col_expr = static_cast<ObColumnRefRawExpr *>(cur_item->expr_);
          }
          if (NULL == col_expr) {
            continue;
          }
          if (OB_FAIL(ObResolverUtils::check_column_name(
                        session_info_, q_name, *col_expr, is_hit))) {
          } else if (is_hit) {
            if (NULL == real_ref_expr) {
              ret = column_namespace_checker_.check_column_existence_in_using_clause(
                                    col_expr->get_table_id(), col_expr->get_column_name());
              if (OB_SUCC(ret)) {
                real_ref_expr = col_expr;
              }
            } else if (real_ref_expr != col_expr) {
              ret = OB_NON_UNIQ_ERROR;
            }
          }
        } else {
          ret = OB_ERR_UNEXPECTED;
        }
      }
      if (OB_SUCC(ret) && NULL == real_ref_expr) {
        ret = OB_ERR_BAD_FIELD_ERROR;
      }
    } else {
      // first loop, find the matched alias column with expr
      for (int32_t i = 0; OB_SUCC(ret) && i < select_stmt->get_select_item_size(); ++i) {
        cur_item = &select_stmt->get_select_item(i);
        if (ObCharset::case_insensitive_equal(q_name.col_name_, cur_item->alias_name_)) {
          /*
           * Column uniqueness is checked among select items for this path.
           * for example, create table t1(a int, b int, c int); create table t2(a int, b int, c int);
           * select t1.a, t1.b from t1 left join t2 on t1.a = t2.a order by b
           * b refers to t1.b.
           */
          if (NULL == real_ref_expr) {
            if (OB_SUCC(ret)) {
             real_ref_expr = cur_item->expr_;
            }
          } else if (real_ref_expr != cur_item->expr_) {
            ret = OB_NON_UNIQ_ERROR;
          }
        }
      }
      if (OB_SUCC(ret) && NULL == real_ref_expr) {
        // might not found, the caller will check the col_item is NULL or not
        //select c1 as cc from t1 having c1 > 0; //should found c1
        for (int32_t i = 0; i < select_stmt->get_select_item_size(); ++i) {
          cur_item = &select_stmt->get_select_item(i);
          if (cur_item->is_real_alias_ && cur_item->expr_->is_column_ref_expr()) {
            if (ObCharset::case_insensitive_equal(q_name.col_name_, cur_item->expr_name_)) {
              real_ref_expr = cur_item->expr_;
              break;
            }
          }
        }
      }
      if (OB_SUCC(ret) && NULL == real_ref_expr) {
        ret = OB_ERR_BAD_FIELD_ERROR;
      }
    }
  } else {
    ret = OB_ERR_BAD_FIELD_ERROR;
  }
  //group by clause can't use aggregate function alias name
  if (OB_SUCC(ret) && T_GROUP_SCOPE == current_scope_) {
    if (real_ref_expr->has_flag(CNT_AGG)) {
      ret = OB_ILLEGAL_REFERENCE;
      // To be able to give an error for group by
      // Compatible with MySQL error,
      // select count(c1) as c from t1 group by c and select count(c1)
      // as c from t1 group by (select c) error different
    }
  }
  // subquery cannot ref parent aggr/window function alias
  // SELECT SUM(c1) OVER () AS c, (SELECT SUM(c) from t2)  FROM t1;
  // SELECT SUM(c1) AS c, (SELECT SUM(c) from t2)  FROM t1;
  if(OB_SUCC(ret) && current_level_ < q_name.current_resolve_level_ && T_FIELD_LIST_SCOPE == current_scope_) {
    if (real_ref_expr->has_flag(CNT_AGG) ||
        real_ref_expr->has_flag(CNT_WINDOW_FUNC)) {
      ret = OB_ILLEGAL_REFERENCE;
    }
  }

  if (OB_SUCC(ret) && OB_FAIL(wrap_alias_column_ref(q_name, real_ref_expr))) {
  }
  return ret;
}

int ObSelectResolver::resolve_column_ref_in_group_by(
  const ObQualifiedName &q_name,
  ObRawExpr *&real_ref_expr)
{
  int ret = OB_SUCCESS;
  ObSelectStmt *select_stmt = get_select_stmt();
  if (OB_ISNULL(select_stmt)) {
    ret = OB_NOT_INIT;
  } else if (q_name.parent_aggr_level_ < current_level_) {
    //the column don't located in aggregate function in having clause
    // resolve column refs from group by and rollup exprs
    ObSEArray<ObRawExpr*, 16> group_and_rollup_exprs;
    if (OB_FAIL(append(group_and_rollup_exprs, select_stmt->get_group_exprs()))) {
    } else if (OB_FAIL(append(group_and_rollup_exprs, select_stmt->get_rollup_exprs()))) {
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < group_and_rollup_exprs.count(); ++i) {
      bool is_hit = false;
      ObRawExpr *expr = NULL;
      ObColumnRefRawExpr *col_ref = NULL;
      if (OB_ISNULL(expr = group_and_rollup_exprs.at(i))) {
        ret = OB_ERR_UNEXPECTED;
      } else if (!expr->is_column_ref_expr()) {
        // do nothing
      } else if (OB_FALSE_IT(col_ref = static_cast<ObColumnRefRawExpr*>(expr))) {
      } else if (OB_FAIL(ObResolverUtils::check_column_name(session_info_, q_name, *col_ref, is_hit))) {
      } else if (is_hit) {
        if (OB_ISNULL(real_ref_expr)) {
          real_ref_expr = col_ref;
        } else if (real_ref_expr != col_ref) {
          ret = OB_NON_UNIQ_ERROR;
        }
      }
    }
  } else if (OB_FAIL(resolve_table_column_ref(q_name, real_ref_expr))) {
    LOG_WARN_IGNORE_COL_NOTFOUND(ret, "resolve table column ref failed", K(ret));
  }
  if (OB_SUCC(ret) && NULL == real_ref_expr) {
    ret = OB_ERR_BAD_FIELD_ERROR;
  }
  return ret;
}

int ObSelectResolver::resolve_column_ref_alias_first(
  const ObQualifiedName &q_name,
  ObRawExpr *&real_ref_expr)
{
  int ret = OB_SUCCESS;
  //search column ref in alias list first
  //if alias column exist, use alias column, otherwise, search column ref in table columns
  if (OB_FAIL(resolve_alias_column_ref(q_name, real_ref_expr))) {
    if (OB_ERR_BAD_FIELD_ERROR == ret) {
      if (OB_FAIL(resolve_table_column_ref(q_name, real_ref_expr))) {
        LOG_WARN_IGNORE_COL_NOTFOUND(ret, "resolve table column refs failed", K(ret), K(q_name));
      }
    } else {
    }
  }
  return ret;
}

/**
 * The SQL standard requires that HAVING must reference only columns in the GROUP BY clause or
 * columns used in aggregate functions. However, MySQL supports an extension to this behavior,
 * and permits HAVING to refer to columns in the SELECT list and columns in outer subqueries as well
 */
int ObSelectResolver::resolve_column_ref_for_having(
  const ObQualifiedName &q_name,
  ObRawExpr *&real_ref_expr)
{
  int ret = OB_SUCCESS;
  ObRawExpr *check_ref = NULL;
  if (OB_FAIL(resolve_column_ref_in_group_by(q_name, real_ref_expr))) {
    if (OB_ERR_BAD_FIELD_ERROR == ret) {
      if (OB_FAIL(resolve_alias_column_ref(q_name, real_ref_expr))) {
        LOG_WARN_IGNORE_COL_NOTFOUND(
          ret,
          "resolve alias column reference failed",
          K(ret),
          K(q_name));
      }
    } else {
    }
  } else if (OB_FAIL(resolve_alias_column_ref(q_name, check_ref))) {
    //check column whether exists in alias select list
    if (OB_ERR_BAD_FIELD_ERROR == ret) {
      ret = OB_SUCCESS;
    } else {
    }
  } else if (!ObRawExprUtils::is_same_column_ref(real_ref_expr, check_ref)) {
    // if column name exist in both group columns and alias name list,
    // use table column and produce warning msg
    ObString col_name = concat_qualified_name(
      q_name.database_name_, q_name.tbl_name_, q_name.col_name_);
    ObString scope_name = ObString::make_string(get_scope_name(current_scope_));
    LOG_USER_WARN(OB_NON_UNIQ_ERROR,
                  col_name.length(),
                  col_name.ptr(),
                  scope_name.length(),
                  scope_name.ptr());
  }

  return ret;
}

int ObSelectResolver::resolve_column_ref_table_first(
  const ObQualifiedName &q_name,
  ObRawExpr *&real_ref_expr,
  bool need_further_match_alias /* = true */)
{
  int ret = OB_SUCCESS;
  //search column ref in table columns first, follow by alias name
  //if table column exist, check column name whether exist in alias name list
  ObRawExpr *tmp_ref = NULL;
  if (OB_FAIL(resolve_table_column_ref(q_name, real_ref_expr))) {
    if (OB_ERR_BAD_FIELD_ERROR == ret) {
      if (OB_FAIL(resolve_alias_column_ref(q_name, real_ref_expr))) {
        LOG_WARN_IGNORE_COL_NOTFOUND(ret, "resolve alias column ref failed", K(ret), K(q_name));
      }
    } else if (OB_NON_UNIQ_ERROR == ret &&
               T_GROUP_SCOPE == current_scope_) {
      // in mysql mode, for t1(c1, c2), t2(c1, c2), select t1.c1 from t1, t2 group by c1;
      // the c1 in group by is resolved as t1.c1 in select items.
      if (OB_FAIL(resolve_alias_column_ref(q_name, real_ref_expr))) {
        ret = OB_NON_UNIQ_ERROR;
      }
    } else {
    }
  } else if (need_further_match_alias) {
    if (OB_FAIL(resolve_alias_column_ref(q_name, tmp_ref))) {
      if (OB_ERR_BAD_FIELD_ERROR == ret || OB_ILLEGAL_REFERENCE == ret) {
        ret = OB_SUCCESS;
      } else {
      }
    } else if (!ObRawExprUtils::is_same_column_ref(real_ref_expr, tmp_ref)) {
      //if column name exist in both table columns and alias name list, use table column and produce warning msg
      ObString col_name = concat_qualified_name(q_name.database_name_, q_name.tbl_name_, q_name.col_name_);
      ObString scope_name = ObString::make_string(get_scope_name(current_scope_));
      LOG_USER_WARN(OB_NON_UNIQ_ERROR, col_name.length(), col_name.ptr(), scope_name.length(), scope_name.ptr());
    }
  }
  return ret;
}


int ObSelectResolver::check_special_join_table(const TableItem &join_table, bool is_left_child, peg::JoinKind join_type)
{
  int ret = OB_SUCCESS;
  if (is_left_child) {
    if (join_table.is_fake_cte_table() && cte_ctx_.is_with_resolver()
        && (peg::JoinKind::Right == join_type || peg::JoinKind::Full == join_type)) {
      ret = OB_ERR_ILLEGAL_JOIN_IN_RECURSIVE_CTE;
    }
  } else {
    if (join_table.is_fake_cte_table() && cte_ctx_.is_with_resolver()
        && (peg::JoinKind::Left == join_type || peg::JoinKind::Full == join_type)) {
      ret = OB_ERR_ILLEGAL_JOIN_IN_RECURSIVE_CTE;
    }
  }
  return ret;
}
//find coalesce_expr in joined table
//@param jointable_idx: the index of joinedtable, use to match correct using_columns/coalesce_expr in
//               jointable_using_columns and jointable_coalesce_exprs_
int ObSelectResolver::recursive_find_coalesce_expr(const JoinedTable *&joined_table,
                                                    const ObString &cname,
                                                    ObRawExpr *&coalesce_expr)
{
  int ret = OB_SUCCESS;
  bool found = false;
  ResolverJoinInfo *join_info = NULL;
  if (get_joininfo_by_id(joined_table->table_id_, join_info) && join_info->coalesce_expr_.count() > 0)
  {
    for (int i = 0; !found && i < join_info->coalesce_expr_.count(); i++) {
      if (ObCharset::case_insensitive_equal(join_info->using_columns_.at(i), cname)) {
        coalesce_expr = join_info->coalesce_expr_.at(i);
        found = true;
      }
    }
  }

  if (!found) {
    if (RIGHT_OUTER_JOIN == joined_table->joined_type_) {
      if (TableItem::JOINED_TABLE == joined_table->right_table_->type_) {
        const JoinedTable *right_table = static_cast<const JoinedTable*>(joined_table->right_table_);
        OZ(SMART_CALL(recursive_find_coalesce_expr(right_table, cname, coalesce_expr)));
      }
    } else if (TableItem::JOINED_TABLE == joined_table->left_table_->type_) {
      const JoinedTable *left_table = static_cast<const JoinedTable*>(joined_table->left_table_);
      OZ(SMART_CALL(recursive_find_coalesce_expr(left_table, cname, coalesce_expr)));
    }
  }
  return ret;
}

int ObSelectResolver::resolve_subquery_info(const ObIArray<ObSubQueryInfo> &subquery_info)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(session_info_)) {
    ret = OB_NOT_INIT;
  } else if (current_level_ + 1 >= OB_MAX_SUBQUERY_LAYER_NUM && subquery_info.count() > 0) {
    ret = OB_NOT_SUPPORTED;
    LOG_USER_ERROR(OB_NOT_SUPPORTED, "too many levels of subqueries");
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < subquery_info.count(); i++) {
    const ObSubQueryInfo &info = subquery_info.at(i);
    ObSelectResolver subquery_resolver(params_);
    subquery_resolver.set_current_level(current_level_ + 1);
    subquery_resolver.set_is_sub_stmt(true);
    subquery_resolver.set_parent_namespace_resolver(this);
    subquery_resolver.set_current_view_level(current_view_level_);
    subquery_resolver.set_in_exists_subquery(info.parents_expr_info_.has_member(IS_EXISTS));
    set_query_ref_exec_params(info.ref_expr_ == NULL ? NULL : &info.ref_expr_->get_exec_params());
    resolve_alias_for_subquery_ = !(T_FIELD_LIST_SCOPE == current_scope_
                                   && info.parents_expr_info_.has_member(IS_AGG));
    if (OB_FAIL(subquery_resolver.add_parent_gen_col_exprs(gen_col_exprs_))) {
    }
    OZ( subquery_resolver.set_cte_ctx(cte_ctx_, true, true) );
    OZ( add_cte_table_to_children(subquery_resolver) );
    if (info.parents_expr_info_.has_member(IS_AGG)) {
      subquery_resolver.set_parent_aggr_level(current_level_);
    } else if (is_only_full_group_by_on(session_info_->get_sql_mode())) {
      subquery_resolver.set_parent_aggr_level(parent_aggr_level_);
    }
    OZ ( do_resolve_subquery_info(info, subquery_resolver) );
    set_query_ref_exec_params(NULL);
  }
  return ret;
}

//can't find column in current namespace, continue to search column in all parent namespace
//compatible with mysql, use of the outer subqueries column follow these rules
//if subquery in having clause, 1. use column in group by, 2. use column in select list
//such as: select c2 as c1 from t1 group by c1 having c2>(select t1.c1 from t) -> use
// t1.c1 in group by
//select c1 from t1 group by c2 having c2>(select t1.c3 from t) -> error, t1.c3 not
// in group by or select list
//if subquery in others clause, 1. use column in table columns, 2. use column in select list
//such as: t1(c1, c2), t2(a), select c1 as c2 from t1 group by (select c2 from t2) -> use t1.c2
//select c1 as c2 from t1 order by (select c2 from t2) -> use t1.c2
//but order by not in subquery will use alias name first, such as: select c1 as c2
// from t1 order by c2 -> use t1.c1
int ObSelectResolver::resolve_column_ref_for_subquery(
  const ObQualifiedName &q_name,
  ObRawExpr *&real_ref_expr)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(T_HAVING_SCOPE == current_scope_)) {
    if (OB_FAIL(resolve_column_ref_in_group_by(q_name, real_ref_expr))) {
      LOG_WARN_IGNORE_COL_NOTFOUND(ret, "resolve column ref in group by failed", K(ret), K(q_name));
    }
  } else if (OB_FAIL(resolve_table_column_ref(q_name, real_ref_expr))) {
    LOG_WARN_IGNORE_COL_NOTFOUND(ret, "resolve table column failed", K(ret), K(q_name));
  }
  if (OB_ERR_BAD_FIELD_ERROR == ret && resolve_alias_for_subquery_) {
    if (OB_FAIL(resolve_alias_column_ref(q_name, real_ref_expr))) {
      LOG_WARN_IGNORE_COL_NOTFOUND(ret, "resolve alias column ref failed", K(ret), K(q_name));
    }
  }
  return ret;
}

int ObSelectResolver::wrap_alias_column_ref(
  const ObQualifiedName &q_name,
  ObRawExpr *&real_ref_expr)
{
  int ret = OB_SUCCESS;
  //aggr in window function isn't used to wrap column ref, just only expand alias column, and do
  //wrap alias column ref is used to help analyze aggregate pullup for alias column in aggr. the
  //other situation should expand alias column directly.
  //eg: select sum(t1.c1) from t1 order by (select sum(t1.c1) from t2);
  // sum(t1.c1) in subquery is from parent stmt.
  if (!q_name.parents_expr_info_.has_member(IS_WINDOW_FUNC) &&
      q_name.parent_aggr_level_ >= 0 &&
      current_level_ <= q_name.parent_aggr_level_) {
    ObAliasRefRawExpr *alias_expr = NULL;
    if (OB_FAIL(ObRawExprUtils::build_alias_column_expr(
                  *params_.expr_factory_,
                  real_ref_expr,
                  current_level_,
                  alias_expr))) {
    } else {
      real_ref_expr = alias_expr;
    }
  }
  return ret;
}

int ObSelectResolver::mark_nested_aggr_if_required(
    const ObIArray<ObAggFunRawExpr*> &aggr_exprs)
{
  int ret = OB_SUCCESS;
  ObSelectStmt *stmt = static_cast<ObSelectStmt*>(get_stmt());
  if (OB_ISNULL(stmt)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (!has_nested_aggr_) {
    for (int64_t i = 0; OB_SUCC(ret) && i < aggr_exprs.count(); i++) {
      if (OB_ISNULL(aggr_exprs.at(i))) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(aggr_exprs.at(i)->extract_info())) {
      } else if (aggr_exprs.at(i)->contain_nested_aggr()) {
        has_nested_aggr_ = true;
        break;
      }
    }
  }
  if (OB_SUCC(ret) && has_nested_aggr_) {
    ObArray<ObAggFunRawExpr*> param_aggrs;
    ObArray<ObWinFunRawExpr *> param_winfuncs;
    ret = OB_ERR_INVALID_GROUP_FUNC_USE;
    for (int64_t i = 0; OB_SUCC(ret) && i < aggr_exprs.count(); ++i) {
      ObAggFunRawExpr *aggr = NULL;
      if (OB_ISNULL(aggr = aggr_exprs.at(i))) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(aggr_exprs.at(i)->extract_info())) {
      } else if (aggr->has_flag(CNT_AGG) ||
                 aggr->has_flag(CNT_WINDOW_FUNC)) {
        for (int64_t j = 0; OB_SUCC(ret) && j < aggr->get_param_count(); ++j) {
          if (OB_FAIL(ObTransformUtils::extract_aggr_expr(aggr->get_param_expr(j),
                                                          param_aggrs))) {
          } else if (OB_FAIL(ObTransformUtils::extract_winfun_expr(aggr->get_param_expr(j),
                                                                   param_winfuncs))) {
          }
        }
      }
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < param_winfuncs.count(); ++i) {
      if (OB_ISNULL(param_winfuncs.at(i))) {
        ret = OB_ERR_UNEXPECTED;
      } else if (param_winfuncs.at(i)->has_flag(CNT_AGG)) {
        ret = OB_ERR_INVALID_GROUP_FUNC_USE;
      }
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < param_aggrs.count(); ++i) {
      if (OB_ISNULL(param_aggrs.at(i))) {
        ret = OB_ERR_UNEXPECTED;
      } else if (param_aggrs.at(i)->contain_nested_aggr()) {
        ret = OB_ERR_INVALID_GROUP_FUNC_USE;
      } else {
        param_aggrs.at(i)->set_nested_aggr_inner_stmt(true);
      }
    }
  }
  return ret;
}

int ObSelectResolver::resolve_aggr_exprs(ObRawExpr *&expr, ObIArray<ObAggFunRawExpr*> &aggr_exprs,
    const bool need_analyze/* = true*/)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(params_.expr_factory_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(mark_nested_aggr_if_required(aggr_exprs))) {
  } else if (need_analyze) {
    for (int64_t i = 0; OB_SUCC(ret) && i < aggr_exprs.count(); ++i) {
      ObRawExpr *final_aggr = NULL;
      ObAggrExprPushUpAnalyzer aggr_pushup_analyzer(*this);
      if (OB_ISNULL(aggr_exprs.at(i))) {
        ret = OB_INVALID_ARGUMENT;
      } else if (OB_FAIL(aggr_pushup_analyzer.analyze_and_push_up_aggr_expr(*params_.expr_factory_,
                                                                            aggr_exprs.at(i),
                                                                            final_aggr))) {
      } else if (final_aggr != aggr_exprs.at(i)) {
        if (OB_FAIL(ObRawExprUtils::replace_ref_column(expr, aggr_exprs.at(i), final_aggr))) {
        } else { /*do nothing.*/ }
      }
    }
  }
  return ret;
}

int ObSelectResolver::resolve_win_func_exprs(ObRawExpr *&expr, common::ObIArray<ObWinFunRawExpr*> &win_exprs)
{
  int ret = OB_SUCCESS;
  ObSelectStmt *select_stmt = get_select_stmt();
  if (OB_ISNULL(expr) || OB_ISNULL(select_stmt)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < win_exprs.count(); ++i) {
      ObWinFunRawExpr *win_expr = static_cast<ObWinFunRawExpr *>(win_exprs.at(i));
      ObAggFunRawExpr *agg_expr = win_expr->get_agg_expr();
      if (OB_ISNULL(win_expr)) {
        ret = OB_INVALID_ARGUMENT;
      } else if (OB_UNLIKELY(select_stmt->is_set_stmt())) {
        ret = OB_ERR_AGGREGATE_ORDER_FOR_UNION;
      } else if (OB_ISNULL(agg_expr)) {
      } else if (OB_FAIL(agg_expr->formalize(session_info_))) {
      } else {/*do nothing.*/}
      ObWinFunRawExpr *final_win_expr = NULL;
      const int64_t N = select_stmt->get_window_func_exprs().count();
      if (OB_SUCC(ret)) {
        if (OB_FAIL(check_ntile_compatiable_with_mysql(win_expr))) {
        } else if (OB_FAIL(select_stmt->get_same_win_func_item(win_expr, final_win_expr))) {
        } else if (OB_ISNULL(final_win_expr)) {
          ret = select_stmt->add_window_func_expr(win_expr);
        } else if (OB_FAIL(ObRawExprUtils::replace_ref_column(expr, win_exprs.at(i), final_win_expr))) {
        } else {/*do nothing.*/}
      }
    }
  }
  return ret;
}

int ObSelectResolver::add_aggr_expr(ObAggFunRawExpr *&final_aggr_expr)
{
  int ret = OB_SUCCESS;
  ObAggFunRawExpr *same_aggr_expr = NULL;
  ObSelectStmt *select_stmt = get_select_stmt();
  if (OB_ISNULL(select_stmt) || OB_ISNULL(final_aggr_expr) || OB_ISNULL(session_info_)) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(select_stmt->is_set_stmt())) {
    ret = OB_ERR_AGGREGATE_ORDER_FOR_UNION;
    LOG_WARN("can't use aggregate function in union stmt");
  } else if (OB_FAIL(select_stmt->check_and_get_same_aggr_item(final_aggr_expr, // Here the judgment is actually wrong
                                                               same_aggr_expr))) {
  } else if (same_aggr_expr != NULL) {
    final_aggr_expr = same_aggr_expr;
  } else if (OB_FAIL(select_stmt->add_agg_item(*final_aggr_expr))) {
  }
  if (OB_SUCC(ret) && is_only_full_group_by_on(session_info_->get_sql_mode())) {
    standard_group_checker_.set_has_group(true);
  }
  return ret;
}

int ObSelectResolver::add_unsettled_column(ObRawExpr *column_expr)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(session_info_)) {
    ret = OB_NOT_INIT;
  } else if (T_HAVING_SCOPE == current_scope_) {
    if (OB_FAIL(check_column_ref_in_group_by_or_field_list(column_expr))) {
      LOG_WARN_IGNORE_COL_NOTFOUND(ret, "check column ref in group by failed", K(ret));
    }
  }
  return ret;
}

/**
 * create table t1(a int, b int);
 * create table t2(c int);
 * SELECT a FROM t1 GROUP BY a HAVING a IN (SELECT c FROM t2 WHERE MAX(b)>20)
 * In the above query, b is located inside max(), but at this point, max() is still within the subquery, we cannot determine if b is a valid column in the upper level
 * For the having clause, mysql considers that columns in the having clause must appear in group exprs or in aggregate functions
 * as well as field list, columns appearing in aggregate functions can come from any column in the current table, do not need to appear in group by
 * When resolving b, it is still undetermined whether b truly resides in an aggregate function, because the aggregate function may be pushed up, or it may not be pushed up
 * During column resolution, we will consider all columns in aggregate functions as existing in aggregate functions, no need to be constrained by group by
 * During the process of aggregate function push-up, after determining the final level of the aggregate function, we will then push back
 * columns that do not appear in aggregate functions to their respective levels for group by exprs checking
 */
int ObSelectResolver::check_column_ref_in_group_by_or_field_list(const ObRawExpr *column_ref) const
{
  int ret = OB_SUCCESS;
  bool found_expr = false;
  const ObSelectStmt *select_stmt = static_cast<const ObSelectStmt*>(stmt_);
  if (OB_ISNULL(select_stmt) || OB_ISNULL(column_ref)) {
    ret = OB_NOT_INIT;
  } else if (column_ref->is_column_ref_expr()) {
    const ObColumnRefRawExpr *column_expr = static_cast<const ObColumnRefRawExpr*>(column_ref);
    for (int64_t i = 0;
         OB_SUCC(ret) && !found_expr && i < select_stmt->get_group_expr_size();
         ++i) {
      if (select_stmt->get_group_exprs().at(i) == column_ref) {
        found_expr = true;
      }
    }
    for (int64_t i = 0;
         OB_SUCC(ret) && !found_expr && i < select_stmt->get_select_item_size();
         ++i) {
      if (select_stmt->get_select_item(i).expr_ == column_ref) {
        found_expr = true;
      }
    }
    if (OB_SUCC(ret) && !found_expr) {
      ret = OB_ERR_BAD_FIELD_ERROR;
      ObString column_name = concat_qualified_name(
        column_expr->get_database_name(),
        column_expr->get_table_name(),
        column_expr->get_column_name());
      ObString scope_name = ObString::make_string(get_scope_name(current_scope_));
      LOG_USER_ERROR(
        OB_ERR_BAD_FIELD_ERROR,
        column_name.length(),
        column_name.ptr(),
        scope_name.length(),
        scope_name.ptr());
    }
  }
  return ret;
}
int ObSelectResolver::check_in_sysview(bool &in_sysview) const
{
  int ret = OB_SUCCESS;
  in_sysview = params_.is_from_show_resolver_ || params_.is_in_sys_view_;
  return ret;
}
// ntile(arg1) (partition by arg2...) requires arg1 = arg2 or calculations
// based on arg2, like group by and select validity checks.
int ObSelectResolver::check_win_func_arg_valid(ObSelectStmt *select_stmt,
                                               const ObItemType func_type,
                                               common::ObIArray<ObRawExpr *> &arg_exp_arr,
                                               common::ObIArray<ObRawExpr *> &partition_exp_arr)
{
  int ret = OB_SUCCESS;
  if (T_WIN_FUN_NTILE == func_type || T_FUN_GROUP_CONCAT == func_type) {
    if (OB_ISNULL(select_stmt)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      // skip add const constraint during prepare stage in PL
      const ParamStore *param_store = (NULL != params_.secondary_namespace_) ? NULL : params_.param_list_;
      if (OB_FAIL(ObGroupByChecker::check_analytic_function(param_store,
                                                            select_stmt,
                                                            arg_exp_arr,
                                                            partition_exp_arr))) {
      }
    }
  }
  return ret;
}

int ObSelectResolver::check_window_exprs()
{
  int ret = OB_SUCCESS;
  ObSelectStmt *select_stmt = get_select_stmt();
  if (OB_ISNULL(select_stmt)) {
    ret = OB_ERR_UNEXPECTED;
  }

  for (int64_t i = 0; OB_SUCC(ret) && i < select_stmt->get_window_func_exprs().count(); ++i) {
    ObWinFunRawExpr *win_expr = select_stmt->get_window_func_exprs().at(i);
    if (OB_ISNULL(win_expr)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (win_expr->get_agg_expr() != NULL &&
               win_expr->get_agg_expr()->has_flag(CNT_WINDOW_FUNC)) {
      ret = OB_ERR_INVALID_WINDOW_FUNC_USE;
    } else {
      const ObIArray<ObRawExpr *> &partition_exprs = win_expr->get_partition_exprs();
      const ObIArray<OrderItem> &order_items = win_expr->get_order_items();
      ObSEArray<ObRawExpr *, 4> exprs;
      ObSEArray<ObRawExpr *, 4> arg_exprs;
      ObRawExpr *bound_expr_arr[2] = {NULL, NULL};
      bool need_check_order_datatype = false;
      for (int64_t j = 0; OB_SUCC(ret) && j < partition_exprs.count(); ++j) {
        ret = exprs.push_back(partition_exprs.at(j));
      }
      for (int64_t j = 0; OB_SUCC(ret) && j < order_items.count(); ++j) {
        ret = exprs.push_back(order_items.at(j).expr_);
      }
      if (OB_SUCC(ret) && win_expr->get_upper().interval_expr_ != NULL) {
        ret = exprs.push_back(win_expr->get_upper().interval_expr_);
        bound_expr_arr[0] = win_expr->get_upper().interval_expr_;
      }
      if (OB_SUCC(ret) && win_expr->get_lower().interval_expr_ != NULL) {
        ret = exprs.push_back(win_expr->get_lower().interval_expr_);
        bound_expr_arr[1] = win_expr->get_lower().interval_expr_;
      }
      for (int64_t j = 0; OB_SUCC(ret) && j < exprs.count(); ++j) {
        ObRawExpr *expr = exprs.at(j);
        if (OB_UNLIKELY(expr->has_flag(CNT_WINDOW_FUNC))) {
          ret = OB_ERR_INVALID_WINDOW_FUNC_USE;
        }
      }
      if (OB_FAIL(ret)) {
        //do nothing...
      } else {
        if (OB_FAIL(arg_exprs.assign(win_expr->get_func_params()))) {
        }
      }
      // Check analysis function parameters and partition by whether they meet the requirements
      if (OB_SUCC(ret) && OB_FAIL(check_win_func_arg_valid(select_stmt,
                                                           win_expr->get_func_type(),
                                                           arg_exprs,
                                                           const_cast<ObIArray<ObRawExpr *>&>(partition_exprs)))) {
      }
      // Check data type validity when frame is range.
      if (OB_SUCC(ret) && need_check_order_datatype) {
        if (1 != order_items.count()) {
          ret = OB_ERR_INVALID_WINDOW_FUNC_USE;

        } else if (OB_ISNULL(order_items.at(0).expr_)) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          for (int64_t i = 0; OB_SUCC(ret) && i < 2; ++ i) {
            const ObObjType &order_res_type = order_items.at(0).expr_->get_data_type();
            if (bound_expr_arr[i] != NULL) {
              if (ob_is_numeric_type(bound_expr_arr[i]->get_data_type())
                  || ob_is_string_tc(bound_expr_arr[i]->get_data_type())
                  || ob_is_interval_tc(bound_expr_arr[i]->get_data_type())) {
                if (ob_is_otimestampe_tc(order_res_type)) {
                  if (!ob_is_interval_tc(bound_expr_arr[i]->get_data_type())) {
                    ret = OB_ERR_INVALID_WINDOW_FUNC_USE;
                  }
                } else if (!ob_is_numeric_type(order_res_type) && !ob_is_datetime_tc(order_res_type)
                    && !ob_is_date_tc(order_res_type)) {
                  ret = OB_ERR_INVALID_WINDOW_FUNC_USE;
                }
              } else {
                //to do: support interval here we need to handle the interval case
                ret = OB_ERR_INVALID_WINDOW_FUNC_USE;
              }
            }
          }
        }
      }
    }
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < select_stmt->get_having_exprs().count() +
         select_stmt->get_group_exprs().count(); ++i) {
    ObRawExpr *expr = i < select_stmt->get_having_exprs().count() ?
       select_stmt->get_having_exprs().at(i) :
       select_stmt->get_group_exprs().at(i - select_stmt->get_having_exprs().count());
    if (OB_ISNULL(expr)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_UNLIKELY(expr->has_flag(CNT_WINDOW_FUNC))) {
      ret = OB_ERR_INVALID_WINDOW_FUNC_USE;
    }
  }

  return ret;
}

/*
 *  The recursive component of the UNION ALL in a recursive WITH clause
 *  element used an operation that was currently not supported.  The
 *  following should not be used in the recursive branch of the
 *  UNION ALL operation: GROUP BY, DISTINCT, MODEL, grouping sets,
 *  CONNECT BY, window functions, HAVING, aggregate functions.
 **/
int ObSelectResolver::check_unsupported_operation_in_recursive_branch()
{
  int ret = OB_SUCCESS;
  ObSelectStmt *select_stmt = get_select_stmt();
  if (!cte_ctx_.is_recursive()) {
    // Do nothing
  } else if (cte_ctx_.cte_resolve_level_ >= 2) {
    // Recursive table cann't be quoted in a subquery,
    // Q1:
    // with cte(c1) as (select 1 from dual union all select c1 + 1 from (select * from cte where c1 < 3) where c1 < 5) select * from cte;
    // You will got a error, 32042. 00000 -  "recursive WITH clause must reference itself directly in one of the UNION ALL branches"
    // Q2:
    // with cte(c,d) AS (SELECT c1,c2 from t1 where c1 < 3 union all select c+1, d+1 from cte, t2 where t2.c1 = c and t2.c2 > some (select c1 from t44  t99 group by c1)) select * from cte;
    // No need to check subquery at the rigth union, because recursive table cann't be here.
    // So.do nothing
  } else if (OB_ISNULL(select_stmt)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    if (select_stmt->has_order_by() ||
        select_stmt->has_distinct() ||
        select_stmt->has_having() ||
        select_stmt->has_group_by() ||
        !select_stmt->get_window_func_exprs().empty() ||
        !select_stmt->get_aggr_items().empty()) {
      ret = OB_ERR_CTE_ILLEGAL_RECURSIVE_BRANCH;
    }
  }
  return ret;
}

int ObSelectResolver::resolve_all_fake_cte_table_columns(const TableItem &table_item, common::ObIArray<ColumnItem> *column_items)
{
  return ObDMLResolver::resolve_all_basic_table_columns(table_item, false, column_items);
}

int ObSelectResolver::check_recursive_cte_usage(const ObSelectStmt &select_stmt)
{
  int ret = OB_SUCCESS;
  int64_t fake_cte_table_count = 0;
  for (int64_t i = 0; i < select_stmt.get_table_items().count(); ++i) {
    const TableItem *table_item = select_stmt.get_table_items().at(i);
    if (table_item->is_fake_cte_table()) {
      fake_cte_table_count++;
    }
  }
  if (cte_ctx_.invalid_recursive_union() && fake_cte_table_count >= 1) {
    ret = OB_NOT_SUPPORTED;
    LOG_USER_ERROR(OB_NOT_SUPPORTED, "recursive UNION DISTINCT in Recursive Common Table Expression");
  } else if (fake_cte_table_count > 1) {
    ret = OB_ERR_CTE_RECURSIVE_QUERY_NAME_REFERENCED_MORE_THAN_ONCE;
  }
  return ret;
}

int ObSelectResolver::check_correlated_column_ref(const ObSelectStmt &select_stmt, ObRawExpr *expr, bool &correalted_query)
{
  int ret = OB_SUCCESS;
  if (expr->is_column_ref_expr()) {
    ObColumnRefRawExpr *col_expr = static_cast<ObColumnRefRawExpr*>(expr);
    uint64_t table_id = col_expr->get_table_id();
    const TableItem *table_item = nullptr;
    if (nullptr == (table_item = select_stmt.get_table_item_by_id(table_id))) {
      correalted_query = true;
    } else {
      LOG_DEBUG("Find table item", K(*select_stmt.get_table_item_by_id(table_id)));
    }
  }
  if (!correalted_query) {
    int64_t param_expr_count = expr->get_param_count();
    for (int64_t i = 0; i < param_expr_count && !correalted_query; ++i) {
      ObRawExpr *param_expr = expr->get_param_expr(i);
      if (OB_ISNULL(param_expr)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(SMART_CALL(check_correlated_column_ref(select_stmt, param_expr,
                                                                correalted_query)))) {
      }
    }
  }
  return ret;
}

int ObSelectResolver::check_ntile_compatiable_with_mysql(ObWinFunRawExpr *win_expr)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(win_expr)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (T_WIN_FUN_NTILE == win_expr->get_func_type()) {
    if (1 != win_expr->get_func_params().count()) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      ObRawExpr *func_param = win_expr->get_func_params().at(0);
      bool is_valid = true;
      if (OB_ISNULL(func_param)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(check_ntile_validity(func_param, is_valid))) {
      } else if (!is_valid) {
        ret = OB_ERR_NOT_CONST_EXPR;
      }
    }
  }
  return ret;
}

int ObSelectResolver::check_ntile_validity(const ObRawExpr *expr,
                                           bool &is_valid)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(expr)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (expr->is_column_ref_expr() ||
             expr->is_aggr_expr() ||
             expr->is_win_func_expr() ||
             expr->get_expr_type() == T_FUN_SYS_RANDOM ||
             expr->get_expr_type() == T_FUN_SYS_RAND) {
    is_valid = false;
  } else if (expr->is_exec_param_expr()) {
    if (OB_FAIL(SMART_CALL(check_ntile_validity(static_cast<const ObExecParamRawExpr *>(expr)->get_ref_expr(),
                                                is_valid)))) {
    }
  }
  for (int64_t i = 0; OB_SUCC(ret) && is_valid && i < expr->get_param_count(); ++i) {
    if (OB_FAIL(SMART_CALL(check_ntile_validity(expr->get_param_expr(i),
                                                is_valid)))) {
    }
  }
  if (OB_SUCC(ret) && expr->is_query_ref_expr()) {
    if (OB_FAIL(SMART_CALL(check_ntile_validity(static_cast<const ObQueryRefRawExpr *>(expr)->get_ref_stmt(),
                                                is_valid)))) {
    }
  }
  return ret;
}

int ObSelectResolver::check_ntile_validity(const ObSelectStmt *stmt,
                                           bool &is_valid) {
  int ret = OB_SUCCESS;
  ObArray<ObSelectStmt*> child_stmts;
  ObArray<ObRawExpr *> relation_exprs;
  if (OB_ISNULL(stmt)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (stmt->is_const_values_table_query()) {
    is_valid = true;
  } else if (stmt->get_column_size() > 0 ||
             stmt->get_window_func_count() > 0 ||
             stmt->get_aggr_item_size() > 0) {
    is_valid = false;
  } else if (OB_FAIL(stmt->get_child_stmts(child_stmts))) {
  } else if (OB_FAIL(stmt->get_relation_exprs(relation_exprs))) {
  }
  for (int64_t i = 0; OB_SUCC(ret) && is_valid && i < relation_exprs.count(); ++i) {
    if (OB_FAIL(check_ntile_validity(relation_exprs.at(i), is_valid))) {
    }
  }
  for (int64_t i = 0; OB_SUCC(ret) && is_valid && i < child_stmts.count(); ++i) {
    if (OB_FAIL(check_ntile_validity(child_stmts.at(i), is_valid))) {
    }
  }
  return ret;
}

/**
 * Subqueries may return multiple columns in select items only when the
 * subquery is a parameter for EXISTS or NOT EXISTS.
 */
int ObSelectResolver::check_subquery_return_one_column(const ObRawExpr &expr, bool is_exists_param)
{
  int ret = OB_SUCCESS;
  if (expr.has_flag(IS_SUB_QUERY)) {
    const ObQueryRefRawExpr &query_expr = static_cast<const ObQueryRefRawExpr&>(expr);
    if (1 != query_expr.get_output_column() && !is_exists_param) {
      ret = OB_ERR_TOO_MANY_VALUES;
      LOG_WARN("subquery return too many columns", K(query_expr.get_output_column()));
    }
  } else {
    bool is_exists_param = T_OP_EXISTS == expr.get_expr_type() || T_OP_NOT_EXISTS == expr.get_expr_type();
    for (int64_t i = 0; OB_SUCC(ret) && i < expr.get_param_count(); ++i) {
      const ObRawExpr *cur_expr = expr.get_param_expr(i);
      if (OB_ISNULL(cur_expr)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (!cur_expr->has_flag(CNT_SUB_QUERY)) {
        // do nothing
      } else if (OB_FAIL(check_subquery_return_one_column(*cur_expr, is_exists_param))) {
      }
    }
  }
  return ret;
}


/*fetch clause:
*[OFFSET offset {ROW | ROWS}] FETCH {NEXT | FIRST} {rowcount| percent PERCENT} {ROW | ROWS} {ONLY | WITH TIES}
 */

int ObSelectResolver::check_auto_gen_column_names() {
  int ret = OB_SUCCESS;
  ObSelectStmt *select_stmt = get_select_stmt();
  if (OB_ISNULL(select_stmt)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(recursive_check_auto_gen_column_names(select_stmt, true))) {
  }
  return ret;
}

int ObSelectResolver::recursive_check_auto_gen_column_names(ObSelectStmt *select_stmt,
                                                            bool in_outer_stmt) {
  int ret = OB_SUCCESS;
  ObSEArray<ObSelectStmt*, 4> child_stmts;
  if (OB_ISNULL(select_stmt) || OB_ISNULL(allocator_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(select_stmt->get_child_stmts(child_stmts))) {
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < child_stmts.count(); i++) {
    ObSelectStmt *child_stmt = child_stmts.at(i);
    if (OB_ISNULL(child_stmt)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(SMART_CALL(recursive_check_auto_gen_column_names(child_stmt, false)))) {
    }
  }

  for (int64_t i = 0; OB_SUCC(ret) && i < select_stmt->get_select_item_size(); ++i) {
    SelectItem *select_item = &(select_stmt->get_select_item(i));
    if (OB_ISNULL(select_item) || OB_ISNULL(select_item->expr_)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(recursive_update_column_name(select_stmt, select_item->expr_))) {
    } else if (select_item->alias_name_.length() > static_cast<size_t>(OB_MAX_COLUMN_NAME_LENGTH)) {
      char temp_str_buf[OB_MAX_COLUMN_NAME_BUF_LENGTH] = { 0 };
      if (snprintf(temp_str_buf, sizeof(temp_str_buf), SYNTHETIC_FIELD_NAME "%" PRIu64, auto_name_id_++) < 0) {
        ret = OB_SIZE_OVERFLOW;
      } else {
        ObString tmp_col_name = ObString::make_string(temp_str_buf);
        ObString col_name;
        if (OB_FAIL(ob_write_string(*allocator_, tmp_col_name, col_name))) {
        } else {
          select_item->alias_name_.assign_ptr(col_name.ptr(), col_name.length());
        }
      }
    }
  }
  return ret;
}

int ObSelectResolver::recursive_update_column_name(ObSelectStmt *select_stmt,
                                                   ObRawExpr *expr) {
  int ret = OB_SUCCESS;
  if (OB_ISNULL(select_stmt) || OB_ISNULL(expr) || OB_ISNULL(allocator_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (expr->is_column_ref_expr()) {
    ObColumnRefRawExpr *col_ref_expr = static_cast<ObColumnRefRawExpr*>(expr);
    TableItem *table_item = NULL;
    ObSelectStmt *ref_stmt = NULL;
    SelectItem *ref_select_item = NULL;
    int64_t select_item_idx = col_ref_expr->get_column_id() - OB_APP_MIN_COLUMN_ID;
    ObString col_name;
    if (OB_ISNULL(table_item = select_stmt->get_table_item_by_id(col_ref_expr->get_table_id()))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (!table_item->is_generated_table()) {
      // do nothing
    } else if (OB_ISNULL(ref_stmt = table_item->ref_query_)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (select_item_idx < 0 || select_item_idx >= ref_stmt->get_select_item_size()) {
      // do nothing, maybe col_ref_expr is ROWID or other pseudo column
    } else if (OB_ISNULL(ref_select_item = &ref_stmt->get_select_item(select_item_idx))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(ob_write_string(*allocator_, ref_select_item->alias_name_, col_name))) {
    } else if (col_name.length() > 0) {
      // Some columns may not have alias names, so only replace the column name
      // when the ref column's alias name (col_name) is not empty.
      col_ref_expr->get_column_name().assign_ptr(col_name.ptr(), col_name.length());
    }
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < expr->get_param_count(); ++i) {
      if (OB_FAIL(SMART_CALL(recursive_update_column_name(select_stmt, expr->get_param_expr(i))))) {
      }
    }
  }
  return ret;
}

int ObSelectResolver::recursive_check_grouping_columns(ObSelectStmt *stmt, ObRawExpr *expr, bool is_in_aggr)
{
  int ret = OB_SUCCESS;
  ObAggFunRawExpr *c_expr = NULL;
  if (OB_ISNULL(stmt) || OB_ISNULL(expr)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (!expr->has_flag(CNT_AGG)) {
    /*do nothing*/
  } else if (T_FUN_GROUPING == expr->get_expr_type()) {
    if (OB_ISNULL(c_expr = static_cast<ObAggFunRawExpr*>(expr))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (is_in_aggr && c_expr->is_aggr_expr()) {
      ret = OB_ERR_GROUP_FUNC_NOT_ALLOWED;
    } else if (1 != c_expr->get_real_param_exprs().count() ||
               OB_ISNULL(c_expr->get_real_param_exprs().at(0))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(check_grouping_columns(*stmt,
                                  c_expr->get_real_param_exprs_for_update().at(0)))) {
    } else {
      assign_grouping();
    }
  } else if (T_FUN_GROUPING_ID == expr->get_expr_type()) {
    // result type of grouping_id() is int64_t in mysql_mode
    // so only allow less than 63 params that the max result will be 2^63 - 1
    const int64_t max_param_num_mysql = 63;
    if (OB_ISNULL(c_expr = static_cast<ObAggFunRawExpr*>(expr))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (is_in_aggr && c_expr->is_aggr_expr()) {
      ret = OB_ERR_GROUP_FUNC_NOT_ALLOWED;
    } else if (c_expr->get_real_param_count() < 1) {
      ret = OB_ERR_UNEXPECTED;
    } else if (c_expr->get_real_param_count() > max_param_num_mysql) {
      ret = ret = OB_ERR_PARAM_SIZE;
      LOG_USER_WARN(OB_NOT_SUPPORTED, "grouping_id() with more than 63 arguments");
    } else {
      for (int64_t i = 0; OB_SUCC(ret) && i < c_expr->get_real_param_count(); i++) {
        if (OB_FAIL(check_grouping_columns(*stmt,
                                  c_expr->get_real_param_exprs_for_update().at(i)))) {
        }
      }
    }
  } else if (T_FUN_GROUP_ID == expr->get_expr_type()) {
    if (OB_ISNULL(c_expr = static_cast<ObAggFunRawExpr*>(expr))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (is_in_aggr && c_expr->is_aggr_expr()) {
      ret = OB_ERR_GROUP_FUNC_NOT_ALLOWED;
    } else if (stmt->get_rollup_expr_size() == 0) {
      ret = OB_ERR_GROUPING_FUNC_WITHOUT_GROUP_BY;
    }
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < expr->get_param_count(); ++i) {
      ObRawExpr *expr_param = expr->get_param_expr(i);
      if (OB_ISNULL(expr_param)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(SMART_CALL(recursive_check_grouping_columns(stmt, expr_param, is_in_aggr || expr->is_aggr_expr())))) {
      } else {/*do nothing*/}
    }
  }
  return ret;
}

int ObSelectResolver::resolve_shared_order_item(OrderItem &order_item, ObSelectStmt *select_stmt)
{
  int ret = OB_SUCCESS;
  ObSEArray<ObRawExpr*, 4> select_exprs;
  ObRawExpr *expr = NULL;
  bool find = false;
  ObQuestionmarkEqualCtx cmp_ctx(false);
  if (OB_ISNULL(select_stmt) ||
      OB_ISNULL(params_.query_ctx_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(select_stmt->get_select_exprs(select_exprs))) {
  } else if (ObOptimizerUtil::find_item(select_exprs, order_item.expr_)) {
    find = true;
  }
  for (int64_t i = 0; OB_SUCC(ret) && !find && i < select_exprs.count(); ++i) {
    if (OB_ISNULL(expr = select_exprs.at(i))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (!expr->same_as(*order_item.expr_, &cmp_ctx)) {
      cmp_ctx.equal_pairs_.reuse();
    } else if (OB_FAIL(append(params_.query_ctx_->all_equal_param_constraints_,
                              cmp_ctx.equal_pairs_))) {
    } else {
      order_item.expr_ = expr;
      find = true;
    }
  }
  return ret;
}


int ObSelectResolver::try_resolve_values_table_from_union(const peg::Node &parse_node,
                                                          bool &resolve_happened)
{
  int ret = OB_SUCCESS;
  bool is_valid = true;
  ObSEArray<const peg::Node *, 16> leaf_nodes;
  ObValuesTableDef *table_def = NULL;
  ObSelectStmt *select_stmt = get_select_stmt();
  resolve_happened = false;
  if (OB_ISNULL(session_info_) || OB_ISNULL(allocator_) || OB_ISNULL(select_stmt)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(set_stmt_set_type(select_stmt, peg::query_set_operator(parse_node)))) {
  } else if (OB_FAIL(check_union_to_values_table_valid(parse_node, *select_stmt, leaf_nodes,
                                                       is_valid))) {
  } else if (!is_valid) {
    /* do nothing */
  } else {
    if (OB_FAIL(resolve_into_clause(parse_node))) {
    } else if (OB_FAIL(resolve_with_clause(parse_node))) {
    } else if (OB_FAIL(resolve_values_table_from_union(leaf_nodes, table_def))) {
    } else if (OB_FAIL(ObResolverUtils::create_values_table_query(session_info_, allocator_,
                                                          params_.expr_factory_, params_.query_ctx_,
                                                          select_stmt, table_def))) {
    } else if (OB_FAIL(resolve_order_clause(peg::query_order(parse_node)))) {
    } else if (OB_FAIL(resolve_limit_clause((peg::query_has_limit(parse_node) ? &peg::query_limit(parse_node) : nullptr)))) {

    } else if (OB_FAIL(select_stmt->formalize_stmt(session_info_))) {
    } else if (has_top_limit_) {
      has_top_limit_ = false;
      select_stmt->set_has_top_limit(peg::query_has_limit(parse_node));
    }
    if (OB_SUCC(ret)) {
      if (select_stmt->is_set_distinct()) {
        select_stmt->assign_distinct();
      } else {
        select_stmt->assign_all();
      }
      select_stmt->assign_set_all();
      select_stmt->assign_set_op(ObSelectStmt::NONE);
    }
    if (OB_SUCC(ret)) {
      resolve_happened = true;
    }
  }
  return ret;
}

int ObSelectResolver::check_union_to_values_table_valid(const peg::Node &parse_node,
                                                        const ObSelectStmt &select_stmt,
                                                        ObIArray<const peg::Node *> &leaf_nodes,
                                                        bool &is_valid)
{
  int ret = OB_SUCCESS;
  const int64_t UNION_TO_VALUES_THRESHOLD = 2;
  is_valid = true;
  const auto operands = peg::query_set_operands(parse_node);
  const auto operation = peg::query_set_operator(parse_node);
  if (OB_ISNULL(session_info_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if ((operation != peg::SetOperator::Union && operation != peg::SetOperator::UnionAll) ||
             params_.is_from_create_view_ || params_.is_from_create_table_ ||
             in_pl_ || is_prepare_stage_) {
    is_valid = false;
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && is_valid && i < operands.size(); i++) {
      if (OB_FAIL(check_union_leaf_to_values_table_valid(operands[i], is_valid))) {
      } else if (is_valid &&
                 OB_FAIL(leaf_nodes.push_back(&operands[i]))) {
      } else if (!is_valid) {
      }
    }
  }
  if (OB_SUCC(ret) && is_valid && leaf_nodes.count() < UNION_TO_VALUES_THRESHOLD) {
    is_valid = false;
    LOG_TRACE("set count is invalid", K(leaf_nodes.count()));
  }
  return ret;
}

int ObSelectResolver::check_union_leaf_to_values_table_valid(const peg::Node &parse_node,
                                                            bool &is_valid)
{
  int ret = OB_SUCCESS;
  is_valid = true;
  is_valid = peg::query_sources(parse_node).empty()
      && peg::query_ctes(parse_node).empty() && peg::query_windows(parse_node).empty()
      && peg::query_order(parse_node).empty() && peg::query_hints(parse_node).empty()
      && peg::query_into_kind(parse_node) == peg::IntoKind::Absent
      && peg::query_vector_parameters(parse_node).empty()
      && !peg::query_has_filter(parse_node) && !peg::query_has_grouping(parse_node)
      && !peg::query_has_having(parse_node) && !peg::query_has_limit(parse_node)
      && !peg::query_has_lock(parse_node) && !peg::query_approximate(parse_node)
      && peg::query_set_operator(parse_node) == peg::SetOperator::None;
  const auto projections = peg::query_projection(parse_node);
  if (!is_valid || projections.empty()) {
    is_valid = false;
  } else {
    ObCollationType connect_collation = CS_TYPE_INVALID;
    int64_t server_collation = CS_TYPE_INVALID;
    const ParamStore *param_store = (NULL != params_.secondary_namespace_) ? NULL : params_.param_list_;
    bool enable_decimal_int = false;
    if (OB_ISNULL(session_info_)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(session_info_->get_collation_connection(connect_collation))) {
    } else if (OB_FAIL(ObSQLUtils::check_enable_decimalint(session_info_, enable_decimal_int))) {
    } else {
      const ObCollationType nchar_collation = session_info_->get_nls_collation_nation();
      for (int64_t i = 0; OB_SUCC(ret) && is_valid && i < projections.size(); i++) {
        const peg::Node *param_node = &peg::projection_expression(projections[i]);
        ObObjType param_type;
        const ParameterBinding *binding = nullptr;
        ObCollationType dummy_collation_type;
        ObCollationLevel dummy_collation_level;
        if (FALSE_IT(binding = params_.parameterization_ != nullptr
            ? params_.parameterization_->find(param_node) : nullptr)) {
        } else if (binding == nullptr && !peg::is_literal(*param_node) && param_node->kind() != peg::NodeKind::Parameter) {
          is_valid = false;
        } else if (OB_FAIL(ObResolverUtils::fast_get_param_type(*param_node, binding, param_store,
                                                    connect_collation, nchar_collation,
                                                    static_cast<ObCollationType>(server_collation),
                                                    enable_decimal_int, *allocator_, param_type,
                                                    dummy_collation_type, dummy_collation_level))) {
        } else if (ob_is_enum_or_set_type(param_type)) {
          is_valid = false;
        }
      }
    }
  }
  return ret;
}

int ObSelectResolver::resolve_values_table_from_union(const ObIArray<const peg::Node *> &leaf_nodes,
                                                      ObValuesTableDef *&table_def)
{
  int ret = OB_SUCCESS;
  void *table_buf = NULL;
  current_scope_ = T_FIELD_LIST_SCOPE;
  ObSelectStmt *select_stmt = get_select_stmt();
  if (OB_ISNULL(allocator_) || OB_ISNULL(select_stmt) || OB_UNLIKELY(leaf_nodes.empty())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(table_buf = allocator_->alloc(sizeof(ObValuesTableDef)))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    table_def = new (table_buf) ObValuesTableDef();
    table_def->row_cnt_ = leaf_nodes.count();
    table_def->access_type_ = ObValuesTableDef::ACCESS_EXPR;
    table_def->is_const_ = true;
  }
  int64_t column_cnt = 0;
  ObInsertStmt *insert_stmt = NULL;
  ObInsertTableInfo *insert_table_info = NULL;
  if (OB_FAIL(ret)) {
  } else if (NULL == upper_insert_resolver_) {
  } else if (OB_ISNULL(insert_stmt = upper_insert_resolver_->get_insert_stmt())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(insert_table_info = &insert_stmt->get_insert_table_info())) {
    ret = OB_ERR_UNEXPECTED;
  }
  /* first set, need resolve select_item name*/
  if (OB_SUCC(ret)) {
    const peg::Node &node = *leaf_nodes.at(0);
    if (OB_FAIL(resolve_query_options(peg::query_options(node)))) {
    } else if (OB_FAIL(resolve_field_list(peg::query_projection(node)))) {
    } else {
      column_cnt = select_stmt->get_select_item_size();
      table_def->column_cnt_ = column_cnt;
      if (insert_table_info != NULL && insert_table_info->values_desc_.count() != column_cnt) {
        ret = OB_ERR_COULUMN_VALUE_NOT_MATCH;
        LOG_WARN("column count mismatch", K(insert_table_info->values_desc_.count()),
                                          K(select_stmt->get_select_item_size()));
        LOG_USER_ERROR(OB_ERR_COULUMN_VALUE_NOT_MATCH, 1l);
      }
      for (int64_t i = 0; OB_SUCC(ret) && i < column_cnt; i++) {
        SelectItem &select_item = select_stmt->get_select_item(i);
        if (insert_table_info != NULL
            && insert_table_info->values_desc_.at(i) != NULL
            && insert_table_info->values_desc_.at(i)->is_generated_column()
            && select_item.expr_->get_expr_type() != T_DEFAULT) {
          // should not insert non-default value to a generated column
          ret = OB_NON_DEFAULT_VALUE_FOR_GENERATED_COLUMN;
          ColumnItem *orig_col_item = NULL;
          uint64_t column_id = insert_table_info->values_desc_.at(i)->get_column_id();
          if (NULL != (orig_col_item = insert_stmt->get_column_item_by_id(insert_table_info->table_id_, column_id))
              && orig_col_item->expr_ != NULL) {
            const ObString &column_name = orig_col_item->expr_->get_column_name();
            const ObString &table_name = orig_col_item->expr_->get_table_name();
            LOG_USER_ERROR(OB_NON_DEFAULT_VALUE_FOR_GENERATED_COLUMN,
                            column_name.length(), column_name.ptr(),
                            table_name.length(), table_name.ptr());
          }
        } else if (OB_FAIL(table_def->access_exprs_.push_back(select_item.expr_))) {
        }
      }
    }
  }
  /* other set */
  for (int64_t i = 1; OB_SUCC(ret) && i < leaf_nodes.count(); i++) {
    const peg::Node &node = *leaf_nodes.at(i);
    const auto projections = peg::query_projection(node);
    if (OB_FAIL(resolve_query_options(peg::query_options(node)))) {
    } else if (OB_UNLIKELY(projections.size() != column_cnt)) {
      ret = OB_ERR_COLUMN_SIZE;
    } else {
      for (int64_t j = 0; OB_SUCC(ret) && j < column_cnt; j++) {
        const peg::Node &param_node = peg::projection_expression(projections[j]);
        ObRawExpr *select_expr = NULL;
        if (OB_FAIL(resolve_sql_expr(param_node, select_expr))) {
        } else if (OB_FAIL(table_def->access_exprs_.push_back(select_expr))) {
        }
      }
    }
  }
  /* add cast */
  if (OB_SUCC(ret)) {
    if (OB_FAIL(ObOptimizerUtil::try_add_cast_to_select_list(allocator_, session_info_,
                                                           params_.expr_factory_, column_cnt,
                                                           select_stmt->is_set_distinct(),
                                                           table_def->access_exprs_,
                                                           &table_def->column_types_))) {
    } else if (OB_FAIL(estimate_values_table_stats(*table_def))) {
    }
  }
  return ret;
}

}  // namespace sql
}  // namespace oceanbase
