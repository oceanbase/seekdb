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

#define USING_LOG_PREFIX SQL_OPT
#include "ob_log_del_upd.h"
#include <inttypes.h>
#include "sql/optimizer/ob_del_upd_log_plan.h"
#include "sql/optimizer/ob_log_table_scan.h"
#include "sql/optimizer/ob_log_exchange.h"
#include "sql/optimizer/ob_log_join.h"
#include "sql/optimizer/ob_opt_est_cost.h"
#include "sql/resolver/ddl/ob_fts_index_builder_util.h"

using namespace oceanbase;
using namespace oceanbase::sql;
using namespace oceanbase::share;
using namespace oceanbase::share::schema;
using namespace common;

int IndexDMLInfo::deep_copy(ObIRawExprCopier &expr_copier, const IndexDMLInfo &other)
{
  int ret = OB_SUCCESS;
  table_id_ = other.table_id_;
  target_table_ref_id_ = other.target_table_ref_id_;
  ref_table_id_ = other.ref_table_id_;
  index_name_ = other.index_name_;
  spk_cnt_ = other.spk_cnt_;
  rowkey_cnt_ = other.rowkey_cnt_;
  need_filter_null_ = other.need_filter_null_;
  is_primary_index_ = other.is_primary_index_;
  is_update_unique_key_ = other.is_update_unique_key_;
  is_update_part_key_ = other.is_update_part_key_;
  is_update_primary_key_ = other.is_update_primary_key_;
  is_vec_hnsw_index_vid_opt_ = other.is_vec_hnsw_index_vid_opt_;
  assignments_.reset();
  if (OB_FAIL(expr_copier.copy(other.column_exprs_, column_exprs_))) {
  } else if (OB_FAIL(expr_copier.copy(other.column_convert_exprs_,
                                      column_convert_exprs_))) {
  } else if (OB_FAIL(expr_copier.copy(other.column_old_values_exprs_,
                                      column_old_values_exprs_))) {
  } else if (OB_FAIL(assignments_.prepare_allocate(other.assignments_.count()))) {
  } else if (OB_FAIL(expr_copier.copy(other.ck_cst_exprs_, ck_cst_exprs_))) {
  } else if (OB_FAIL(part_ids_.assign(other.part_ids_))) {
  } else if (OB_NOT_NULL(other.trans_info_expr_)) {
    if (OB_FAIL(expr_copier.copy(other.trans_info_expr_, trans_info_expr_))) {
    }
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < other.assignments_.count(); ++i) {
    if (OB_FAIL(assignments_.at(i).deep_copy(expr_copier,
                                             other.assignments_.at(i)))) {
    }
  }
  return ret;
}

int IndexDMLInfo::assign_basic(const IndexDMLInfo &other)
{
  int ret = OB_SUCCESS;
  table_id_ = other.table_id_;
  target_table_ref_id_ = other.target_table_ref_id_;
  ref_table_id_ = other.ref_table_id_;
  index_name_ = other.index_name_;
  spk_cnt_ = other.spk_cnt_;
  rowkey_cnt_ = other.rowkey_cnt_;
  need_filter_null_ = other.need_filter_null_;
  is_primary_index_ = other.is_primary_index_;
  is_update_unique_key_ = other.is_update_unique_key_;
  is_update_part_key_ = other.is_update_part_key_;
  is_update_primary_key_ = other.is_update_primary_key_;
  trans_info_expr_ = other.trans_info_expr_;
  is_vec_hnsw_index_vid_opt_ = other.is_vec_hnsw_index_vid_opt_;
  if (OB_FAIL(column_exprs_.assign(other.column_exprs_))) {
  } else if (OB_FAIL(column_convert_exprs_.assign(other.column_convert_exprs_))) {
  } else if (OB_FAIL(column_old_values_exprs_.assign(other.column_old_values_exprs_))) {
  } else if (OB_FAIL(assignments_.assign(other.assignments_))) {
  } else if (OB_FAIL(ck_cst_exprs_.assign(other.ck_cst_exprs_))) {
  } else if (OB_FAIL(part_ids_.assign(other.part_ids_))) {
  }
  return ret;
}

int IndexDMLInfo::assign(const ObDmlTableInfo &info)
{
  int ret = OB_SUCCESS;
  table_id_ = info.table_id_;
  target_table_ref_id_ = info.target_table_ref_id_;
  ref_table_id_ = info.ref_table_id_;
  index_name_ = info.table_name_;
  need_filter_null_ = info.need_filter_null_;
  if (OB_FAIL(column_exprs_.assign(info.column_exprs_))) {
  } else if (OB_FAIL(ck_cst_exprs_.assign(info.check_constraint_exprs_))) {
  } else if (OB_FAIL(part_ids_.assign(info.part_ids_))) {
  }
  return ret;
}

int64_t IndexDMLInfo::to_explain_string(char *buf, int64_t buf_len, ExplainType type) const
{
  int64_t pos = 0;
  int ret = OB_SUCCESS;
  BUF_PRINTF("{");
  if (index_name_.empty()) {
    BUF_PRINTF("%" PRIu64 ": ", ref_table_id_);
  } else {
    pos += index_name_.to_string(buf + pos, buf_len - pos);
  }
  int64_t N = column_exprs_.count();
  BUF_PRINTF(": (");
  for (int64_t i = 0; OB_SUCC(ret) && i < N; i++) {
    if (NULL != column_exprs_.at(i)) {
      if (OB_SUCC(ret)) {
        if (OB_FAIL(column_exprs_.at(i)->get_name(buf, buf_len, pos, type))) {
        }
      }
      if (i < N - 1) {
        BUF_PRINTF(", ");
      }
    }
  }
  BUF_PRINTF(")");
  BUF_PRINTF("}");

  return pos;
}

int IndexDMLInfo::init_assignment_info(const ObAssignments &assignments,
                                       ObRawExprFactory &expr_factory)
{
  int ret = OB_SUCCESS;
  assignments_.reset();
  for (int64_t i = 0; OB_SUCC(ret) && i < assignments.count(); ++i) {
    if (has_exist_in_array(column_exprs_, assignments.at(i).column_expr_)) {
      // Add the index of the update expression to the index info, indicating that this index is related to the assignment
      if (OB_FAIL(assignments_.push_back(assignments.at(i)))) {
      }
    }
  }
  return ret;
}


int IndexDMLInfo::get_rowkey_exprs(ObIArray<ObRawExpr *> &rowkey, bool need_spk) const
{
  int ret = OB_SUCCESS;
  rowkey.reuse();
  for (int64_t i = 0; OB_SUCC(ret) && i < get_real_uk_cnt(); ++i) {
    if (OB_FAIL(rowkey.push_back(column_exprs_.at(i)))) {
    }
  }
  if (OB_SUCC(ret) && need_spk) {
    for (int64_t i = get_real_uk_cnt(); OB_SUCC(ret) && i < rowkey_cnt_; ++i) {
      if (i >= column_exprs_.count() || !is_shadow_column(column_exprs_.at(i)->get_column_id())) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(rowkey.push_back(column_exprs_.at(i)))) {
      }
    }
  }
  return ret;
}

