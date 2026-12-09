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

#define USING_LOG_PREFIX SQL_ENG
#include "ob_dml_ctx_define.h"
#include "sql/engine/dml/ob_fk_checker.h"
#include "sql/das/ob_das_utils.h"
#include "sql/engine/dml/ob_trigger_handler.h"
#include "src/sql/engine/ob_exec_context.h"
namespace oceanbase
{
namespace sql
{
bool ObDMLBaseCtDef::supports_global_index_target(const ObDMLBaseCtDef *index)
{
  if (index == nullptr || index->is_primary_index_ || index->das_base_ctdef_.is_ignore_
      || !index->get_constraint_checks().foreign_keys_.empty() || !index->get_trigger_ctdef().tg_args_.empty()) {
    return false;
  }
  const auto type = index->das_base_ctdef_.table_param_.get_data_table().get_index_type();
  return type == share::schema::INDEX_TYPE_NORMAL_GLOBAL || type == share::schema::INDEX_TYPE_UNIQUE_GLOBAL;
}

OB_SERIALIZE_MEMBER(ObTrigDMLCtDef,
                    tg_event_,
                    tg_args_,
                    trig_col_info_,
                    all_tm_points_.bit_value_,
                    old_row_exprs_,
                    new_row_exprs_,
                    rowid_old_expr_,
                    rowid_new_expr_);

OB_SERIALIZE_MEMBER(ObTriggerColumnsInfo::Flags, flags_);

OB_DEF_SERIALIZE(ObTriggerColumnsInfo)
{
  int ret = OB_SUCCESS;
  OB_UNIS_ENCODE_ARRAY(flags_, count_);
  return ret;
}

OB_DEF_DESERIALIZE(ObTriggerColumnsInfo)
{
  int ret = OB_SUCCESS;
  int64_t flags_count = 0;
  OB_UNIS_DECODE(flags_count);
  if (flags_count > 0) {
    if (OB_FAIL(init(flags_count))) {
    } else {
      OB_UNIS_DECODE_ARRAY(flags_, flags_count);
      count_ = flags_count;
    }
  } else {
    flags_ = NULL;
  }
  return ret;
}

OB_DEF_SERIALIZE_SIZE(ObTriggerColumnsInfo)
{
  int64_t len = 0;
  OB_UNIS_ADD_LEN_ARRAY(flags_, count_);
  return len;
}

int ObTriggerColumnsInfo::init(int64_t count)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(allocator_) || 0 == count) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(flags_ = static_cast<Flags *>(allocator_->alloc(sizeof(Flags) * count)))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    capacity_ = count;
  }
  return ret;
}

int ObTriggerColumnsInfo::set_trigger_column(
  bool is_hidden,
  bool is_update,
  bool is_gen_col,
  bool is_gen_col_dep,
  bool is_rowid)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(flags_) || 0 == capacity_ || count_ >= capacity_) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    flags_[count_].is_hidden_ = is_hidden;
    flags_[count_].is_update_ = is_update;
    flags_[count_].is_gen_col_ = is_gen_col;
    flags_[count_].is_gen_col_dep_ = is_gen_col_dep;
    flags_[count_].is_rowid_ = is_rowid;
    ++count_;
  }
  return ret;
}


OB_SERIALIZE_MEMBER(ObForeignKeyCheckerCtdef,
                    calc_part_id_expr_,
                    part_id_dep_exprs_,
                    das_scan_ctdef_,
                    access_meta_,
                    is_part_table_,
                    tablet_id_,
                    rowkey_count_,
                    rowkey_ids_);

OB_SERIALIZE_MEMBER(ObTriggerArg, trigger_id_, trigger_events_.bit_value_, timing_points_.bit_value_);

OB_SERIALIZE_MEMBER(ObForeignKeyColumn, name_, idx_, name_idx_, obj_meta_);

// OB_SERIALIZE_MEMBER(ObForeignKeyArg,
//                     ref_action_,
//                     table_name_,
//                     columns_,
//                     database_name_,
//                     is_self_ref_,
//                     table_id_,
//                     fk_ctdef_);

OB_DEF_SERIALIZE(ObForeignKeyArg)
{
  int ret = OB_SUCCESS;
  LST_DO_CODE(OB_UNIS_ENCODE,
              ref_action_,
              table_name_,
              columns_,
              database_name_,
              is_self_ref_,
              table_id_
  );
  if (OB_NOT_NULL(fk_ctdef_)) {
    OB_UNIS_ENCODE(*fk_ctdef_);
  }
  return ret;
}

