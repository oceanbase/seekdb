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
#include "ob_log_update.h"
#include <inttypes.h>
#include "sql/optimizer/ob_join_order.h"

using namespace oceanbase;
using namespace sql;
using namespace oceanbase::common;
using namespace oceanbase::share::schema;

int ObLogUpdate::get_plan_item_info(PlanText &plan_text, 
                                    ObSqlPlanItem &plan_item)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(ObLogDelUpd::get_plan_item_info(plan_text, plan_item))) {
  } else {
    BEGIN_BUF_PRINT; 
    if (OB_FAIL(print_table_infos(ObString::make_string("table_columns"),
                                  buf, 
                                  buf_len, 
                                  pos,
                                  type))) {
    } else if (need_barrier()) {
      ret = BUF_PRINTF(", ");
      ret = BUF_PRINTF("with_barrier");
    }
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(BUF_PRINTF(",\n      "))) {
    } else if (OB_FAIL(BUF_PRINTF("update("))) {
    } else { /* Do nothing */ }
    bool has_assign = false;
    for (int64_t k = 0; OB_SUCC(ret) && k < get_index_dml_infos().count(); ++k) {
      const IndexDMLInfo *info = get_index_dml_infos().at(k);
      if (OB_ISNULL(info)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (!info->is_primary_index_ && !is_pdml()) {
        continue;
      } else {
        const int64_t N = info->assignments_.count();
        for (int64_t i = 0; OB_SUCC(ret) && i < N; ++i) {
          OZ(BUF_PRINTF("["));
          CK(OB_NOT_NULL(info->assignments_.at(i).column_expr_));
          OZ(info->assignments_.at(i).column_expr_->get_name(buf, buf_len, pos, type));
          OZ(BUF_PRINTF("="));
          CK(OB_NOT_NULL(info->assignments_.at(i).expr_));
          OZ(info->assignments_.at(i).expr_->get_name(buf, buf_len, pos, type));
          OZ(BUF_PRINTF("]"));
          OZ(BUF_PRINTF(", "));
          has_assign = true;
        }
      }
    }
    if (OB_SUCC(ret) && has_assign) {
      pos = pos - 2;
    }
    OZ(BUF_PRINTF(")"));
    if (OB_SUCC(ret) && get_das_dop() > 0) {
      ret = BUF_PRINTF(", das_dop=%" PRId64 "", this->get_das_dop());
    }
    END_BUF_PRINT(plan_item.special_predicates_, 
                  plan_item. special_predicates_len_);
  }
  return ret;
}

const char *ObLogUpdate::get_name() const
{
  const char *name = NULL;
  if (is_pdml()) {
    if (is_index_maintenance()) {
      name = "INDEX UPDATE";
    } else {
      name = ObLogDelUpd::get_name();
    }
  } else if (is_multi_part_dml()) {
    name = "DISTRIBUTED UPDATE";
  } else {
    name = ObLogDelUpd::get_name();
  }
  return name;
}

int ObLogUpdate::get_op_exprs(ObIArray<ObRawExpr*> &all_exprs)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(get_plan())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ObLogDelUpd::inner_get_op_exprs(all_exprs, true))) {
  }
  return ret;
}

int ObLogUpdate::est_cost()
{
  return estimate_dml_cost(*this);
}

int ObLogUpdate::do_re_est_cost(EstimateCostInfo &param, double &card, double &op_cost, double &cost)
{
  return reestimate_dml_cost(*this, param, card, op_cost, cost);
}

int ObLogUpdate::inner_est_cost(double child_card, double &op_cost)
{
  return estimate_update_delete_cost(child_card, op_cost, ObOptEstCost::cost_update);
}

int ObLogUpdate::inner_est_cost(const ObOptimizerContext &opt_ctx,
                                const ObIArray<IndexDMLInfo*> &index_infos,
                                const double child_card,
                                double &op_cost)
{
  return estimate_update_delete_cost(opt_ctx, index_infos, child_card, op_cost, ObOptEstCost::cost_update);
}

int ObLogUpdate::generate_part_id_expr_for_foreign_key(ObIArray<ObRawExpr*> &all_exprs)
{
  int ret = OB_SUCCESS;
  for (int64_t i = 0; OB_SUCC(ret) && i < get_index_dml_infos().count(); ++i) {
    IndexDMLInfo *dml_info = get_index_dml_infos().at(i);
    if (OB_ISNULL(dml_info)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (!dml_info->is_primary_index_) {
      // do nothing
    } else if (OB_FAIL(generate_fk_lookup_part_id_expr(*dml_info))) {
    } else if (OB_FAIL(convert_update_new_fk_lookup_part_id_expr(all_exprs, *dml_info))) {
    }
  }
  return ret;
}

int ObLogUpdate::generate_multi_part_partition_id_expr()
{
  int ret = OB_SUCCESS;
  for (int64_t i = 0; OB_SUCC(ret) && i < get_index_dml_infos().count(); ++i) {
    IndexDMLInfo *info = get_index_dml_infos().at(i);
    if (OB_ISNULL(info)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(generate_old_calc_partid_expr(*info))) {
    } else if (OB_FAIL(generate_update_new_calc_partid_expr(*info))) {
    } else if (OB_FAIL(use_scanned_tablet_for_old_row(*info))) {
    } else if (!info->is_update_part_key_ &&
               info->old_part_id_expr_->get_expr_type() == T_PDML_PARTITION_ID) {
      info->new_part_id_expr_ = info->old_part_id_expr_;
    }
  }
  return ret;
}

int ObLogUpdate::op_is_update_pk_with_dop(bool &is_update)
{
  int ret = OB_SUCCESS;
  is_update = false;
  if (!index_dml_infos_.empty()) {
    IndexDMLInfo *index_dml_info = index_dml_infos_.at(0);
    if (OB_ISNULL(index_dml_info)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (index_dml_info->is_update_primary_key_ && (is_pdml() || get_das_dop() > 1)) {
      is_update = true;
    }
  }
  return ret;
}