int IndexDMLInfo::init_column_convert_expr(const ObAssignments &assignments)
{
  // Put expr1 in the expression col1 = expr1 into column_convert_exprs
  // , used for the subsequent insert operation
  int ret = OB_SUCCESS;
  int found = 0; // The number of matching expressions found in the assignment
  column_convert_exprs_.reset();
  for (int i = 0; OB_SUCC(ret) && i < column_exprs_.count(); ++i) {
    ObRawExpr *insert_expr = column_exprs_.at(i);
    // find_replacement_in_assignment
    for (int j = 0; OB_SUCC(ret) && j < assignments.count(); ++j) {
      if (insert_expr == assignments.at(j).column_expr_) {
        insert_expr = const_cast<ObRawExpr *>(assignments.at(j).expr_);
        found++;
        break;
      }
    }
    if (OB_ISNULL(insert_expr)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(column_convert_exprs_.push_back(insert_expr))) {
    }
  }
  if (OB_SUCC(ret) && found != assignments.count()) {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

int IndexDMLInfo::convert_old_row_exprs(const ObIArray<ObColumnRefRawExpr*> &columns,
                                          ObIArray<ObRawExpr*> &access_exprs,
                                          int64_t col_cnt /*= -1*/)
{
  int ret = OB_SUCCESS;
  if (-1 == col_cnt) {
    col_cnt = columns.count();
  }
  if (col_cnt > 0 && col_cnt <= columns.count()) {
  } else {
    ret = OB_ERR_UNEXPECTED;
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < col_cnt; ++i) {
    ObColumnRefRawExpr *col_expr = const_cast<ObColumnRefRawExpr*>(columns.at(i));
    if (OB_FAIL(access_exprs.push_back(col_expr))) {
    }
  }
  return ret;
}

int IndexDMLInfo::generate_column_old_values_exprs()
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(convert_old_row_exprs(column_exprs_, column_old_values_exprs_))) {
  }
  return ret;
}

int IndexDMLInfo::is_new_row_expr(const ObRawExpr *expr, bool &bret) const
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(expr)) {
    bret = false;
  } else {
    bret = ObOptimizerUtil::find_item(column_convert_exprs_, expr)
        || ObOptimizerUtil::find_item(ck_cst_exprs_, expr)
        || lookup_part_id_expr_ == expr
        || new_part_id_expr_ == expr
        || new_rowid_expr_ == expr;
  }
  for (int64_t i = 0; OB_SUCC(ret) && !bret && i < assignments_.count(); ++i) {
    bret = assignments_.at(i).expr_ == expr;
  }
  return ret;
}

ObLogDelUpd::ObLogDelUpd(ObDelUpdLogPlan &plan)
  : ObLogicalOperator(plan),
    my_dml_plan_(plan),
    view_check_exprs_(),
    table_partition_info_(NULL),
    stmt_id_expr_(nullptr),
    lock_row_flag_expr_(NULL),
    ignore_(false),
    is_multi_part_dml_(false),
    is_pdml_(false),
    gi_charged_(false),
    is_index_maintenance_(false),
    need_barrier_(false),
    is_first_dml_op_(false),
    has_dynamic_tablets_(false),
    is_pdml_update_split_(false),
    das_dop_(0),
    pdml_partition_id_expr_(NULL),
    ddl_slice_id_expr_(NULL),
    pdml_is_returning_(false),
    need_alloc_part_id_expr_(false),
    produced_trans_exprs_()
{
}

int ObLogDelUpd::is_split_update_pk_with_dop(bool &is_update)
{
  int ret = OB_SUCCESS;
  is_update = false;
  if (!index_dml_infos_.empty()) {
    IndexDMLInfo *index_dml_info = index_dml_infos_.at(0);
    if (OB_ISNULL(index_dml_info)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (!is_pdml_update_split_) {
      // is_update = false;
    } else if (index_dml_info->is_update_primary_key_ && (is_pdml() || get_das_dop() > 1)) {
      is_update = true;
    }
  }
  return ret;
}

int ObLogDelUpd::get_plan_item_info(PlanText &plan_text,
                                    ObSqlPlanItem &plan_item)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(ObLogicalOperator::get_plan_item_info(plan_text, plan_item))) {
  } else {
    ObString base_table;
    ObString index_table;
    if (is_pdml()
        && is_index_maintenance()
        && NULL != get_index_dml_infos().at(0)
        && OB_SUCC(get_table_index_name(*get_index_dml_infos().at(0),
                                                base_table,
                                                index_table))) {
      BEGIN_BUF_PRINT;
      if (OB_FAIL(BUF_PRINTF("%.*s(%.*s)",
                             base_table.length(),
                             base_table.ptr(),
                             index_table.length(),
                             index_table.ptr()))) {
      }
      END_BUF_PRINT(plan_item.object_alias_,
                    plan_item.object_alias_len_);
    }
  }
  return ret;
}

uint64_t ObLogDelUpd::hash(uint64_t seed) const
{
  seed = do_hash(is_multi_part_dml_, seed);
  seed = ObLogicalOperator::hash(seed);

  return seed;
}

int ObLogDelUpd::allocate_granule_pre(AllocGIContext &ctx)
{
  return pw_allocate_granule_pre(ctx);
}

int ObLogDelUpd::allocate_granule_post(AllocGIContext &ctx)
{
  int ret = OB_SUCCESS;
  bool is_partition_wise_state = ctx.is_in_partition_wise_state();
  if (OB_ISNULL(get_plan())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(pw_allocate_granule_post(ctx))){
  } else {
    if (is_partition_wise_state && ctx.is_op_set_pw(this)) {
      if (get_type() == log_op_def::LOG_UPDATE || // UPDATE: UPDATE, UPDATE RETURNING
          get_type() == log_op_def::LOG_DELETE || // DELETE: DELETE, DELETE RETURNING
          get_type() == log_op_def::LOG_INSERT) {  // INSERT: INSERT, INSERT UPDATE, REPLACE
        ObSEArray<ObLogicalOperator *, 2> tsc_ops;
        if (OB_FAIL(find_all_tsc(tsc_ops, this))) {
        } else if (tsc_ops.count() < 1){
          // do nothing
          set_gi_above(true);
        } else {
          // tsc op and current dml operator both need to set gi above
          ARRAY_FOREACH(tsc_ops, idx) {
            ObLogTableScan *tsc_op = static_cast<ObLogTableScan*>(tsc_ops.at(idx));
            tsc_op->set_gi_above(true);
          }
          set_gi_above(true);
        }
      } else {
        ret = OB_ERR_UNEXPECTED;
      }
    } else {
      LOG_TRACE("not allocate dml gi for px",
        K(ret), K(ctx), K(ctx.is_op_set_pw(this)));
    }
  }
  return ret;
}

int ObLogDelUpd::generate_pdml_partition_id_expr()
{
  int ret = OB_SUCCESS;
  // pdml assign partition id expr
  // 1. If the table corresponding to the current pdml op is a non-partitioned table, do not allocate partition id expr
  // 2. If the table corresponding to the current pdml op is a partitioned table, allocate partition id expr
  uint64_t table_id = OB_INVALID_ID;
  ObOpPseudoColumnRawExpr *partition_id_expr = nullptr;
  ObLogExchange *producer = NULL;
  ObLogTableScan *src_tsc = NULL;
  if (OB_UNLIKELY(!is_pdml()) ||
      OB_UNLIKELY(index_dml_infos_.count() != 1) ||
      OB_ISNULL(index_dml_infos_.at(0))) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(ObLogicalOperator::generate_pseudo_partition_id_expr(partition_id_expr))) {
  } else if (OB_FAIL(find_pdml_part_id_producer(get_child(ObLogicalOperator::first_child),
                                                index_dml_infos_.at(0)->target_table_ref_id_,
                                                index_dml_infos_.at(0)->ref_table_id_,
                                                producer,
                                                src_tsc))) {
  } else if (NULL != src_tsc && NULL != producer) {
    pdml_partition_id_expr_ = partition_id_expr;
    producer->set_partition_id_expr(partition_id_expr);
  } else if (NULL != src_tsc) {
    pdml_partition_id_expr_ = partition_id_expr;
    src_tsc->set_tablet_id_expr(partition_id_expr);
  } else if (NULL != producer) {
    pdml_partition_id_expr_ = partition_id_expr;
    producer->set_partition_id_expr(partition_id_expr);
  } else {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

int ObLogDelUpd::generate_ddl_slice_id_expr()
{
  int ret = OB_SUCCESS;
  ObRawExpr *ddl_slice_expr = nullptr;
  ObLogicalOperator *sort_op = nullptr;
  ObLogicalOperator *consumer = nullptr;
  ObLogExchange *producer = nullptr;
  ObOptimizerContext &ctx = get_plan()->get_optimizer_context();
  if (OB_FAIL(ObRawExprUtils::build_pseudo_ddl_slice_id(ctx.get_expr_factory(), *ctx.get_session_info(), ddl_slice_expr))) {
  } else if (OB_ISNULL(sort_op = get_child(ObLogicalOperator::first_child)) || sort_op->get_type() != log_op_def::LOG_SORT // sort op
      || OB_ISNULL(consumer = sort_op->get_child(ObLogicalOperator::first_child)) || consumer->get_type() != log_op_def::LOG_EXCHANGE // exchange consumer
      || OB_ISNULL(producer = static_cast<ObLogExchange *>(consumer->get_child(ObLogicalOperator::first_child))) || !producer->is_producer()) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ddl_slice_id_expr_ = ddl_slice_expr;
    producer->set_ddl_slice_id_expr(ddl_slice_expr);
  }
  return ret;
}