OB_DEF_DESERIALIZE(ObForeignKeyArg)
{
  int ret = OB_SUCCESS;
  LST_DO_CODE(OB_UNIS_DECODE,
              ref_action_,
              table_name_,
              columns_,
              database_name_,
              is_self_ref_,
              table_id_
  );
  if (OB_NOT_NULL(fk_ctdef_)) {
    OB_UNIS_DECODE(*fk_ctdef_);
  }
  return ret;
}

OB_DEF_SERIALIZE_SIZE(ObForeignKeyArg)
{
  int64_t len = 0;
  LST_DO_CODE(OB_UNIS_ADD_LEN,
              ref_action_,
              table_name_,
              columns_,
              database_name_,
              is_self_ref_,
              table_id_
  );
  if (OB_NOT_NULL(fk_ctdef_)) {
    OB_UNIS_ADD_LEN(*fk_ctdef_);
  }
  return len;
}

OB_SERIALIZE_MEMBER(ColumnContent,
                    projector_index_,
                    auto_filled_timestamp_,
                    column_name_,
                    is_nullable_,
                    is_implicit_,
                    is_predicate_column_,
                    srs_id_);





namespace
{
common::ObNullAllocator empty_dml_ctdef_allocator;
}

const ObDMLBaseCtDef::ConstraintChecks ObDMLBaseCtDef::EMPTY_CONSTRAINT_CHECKS(empty_dml_ctdef_allocator);
const ObTrigDMLCtDef ObDMLBaseCtDef::EMPTY_TRIGGER_CTDEF(empty_dml_ctdef_allocator);

ObDMLBaseCtDef::~ObDMLBaseCtDef()
{
  if (trig_ctdef_ != nullptr) {
    trig_ctdef_->trig_col_info_.reset();
    trig_ctdef_->~ObTrigDMLCtDef();
    column_ids_.get_allocator()->free(trig_ctdef_);
  }
  OB_DELETEx(ConstraintChecks, column_ids_.get_allocator(), constraint_checks_);
}

int ObDMLBaseCtDef::ensure_constraint_checks(ConstraintChecks *&checks)
{
  int ret = OB_SUCCESS;
  ObIAllocator *allocator = column_ids_.get_allocator();
  if (constraint_checks_ == nullptr
      && OB_ISNULL(constraint_checks_ = OB_NEWx(ConstraintChecks, allocator, *allocator))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    checks = constraint_checks_;
  }
  return ret;
}

template <typename Array>
int ObDMLBaseCtDef::deserialize_constraint_array(const char *buf, const int64_t data_len,
                                               int64_t &pos, Array ConstraintChecks::*member)
{
  int ret = OB_SUCCESS;
  int64_t count = 0;
  OB_UNIS_DECODE(count);
  if (OB_SUCC(ret) && count > 0) {
    ConstraintChecks *checks = nullptr;
    if (OB_FAIL(ensure_constraint_checks(checks))) {
    } else {
      Array &array = checks->*member;
      if (OB_FAIL(array.prepare_allocate(count))) {
      } else {
        for (int64_t i = 0; OB_SUCC(ret) && i < count; ++i) {
          OB_UNIS_DECODE(array.at(i));
        }
      }
    }
  }
  return ret;
}

int ObDMLBaseCtDef::init_trigger_ctdef(ObTrigDMLCtDef *&ctdef)
{
  int ret = OB_SUCCESS;
  if (trig_ctdef_ != nullptr) {
    ret = OB_INIT_TWICE;
  } else {
    ObDMLCtDefAllocator<ObTrigDMLCtDef> allocator(*column_ids_.get_allocator());
    if (OB_ISNULL(trig_ctdef_ = allocator.alloc())) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else {
      ctdef = trig_ctdef_;
    }
  }
  return ret;
}

