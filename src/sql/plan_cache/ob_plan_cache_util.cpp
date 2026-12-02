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

#define USING_LOG_PREFIX SQL_PC

#include "rust/config.h"
#include <inttypes.h>
#include "ob_plan_cache_util.h"
#include "sql/session/ob_basic_session_info.h"
#include "sql/optimizer/ob_log_plan.h"
using namespace oceanbase::share;
using namespace oceanbase::share::schema;
using namespace oceanbase::omt;

namespace oceanbase
{
namespace sql
{



int ObPCMemPctConf::load_from_global_variables(common::ObIAllocator &alloc)
{
  int ret = common::OB_SUCCESS;
  const char *conf_names[] = {
    "ob_plan_cache_percentage",
    "ob_plan_cache_evict_low_percentage",
    "ob_plan_cache_evict_high_percentage",
  };
  int64_t *conf_values[] = {&limit_pct_, &low_pct_, &high_pct_};
  common::ObObj obj_val;
  for (int32_t i = 0; i < ARRAYSIZEOF(conf_names) && OB_SUCC(ret); ++i) {
    if (OB_FAIL(ObBasicSessionInfo::get_global_sys_variable(
        alloc, common::ObDataTypeCastParams(), common::ObString(conf_names[i]), obj_val))) {
    } else if (OB_FAIL(obj_val.get_int(*conf_values[i]))) {
    } else if (*conf_values[i] < 0 || *conf_values[i] > 100) {
      ret = common::OB_INVALID_ARGUMENT;
      LOG_WARN("invalid value of plan cache conf", K(obj_val));
    }
  }
  return ret;
}

void ObPCMemPctConf::apply_to(int64_t &mem_limit_pct, int64_t &mem_high_pct, int64_t &mem_low_pct) const
{
  if (limit_pct_ != ATOMIC_LOAD(&mem_limit_pct)) {
    ATOMIC_STORE(&mem_limit_pct, limit_pct_);
    LOG_INFO("update ob_plan_cache_percentage",
             "new value", limit_pct_,
             "old value", ATOMIC_LOAD(&mem_limit_pct));
  }
  if (high_pct_ != ATOMIC_LOAD(&mem_high_pct)) {
    ATOMIC_STORE(&mem_high_pct, high_pct_);
    LOG_INFO("update ob_plan_cache_evict_high_percentage",
             "new value", high_pct_,
             "old value", ATOMIC_LOAD(&mem_high_pct));
  }
  if (low_pct_ != ATOMIC_LOAD(&mem_low_pct)) {
    ATOMIC_STORE(&mem_low_pct, low_pct_);
    LOG_INFO("update ob_plan_cache_evict_low_percentage",
             "new value", low_pct_,
             "old value", ATOMIC_LOAD(&mem_low_pct));
  }
}

int ObGetAllCacheIdOp::operator()(common::hash::HashMapPair<ObCacheObjID, ObILibCacheObject *> &entry)
{
  int ret = common::OB_SUCCESS;
  if (NULL == key_array_ || OB_ISNULL(entry.second)) {
    ret = common::OB_NOT_INIT;
    SQL_PC_LOG(WARN, "invalid argument", K(ret));
  } else if ((entry.second->get_ns() >= ObLibCacheNameSpace::NS_CRSR
            && entry.second->get_ns() <= ObLibCacheNameSpace::NS_PKG)
            ||entry.second->get_ns() == ObLibCacheNameSpace::NS_CALLSTMT) {
    if (OB_ISNULL(entry.second)) {
      // do nothing
    } else if (!entry.second->added_lc()) {
      // do nothing
    } else if (OB_FAIL(key_array_->push_back(entry.first))) {
    }
  }
  return ret;
}

int TableAccessTargetBuilder::collect_access_targets(const common::ObIArray<ObTablePartitionInfo *> &partition_infos,
                                           ObIArray<TableAccessTargets> &table_targets)
{
  int ret = OB_SUCCESS;
  int64_t N = partition_infos.count();
  if (OB_FAIL(table_targets.reserve(N))) {
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < N; i++) {
    if (OB_ISNULL(partition_infos.at(i))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(table_targets.push_back(
                   partition_infos.at(i)->get_access_targets()))) {
    } else { /* do nothing */ }
  }
  return ret;
}
int TableAccessTargetBuilder::collect_access_targets(const ObIArray<TableAccessPlan> &table_access_plans,
                                           const ObPlanCacheCtx &pc_ctx,
                                           ObIArray<TableAccessTargets> &table_targets)
{
  int ret = OB_SUCCESS;
  ObExecContext &exec_ctx = pc_ctx.exec_ctx_;
  const ObDataTypeCastParams dtc_params = ObBasicSessionInfo::create_dtc_params(pc_ctx.sql_ctx_.session_info_);
  ObPhysicalPlanCtx *plan_ctx = exec_ctx.get_physical_plan_ctx();
  int64_t N = table_access_plans.count();
  if (OB_ISNULL(plan_ctx)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObSEArray<const TableAccessPlan *, 2> table_access_plan_ptrs;
    ObSEArray<TableAccessTargets *, 2> target_ptrs;
    const ParamStore &params = plan_ctx->get_param_store();
    if (OB_FAIL(table_targets.prepare_allocate(N))) {
    } else {
      for (int64_t i = 0; OB_SUCC(ret) && i < N; i++) {
        const TableAccessPlan &table_access_plan = table_access_plans.at(i);
        TableAccessTargets &targets = table_targets.at(i);
        NG_TRACE(calculate_partition_targets_begin);
        if (OB_FAIL(table_access_plan.calculate_tablet_targets(exec_ctx,
                                                          params,
                                                          targets.get_tablets_for_update(),
                                                          dtc_params))) {
        } else {
          NG_TRACE(calculate_partition_targets_end);
          targets.set_table_identity(
              table_access_plan.get_table_id(), table_access_plan.get_ref_table_id());
        }
        if (OB_SUCC(ret)) {
          if (OB_FAIL(table_access_plan_ptrs.push_back(&table_access_plan))) {
          } else if (OB_FAIL(target_ptrs.push_back(&targets))) {
          }
        }
      } // for end
    }

    if (OB_SUCC(ret) && N!=0 ) {
      if (OB_FAIL(ObLogPlan::validate_local_tablets(exec_ctx,
                                                    table_access_plan_ptrs,
                                                    target_ptrs))) {
      }
    }
  }

  return ret;
}

int TableAccessTargetBuilder::build_runtime_accesses(ObDASCtx &das_ctx,
                                          const ObIArray<TableAccessPlan> &table_access_plans,
                                          const ObIArray<TableAccessTargets> &table_targets)
{
  int ret = OB_SUCCESS;
  CK(table_access_plans.count() == table_targets.count());
  for (int64_t i = 0; OB_SUCC(ret) && i < table_access_plans.count(); i++) {
    if (OB_FAIL(das_ctx.add_table_access_targets(table_access_plans.at(i).get_access_meta(), table_targets.at(i)))) {
    }
  }
  if (OB_FAIL(ret)) {
    das_ctx.clear_table_accesses();
  }

  return ret;
}


//this function will rewrite the related tablet map info in DASCtx
int TableAccessTargetBuilder::build_related_tablet_info(const TableAccessPlan &table_access_plan,
                                                   ObExecContext &exec_ctx,
                                                   DASRelatedTabletMap *&related_map)
{
  int ret = OB_SUCCESS;
  ObDataTypeCastParams dtc_params = ObBasicSessionInfo::create_dtc_params(exec_ctx.get_my_session());
  ObPhysicalPlanCtx *plan_ctx = exec_ctx.get_physical_plan_ctx();
  ObArray<ObObjectID> partition_ids;
  ObArray<ObObjectID> first_level_part_ids;
  ObArray<ObTabletID> tablet_ids;

  if (OB_FAIL(table_access_plan.calculate_tablet_ids(exec_ctx,
                                                  plan_ctx->get_param_store(),
                                                  tablet_ids,
                                                  partition_ids,
                                                  first_level_part_ids,
                                                  dtc_params))) {
  } else {
    related_map = &exec_ctx.get_das_ctx().get_related_tablet_map();
    LOG_DEBUG("build_related tablet info", K(tablet_ids), K(partition_ids),
             K(table_access_plan.get_access_meta()), KPC(related_map));
  }
  return ret;
}

int ObConfigInfoInPC::load_influence_plan_config()
{
  int ret = OB_SUCCESS;
  // Add runtime configuration dependencies here when needed.

  // For Cluster configs
  // here to add value of configs that can influence execution plan.
  enable_px_ordered_coord_ = config::_enable_px_ordered_coord();
  enable_newsort_ = config::_enable_newsort();
  is_strict_defensive_check_ = (config::_enable_defensive_check() == 2);
  bloom_filter_ratio_ = config::_bloom_filter_ratio();
  realistic_runtime_bloom_filter_size_ = !config::_preset_runtime_bloom_filter_size();
  ndv_runtime_bloom_filter_size_ = config::_ndv_runtime_bloom_filter_size();

  // Runtime configuration dependencies.
  // Use the runtime configuration to read the current settings.

  pushdown_storage_level_ = config::_pushdown_storage_level();
  enable_px_batch_rescan_ = config::_enable_px_batch_rescan();
  bloom_filter_enabled_ = config::_bloom_filter_enabled();
  px_join_skew_handling_ = config::_px_join_skew_handling();
  px_join_skew_minfreq_ = static_cast<int8_t>(config::_px_join_skew_minfreq());
  enable_spf_batch_rescan_ = config::_enable_spf_batch_rescan();
  enable_var_assign_use_das_ = config::_enable_var_assign_use_das();
  enable_das_keep_order_ = config::_enable_das_keep_order();
  enable_index_merge_ = config::_enable_index_merge();
  enable_parallel_das_dml_ = config::_enable_parallel_das_dml();
  const rust::String rollup_value = config::_use_hash_rollup();
  const ObString rollup_policy(static_cast<int32_t>(rollup_value.size()), rollup_value.data());
  hash_rollup_policy_ = rollup_policy.case_compare("auto") == 0 ?
                          0 :
                          (rollup_policy.case_compare("forced") == 0 ? 1 : 2);
  enable_das_batch_rescan_flag_ = config::_enable_das_batch_rescan_flag();
  enable_topn_runtime_filter_ = config::_enable_topn_runtime_filter();
  min_const_integer_precision_ = static_cast<int8_t>(config::_min_const_integer_precision());


  return ret;
}

// reading values and generate strings
int ObConfigInfoInPC::serialize_configs(char *buf, int buf_len, int64_t &pos)
{
  int ret = OB_SUCCESS;
  pos = 0;

  // gen config str
  if (OB_FAIL(databuff_printf(buf, buf_len, pos,
                              "%d,", pushdown_storage_level_))) {
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos,
                              "%d,", enable_px_batch_rescan_))) {
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos,
                              "%d,", enable_px_ordered_coord_))) {
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos,
                              "%d,", bloom_filter_enabled_))) {
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos,
                              "%d,", enable_newsort_))) {
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos,
                              "%d,", px_join_skew_handling_))) {
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos,
                              "%d,", is_strict_defensive_check_))) {
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos,
                              "%d,", px_join_skew_minfreq_))) {
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos,
                               "%d,", enable_spf_batch_rescan_))) {
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos,
                               "%d,", enable_var_assign_use_das_))) {
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos,
                               "%d,", enable_das_keep_order_))) {
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos,
                               "%d,", bloom_filter_ratio_))) {
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos,
                               "%d,", realistic_runtime_bloom_filter_size_))) {
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos,
                               "%d,", enable_parallel_das_dml_))) {
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos, "%d,", hash_rollup_policy_))) {
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos,
                               "%d,", ndv_runtime_bloom_filter_size_))) {
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos,
                               "%d,", enable_index_merge_))) {
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos,
                              "%" PRId64 ",", enable_das_batch_rescan_flag_))) {
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos,
                              "%d,", enable_topn_runtime_filter_))) {
  } else if (OB_FAIL(databuff_printf(buf, buf_len, pos, "%d,", min_const_integer_precision_))) {
  } else {
    // do nothing
  }
  // trim last comma
  pos--;
  return ret;
}

}
}