int ObLogDelUpd::find_pdml_part_id_producer(ObLogicalOperator *op,
                                            const uint64_t target_table_ref_id,
                                            const uint64_t ref_tid,
                                            ObLogExchange *&producer,
                                            ObLogTableScan *&src_tsc)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(op)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (op->is_dml_operator()) {
    // for pdml insert split by update, generate partition id by exchange above delete
  } else if (op->get_type() == log_op_def::LOG_TABLE_SCAN) {
    // PDML partition id expr allocation logic in table scan
    // pdml table scan assign partition id expr's producer
    // The logic of the producer that allocates partition id expr in table scan is special:
    //  Assign partition id when, need to ensure partition id expr corresponding table id with table
    // scan's table id is the same
    //  Corresponding insert DML operation, for example: insert into t1 select from t1,
    //  The generated plan is as follows:
    //      insert
    //        subplan
    //          GI
    //            TSC
    //            ....
    //
    // In this case, if the partition idexpr is assigned to the TSC operator, then according to the framework of expression-based allocation,
    // It will be trimmed, therefore an EX operator will be added between insert and subplan currently.
    // Later will be optimized, if insert with subplan is a full partition wise
    // join, then allocate a GI operator on the insert operator, currently implemented by allocating an EX operator on the subplan
    ObLogTableScan *tsc = static_cast<ObLogTableScan*>(op);
    if (target_table_ref_id == tsc->get_table_id() &&
        ref_tid == (tsc->get_is_index_global() ? tsc->get_index_table_id() : tsc->get_ref_table_id())) {
      src_tsc = tsc;
      producer = NULL;
    }
  } else {
    if (OB_SUCC(ret) && NULL == producer && op->get_type() == log_op_def::LOG_EXCHANGE
        && static_cast<ObLogExchange*>(op)->is_producer()) {
      // find the first exchange below dml, use this exchange generate partition id for pdml insert
      producer = static_cast<ObLogExchange*>(op);
    }
    for (int64_t i = 0; OB_SUCC(ret) && NULL == src_tsc && i < op->get_num_of_child(); i++) {
      if (OB_FAIL(SMART_CALL(find_pdml_part_id_producer(op->get_child(i), target_table_ref_id, ref_tid, producer, src_tsc)))) {
      }
    }
    if (OB_SUCC(ret) && NULL != src_tsc && op->get_type() == log_op_def::LOG_EXCHANGE
        && static_cast<ObLogExchange*>(op)->is_producer()) {
      // generate partition id by exchange above dml target table scan
      producer = static_cast<ObLogExchange*>(op);
    }
  }
  return ret;
}

int ObLogDelUpd::find_trans_info_producer() {
  int ret = OB_SUCCESS;
  for (int64_t i = 0 ; OB_SUCC(ret) && i < index_dml_infos_.count(); i++) {
    ObLogicalOperator *producer = NULL;
    IndexDMLInfo *index_dml_info = index_dml_infos_.at(i);
    if (OB_ISNULL(index_dml_info)) {
      ret = OB_ERR_UNEXPECTED;
    } else if ((!is_pdml() && !index_dml_info->is_primary_index_)) {
      // Don't worry about non-pdml and non-main tables
      // Every operator in pdml needs to try to press down once
    } else if (OB_ISNULL(index_dml_info->trans_info_expr_)) {
      // do nothing
    } else if (OB_FAIL(find_trans_info_producer(*this, index_dml_info->table_id_, producer))) {
    } else if (NULL == producer) {
      // No error can be reported here,
      // the producer of the corresponding trans_info expression was not found, ignore these
    } else if (OB_FAIL(add_var_to_array_no_dup(produced_trans_exprs_,
                                               index_dml_info->trans_info_expr_))) {
    } else {
      if (producer->get_type() == log_op_def::LOG_TABLE_SCAN) {
        if (static_cast<ObLogTableScan *>(producer)->get_trans_info_expr() == index_dml_info->trans_info_expr_) {
        } else {
          static_cast<ObLogTableScan *>(producer)->
                      set_trans_info_expr(static_cast<ObOpPseudoColumnRawExpr *>(index_dml_info->trans_info_expr_));
        }
      } else {
        ret = OB_ERR_UNEXPECTED;
      }
    }
  }
  return ret;
}