OB_DEF_SERIALIZE(ObDMLBaseCtDef)
{
  int ret = OB_SUCCESS;
  const bool has_trigger = trig_ctdef_ != nullptr;
  const ConstraintChecks &checks = get_constraint_checks();
  LST_DO_CODE(OB_UNIS_ENCODE, checks.check_exprs_, checks.foreign_keys_, has_trigger);
  if (has_trigger) {
    OB_UNIS_ENCODE(*trig_ctdef_);
  }
  LST_DO_CODE(OB_UNIS_ENCODE, column_ids_, old_row_, new_row_, checks.view_check_exprs_,
              is_primary_index_, is_table_without_pk_,
              trans_info_expr_, is_vec_hnsw_index_vid_opt_);
  return ret;
}

OB_DEF_DESERIALIZE(ObDMLBaseCtDef)
{
  int ret = OB_SUCCESS;
  bool has_trigger = false;
  OB_DELETEx(ConstraintChecks, column_ids_.get_allocator(), constraint_checks_);
  OZ(deserialize_constraint_array(buf, data_len, pos, &ConstraintChecks::check_exprs_));
  OZ(deserialize_constraint_array(buf, data_len, pos, &ConstraintChecks::foreign_keys_));
  OB_UNIS_DECODE(has_trigger);
  if (OB_SUCC(ret) && has_trigger) {
    ObTrigDMLCtDef *ctdef = nullptr;
    if (OB_FAIL(init_trigger_ctdef(ctdef))) {
    } else {
      OB_UNIS_DECODE(*ctdef);
    }
  }
  LST_DO_CODE(OB_UNIS_DECODE, column_ids_, old_row_, new_row_);
  OZ(deserialize_constraint_array(buf, data_len, pos, &ConstraintChecks::view_check_exprs_));
  LST_DO_CODE(OB_UNIS_DECODE,
              is_primary_index_, is_table_without_pk_,
              trans_info_expr_, is_vec_hnsw_index_vid_opt_);
  return ret;
}

OB_DEF_SERIALIZE_SIZE(ObDMLBaseCtDef)
{
  int64_t len = 0;
  const bool has_trigger = trig_ctdef_ != nullptr;
  const ConstraintChecks &checks = get_constraint_checks();
  LST_DO_CODE(OB_UNIS_ADD_LEN, checks.check_exprs_, checks.foreign_keys_, has_trigger);
  if (has_trigger) {
    OB_UNIS_ADD_LEN(*trig_ctdef_);
  }
  LST_DO_CODE(OB_UNIS_ADD_LEN, column_ids_, old_row_, new_row_, checks.view_check_exprs_,
              is_primary_index_, is_table_without_pk_,
              trans_info_expr_, is_vec_hnsw_index_vid_opt_);
  return len;
}

OB_SERIALIZE_MEMBER(ObMultiInsCtDef,
                    calc_part_id_expr_,
                    hint_part_ids_,
                    access_meta_);

OB_DEF_SERIALIZE(ObInsCtDef)
{
  int ret = OB_SUCCESS;
  BASE_SER((ObInsCtDef,ObDMLBaseCtDef));
  bool has_multi_ctx = (multi_ctdef_ != nullptr);
  LST_DO_CODE(OB_UNIS_ENCODE,
              das_ctdef_,
              column_infos_,
              has_multi_ctx);
  if (has_multi_ctx) {
    OB_UNIS_ENCODE(*multi_ctdef_);
  }
  OZ(ObDASUtils::serialize_das_ctdefs(buf, buf_len, pos, related_ctdefs_));
  OB_UNIS_ENCODE(is_single_value_);
  return ret;
}

OB_DEF_DESERIALIZE(ObInsCtDef)
{
  int ret = OB_SUCCESS;
  BASE_DESER((ObInsCtDef,ObDMLBaseCtDef));
  bool has_multi_ctx = false;
  LST_DO_CODE(OB_UNIS_DECODE,
              das_ctdef_,
              column_infos_,
              has_multi_ctx);
  if (OB_SUCC(ret) && has_multi_ctx) {
    ObDMLCtDefAllocator<ObMultiInsCtDef> multi_ctdef_allocator(alloc_);
    multi_ctdef_ = multi_ctdef_allocator.alloc();
    if (OB_ISNULL(multi_ctdef_)) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    }
    OB_UNIS_DECODE(*multi_ctdef_);
  }
  OZ(ObDASUtils::deserialize_das_ctdefs(buf, data_len, pos,
                                        alloc_, DAS_OP_TABLE_INSERT,
                                        related_ctdefs_));
  OB_UNIS_DECODE(is_single_value_);
  return ret;
}

