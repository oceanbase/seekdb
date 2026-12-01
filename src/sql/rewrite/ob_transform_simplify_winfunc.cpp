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

#define USING_LOG_PREFIX SQL_REWRITE
#include "sql/rewrite/ob_transform_simplify_winfunc.h"
#include "sql/rewrite/ob_transform_utils.h"
#include "sql/resolver/expr/ob_raw_expr_util.h"

using namespace oceanbase::sql;

int ObTransformSimplifyWinfunc::transform_one_stmt(common::ObIArray<ObParentDMLStmt> &parent_stmts,
                                                   ObDMLStmt *&stmt,
                                                   bool &trans_happened)
{
  int ret = OB_SUCCESS;
  ObSelectStmt *sel_stmt = static_cast<ObSelectStmt *>(stmt);
  bool is_removed = false;
  bool is_simplified = false;
  UNUSED(parent_stmts);
  if (OB_ISNULL(stmt)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (!sel_stmt->is_select_stmt()) {
    // do nothing
  } else if (OB_FAIL(remove_stmt_win(sel_stmt, is_removed))) {
  } else if (OB_FAIL(simplify_win_exprs(sel_stmt, is_simplified))) {
  } else {
    trans_happened = is_removed || is_simplified;
    OPT_TRACE("remove stmt win func:", is_removed);
    OPT_TRACE("simplify win exprs:", is_simplified);
  }
  if (OB_SUCC(ret) && trans_happened) {
    if (OB_FAIL(add_transform_hint(*stmt))) {
    }
  }
  return ret;
}

/* window function partition by unique time, eliminate window function
create table t(pk int primary key, c1 int);
select max(c1) over(partition by pk) from t;
=>
select c1 from t;
*/
int ObTransformSimplifyWinfunc::remove_stmt_win(ObSelectStmt *select_stmt, bool &trans_happened)
{
  int ret = OB_SUCCESS;
  ObSEArray<ObRawExpr*, 4> win_exprs;
  ObWinFunRawExpr *win_expr = NULL;
  trans_happened = false;
  if (OB_ISNULL(select_stmt)) {
    ret = OB_ERR_UNEXPECTED;
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < select_stmt->get_window_func_count(); ++i) {
    bool can_be = false;
    if (OB_ISNULL(win_expr = select_stmt->get_window_func_expr(i))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(check_stmt_win_can_be_removed(select_stmt, win_expr, can_be))) {
    } else if (!can_be) {
      /*do nothing*/
    } else if (OB_FAIL(win_exprs.push_back(win_expr))) {
    }
  }
  if (OB_SUCC(ret) && !win_exprs.empty()) {
    if (OB_FAIL(do_remove_stmt_win(select_stmt, win_exprs))) {
    } else {
      trans_happened = true;
    }
  }
  return ret;
}

int ObTransformSimplifyWinfunc::check_aggr_win_can_be_removed(const ObDMLStmt *stmt,
                                                              ObRawExpr *expr,
                                                              bool &can_remove)
{
  can_remove = false;
  int ret = OB_SUCCESS;
  ObItemType func_type = T_INVALID;
  ObAggFunRawExpr *aggr = NULL;
  ObWinFunRawExpr *win_func = NULL;
  if (OB_ISNULL(expr)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (expr->is_aggr_expr()) {
    aggr = static_cast<ObAggFunRawExpr*>(expr);
    func_type = aggr->get_expr_type();
  } else if (expr->is_win_func_expr()) {
    win_func = static_cast<ObWinFunRawExpr*>(expr);
    func_type = win_func->get_func_type();
    aggr = win_func->get_agg_expr();
    func_type = NULL == aggr ? win_func->get_func_type() : aggr->get_expr_type();
  } else {
    ret = OB_ERR_UNEXPECTED;
  }
  if (OB_SUCC(ret)) {
    switch (func_type) {
    // aggr func
    case T_FUN_COUNT: //case when 1 or 0
    case T_FUN_MAX: //return expr
    case T_FUN_MIN:
      //case T_FUN_APPROX_COUNT_DISTINCT_SYNOPSIS_MERGE: //do not rewrite
    case T_FUN_AVG: //return expr
    case T_FUN_COUNT_SUM:
    case T_FUN_SUM:
      //case T_FUN_APPROX_COUNT_DISTINCT: // return 1 or 0 //do not rewrite
      //case T_FUN_APPROX_COUNT_DISTINCT_SYNOPSIS://do not rewrite
    case T_FUN_GROUP_CONCAT:// return expr
    case T_FUN_MEDIAN: // return expr
    case T_FUN_GROUP_PERCENTILE_CONT:
    case T_FUN_GROUP_PERCENTILE_DISC:
      // Some mathematical analysis functions will be expanded during the rewrite phase:
      // ObExpandAggregateUtils::expand_aggr_expr
      // ObExpandAggregateUtils::expand_window_aggr_expr

      // window func
    case T_WIN_FUN_ROW_NUMBER: // return 1
    case T_WIN_FUN_RANK: // return 1
    case T_WIN_FUN_DENSE_RANK: // return 1
    case T_WIN_FUN_PERCENT_RANK: // return 0
    case T_FUN_SYS_BIT_AND: // return expr or UINT64MAX
    case T_FUN_SYS_BIT_OR: // return expr or 0
    case T_FUN_SYS_BIT_XOR: { // return expr or 0
      can_remove = true;
      break;
    }
    case T_WIN_FUN_NTILE: {//return 1
      //need check invalid param: ntile(-1)
      can_remove = false;
      ObRawExpr *expr = NULL;
      int64_t bucket_num = 0;
      bool is_valid = false;
      if (OB_ISNULL(win_func) || OB_UNLIKELY(win_func->get_func_params().empty())
          || OB_ISNULL(expr = win_func->get_func_params().at(0))) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(ObTransformUtils::get_single_row_int_param(ctx_, stmt, expr, true, is_valid, bucket_num))) {
      } else if (!is_valid) {
        can_remove = false;
      } else if (OB_UNLIKELY(bucket_num <= 0)) {
        ret = OB_INVALID_ARGUMENT;
      } else {
        can_remove = true;
      }
      break;
    }
    case T_WIN_FUN_NTH_VALUE: { // nth_value(expr,1) return expr, else return null
      //need check invalid param: nth_value(expr, -1)
      can_remove = false;
      ObRawExpr *nth_expr = NULL;
      int64_t value = 0;
      bool is_valid = false;
      if (OB_ISNULL(win_func) || OB_UNLIKELY(2 > win_func->get_func_params().count())
          || OB_ISNULL(nth_expr = win_func->get_func_params().at(1))) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(ObTransformUtils::get_single_row_int_param(ctx_, stmt, nth_expr, true, is_valid, value))) {
      } else if (!is_valid) {
        can_remove = false;
      } else if (OB_UNLIKELY(value <= 0)) {
        ret = OB_DATA_OUT_OF_RANGE;
      } else {
        can_remove = true;
      }
      break;
    }
    case T_WIN_FUN_FIRST_VALUE: // return expr (respect or ignore nulls)
    case T_WIN_FUN_LAST_VALUE: { // return expr (respect or ignore nulls)
      // first_value && last_value has been converted to nth_value when resolving
      can_remove = false;
      break;
    }
    case T_WIN_FUN_CUME_DIST: { // return 1
      can_remove = true;
      break;
    }
    case T_WIN_FUN_LEAD: // return null or default value
    case T_WIN_FUN_LAG: { // return null or default value
      can_remove = false;
      ObRawExpr *expr = NULL;
      int64_t value = 0;
      bool is_valid = false;
      if (OB_ISNULL(win_func)|| OB_UNLIKELY(win_func->get_func_params().empty())) {
        ret = OB_ERR_UNEXPECTED;
      } else if (1 == win_func->get_func_params().count()) {
        can_remove = true;
      } else if (OB_ISNULL(expr = win_func->get_func_params().at(1))) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(ObTransformUtils::get_single_row_int_param(ctx_, stmt, expr, true, is_valid, value))) {
      } else if (!is_valid) {
        can_remove = false;
      } else if (OB_UNLIKELY(value < 0)) {
        ret = OB_ERR_ARGUMENT_OUT_OF_RANGE;
        LOG_USER_ERROR(OB_ERR_ARGUMENT_OUT_OF_RANGE, value);
      } else {
        can_remove = true;
      }
      break;
    }
    case T_WIN_FUN_RATIO_TO_REPORT: { // resolver stage is converted to expr/sum(expr)
      can_remove = true;
      break;
    }
    case T_WIN_FUN_SUM: // invalid
    case T_WIN_FUN_MAX: // invalid
    case T_WIN_FUN_AVG: // invalid
    default: {
      can_remove = false;
      break;
    }
    }
  }
  return ret;
}