int ObLogDelUpd::find_trans_info_producer(ObLogicalOperator &op,
                                          const uint64_t tid,
                                          ObLogicalOperator *&producer)
{
  int ret = OB_SUCCESS;
  producer = NULL;
  if (op.get_type() == log_op_def::LOG_TABLE_SCAN) {
    ObLogTableScan &tsc = static_cast<ObLogTableScan &>(op);
    if (tid == tsc.get_table_id()) {
      producer = &op;
    }
  }

  for (int64_t i = 0; OB_SUCC(ret) && NULL == producer && i < op.get_num_of_child(); i++) {
    if (OB_ISNULL(op.get_child(i))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (log_op_def::LOG_JOIN == op.get_type()) {
      ObLogJoin &join_op = static_cast<ObLogJoin&>(op);
      if (IS_LEFT_SEMI_ANTI_JOIN(join_op.get_join_type()) &&
          second_child == i) {
        continue;
      } else if (IS_RIGHT_SEMI_ANTI_JOIN(join_op.get_join_type()) &&
                 first_child == i) {
        continue;
      }
      if (OB_FAIL(SMART_CALL(find_trans_info_producer(*op.get_child(i), tid, producer)))) {
      }
    } else if (OB_FAIL(SMART_CALL(find_trans_info_producer(*op.get_child(i), tid, producer)))) {
    }
  }
  return ret;
}

int ObLogDelUpd::inner_get_op_exprs(ObIArray<ObRawExpr*> &all_exprs, bool need_column_expr)
{
  int ret = OB_SUCCESS;
  if (is_multi_part_dml() && OB_FAIL(generate_multi_part_partition_id_expr())) {
  } else if (is_pdml() && need_alloc_part_id_expr_ &&
             OB_FAIL(generate_pdml_partition_id_expr())) {
  } else if (get_plan()->get_optimizer_context().is_online_ddl()
      && !get_plan()->get_optimizer_context().is_heap_table_ddl()
      && OB_FAIL(generate_ddl_slice_id_expr())) {
  } else if (OB_FAIL(find_trans_info_producer())) {
  } else if (OB_FAIL(generate_part_id_expr_for_foreign_key(all_exprs))) {
  } else if (NULL != lock_row_flag_expr_ && OB_FAIL(all_exprs.push_back(lock_row_flag_expr_))) {
  } else if (OB_FAIL(append(all_exprs, view_check_exprs_))) {
  } else if (NULL != pdml_partition_id_expr_ && OB_FAIL(all_exprs.push_back(pdml_partition_id_expr_))) {
  } else if (NULL != ddl_slice_id_expr_ && OB_FAIL(all_exprs.push_back(ddl_slice_id_expr_))) {
  } else if (OB_FAIL(append_array_no_dup(all_exprs, produced_trans_exprs_))) {
  } else if (OB_FAIL(get_table_columns_exprs(get_index_dml_infos(), all_exprs, need_column_expr))) {
  } else if (OB_FAIL(ObLogicalOperator::get_op_exprs(all_exprs))) {
  } else if (get_plan()->get_optimizer_context().is_batched_multi_stmt()) {
    const ObDelUpdStmt *upd_stmt = static_cast<const ObDelUpdStmt*>(get_stmt());
    if (OB_ISNULL(upd_stmt)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_ISNULL(stmt_id_expr_ = upd_stmt->get_ab_stmt_id_expr())) {
      // new engine, stmt_id_expr_ come from update_stmt/insert_stmt, allocated by transformer
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(all_exprs.push_back(upd_stmt->get_ab_stmt_id_expr()))) {
    }
  }
  return ret;
}

int ObLogDelUpd::get_table_columns_exprs(const ObIArray<IndexDMLInfo *> &index_dml_infos,
                                         ObIArray<ObRawExpr*> &all_exprs,
                                         bool need_column_expr)
{
  int ret = OB_SUCCESS;
  ObSEArray<ObRawExpr*, 16> dml_columns;
  ObSEArray<ObRawExpr *, 16> dml_values;
  if (OB_ISNULL(get_plan())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    need_column_expr |= get_plan()->get_optimizer_context().is_online_ddl();
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < index_dml_infos.count(); ++i) {
    const IndexDMLInfo *index_dml_info = index_dml_infos.at(i);
    dml_columns.reuse();
    dml_values.reuse();
    if (OB_ISNULL(index_dml_info)) {
      ret = OB_ERR_UNEXPECTED;
    //for insert index info, no need add column exprs.
    } else if (need_column_expr &&
               OB_FAIL(append(all_exprs, index_dml_info->column_exprs_))) {
    } else if (OB_FAIL(append_array_no_dup(all_exprs, index_dml_info->column_convert_exprs_))) {
    } else if (OB_FAIL(get_update_exprs(*index_dml_info, dml_columns, dml_values))) {
    } else if (OB_FAIL(append_array_no_dup(all_exprs, dml_columns))) {
    } else if (OB_FAIL(append_array_no_dup(all_exprs, dml_values))) {
    } else if (OB_FAIL(append_array_no_dup(all_exprs, index_dml_info->ck_cst_exprs_))) {
    } else if (NULL != index_dml_infos.at(i)->old_part_id_expr_ &&
               OB_FAIL(all_exprs.push_back(index_dml_info->old_part_id_expr_))) {
    } else if (NULL != index_dml_infos.at(i)->new_part_id_expr_ &&
               OB_FAIL(all_exprs.push_back(index_dml_info->new_part_id_expr_))) {
    } else if (NULL != index_dml_infos.at(i)->old_rowid_expr_ &&
               OB_FAIL(all_exprs.push_back(index_dml_info->old_rowid_expr_))) {
    } else if (NULL != index_dml_infos.at(i)->new_rowid_expr_ &&
               OB_FAIL(all_exprs.push_back(index_dml_info->new_rowid_expr_))) {
    } else if (NULL != index_dml_infos.at(i)->lookup_part_id_expr_ &&
               OB_FAIL(all_exprs.push_back(index_dml_info->lookup_part_id_expr_))) {
    } else if (need_column_expr) {
      ObColumnRefRawExpr *column_expr = NULL;
      for (int64_t k = 0; OB_SUCC(ret) && k < index_dml_info->column_exprs_.count(); k++) {
        if (OB_ISNULL(column_expr = index_dml_info->column_exprs_.at(k))) {
          ret = OB_ERR_UNEXPECTED;
        } else if (is_shadow_column(column_expr->get_column_id()) &&
                   NULL != column_expr->get_dependant_expr() &&
                   OB_FAIL(add_var_to_array_no_dup(all_exprs, column_expr->get_dependant_expr()))) {
        } else { /*do nothing*/ }
      }
    }
  }
  return ret;
}


int ObLogDelUpd::allocate_expr_post(ObAllocExprContext &ctx)
{
  int ret = OB_SUCCESS;
  for (int64_t i = 0; OB_SUCC(ret) && i < ctx.expr_producers_.count(); i++) {
    ExprProducer expr_producer = ctx.expr_producers_.at(i);
    if (expr_producer.producer_id_ == id_ && expr_producer.expr_->is_column_ref_expr() &&
        expr_producer.producer_branch_ == OB_INVALID_ID) {
      if (OB_FAIL(mark_expr_produced(const_cast<ObRawExpr*>(expr_producer.expr_), branch_id_, id_, ctx))) {
      } else { /*do nothing*/ }
    }
  }
  if (OB_FAIL(ret)) {
    /*do nothing*/
  } else if (OB_FAIL(ObLogicalOperator::allocate_expr_post(ctx))) {
  } else if (get_type() == log_op_def::LOG_DELETE || get_type() == log_op_def::LOG_UPDATE) {
    for (int64_t i = 0; OB_SUCC(ret) && i < index_dml_infos_.count(); ++i) {
      const IndexDMLInfo *index_info = index_dml_infos_.at(i);
      const ObRawExpr *old_part_id_expr = nullptr;
      const ObLogicalOperator *child = get_child(first_child);
      if (OB_ISNULL(index_info) || OB_ISNULL(child)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (!index_info->is_primary_index_ || is_pdml() ||
                 nullptr == (old_part_id_expr = index_info->old_part_id_expr_) ||
                 old_part_id_expr->get_expr_type() != T_PDML_PARTITION_ID) {
      } else if (!ObOptimizerUtil::find_item(child->get_output_exprs(), old_part_id_expr)) {
        ret = OB_ERR_UNEXPECTED;
        LOG_ERROR("scanned tablet id is not delivered to DML", K(ret), K(id_),
                  K(child->get_operator_id()), K(child->get_type()), KP(old_part_id_expr));
      }
    }
  }
  return ret;
}

// table id for access lookup.
uint64_t ObLogDelUpd::get_target_table_ref_id() const
{
  uint64_t tid = common::OB_INVALID_ID;
  if (!get_index_dml_infos().empty() &&
      NULL != get_index_dml_infos().at(0)) {
    tid = get_index_dml_infos().at(0)->target_table_ref_id_;
  }
  return tid;
}

uint64_t ObLogDelUpd::get_index_tid() const
{
  uint64_t index_tid = common::OB_INVALID_ID;
  if (!get_index_dml_infos().empty() &&
      NULL != get_index_dml_infos().at(0)) {
    index_tid = get_index_dml_infos().at(0)->ref_table_id_;
  }
  return index_tid;
}


int ObLogDelUpd::estimate_update_delete_cost(double child_card, double &op_cost,
                                             DmlCostEstimator estimate)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(get_plan())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ret = estimate_update_delete_cost(get_plan()->get_optimizer_context(), get_index_dml_infos(),
                                      child_card, op_cost, estimate);
  }
  return ret;
}

int ObLogDelUpd::estimate_update_delete_cost(const ObOptimizerContext &opt_ctx,
                                             const ObIArray<IndexDMLInfo *> &index_infos,
                                             double child_card, double &op_cost, DmlCostEstimator estimate)
{
  int ret = OB_SUCCESS;
  ObDelUpCostInfo cost_info(0, 0, 0);
  cost_info.affect_rows_ = child_card;
  cost_info.index_count_ = index_infos.count();
  const IndexDMLInfo *dml_info = nullptr;
  if (OB_UNLIKELY(cost_info.index_count_ <= 0) || OB_ISNULL(dml_info = index_infos.at(0))) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    cost_info.constraint_count_ = dml_info->ck_cst_exprs_.count();
    ret = estimate(cost_info, op_cost, opt_ctx);
  }
  return ret;
}