OB_DEF_SERIALIZE_SIZE(ObInsCtDef)
{
  int64_t len = 0;
  BASE_ADD_LEN((ObInsCtDef,ObDMLBaseCtDef));
  bool has_multi_ctx = (multi_ctdef_ != nullptr);
  LST_DO_CODE(OB_UNIS_ADD_LEN,
              das_ctdef_,
              column_infos_,
              has_multi_ctx);
  if (has_multi_ctx) {
    OB_UNIS_ADD_LEN(*multi_ctdef_);
  }
  len += ObDASUtils::das_ctdefs_serialize_size(related_ctdefs_);
  OB_UNIS_ADD_LEN(is_single_value_);
  return len;
}

OB_SERIALIZE_MEMBER(DmlOldRowRoute, expression_, from_scan_);

OB_SERIALIZE_MEMBER(ObMultiDelCtDef,
                    old_row_route_,
                    access_meta_);

OB_DEF_SERIALIZE(ObDelCtDef)
{
  int ret = OB_SUCCESS;
  BASE_SER((ObDelCtDef,ObDMLBaseCtDef));
  bool has_multi_ctx = (multi_ctdef_ != nullptr);
  LST_DO_CODE(OB_UNIS_ENCODE,
              das_ctdef_,
              need_check_filter_null_,
              distinct_algo_,
              has_multi_ctx);
  if (has_multi_ctx) {
    OB_UNIS_ENCODE(*multi_ctdef_);
  }
  OZ(ObDASUtils::serialize_das_ctdefs(buf, buf_len, pos, related_ctdefs_));
  OB_UNIS_ENCODE(distinct_key_);
  return ret;
}

OB_DEF_DESERIALIZE(ObDelCtDef)
{
  int ret = OB_SUCCESS;
  BASE_DESER((ObDelCtDef,ObDMLBaseCtDef));
  bool has_multi_ctx = false;
  LST_DO_CODE(OB_UNIS_DECODE,
              das_ctdef_,
              need_check_filter_null_,
              distinct_algo_,
              has_multi_ctx);
  if (OB_SUCC(ret) && has_multi_ctx) {
    ObDMLCtDefAllocator<ObMultiDelCtDef> multi_ctdef_allocator(alloc_);
    multi_ctdef_ = multi_ctdef_allocator.alloc();
    if (OB_ISNULL(multi_ctdef_)) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    }
    OB_UNIS_DECODE(*multi_ctdef_);
  }
  OZ(ObDASUtils::deserialize_das_ctdefs(buf, data_len, pos,
                                        alloc_, DAS_OP_TABLE_DELETE,
                                        related_ctdefs_));
  OB_UNIS_DECODE(distinct_key_);
  return ret;
}

OB_DEF_SERIALIZE_SIZE(ObDelCtDef)
{
  int64_t len = 0;
  BASE_ADD_LEN((ObDelCtDef,ObDMLBaseCtDef));
  bool has_multi_ctx = (multi_ctdef_ != nullptr);
  LST_DO_CODE(OB_UNIS_ADD_LEN,
              das_ctdef_,
              need_check_filter_null_,
              distinct_algo_,
              has_multi_ctx);
  if (has_multi_ctx) {
    OB_UNIS_ADD_LEN(*multi_ctdef_);
  }
  len += ObDASUtils::das_ctdefs_serialize_size(related_ctdefs_);
  OB_UNIS_ADD_LEN(distinct_key_);
  return len;
}

OB_SERIALIZE_MEMBER(ObMultiLockCtDef,
                    calc_part_id_expr_,
                    partition_cnt_,
                    access_meta_);

OB_DEF_SERIALIZE(ObLockCtDef)
{
  int ret = OB_SUCCESS;
  BASE_SER((ObLockCtDef,ObDMLBaseCtDef));
  bool has_multi_ctx = (multi_ctdef_ != nullptr);
  LST_DO_CODE(OB_UNIS_ENCODE,
              das_ctdef_,
              need_check_filter_null_,
              distinct_algo_,
              has_multi_ctx);
  if (has_multi_ctx) {
    OB_UNIS_ENCODE(*multi_ctdef_);
  }
  return ret;
}