/**
 * Rewrite aggr/win as a normal expr, e.g.:
 *   count(x) --> case when x is not null then 1 else 0 end
 *   count(*) --> 1
 **/
int ObTransformSimplifyWinfunc::transform_aggr_win_to_common_expr(ObSelectStmt *select_stmt,
                                                                  ObRawExpr *expr,
                                                                  ObRawExpr *&new_expr)
{
  int ret = OB_SUCCESS;
  new_expr = NULL;
  ObRawExpr *param_expr = NULL;
  if (OB_FAIL(ObTransformUtils::build_single_row_aggr_expr(ctx_, select_stmt, expr, true, param_expr))) {
  } else if (OB_ISNULL(new_expr = param_expr)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(ObTransformUtils::add_cast_for_replace_if_need(
      *ctx_->expr_factory_, expr, new_expr, ctx_->session_info_))) {
  } else if (OB_ISNULL(new_expr)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(new_expr->formalize(ctx_->session_info_))) {
  }
  return ret;
}

int ObTransformSimplifyWinfunc::check_stmt_win_can_be_removed(ObSelectStmt *select_stmt,
                                                              ObWinFunRawExpr *win_expr,
                                                              bool &can_be)
{
  int ret = OB_SUCCESS;
  can_be = false;
  bool is_unique = false;
  bool can_remove = false;
  bool contain = false;
  if (OB_ISNULL(select_stmt) || OB_ISNULL(win_expr) || OB_ISNULL(ctx_)
      || OB_ISNULL(ctx_->schema_checker_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(ObTransformUtils::check_stmt_unique(select_stmt, ctx_->session_info_,
                                                         ctx_->schema_checker_,
                                                         win_expr->get_partition_exprs(),
                                                         true,
                                                         is_unique,
                                                         FLAGS_IGNORE_DISTINCT))) {
  } else if (!is_unique) {
    /*do nothing*/
  } else if (BoundType::BOUND_CURRENT_ROW != win_expr->get_lower().type_
             && BoundType::BOUND_CURRENT_ROW != win_expr->get_upper().type_
             && win_expr->get_upper().is_preceding_ == win_expr->get_lower().is_preceding_) {
    // upper and lower are both not BOUND_CURRENT_ROW and is_preceding are the same, a window that does not include the current row may appear, prohibit elimination
  // Elimination is prohibited
  } else if (OB_FAIL(check_aggr_win_can_be_removed(select_stmt, win_expr, can_remove))) {
  } else if (!can_remove) {
    can_be = false;
  } else if (select_stmt->is_scala_group_by() &&
             OB_FAIL(check_window_contain_aggr(win_expr, contain))) {
  } else if (contain) {
    // scala group by when, if win func window's order by/ partition by contains aggr,
    // To avoid removing all aggr and losing group by, do not remove for now. The following query cannot maintain scala group by after removing win func
    // select count(1) over (partition by max(a) order by min(a)) from t1;
    can_be = false;
  } else {
    can_be = true;
  }
  return ret;
}

int ObTransformSimplifyWinfunc::check_window_contain_aggr(ObWinFunRawExpr *win_expr,
                                                          bool &contain)
{
  int ret = OB_SUCCESS;
  contain = false;
  if (OB_ISNULL(win_expr)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObRawExpr *expr = NULL;
    ObIArray<OrderItem> &win_order = win_expr->get_order_items();
    for (int64_t i = 0; !contain && OB_SUCC(ret) && i < win_order.count(); ++i) {
      if (OB_ISNULL(expr = win_order.at(i).expr_)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (expr->has_flag(CNT_AGG)) {
        contain = true;
      }
    }
    ObIArray<ObRawExpr*> &win_partition = win_expr->get_partition_exprs();
    for (int64_t i = 0; !contain && OB_SUCC(ret) && i < win_partition.count(); ++i) {
      if (OB_ISNULL(expr = win_partition.at(i))) {
        ret = OB_ERR_UNEXPECTED;
      } else if (expr->has_flag(CNT_AGG)) {
        contain = true;
      }
    }
    if (OB_SUCC(ret) && !contain) {
      if (NULL != win_expr->get_upper().interval_expr_ &&
          win_expr->get_upper().interval_expr_->has_flag(CNT_AGG)) {
        contain = true;
      } else if (NULL != win_expr->get_lower().interval_expr_ &&
                 win_expr->get_lower().interval_expr_->has_flag(CNT_AGG)) {
        contain = true;
      }
    }
  }
  return ret;
}

int ObTransformSimplifyWinfunc::do_remove_stmt_win(ObSelectStmt *select_stmt,
                                                   ObIArray<ObRawExpr*> &exprs)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(select_stmt)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObRawExpr *new_expr = NULL;
    ObSEArray<ObRawExpr*, 4> new_exprs;
    for (int64_t i = 0; OB_SUCC(ret) && i < exprs.count(); ++i) {
      if (OB_ISNULL(exprs.at(i)) || !exprs.at(i)->is_win_func_expr()) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(transform_aggr_win_to_common_expr(select_stmt, exprs.at(i), new_expr))) {
      } else if (OB_FAIL(new_exprs.push_back(new_expr))) {
      } else if (OB_FAIL(select_stmt->remove_window_func_expr(
                           static_cast<ObWinFunRawExpr*>(exprs.at(i))))) {
      } else if (new_expr->is_win_func_expr()) {
        ret = OB_ERR_UNEXPECTED;
      }
    }
    if (OB_SUCC(ret) && OB_FAIL(select_stmt->replace_relation_exprs(exprs, new_exprs))) {
    }
    if (OB_SUCC(ret)) {
      //check qualify filters
      if (OB_FAIL(ObTransformUtils::pushdown_qualify_filters(select_stmt))) {
      }
    }
  }
  return ret;
}