int ObLogDelUpd::est_cost()
{
  int ret = OB_SUCCESS;
  ObLogicalOperator *child = NULL;
  if (OB_ISNULL(get_plan()) ||
      OB_ISNULL(child = get_child(ObLogicalOperator::first_child))) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObOptimizerContext &opt_ctx = get_plan()->get_optimizer_context();
    card_ = child->get_card();
    op_cost_ = ObOptEstCost::cost_get_rows(child->get_card(), opt_ctx);
    cost_ = op_cost_ + child->get_cost();
  }
  return ret;
}

int ObLogDelUpd::compute_sharding_info()
{
  int ret = OB_SUCCESS;
  ObLogicalOperator *child = NULL;
  if (OB_ISNULL(child = get_child(ObLogicalOperator::first_child))) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(ObLogicalOperator::compute_sharding_info())) {
  } else if (OB_ISNULL(get_sharding())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (!(is_pdml() || get_das_dop() > 0)) {
    is_partition_wise_ = !is_multi_part_dml_ && !child->is_exchange_allocated() &&
                         get_sharding()->is_distributed() &&
                         NULL != get_sharding()->get_access_targets();
  }
  return ret;
}


int ObLogDelUpd::compute_op_ordering()
{
  int ret = OB_SUCCESS;
  get_op_ordering().reset();
  is_local_order_ = false;
  return ret;
}

int ObLogDelUpd::compute_plan_type()
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(ObLogicalOperator::compute_plan_type())) {
  } else if (is_multi_part_dml()) {
    access_shape_ = ObPhyPlanType::OB_PHY_PLAN_UNCERTAIN;
  } else { /*do nothing*/ }
  return ret;
}

int ObLogDelUpd::get_table_access_shape(TableAccessShape &type)
{
  int ret = OB_SUCCESS;
  type = TABLE_ACCESS_UNINITIALIZED;
  if (OB_ISNULL(table_partition_info_)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    type = table_partition_info_->get_access_shape();
  }
  return ret;
}

int ObLogDelUpd::assign_dml_infos(const ObIArray<IndexDMLInfo *> &index_dml_infos)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(index_dml_infos_.assign(index_dml_infos))) {
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < index_dml_infos.count(); ++i) {
    if (OB_ISNULL(index_dml_infos.at(i))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (index_dml_infos.at(i)->is_primary_index_ &&
               OB_FAIL(target_table_ref_ids_.push_back(index_dml_infos.at(i)->target_table_ref_id_))) {
    }
  }
  return ret;
}

int ObLogDelUpd::add_index_dml_info(IndexDMLInfo *index_dml_info)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(index_dml_info)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(index_dml_infos_.push_back(index_dml_info))) {
  } else if (index_dml_info->is_primary_index_ &&
               OB_FAIL(target_table_ref_ids_.push_back(index_dml_info->target_table_ref_id_))) {
  }
  return ret;
}


int ObLogDelUpd::get_index_dml_infos(uint64_t target_table_ref_id,
                                     ObIArray<IndexDMLInfo *> &index_infos)
{
  int ret = OB_SUCCESS;
  for (int64_t i = 0; OB_SUCC(ret) && i < index_dml_infos_.count(); ++i) {
    if (OB_ISNULL(index_dml_infos_.at(i))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (index_dml_infos_.at(i)->target_table_ref_id_ != target_table_ref_id) {
      // do nothing
    } else if (OB_FAIL(index_infos.push_back(index_dml_infos_.at(i)))) {
    }
  }
  return ret;
}


const IndexDMLInfo* ObLogDelUpd::get_primary_dml_info() const
{
  const IndexDMLInfo *ret = NULL;
  if (1 == target_table_ref_ids_.count()) {
    ret = get_primary_dml_info(target_table_ref_ids_.at(0));
  }
  return ret;
}

IndexDMLInfo* ObLogDelUpd::get_primary_dml_info(uint64_t target_table_ref_id)
{
  IndexDMLInfo *ret = NULL;
  for (int64_t i = 0; i < index_dml_infos_.count(); ++i) {
    if (NULL == index_dml_infos_.at(i)) {
      // do nothing
    } else if (index_dml_infos_.at(i)->target_table_ref_id_ == target_table_ref_id &&
               index_dml_infos_.at(i)->is_primary_index_) {
      ret = index_dml_infos_.at(i);
      break;
    }
  }
  return ret;
}

const IndexDMLInfo* ObLogDelUpd::get_primary_dml_info(uint64_t target_table_ref_id) const
{
  const IndexDMLInfo *ret = NULL;
  for (int64_t i = 0; i < index_dml_infos_.count(); ++i) {
    if (NULL == index_dml_infos_.at(i)) {
      // do nothing
    } else if (index_dml_infos_.at(i)->target_table_ref_id_ == target_table_ref_id &&
               index_dml_infos_.at(i)->is_primary_index_) {
      ret = index_dml_infos_.at(i);
      break;
    }
  }
  return ret;
}

const ObIArray<uint64_t>& ObLogDelUpd::get_table_list() const
{
  return target_table_ref_ids_;
}

int ObLogDelUpd::get_table_index_name(const IndexDMLInfo &index_info,
                                      ObString &table_name,
                                      ObString &index_name)
{
  int ret = OB_SUCCESS;
  const ObDelUpdStmt *stmt = NULL;
  const TableItem* table_item = nullptr;
  ObSEArray<const ObDmlTableInfo*, 2> table_infos;
  if (OB_ISNULL(stmt = static_cast<const ObDelUpdStmt *>(get_stmt()))) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(stmt->get_dml_table_infos(table_infos))) {
  } else {
    index_name = index_info.index_name_;
    bool find = false;
    for (int64_t i = 0; OB_SUCC(ret) && !find && i < table_infos.count(); ++i) {
      const ObDmlTableInfo* table_info = table_infos.at(i);
      if (OB_ISNULL(table_info)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (table_info->target_table_ref_id_ != index_info.target_table_ref_id_) {
        // do nothing
      } else if (OB_ISNULL(table_item = stmt->get_table_item_by_id(table_info->table_id_))) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        table_name = table_item->get_table_name();
        find = true;
      }
    }
  }
  return ret;
}

int ObLogDelUpd::print_table_infos(const ObString &prefix,
                                   char *buf,
                                   int64_t &buf_len,
                                   int64_t &pos,
                                   ExplainType type)
{
  int ret = OB_SUCCESS;
  const ObIArray<IndexDMLInfo *> &index_dml_infos = get_index_dml_infos();
  // pre check validity
  for (int64_t i = 0; OB_SUCC(ret) && i < index_dml_infos.count(); ++i) {
    if (OB_ISNULL(index_dml_infos.at(i))) {
      ret = OB_ERR_UNEXPECTED;
    }
  }
  if (OB_SUCC(ret)) {
    pos += prefix.to_string(buf + pos, buf_len - pos);
    BUF_PRINTF("(");
    if (index_dml_infos.count() == 0) {
      BUF_PRINTF("nil");
    } else {
      for (int64_t i = 0; i < index_dml_infos.count(); ++i) {
        const IndexDMLInfo *dml_info = index_dml_infos.at(i);
        ObString table_name;
        ObString index_name;
        ret = get_table_index_name(*dml_info, table_name, index_name);
        BUF_PRINTF("[");

        BUF_PRINTF("{");
        pos += table_name.to_string(buf + pos, buf_len - pos);
        BUF_PRINTF(": (");
        int64_t j = i + 1;
        for (; j < index_dml_infos.count() &&
             index_dml_infos.at(j)->target_table_ref_id_ == dml_info->target_table_ref_id_; ++j);
        for (; i < j; ++i) {
          pos += index_dml_infos.at(i)->to_explain_string(buf + pos, buf_len - pos, type);
          BUF_PRINTF(", ");
        }
        --i;
        pos -= 2;
        BUF_PRINTF(")");
        if (T_MERGE_DISTINCT == dml_info->distinct_algo_) {
          BUF_PRINTF(", merge_distinct");
        } else if (T_HASH_DISTINCT == dml_info->distinct_algo_) {
          BUF_PRINTF(", hash_distinct");
        }
        BUF_PRINTF("}");

        BUF_PRINTF("]");
        if (i < index_dml_infos.count() - 1) {
          BUF_PRINTF(", ");
        }
      }
    }
    BUF_PRINTF(")");
  }
  return ret;
}