OB_DEF_DESERIALIZE(ObLockCtDef)
{
  int ret = OB_SUCCESS;
  BASE_DESER((ObLockCtDef,ObDMLBaseCtDef));
  bool has_multi_ctx = false;
  LST_DO_CODE(OB_UNIS_DECODE,
              das_ctdef_,
              need_check_filter_null_,
              distinct_algo_,
              has_multi_ctx);
  if (OB_SUCC(ret) && has_multi_ctx) {
    ObDMLCtDefAllocator<ObMultiLockCtDef> multi_ctdef_allocator(alloc_);
    multi_ctdef_ = multi_ctdef_allocator.alloc();
    if (OB_ISNULL(multi_ctdef_)) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    }
    OB_UNIS_DECODE(*multi_ctdef_);
  }
  return ret;
}

OB_DEF_SERIALIZE_SIZE(ObLockCtDef)
{
  int64_t len = 0;
  BASE_ADD_LEN((ObLockCtDef,ObDMLBaseCtDef));
  bool has_multi_ctx = (multi_ctdef_ != nullptr);
  LST_DO_CODE(OB_UNIS_ADD_LEN,
              das_ctdef_,
              need_check_filter_null_,
              distinct_algo_,
              has_multi_ctx);
  if (has_multi_ctx) {
    OB_UNIS_ADD_LEN(*multi_ctdef_);
  }
  return len;
}

OB_SERIALIZE_MEMBER(ObMultiUpdCtDef,
                    old_row_route_,
                    calc_part_id_new_,
                    is_enable_row_movement_,
                    access_meta_);

OB_DEF_SERIALIZE(ObUpdCtDef)
{
  int ret = OB_SUCCESS;
  BASE_SER((ObUpdCtDef,ObDMLBaseCtDef));
  bool has_pkey_upd = (ddel_ctdef_ != nullptr);
  bool has_lock_def = (dlock_ctdef_ != nullptr);
  bool has_multi_def = (multi_ctdef_ != nullptr);
  LST_DO_CODE(OB_UNIS_ENCODE,
              full_row_,
              dupd_ctdef_,
              need_check_filter_null_,
              distinct_algo_,
              assign_columns_,
              distinct_key_,
              has_pkey_upd,
              has_lock_def,
              has_multi_def);
  if (has_pkey_upd) {
    OB_UNIS_ENCODE(*ddel_ctdef_);
    OB_UNIS_ENCODE(*dins_ctdef_);
  }
  if (has_lock_def) {
    OB_UNIS_ENCODE(*dlock_ctdef_);
  }
  if (has_multi_def) {
    OB_UNIS_ENCODE(*multi_ctdef_);
  }
  OZ(ObDASUtils::serialize_das_ctdefs(buf, buf_len, pos, related_upd_ctdefs_));
  OZ(ObDASUtils::serialize_das_ctdefs(buf, buf_len, pos, related_del_ctdefs_));
  OZ(ObDASUtils::serialize_das_ctdefs(buf, buf_len, pos, related_ins_ctdefs_));
  return ret;
}

OB_DEF_DESERIALIZE(ObUpdCtDef)
{
  int ret = OB_SUCCESS;
  BASE_DESER((ObUpdCtDef,ObDMLBaseCtDef));
  bool has_pkey_upd = false;
  bool has_lock_def = false;
  bool has_multi_def = false;
  LST_DO_CODE(OB_UNIS_DECODE,
              full_row_,
              dupd_ctdef_,
              need_check_filter_null_,
              distinct_algo_,
              assign_columns_,
              distinct_key_,
              has_pkey_upd,
              has_lock_def,
              has_multi_def);
  if (OB_SUCC(ret) && has_pkey_upd) {
    ObDMLCtDefAllocator<ObDASDelCtDef> ddel_allocator(alloc_);
    ObDMLCtDefAllocator<ObDASInsCtDef> dins_allocator(alloc_);
    ddel_ctdef_ = ddel_allocator.alloc();
    dins_ctdef_ = dins_allocator.alloc();
    if (OB_ISNULL(ddel_ctdef_) || OB_ISNULL(dins_ctdef_)) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    }
    OB_UNIS_DECODE(*ddel_ctdef_);
    OB_UNIS_DECODE(*dins_ctdef_);
  }
  if (OB_SUCC(ret) && has_lock_def) {
    ObDMLCtDefAllocator<ObDASLockCtDef> dlock_allocator(alloc_);
    dlock_ctdef_ = dlock_allocator.alloc();
    if (OB_ISNULL(dlock_ctdef_)) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    }
    OB_UNIS_DECODE(*dlock_ctdef_);
  }
  if (OB_SUCC(ret) && has_multi_def) {
    ObDMLCtDefAllocator<ObMultiUpdCtDef> mctdef_allocator(alloc_);
    multi_ctdef_ = mctdef_allocator.alloc();
    if (OB_ISNULL(multi_ctdef_)) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    }
    OB_UNIS_DECODE(*multi_ctdef_);
  }
  OZ(ObDASUtils::deserialize_das_ctdefs(buf, data_len, pos,
                                        alloc_, DAS_OP_TABLE_UPDATE,
                                        related_upd_ctdefs_));
  OZ(ObDASUtils::deserialize_das_ctdefs(buf, data_len, pos,
                                        alloc_, DAS_OP_TABLE_DELETE,
                                        related_del_ctdefs_));
  OZ(ObDASUtils::deserialize_das_ctdefs(buf, data_len, pos,
                                        alloc_, DAS_OP_TABLE_INSERT,
                                        related_ins_ctdefs_));
  return ret;
}