int ObTransformSimplifyWinfunc::simplify_win_exprs(ObSelectStmt *stmt,
                                                   bool &trans_happened)
{
  int ret = OB_SUCCESS;
  bool is_happened = false;
  trans_happened = false;
  if (OB_ISNULL(stmt) || OB_ISNULL(ctx_)) {
    ret = OB_ERR_UNEXPECTED;
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < stmt->get_window_func_count(); ++i) {
    ObWinFunRawExpr *win_expr = NULL;
    if (OB_ISNULL(win_expr = stmt->get_window_func_expr(i))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(simplify_win_expr(*win_expr, is_happened))) {
    } else {
      trans_happened |= is_happened;
      if (is_happened && OB_FAIL(win_expr->formalize(ctx_->session_info_))) {
      }
    }
  }
  return ret;
}

int ObTransformSimplifyWinfunc::simplify_win_expr(ObWinFunRawExpr &win_expr,
                                                  bool &trans_happened)
{
  int ret = OB_SUCCESS;
  ObIArray<ObRawExpr *> &partition_exprs = win_expr.get_partition_exprs();
  ObIArray<OrderItem> &order_items = win_expr.get_order_items();
  ObSEArray<ObRawExpr *, 4> new_partition_exprs;
  ObSEArray<OrderItem, 4> new_order_items;
  ObSEArray<ObRawExpr *, 4> added_expr;
  trans_happened = false;
  for (int64_t i = 0; OB_SUCC(ret) && i < partition_exprs.count(); ++i) {
    ObRawExpr *part_expr = partition_exprs.at(i);
    if (part_expr->is_const_expr()) {
    } else if (ObRawExprUtils::find_expr(added_expr, part_expr)) {
    } else if (OB_FAIL(new_partition_exprs.push_back(part_expr))) {
    } else if (OB_FAIL(added_expr.push_back(part_expr))) {
    }
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < order_items.count(); ++i) {
    ObRawExpr *order_expr = order_items.at(i).expr_;
    if (order_expr->is_const_expr()) {
    } else if (ObRawExprUtils::find_expr(added_expr, order_expr)) {
    } else if (OB_FAIL(new_order_items.push_back(order_items.at(i)))) {
    } else if (OB_FAIL(added_expr.push_back(order_expr))) {
    }
  }
  if (OB_SUCC(ret)
      && new_order_items.count() == 0 && order_items.count() > 0) {
    // for computing range frame
    // at least one order item when executing
    if (win_expr.win_type_ == WINDOW_RANGE &&
        OB_FAIL(ObTransformUtils::rebuild_win_compare_range_expr(ctx_->expr_factory_, win_expr, order_items.at(0).expr_))) {
    }
  }
  if (OB_SUCC(ret)) {
    trans_happened = (new_partition_exprs.count() < partition_exprs.count()
                      || new_order_items.count() < order_items.count());
    if (OB_FAIL(partition_exprs.assign(new_partition_exprs))) {
    } else if (OB_FAIL(order_items.assign(new_order_items))) {
    }
  }
  return ret;
}