int ObLogDelUpd::print_assigns(const ObAssignments &assigns,
                               char *buf,
                               int64_t &buf_len,
                               int64_t &pos,
                               ExplainType type)
{
  int ret = OB_SUCCESS;
  int64_t N = assigns.count();
  if (N == 0) {
    if (OB_FAIL(BUF_PRINTF("nil"))) {
    } else { /* Do nothing */ }
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < N; i++) {
      if (OB_FAIL(BUF_PRINTF("["))) {
      } else if (OB_ISNULL(assigns.at(i).column_expr_)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(assigns.at(i).column_expr_
                         ->get_name(buf, buf_len, pos, type))) {
      } else if(OB_FAIL(BUF_PRINTF("="))) {
      } else if (OB_ISNULL(assigns.at(i).expr_)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(assigns.at(i).expr_
                         ->get_name(buf, buf_len, pos, type))) {
      } else if (OB_FAIL(BUF_PRINTF("]"))) {
      } else { /* Do nothing */ }
      if (OB_SUCCESS == ret && i < N - 1) {
        if (OB_FAIL(BUF_PRINTF(", "))) {
        } else { /* Do nothing */ }
      } else { /* Do nothing */ }
    }
  }
  return ret;
}

const common::ObIArray<ObColumnRefRawExpr *>* ObLogDelUpd::get_table_columns() const
{
  const IndexDMLInfo *index_info = get_primary_dml_info();
  const common::ObIArray<ObColumnRefRawExpr *> *ret = NULL;
  if (NULL != index_info) {
    ret = &index_info->column_exprs_;
  }
  return ret;
}

int ObLogDelUpd::generate_old_calc_partid_expr(IndexDMLInfo &index_info)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(get_plan())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(get_plan()->gen_calc_part_id_expr(index_info.target_table_ref_id_,
                                                      index_info.ref_table_id_,
                                                      CALC_PARTITION_TABLET_ID,
                                                      index_info.old_part_id_expr_))) {
  }
  return ret;
}

int ObLogDelUpd::use_scanned_tablet_for_old_row(IndexDMLInfo &index_info)
{
  int ret = OB_SUCCESS;
  ObLogExchange *exchange = nullptr;
  ObLogTableScan *scan = nullptr;
  ObLogicalOperator *scan_root = nullptr;
  ObOpPseudoColumnRawExpr *tablet_id = nullptr;
  if (!index_info.is_primary_index_ || is_pdml()) {
  } else if (OB_FAIL(find_pdml_part_id_producer(get_child(first_child),
                                               index_info.target_table_ref_id_,
                                               index_info.ref_table_id_,
                                               exchange,
                                               scan))) {
  } else if (scan == nullptr || scan->get_tablet_id_type() != 0) {
  } else {
    // A set or subquery projects its own row. A tablet from one inner scan
    // cannot describe every row delivered to this DML.
    ObLogicalOperator *op = scan;
    for (; op != nullptr && op != this; op = op->get_parent()) {
      if (op->get_plan() != get_plan() || op->get_type() == log_op_def::LOG_SET ||
          op->get_type() == log_op_def::LOG_SUBPLAN_SCAN) {
        break;
      } else if (op->is_plan_root()) {
        if (op != scan && op->get_type() != log_op_def::LOG_GRANULE_ITERATOR) {
          break;
        }
        scan_root = op;
      }
    }
    if (op != this) {
    } else if ((tablet_id = scan->get_tablet_id_expr()) == nullptr &&
               OB_FAIL(generate_pseudo_partition_id_expr(tablet_id))) {
    } else if (tablet_id->get_expr_type() != T_PDML_PARTITION_ID) {
    } else if (scan_root != nullptr &&
               OB_FAIL(add_var_to_array_no_dup(scan_root->get_output_exprs(),
                                              static_cast<ObRawExpr *>(tablet_id)))) {
    } else {
      // The scan owns the old row's location, including after partition exchange.
      scan->set_tablet_id_expr(tablet_id);
      index_info.old_part_id_expr_ = tablet_id;
    }
  }
  return ret;
}

// for replace and insert_up conflict scene, generate lookup_part_id_expr.
int ObLogDelUpd::generate_lookup_part_id_expr(IndexDMLInfo &index_info)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(get_plan())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(get_plan()->gen_calc_part_id_expr(index_info.target_table_ref_id_,
                                                      index_info.ref_table_id_,
                                                      CALC_PARTITION_TABLET_ID,
                                                      index_info.lookup_part_id_expr_))) {
  }
  return ret;
}

int ObLogDelUpd::generate_fk_lookup_part_id_expr(IndexDMLInfo &index_dml_info)
{
  int ret = OB_SUCCESS;
  const uint64_t table_id = index_dml_info.ref_table_id_;
  ObLogPlan *log_plan = NULL;
  ObSchemaGetterGuard *schema_guard = NULL;
  ObSQLSessionInfo *session_info = NULL;
  const ObIArray<ObForeignKeyInfo> *fk_infos = NULL;
  const ObTableSchema *table_schema = NULL;
  if (OB_ISNULL(log_plan = get_plan())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(schema_guard = get_plan()->get_optimizer_context().get_schema_guard()) ||
             OB_ISNULL(session_info = get_plan()->get_optimizer_context().get_session_info())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(schema_guard->get_table_schema(
                                                    index_dml_info.ref_table_id_,
                                                    table_schema))) {
  } else if (OB_ISNULL(table_schema)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (!table_schema->is_user_table()) {
    // do nothing, especially for global index.
    LOG_DEBUG("skip generate partition key for foreign key",
              "table_name", table_schema->get_table_name_str(),
              "table_type", table_schema->get_table_type());
  } else if (OB_ISNULL(fk_infos = &table_schema->get_foreign_key_infos())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < fk_infos->count(); i++) {
      const ObForeignKeyInfo &fk_info = fk_infos->at(i);
      ObRawExpr* fk_scan_part_expr = nullptr;
      if (fk_info.table_id_ != fk_info.child_table_id_ || fk_info.is_parent_table_mock_ || !fk_info.is_ref_unique_index()) {
        // update parent table, check child table, referencing non-unique index, don't use das task to perform foreign key check
        ret = index_dml_info.fk_lookup_part_id_expr_.push_back(fk_scan_part_expr);
      } else {
        const uint64_t parent_table_id = fk_info.parent_table_id_;
        const ObTableSchema *parent_table_schema = NULL;
        uint64_t scan_index_tid = OB_INVALID_ID;
        if (OB_FAIL(schema_guard->get_table_schema(
                                                   parent_table_id,
                                                   parent_table_schema))) {
        } else if (OB_ISNULL(parent_table_schema)) {
          ret = OB_TABLE_NOT_EXIST;
        } else if (OB_FAIL(parent_table_schema->get_fk_check_index_tid(*schema_guard, fk_info.parent_column_ids_, scan_index_tid))) {
        } else if (OB_INVALID_ID == scan_index_tid) {
          ret = OB_ERR_CANNOT_ADD_FOREIGN;
        } else {
          ObRawExpr* fk_look_up_part_id_expr = nullptr;
          const ObTableSchema* scan_table_schema = nullptr;
          if (schema_guard->get_table_schema(
                                             scan_index_tid,
                                             scan_table_schema)) {
          } else if (OB_ISNULL(scan_table_schema)) {
            ret = OB_TABLE_NOT_EXIST;
          } else if (scan_table_schema->get_part_level() != PARTITION_LEVEL_ZERO &&
                    OB_FAIL(log_plan->gen_calc_part_id_expr(fk_info.foreign_key_id_, // init table_id by foreign key id
                                                            scan_index_tid,
                                                            CALC_PARTITION_TABLET_ID,
                                                            fk_look_up_part_id_expr))) {
          } else if (OB_FAIL(index_dml_info.fk_lookup_part_id_expr_.push_back(fk_look_up_part_id_expr))) {
          }
        }
      }
    }
  }
  return ret;
}