OB_DEF_SERIALIZE_SIZE(ObUpdCtDef)
{
  int64_t len = 0;
  BASE_ADD_LEN((ObUpdCtDef,ObDMLBaseCtDef));
  bool has_pkey_upd = (ddel_ctdef_ != nullptr);
  bool has_lock_def = (dlock_ctdef_ != nullptr);
  bool has_multi_def = (multi_ctdef_ != nullptr);
  LST_DO_CODE(OB_UNIS_ADD_LEN,
              full_row_,
              dupd_ctdef_,
              need_check_filter_null_,
              distinct_algo_,
              assign_columns_,
              distinct_key_,
              has_pkey_upd,
              has_lock_def,
              has_multi_def);
  if (has_pkey_upd) {
    OB_UNIS_ADD_LEN(*ddel_ctdef_);
    OB_UNIS_ADD_LEN(*dins_ctdef_);
  }
  if (has_lock_def) {
    OB_UNIS_ADD_LEN(*dlock_ctdef_);
  }
  if (has_multi_def) {
    OB_UNIS_ADD_LEN(*multi_ctdef_);
  }
  len += ObDASUtils::das_ctdefs_serialize_size(related_upd_ctdefs_);
  len += ObDASUtils::das_ctdefs_serialize_size(related_del_ctdefs_);
  len += ObDASUtils::das_ctdefs_serialize_size(related_ins_ctdefs_);
  return len;
}

OB_DEF_SERIALIZE(ObMergeCtDef)
{
  int ret = OB_SUCCESS;
  bool has_insert = (ins_ctdef_ != nullptr);
  bool has_update = (upd_ctdef_ != nullptr);
  bool has_delete = (del_ctdef_ != nullptr);
  LST_DO_CODE(OB_UNIS_ENCODE,
              has_insert,
              has_update,
              has_delete);
  if (has_insert) {
    OB_UNIS_ENCODE(*ins_ctdef_);
  }

  if (has_update) {
    OB_UNIS_ENCODE(*upd_ctdef_);
  }

  if (has_delete) {
    OB_UNIS_ENCODE(*del_ctdef_);
  }
  return ret;
}

OB_DEF_DESERIALIZE(ObMergeCtDef)
{
  int ret = OB_SUCCESS;
  bool has_insert = false;
  bool has_update = false;
  bool has_delete = false;
  LST_DO_CODE(OB_UNIS_DECODE,
              has_insert,
              has_update,
              has_delete);
  if (OB_SUCC(ret) && has_insert) {
    ObDMLCtDefAllocator<ObInsCtDef> ins_ctdef_allocator(alloc_);
    ins_ctdef_ = ins_ctdef_allocator.alloc();
    if (OB_ISNULL(ins_ctdef_)) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    }
    OB_UNIS_DECODE(*ins_ctdef_);
  }

  if (OB_SUCC(ret) && has_update) {
    ObDMLCtDefAllocator<ObUpdCtDef> upd_ctdef_allocator(alloc_);
    upd_ctdef_ = upd_ctdef_allocator.alloc();
    if (OB_ISNULL(upd_ctdef_)) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    }
    OB_UNIS_DECODE(*upd_ctdef_);
  }

  if (OB_SUCC(ret) && has_delete) {
    ObDMLCtDefAllocator<ObDelCtDef> ins_ctdef_allocator(alloc_);
    del_ctdef_ = ins_ctdef_allocator.alloc();
    if (OB_ISNULL(del_ctdef_)) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    }
    OB_UNIS_DECODE(*del_ctdef_);
  }
  return ret;
}