int ObLogDelUpd::convert_insert_new_fk_lookup_part_id_expr(ObIArray<ObRawExpr*> &all_exprs, IndexDMLInfo &index_dml_info)
{
  int ret = OB_SUCCESS;
  ObSEArray<ObRawExpr *, 4> dml_columns;
  ObSEArray<ObRawExpr *, 4> dml_values;
  if (OB_FAIL(get_insert_exprs(index_dml_info, dml_columns, dml_values))) {
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < index_dml_info.fk_lookup_part_id_expr_.count(); ++i) {
      ObRawExpr *fk_look_up_part_id_expr = index_dml_info.fk_lookup_part_id_expr_.at(i);
      if (OB_ISNULL(fk_look_up_part_id_expr)) {
        //nothing to do
      } else if (OB_FAIL(replace_expr_for_fk_part_expr(dml_columns,
                                                      dml_values,
                                                      fk_look_up_part_id_expr))) {
      } else if (OB_FAIL(all_exprs.push_back(fk_look_up_part_id_expr))) {
      }
    }
  }
  return ret;
}

int ObLogDelUpd::convert_update_new_fk_lookup_part_id_expr(ObIArray<ObRawExpr*> &all_exprs, IndexDMLInfo &index_dml_info)
{
  int ret = OB_SUCCESS;
  ObSEArray<ObRawExpr *, 4> dml_columns;
  ObSEArray<ObRawExpr *, 4> dml_values;
  if (OB_FAIL(get_update_exprs(index_dml_info, dml_columns, dml_values))) {
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < index_dml_info.fk_lookup_part_id_expr_.count(); ++i) {
      ObRawExpr *fk_look_up_part_id_expr = index_dml_info.fk_lookup_part_id_expr_.at(i);
      if (OB_ISNULL(fk_look_up_part_id_expr)) {

      } else if (OB_FAIL(replace_expr_for_fk_part_expr(dml_columns,
                                                       dml_values,
                                                       fk_look_up_part_id_expr))) {
      } else if (OB_FAIL(all_exprs.push_back(fk_look_up_part_id_expr))) {
      }
    }
  }
  return ret;
}

int ObLogDelUpd::generate_insert_new_calc_partid_expr(IndexDMLInfo &index_dml_info)
{
  int ret = OB_SUCCESS;
  ObSEArray<ObRawExpr *, 4> dml_columns;
  ObSEArray<ObRawExpr *, 4> dml_values;
  if (OB_FAIL(get_insert_exprs(index_dml_info, dml_columns, dml_values))) {
  } else if (OB_FAIL(convert_expr_by_dml_operation(
                       dml_columns,
                       dml_values,
                       index_dml_info.old_part_id_expr_,
                       index_dml_info.new_part_id_expr_))) {
  } else {
    // insert does not have old partition id expr
    index_dml_info.old_part_id_expr_ = NULL;
  }
  return ret;
}

int ObLogDelUpd::generate_update_new_calc_partid_expr(IndexDMLInfo &index_dml_info)
{
  int ret = OB_SUCCESS;
  ObSEArray<ObRawExpr *, 4> update_columns;
  ObSEArray<ObRawExpr *, 4> update_values;
  if (OB_FAIL(get_update_exprs(index_dml_info, update_columns, update_values))) {
  } else if (OB_FAIL(convert_expr_by_dml_operation(update_columns,
                                                   update_values,
                                                   index_dml_info.old_part_id_expr_,
                                                   index_dml_info.new_part_id_expr_))) {
  }
  return ret;
}


int ObLogDelUpd::convert_expr_by_dml_operation(const ObIArray<ObRawExpr *> &dml_columns,
                                               const ObIArray<ObRawExpr *> &dml_new_values,
                                               ObRawExpr *cur_value,
                                               ObRawExpr *&new_value)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(cur_value) || OB_ISNULL(get_plan())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObRawExprCopier copier(get_plan()->get_optimizer_context().get_expr_factory());
    if (OB_FAIL(copier.add_replaced_expr(dml_columns, dml_new_values))) {
    } else if (OB_FAIL(copier.copy_on_replace(cur_value, new_value))) {
    }
  }
  return ret;
}

int ObLogDelUpd::replace_expr_for_fk_part_expr(const ObIArray<ObRawExpr *> &dml_columns,
                                               const ObIArray<ObRawExpr *> &dml_new_values,
                                               ObRawExpr *fk_part_id_expr)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(get_plan())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObRawExprCopier copier(get_plan()->get_optimizer_context().get_expr_factory());
    if (OB_FAIL(copier.add_replaced_expr(dml_columns, dml_new_values))) {
    } else {
      for (int64_t i = 0; OB_SUCC(ret) && i < fk_part_id_expr->get_param_count(); ++i) {
        ObRawExpr *param = fk_part_id_expr->get_param_expr(i);
        ObRawExpr *new_param = NULL;
        if (OB_FAIL(copier.copy_on_replace(param, new_param))) {
        } else {
          fk_part_id_expr->get_param_expr(i) = new_param;
        }
      }
    }
  }
  return ret;
}

int ObLogDelUpd::get_update_exprs(const IndexDMLInfo &dml_info,
                                  ObIArray<ObRawExpr *> &dml_columns,
                                  ObIArray<ObRawExpr *> &dml_values)
{
  int ret = OB_SUCCESS;
  const ObAssignments &assigns = dml_info.assignments_;
  for (int64_t i = 0; OB_SUCC(ret) && i < assigns.count(); ++i) {
    if (OB_FAIL(dml_columns.push_back(assigns.at(i).column_expr_))) {
    } else if (OB_FAIL(dml_values.push_back(assigns.at(i).expr_))) {
    }
  }
  return ret;
}

int ObLogDelUpd::get_insert_exprs(const IndexDMLInfo &dml_info,
                                  ObIArray<ObRawExpr *> &dml_columns,
                                  ObIArray<ObRawExpr *> &dml_values)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(dml_info.column_exprs_.count() != dml_info.column_convert_exprs_.count())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(append(dml_columns, dml_info.column_exprs_))) {
  } else if (OB_FAIL(append(dml_values, dml_info.column_convert_exprs_))) {
  }
  return ret;
}

int ObLogDelUpd::print_outline_data(PlanText &plan_text)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(get_plan())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (is_multi_part_dml()) {
    char *buf = plan_text.buf_;
    int64_t &buf_len = plan_text.buf_len_;
    int64_t &pos = plan_text.pos_;
    const ObDMLStmt *stmt = NULL;
    ObString qb_name;
    if (OB_ISNULL(stmt = get_plan()->get_stmt())) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(stmt->get_qb_name(qb_name))) {
    } else if (OB_FAIL(BUF_PRINTF("%s%s(@\"%.*s\")",
                                  ObQueryHint::get_outline_indent(plan_text.is_oneline_),
                                  ObHint::get_hint_name(T_USE_DISTRIBUTED_DML),
                                  qb_name.length(), qb_name.ptr()))) {
    }
  }
  return ret;
}

int ObLogDelUpd::inner_replace_op_exprs(ObRawExprReplacer &replacer)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(replace_dml_info_exprs(replacer, get_index_dml_infos()))) {
  } else if (OB_FAIL(replace_exprs_action(replacer, view_check_exprs_))) {
  } else if (OB_FAIL(replace_exprs_action(replacer, produced_trans_exprs_))) {
  } else if (NULL != pdml_partition_id_expr_ &&
    OB_FAIL(replace_expr_action(replacer, pdml_partition_id_expr_))) {
  } else if (NULL != ddl_slice_id_expr_ &&
    OB_FAIL(replace_expr_action(replacer, ddl_slice_id_expr_))) {
  }
  return ret;
}

int ObLogDelUpd::check_fts_docid_expr(const ObColumnRefRawExpr *expr, const uint64_t table_id, bool &need_column_ref_expr)
{
  int ret = OB_SUCCESS;
  ObSqlSchemaGuard *schema_guard = nullptr;
  const ObTableSchema *table_schema = nullptr;
  ObSEArray<ObAuxTableMetaInfo, 16> simple_index_infos;
  need_column_ref_expr = false;
  if (!expr->is_virtual_generated_column()) {
  } else {
    bool has_valid_index = false;
    if (OB_ISNULL(get_plan()) || OB_ISNULL(schema_guard = get_plan()->get_optimizer_context().get_sql_schema_guard())) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(schema_guard->get_table_schema(table_id, table_schema))) {
    } else if (OB_ISNULL(table_schema)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(ObFtsIndexBuilderUtil::check_has_valid_fts_or_multivalue_index(*table_schema, *schema_guard, has_valid_index))) {
    } else {
      need_column_ref_expr = has_valid_index;
    }
  }
  return ret;
}

int ObLogDelUpd::replace_dml_info_exprs(
    ObRawExprReplacer &replacer,
    const ObIArray<IndexDMLInfo *> &index_dml_infos)
{
  int ret = OB_SUCCESS;
  ObSchemaGetterGuard *schema_guard = NULL;
  if (OB_ISNULL(get_plan()) || OB_ISNULL(schema_guard = get_plan()->get_optimizer_context().get_schema_guard())) {
    ret = OB_ERR_UNEXPECTED;
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < index_dml_infos.count(); i++) {
    IndexDMLInfo *index_dml_info = index_dml_infos.at(i);
    if (OB_ISNULL(index_dml_info)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(replace_exprs_action(replacer,
                                            index_dml_info->column_convert_exprs_))) {
    } else if (OB_FAIL(replace_exprs_action(replacer,
                                            index_dml_info->ck_cst_exprs_))) {
    } else if (NULL != index_dml_info->new_part_id_expr_ &&
            OB_FAIL(replace_expr_action(replacer, index_dml_info->new_part_id_expr_))) {
    } else if (NULL != index_dml_info->old_part_id_expr_ &&
      OB_FAIL(replace_expr_action(replacer, index_dml_info->old_part_id_expr_))) {
    } else if (NULL != index_dml_info->old_rowid_expr_ &&
      OB_FAIL(replace_expr_action(replacer, index_dml_info->old_rowid_expr_))) {
    } else if (NULL != index_dml_info->new_rowid_expr_ &&
      OB_FAIL(replace_expr_action(replacer, index_dml_info->new_rowid_expr_))) {
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < index_dml_info->column_old_values_exprs_.count(); ++i) {
      ObRawExpr *&expr = index_dml_info->column_old_values_exprs_.at(i);
      if (expr->is_column_ref_expr() && static_cast<ObColumnRefRawExpr *>(expr)->is_doc_id_column()) {
        bool need_column_ref_expr = false;
        if (OB_FAIL(check_fts_docid_expr(static_cast<ObColumnRefRawExpr *>(expr), index_dml_info->ref_table_id_, need_column_ref_expr))) {
        } else if (!need_column_ref_expr && OB_FAIL(replace_expr_action(replacer, index_dml_info->column_old_values_exprs_.at(i)))) {
        }
      } else if (expr->is_column_ref_expr() && static_cast<ObColumnRefRawExpr *>(expr)->is_vec_hnsw_vid_column()) {
        // just skip, nothing to do.
      } else if (expr->is_column_ref_expr() && static_cast<ObColumnRefRawExpr *>(expr)->is_vec_cid_column()) {
        const ObTableSchema *table_schema = NULL;
        if (OB_FAIL(schema_guard->get_table_schema( index_dml_info->ref_table_id_, table_schema))) {
        } else if (OB_NOT_NULL(table_schema)) {
          uint64_t rowkey_cid_tid = OB_INVALID_ID;
          if (OB_FAIL(ObVectorIndexUtil::check_rowkey_cid_table_readable(schema_guard, *table_schema, static_cast<ObColumnRefRawExpr *>(expr)->get_column_id(), rowkey_cid_tid))) {
          } else if (OB_INVALID_ID == rowkey_cid_tid) {
            if (OB_FAIL(replace_expr_action(replacer, index_dml_info->column_old_values_exprs_.at(i)))) {
            }
          }
        }
        // just skip, nothing to do.
      } else if (expr->is_column_ref_expr() && static_cast<ObColumnRefRawExpr *>(expr)->is_hybrid_embedded_vec_column()) {
        const ObTableSchema *table_schema = NULL;
        if (OB_FAIL(schema_guard->get_table_schema( index_dml_info->ref_table_id_, table_schema))) {
        } else if (OB_NOT_NULL(table_schema)) {
          uint64_t embedded_vec_tid = OB_INVALID_ID;
          if (OB_FAIL(ObVectorIndexUtil::check_hybrid_embedded_vec_cid_table_readable(schema_guard, *table_schema, static_cast<ObColumnRefRawExpr *>(expr)->get_column_id(), embedded_vec_tid))) {
          } else if (OB_INVALID_ID == embedded_vec_tid) {
            if (OB_FAIL(replace_expr_action(replacer, index_dml_info->column_old_values_exprs_.at(i)))) {
            }
          }
        }
        // just skip, nothing to do.
      } else if (OB_FAIL(replace_expr_action(replacer, index_dml_info->column_old_values_exprs_.at(i)))) {
      }
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < index_dml_info->assignments_.count(); ++i) {
      if (OB_FAIL(replace_expr_action(replacer, index_dml_info->assignments_.at(i).expr_))) {
      }
    }
  }
  return ret;
}

int ObLogDelUpd::print_used_hint(PlanText &plan_text)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(get_plan())) {
    ret = OB_ERR_UNEXPECTED;
  } else  {
    const ObHint *hint = get_plan()->get_log_plan_hint().get_normal_hint(T_USE_DISTRIBUTED_DML);
    if (NULL != hint) {
      bool match_hint = is_multi_part_dml() ?
                        hint->is_enable_hint() : hint->is_disable_hint();
      if (match_hint && OB_FAIL(hint->print_hint(plan_text))) {
      }
    }
  }
  return ret;
}

int ObLogDelUpd::is_my_fixed_expr(const ObRawExpr *expr, bool &is_fixed)
{
  return is_dml_fixed_expr(expr, get_index_dml_infos(), is_fixed);
}

int ObLogDelUpd::is_dml_fixed_expr(const ObRawExpr *expr,
                                   const ObIArray<IndexDMLInfo *> &index_dml_infos,
                                   bool &is_fixed)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(expr)) {
    ret = OB_ERR_UNEXPECTED;
  }
  for (int64_t i = 0; OB_SUCC(ret) && !is_fixed && i < index_dml_infos.count(); ++i) {
    const IndexDMLInfo *index_dml_info = index_dml_infos.at(i);
    if (OB_ISNULL(index_dml_info)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(index_dml_info->is_new_row_expr(expr, is_fixed))) {
    } else if (!is_fixed) {
      is_fixed = ObOptimizerUtil::find_item(index_dml_info->column_exprs_, expr);
    }
  }
  return ret;
}

int ObLogDelUpd::check_use_child_ordering(bool &used, int64_t &inherit_child_ordering_index)
{
  int ret = OB_SUCCESS;
  used = false;
  inherit_child_ordering_index = -1;
  return ret;
}