OB_DEF_SERIALIZE_SIZE(ObMergeCtDef)
{
  int64_t len = 0;
  bool has_insert = (ins_ctdef_ != nullptr);
  bool has_update = (upd_ctdef_ != nullptr);
  bool has_delete = (del_ctdef_ != nullptr);
  LST_DO_CODE(OB_UNIS_ADD_LEN,
              has_insert,
              has_update,
              has_delete);
  if (has_insert) {
    OB_UNIS_ADD_LEN(*ins_ctdef_);
  }
  if (has_update) {
    OB_UNIS_ADD_LEN(*upd_ctdef_);
  }
  if (has_delete) {
    OB_UNIS_ADD_LEN(*del_ctdef_);
  }
  return len;
}

// replace into serialize and deserialize
OB_DEF_SERIALIZE(ObReplaceCtDef)
{
  int ret = OB_SUCCESS;
  OB_UNIS_ENCODE(*ins_ctdef_);
  OB_UNIS_ENCODE(*del_ctdef_);
  return ret;
}
OB_DEF_DESERIALIZE(ObReplaceCtDef)
{
  int ret = OB_SUCCESS;
  ObDMLCtDefAllocator<ObInsCtDef> ins_ctdef_allocator(alloc_);
  ins_ctdef_ = ins_ctdef_allocator.alloc();
  ObDMLCtDefAllocator<ObDelCtDef> del_ctdef_allocator(alloc_);
  del_ctdef_ = del_ctdef_allocator.alloc();
  if (OB_ISNULL(del_ctdef_)) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_ISNULL(ins_ctdef_)) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  }
  OB_UNIS_DECODE(*ins_ctdef_);
  OB_UNIS_DECODE(*del_ctdef_);
  return ret;
}
OB_DEF_SERIALIZE_SIZE(ObReplaceCtDef)
{
  int64_t len = 0;
  OB_UNIS_ADD_LEN(*ins_ctdef_);
  OB_UNIS_ADD_LEN(*del_ctdef_);
  return len;
}

// insert up serialize and deserialize
OB_DEF_SERIALIZE(ObInsertUpCtDef)
{
  int ret = OB_SUCCESS;
  OB_UNIS_ENCODE(*ins_ctdef_);
  OB_UNIS_ENCODE(*upd_ctdef_);
  return ret;
}

OB_DEF_DESERIALIZE(ObInsertUpCtDef)
{
  int ret = OB_SUCCESS;
  ObDMLCtDefAllocator<ObInsCtDef> ins_ctdef_allocator(alloc_);
  ins_ctdef_ = ins_ctdef_allocator.alloc();
  ObDMLCtDefAllocator<ObUpdCtDef> upd_ctdef_allocator(alloc_);
  upd_ctdef_ = upd_ctdef_allocator.alloc();
  if (OB_ISNULL(upd_ctdef_)) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_ISNULL(ins_ctdef_)) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  }
  OB_UNIS_DECODE(*ins_ctdef_);
  OB_UNIS_DECODE(*upd_ctdef_);
  return ret;
}

OB_DEF_SERIALIZE_SIZE(ObInsertUpCtDef)
{
  int64_t len = 0;
  OB_UNIS_ADD_LEN(*ins_ctdef_);
  OB_UNIS_ADD_LEN(*upd_ctdef_);
  return len;
}

ObDMLBaseRtDef::~ObDMLBaseRtDef()
{
  for (int64_t i = 0; i < fk_checker_array_.count(); ++i) {
    ObForeignKeyChecker *fk_checker = fk_checker_array_.at(i);
    if (OB_NOT_NULL(fk_checker)) {
      fk_checker->reset();
      fk_checker = nullptr;
    }
  }
  fk_checker_array_.release_array();
  (void)TriggerHandle::free_trigger_param_memory(trig_rtdef_, false);
}
}  // namespace sql
}  // namespace oceanbase
