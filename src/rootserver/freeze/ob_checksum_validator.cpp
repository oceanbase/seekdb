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

#define USING_LOG_PREFIX RS_COMPACTION

#include "ob_checksum_validator.h"
#include "rootserver/freeze/ob_major_merge_progress_checker.h"
#include "storage/compaction/ob_medium_compaction_func.h"
#include "storage/meta_mem/ob_storage_meta_mem_mgr.h"
#include "storage/meta_store/storage_meta_service.h"
#include "storage/tablet/ob_tablet.h"
#include "storage/tablet/transaction_row_coverage.h"
#include "share/ob_structured_event_logger.h"

namespace oceanbase
{
namespace rootserver
{
using namespace common;
using namespace share;
using namespace schema;
using namespace compaction;
///////////////////////////////////////////////////////////////////////////////

int ObChecksumValidator::init(
    const bool is_primary_service,
    ObMySQLProxy &sql_proxy)
{
  int ret = OB_SUCCESS;
  if (IS_INIT) {
    ret = OB_INIT_TWICE;
  } else if (OB_FAIL(local_ckm_items_.init(DEFAULT_TABLET_CNT))) {
  } else {
    is_primary_service_ = is_primary_service;
    cur_tablet_ids_.set_attr(ObMemAttr("RSCompTabs"));
    sql_proxy_ = &sql_proxy;
    is_inited_ = true;
  }
  return ret;
}

int ObChecksumValidator::set_basic_info(
    const share::ObFreezeInfo &freeze_info)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!freeze_info.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (FALSE_IT(freeze_info_ = freeze_info)) {
  } else if (OB_FAIL(set_need_validate())) { // init freeze_info_ before call this func
  } else {
    statistics_.reset();
  }
  return ret;
}

int ObChecksumValidator::deal_with_special_table_at_last(bool &finish_validate)
{
  int ret = OB_SUCCESS;
  finish_validate = false;
  const storage::tablet_storage_rs::StoreHandle *native_store = nullptr;
  ObSchemaGetterGuard schema_guard(ObSchemaMgrItem::MOD_RS_MAJOR_CHECK);
  cur_tablet_ids_.reuse();
  if (OB_FAIL(ObMultiVersionSchemaService::get_instance().get_runtime_schema_guard(
    schema_guard, OB_INVALID_VERSION,
    ObMultiVersionSchemaService::RefreshSchemaMode::FORCE_LAZY))) {
  } else if (FALSE_IT(schema_guard_ = &schema_guard)) {
  } else if (OB_FAIL(check_inner_status())) {
  } else if (FALSE_IT(table_id_ = ObChecksumValidator::SPECIAL_TABLE_ID)) {
  } else if (OB_FAIL(get_table_compaction_info(table_id_, table_compaction_info_))) {
  } else if (OB_FAIL(schema_guard_->get_simple_table_schema( table_id_, simple_schema_))) {
  } else if (OB_ISNULL(simple_schema_)) {
    ret = OB_TABLE_NOT_EXIST;
  } else if (OB_FAIL(simple_schema_->get_tablet_ids(cur_tablet_ids_))) {
  } else if (OB_UNLIKELY(cur_tablet_ids_.empty())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (STORAGE_META_SERVICE.may_have_native_tablets()
      && OB_FAIL(STORAGE_META_SERVICE.get_native_row_store(cur_tablet_ids_.at(0), native_store, false))) {
  }
  if (OB_FAIL(ret)) {
  } else if (native_store != nullptr) {
    ret = update_table_compaction_info_by_tablet();
    finish_validate = OB_SUCC(ret) && table_compaction_info_.is_compacted();
  } else if (OB_FAIL(get_local_tablet_checksum_and_validate(true /*include_larger_than*/))) {
    if (OB_ITEM_NOT_MATCH == ret) {
      (void) uncompact_info_.add_skip_verify_table(table_id_);
      ret = OB_SUCCESS;
    } else {
      LOG_ERROR("fail to validate local tablet checksum", KR(ret), "compaction_scn", get_compaction_scn(), K_(table_id),
        KPC(simple_schema_), K_(cur_tablet_ids));
    }
  } else if (FALSE_IT(table_compaction_info_.set_index_ckm_verified())) {
  } else if (OB_FAIL(finish_checksum_validation())) {
  } else {
    finish_validate = true;
    LOG_INFO("success to deal with special table", KR(ret), K_(table_id), K_(table_compaction_info));
  }
  return ret;
}

// check for every merge round
int ObChecksumValidator::set_need_validate()
{
  int ret = OB_SUCCESS;
  need_validate_index_ckm_ = is_primary_service_;
  LOG_INFO("set checksum validate mode", K_(is_primary_service), K_(need_validate_index_ckm));
  return ret;
}

int ObChecksumValidator::get_table_compaction_info(
  const uint64_t table_id, compaction::ObTableCompactionInfo &table_compaction_info)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(table_compaction_map_.get_refactored(table_id, table_compaction_info))) {
    if (OB_HASH_NOT_EXIST == ret) {  // first initialization
      ret = OB_SUCCESS;
      table_compaction_info.reset();
      table_compaction_info.table_id_ = table_id;
    } else {
    }
  }
  return ret;
}

int ObChecksumValidator::check_inner_status()
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (stop_) {
    ret = OB_CANCELED;
  } else if (OB_UNLIKELY(!freeze_info_.is_valid() || nullptr == schema_guard_)) {
    ret = OB_INVALID_ARGUMENT;
  }
  return ret;
}

void ObChecksumValidator::clear_cached_info()
{
  freeze_info_.reset();
  schema_guard_ = nullptr;
  simple_schema_ = nullptr;
  table_compaction_info_.reset();
  cur_tablet_ids_.reuse();
  finish_tablet_ids_.reuse();
  local_ckm_items_.reset();
  last_table_ckm_items_.clear();
  native_verification_.reset();
  native_verification_index_id_ = OB_INVALID_ID;
}

int ObChecksumValidator::get_tablet_ids(
  const share::schema::ObSimpleTableSchemaV2 &simple_schema)
{
  int ret = OB_SUCCESS;
  cur_tablet_ids_.reuse();
  SMART_VAR(ObArray<ObTabletID>, tablet_ids) {
    if (OB_UNLIKELY(!simple_schema.has_tablet())) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(simple_schema.get_tablet_ids(tablet_ids))) {
    } else if (OB_UNLIKELY(tablet_ids.empty())) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(cur_tablet_ids_.reserve(tablet_ids.count()))) {
    } else if (OB_FAIL(finish_tablet_ids_.reserve(tablet_ids.count()))) {
    } else if (OB_FAIL(cur_tablet_ids_.assign(tablet_ids))) {
    } else {
    }
  }
  return ret;
}

int ObChecksumValidator::validate_checksum(
  const uint64_t table_id,
  share::schema::ObSchemaGetterGuard &schema_guard)
{
  int ret = OB_SUCCESS;
  schema_guard_ = &schema_guard;
  if (OB_UNLIKELY(0 == table_id)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (FALSE_IT(table_id_ = table_id)) {
  } else if (OB_FAIL(get_table_compaction_info(table_id_, table_compaction_info_))) {
  } else if (OB_FAIL(check_inner_status())) {
  } else if (table_compaction_info_.is_verified()
    || table_compaction_info_.can_skip_verifying()) {
    // do nothing
  } else if (OB_FAIL(schema_guard_->get_simple_table_schema( table_id_, simple_schema_))) {
  } else if (OB_UNLIKELY(nullptr == simple_schema_ // table deleted
    || !simple_schema_->has_tablet())) {
    // like VIEW, it does not have tablet, treat it as compaction finished and can skip verifying
     table_compaction_info_.set_can_skip_verifying();
  } else if (OB_FAIL(get_tablet_ids(*simple_schema_))) {
    if (OB_ITEM_NOT_MATCH == ret) {
      ret = OB_SUCCESS;
      table_compaction_info_.set_can_skip_verifying();
      (void) uncompact_info_.add_skip_verify_table(table_id_);
    } else {
    }
  } else if (OB_UNLIKELY(cur_tablet_ids_.empty())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    bool native_checked = false;
    if (OB_FAIL(validate_local_tablet_checksum(native_checked))) {
    } else if (OB_FAIL(validate_index_checksum(native_checked))) {
    } else if (OB_FAIL(finish_checksum_validation())) {
    }
    if (OB_FAIL(ret)) {
    } else if (table_compaction_info_.unfinish_index_cnt_ <= 0
      || table_compaction_info_.is_uncompacted()
      || table_compaction_info_.can_skip_verifying()) {
      // not cache index table/uncompacted or skip_verify data table
    } else if (local_ckm_items_.count() > 0) {
      int tmp_ret = OB_SUCCESS;
      last_table_ckm_items_.clear();
      if (OB_TMP_FAIL(last_table_ckm_items_.build(*schema_guard_, *simple_schema_, cur_tablet_ids_, local_ckm_items_))) {
      } else {
      }
    } else {
      last_table_ckm_items_.clear();
    }
  }
  cur_tablet_ids_.reuse(); // need reuse array when get_tablet_ids failed

  if (FAILEDx(table_compaction_map_.set_refactored(table_id_, table_compaction_info_, true /*overwrite*/))) {
  } else {
  }
  // do no clear table_compaction_info_ until validate next table
  local_ckm_items_.reset();
  schema_guard_ = nullptr;
  simple_schema_ = nullptr;
  return ret;
}

int ObChecksumValidator::validate_local_tablet_checksum(bool &native_checked)
{
  int ret = OB_SUCCESS;
  native_checked = false;
  if (table_compaction_info_.is_uncompacted()) {
    if (OB_UNLIKELY(nullptr == simple_schema_ || !simple_schema_->has_tablet())) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      if (OB_FAIL(update_table_compaction_info_by_tablet())) {
      } else if (table_compaction_info_.is_compacted()) {
        if (need_validate_index_ckm_ && simple_schema_->is_index_table()
            && OB_FAIL(verify_native_index(*simple_schema_, native_checked))) {
          table_compaction_info_.set_uncompacted();
        } else if (!native_checked && OB_FAIL(get_local_tablet_checksum_and_validate(false /*include_larger_than*/))) {
          if (OB_ITEM_NOT_MATCH == ret) {
            ret = OB_SUCCESS;
            table_compaction_info_.set_can_skip_verifying();
          } else {
            LOG_ERROR("fail to validate local tablet checksum", KR(ret), "compaction_scn", get_compaction_scn(), K_(table_compaction_info));
          }
        }
      }
    }
  }
  return ret;
}

int ObChecksumValidator::update_table_compaction_info_by_tablet()
{
  int ret = OB_SUCCESS;
  // iterate all tablets to check 'compacted/finished status' or not.
  int64_t idx = 0;
  const int64_t end_idx = cur_tablet_ids_.count();
  for ( ; OB_SUCC(ret) && (idx < end_idx); ++idx) {
    const ObTabletID &tablet_id = cur_tablet_ids_.at(idx);
    ObTabletCompactionStatusEnum tablet_status = ObTabletCompactionStatusEnum::INITIAL;
    const storage::tablet_storage_rs::StoreHandle *native_store = nullptr;
    if (!tablet_id.is_ls_inner_tablet() && STORAGE_META_SERVICE.may_have_native_tablets()
        && OB_FAIL(STORAGE_META_SERVICE.get_native_row_store(tablet_id, native_store, false))) {
      if (OB_TABLET_NOT_EXIST == ret) {
        ret = OB_SUCCESS;
      }
    }
    if (OB_FAIL(ret)) {
    } else if (native_store != nullptr) {
      auto *tablets = server_service<storage::ObStorageMetaMemMgr>();
      storage::ObTabletHandle tablet;
      storage::TransactionRowCoverage coverage;
      if (OB_ISNULL(tablets)) {
        ret = OB_NOT_INIT;
      } else if (OB_FAIL(tablets->get_tablet(storage::WashTabletPriority::WTP_LOW,
                     storage::ObTabletMapKey(tablet_id), tablet))) {
        if (ret == OB_TABLET_NOT_EXIST) {
          ret = OB_EAGAIN;
        }
      } else if (tablet.get_obj()->get_tablet_meta().create_scn_ > get_compaction_scn()) {
        continue;
      } else if (OB_FAIL(STORAGE_META_SERVICE.get_native_row_coverage(*native_store, tablet_id, coverage))) {
        if (ret == OB_TABLET_NOT_EXIST) {
          // GC can retire the tablet between the catalog and the root reads.
          ret = STORAGE_META_SERVICE.get_native_row_store(tablet_id, native_store, false);
          if (ret == OB_TABLET_NOT_EXIST) {
            ret = OB_EAGAIN;
          } else if (OB_SUCC(ret)) {
            ret = OB_CHECKSUM_ERROR;
          }
        }
      } else if (coverage.through_version_ < static_cast<uint64_t>(get_compaction_scn_val())) {
        table_compaction_info_.set_uncompacted();
        (void) uncompact_info_.add_tablet(tablet_id);
        break;
      } else if (simple_schema_->is_fts_index_aux()) {
        const auto cutoff = static_cast<uint64_t>(get_compaction_scn_val());
        uint64_t stat_version = 0;
        double sum = 0;
        if (OB_FAIL(STORAGE_META_SERVICE.get_native_major_sum(
            *native_store, tablet_id, cutoff, 0, stat_version, sum))) {
          if (ret == OB_TABLET_NOT_EXIST) {
            ret = OB_EAGAIN;
          }
        } else if (stat_version != cutoff) {
          table_compaction_info_.set_uncompacted();
          (void) uncompact_info_.add_tablet(tablet_id);
          break;
        }
      }
    } else if (OB_FAIL(tablet_status_map_.get_refactored(tablet_id, tablet_status))) {
      // if tablet not finish compaction, it won't be added into this map
      if (OB_HASH_NOT_EXIST == ret) {
        ret = OB_SUCCESS;
        table_compaction_info_.set_uncompacted();
        (void) uncompact_info_.add_tablet(tablet_id);
        break;
      } else {
      }
    } else if (ObTabletCompactionStatusEnum::INITIAL == tablet_status) {
      ret = OB_ERR_UNEXPECTED;
    } else if (ObTabletCompactionStatusEnum::CAN_SKIP_VERIFYING == tablet_status) {
      table_compaction_info_.set_can_skip_verifying();
      break;
    }
  } // end of for
  if (OB_SUCC(ret)) {
    if (idx == end_idx) { // loop finish
      table_compaction_info_.tablet_cnt_ = cur_tablet_ids_.count();
      table_compaction_info_.set_compacted();
    }
  }

  return ret;
}

int ObChecksumValidator::get_local_tablet_checksum_and_validate(const bool include_larger_than)
{
  int ret = OB_SUCCESS;
  FREEZE_TIME_GUARD;
  if (OB_FAIL(get_local_ckm(include_larger_than))) {
  } else if (OB_UNLIKELY(local_ckm_items_.get_tablet_cnt() != cur_tablet_ids_.count())) {
    ret = OB_ITEM_NOT_MATCH;
    local_ckm_items_.reset();
    (void) uncompact_info_.add_skip_verify_table(table_id_);
    LOG_TRACE("checksum count is not equal to tablet id count", KR(ret),
      K_(cur_tablet_ids), "compaction_scn", get_compaction_scn(), K_(table_compaction_info), K(local_ckm_items_));
  }
  return ret;
}


int ObChecksumValidator::finish_checksum_validation()
{
  int ret = OB_SUCCESS;
  if (stop_) {
    ret = OB_CANCELED;
  } else if (table_compaction_info_.is_index_ckm_verified()) {
    if (OB_FAIL(push_finish_tablet_ids_with_update(table_id_, cur_tablet_ids_))) {
    } else {
      table_compaction_info_.set_verified();
    }
  }
  return ret;
}

int ObChecksumValidator::batch_update_report_scn()
{
  int ret = OB_SUCCESS;
  if (finish_tablet_ids_.empty()) {
  } else if (OB_FAIL(ObTabletMetaTableCompactionOperator::batch_update_report_scn(
          GCTX.local_store_,
          get_compaction_scn_val(),
          finish_tablet_ids_,
          ObTabletRuntimeInfo::ScnStatus::SCN_STATUS_ERROR /*except_status*/))) {
  } else {
    ++statistics_.update_report_scn_sql_cnt_;
    LOG_INFO("success to batch update report_scn", KR(ret),
             "table_cnt", finish_tablet_ids_.count());
    finish_tablet_ids_.reuse();
  }
  return ret;
}

int ObChecksumValidator::push_finish_tablet_ids_with_update(
  const uint64_t table_id,
  const common::ObIArray<common::ObTabletID> &tablet_ids)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(finish_tablet_ids_.push_back(tablet_ids))) {
  } else {
    bool need_update_report_scn = (finish_tablet_ids_.count() >= MAX_BATCH_INSERT_COUNT)
      || table_id == SPECIAL_TABLE_ID;
    if (need_update_report_scn) {
      int64_t tmp_ret = OB_SUCCESS;
      if (OB_TMP_FAIL(batch_update_report_scn())) {
      }
    }
  }
  return ret;
}

///////////////////////////////////////////////////////////////////////////////
/* Data Table - Index Table Checksum Validator Section */
int ObChecksumValidator::validate_index_checksum(const bool native_checked) {
  int ret = OB_SUCCESS;
  if (stop_) {
    ret = OB_CANCELED;
  } else if (OB_ISNULL(simple_schema_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (!need_validate_index_ckm_) { // no need to validate data-index checksum
    table_compaction_info_.set_index_ckm_verified();
  } else if (simple_schema_->is_index_table()) { // for index table, do not check status
    bool should_handle_index_table = true;
    // only for case : check special index table first
    if (should_handle_index_table && !table_compaction_info_.finish_idx_verified()
        && OB_FAIL(handle_index_table(*simple_schema_, native_checked))) {
    }
  } else if (table_compaction_info_.need_check_fts_) {
    LOG_INFO("check fts for data table", KR(ret), K_(table_compaction_info));
  } else if (table_compaction_info_.is_compacted()) { // for data table, check status
    if (0 == table_compaction_info_.unfinish_index_cnt_) { // no unfinish index
      table_compaction_info_.set_index_ckm_verified();
    }
  }
  return ret;
}

int ObChecksumValidator::handle_index_table(
  const share::schema::ObSimpleTableSchemaV2 &index_simple_schema, const bool native_checked)
{
  int ret = OB_SUCCESS;
  const uint64_t index_table_id = index_simple_schema.get_table_id();
  const uint64_t data_table_id = index_simple_schema.get_data_table_id();
  ObTableCompactionInfo &index_compaction_info = table_compaction_info_; // cur table is index
  ObTableCompactionInfo data_compaction_info;
  if (OB_FAIL(get_table_compaction_info(data_table_id, data_compaction_info))) {
  } else if (!index_simple_schema.can_read_index()) {
    // for index table can not read, directly mark it as VERIFIED
    // do not check compaction_scn and validate checksum of can not read
    // index's tablets. although update_all_tablets_report_scn will update
    // its report_scn. the storage layer may schedule major compaction and
    // increase compaction_scn of this index's tablets later.
    index_compaction_info.set_can_skip_verifying();
  } else if (native_checked) {
    index_compaction_info.set_index_ckm_verified();
  } else if (data_compaction_info.is_index_ckm_verified() || data_compaction_info.is_verified()) {
    // if a data table finished verification, then create index on this data table.
    // we should skip verification for this index table, cuz the data table may already
    // launched another medium compaction.
    LOG_INFO("index table is not verified while data table is already verified, skip"
            " verification for this index table", K(index_table_id), K(data_table_id),
            K(index_compaction_info), K(data_compaction_info));
    if (index_compaction_info.finish_compaction()) {
      index_compaction_info.set_index_ckm_verified();
    }
  } else if (fts_group_array_.need_check_fts() && index_simple_schema.is_fts_or_multivalue_index()) {
    LOG_INFO("skip fts or multivalue index", KR(ret), K(index_table_id), K(index_compaction_info));
  } else {
      if (index_compaction_info.is_compacted() && data_compaction_info.is_compacted()) {
      // set it to false, if succ to handle_table_can_not_verify
      // both tables' all tablets finished compaction, validate column
      // checksum if need_validate()
      if (OB_UNLIKELY(index_simple_schema.should_not_validate_data_index_ckm())) {
        // do nothing
        // spatial index column is different from data table column
        index_compaction_info.set_index_ckm_verified();
      } else if (1 == data_compaction_info.unfinish_index_cnt_ || last_table_ckm_items_.is_inited()) {
        // only one index
        if (OB_FAIL(verify_table_index(index_simple_schema, data_compaction_info, index_compaction_info))) {
        }
      } else if (OB_FAIL(idx_ckm_validate_array_.push_back(ObIndexCkmValidatePair(data_table_id, index_table_id)))) {
      }
    } else if (index_compaction_info.can_skip_verifying()
      || data_compaction_info.can_skip_verifying()) {
        // if one of them can skip verifying, that means we don't need to
        // execute index checksum verification. Mark index table as
        // INDEX_CKM_VERIFIED directly.
      index_compaction_info.set_index_ckm_verified();
    }
  }
  // deal with data table
  if (OB_SUCC(ret) && index_compaction_info.finish_idx_verified() && !data_compaction_info.finish_idx_verified()) {
    if (index_simple_schema.should_not_validate_data_index_ckm()) { // special index table not count in unfinish index cnt
      if (0 == data_compaction_info.unfinish_index_cnt_) {
        data_compaction_info.set_index_ckm_verified();
      }
    } else {
      if ((0 == (--data_compaction_info.unfinish_index_cnt_)) && !data_compaction_info.need_check_fts_) {
        data_compaction_info.set_index_ckm_verified();
      }
    }
    // add for defend, unfinish_index_cnt_ of data table should not be less than 0
    if (data_compaction_info.unfinish_index_cnt_ < 0) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(table_compaction_map_.set_refactored(
            data_compaction_info.table_id_, data_compaction_info,
            true /*overwrite*/))) {
    }
  }
  return ret;
}

int ObChecksumValidator::verify_native_index(const ObSimpleTableSchemaV2 &index, bool &applicable)
{
  int ret = OB_SUCCESS;
  applicable = false;
  const ObTableSchema *data = nullptr;
  const ObTableSchema *physical_index = nullptr;
  if (native_verification_ != nullptr && native_verification_index_id_ != index.get_table_id()) {
    const ObSimpleTableSchemaV2 *pending_index = nullptr;
    const ObSimpleTableSchemaV2 *pending_data = nullptr;
    if (OB_FAIL(schema_guard_->get_simple_table_schema(native_verification_index_id_, pending_index))) {
      return ret;
    }
    if (pending_index != nullptr && pending_index->can_read_index()
        && pending_index->get_schema_version() <= freeze_info_.schema_version_) {
      if (OB_FAIL(schema_guard_->get_simple_table_schema(pending_index->get_data_table_id(), pending_data))) {
        return ret;
      }
      if (pending_data != nullptr && pending_data->get_schema_version() <= freeze_info_.schema_version_) {
        return OB_EAGAIN;
      }
    }
    native_verification_.reset();
    native_verification_index_id_ = OB_INVALID_ID;
  }
  if (!STORAGE_META_SERVICE.may_have_native_tablets()
      || index.should_not_validate_data_index_ckm()
      || !(is_index_support_empty_table_opt(index.get_index_type())
           || index.get_index_type() == INDEX_TYPE_HEAP_ORGANIZED_TABLE_PRIMARY)) {
  } else if (OB_FAIL(schema_guard_->get_table_schema(index.get_data_table_id(), data))) {
  } else if (OB_FAIL(schema_guard_->get_table_schema(index.get_table_id(), physical_index))) {
  } else if (data == nullptr || physical_index == nullptr) {
    ret = OB_EAGAIN;
  } else if (data->get_schema_version() <= freeze_info_.schema_version_
      && physical_index->get_schema_version() <= freeze_info_.schema_version_) {
    ret = STORAGE_META_SERVICE.verify_native_index(*data, *physical_index, get_compaction_scn_val(),
                                                   native_verification_, applicable);
    native_verification_index_id_ = native_verification_ == nullptr ? OB_INVALID_ID : index.get_table_id();
  } else if (native_verification_index_id_ == index.get_table_id()) {
    native_verification_.reset();
    native_verification_index_id_ = OB_INVALID_ID;
  }
  return ret;
}

int ObChecksumValidator::verify_table_index(
    const share::schema::ObSimpleTableSchemaV2 &index_simple_schema,
    compaction::ObTableCompactionInfo &data_compaction_info,
    compaction::ObTableCompactionInfo &index_compaction_info)
{
  int ret = OB_SUCCESS;
  FREEZE_TIME_GUARD;
  const uint64_t index_table_id = index_simple_schema.get_table_id();
  const uint64_t data_table_id = index_simple_schema.get_data_table_id();
  if (local_ckm_items_.empty() && OB_FAIL(get_local_ckm())) {
    LOG_ERROR("fail to batch get local tablet checksum items", KR(ret),  "compaction_scn", get_compaction_scn());
  } else if (local_ckm_items_.get_tablet_cnt() < cur_tablet_ids_.count()) {
    ret = OB_ITEM_NOT_MATCH;
    (void) uncompact_info_.add_skip_verify_table(table_id_);
    LOG_WARN("fail to get local tablet checksum items", KR(ret),  "compaction_scn", get_compaction_scn(),
      K_(cur_tablet_ids), K(local_ckm_items_));
  } else {
    ObTableCkmItems data_table_ckm{};
    ObTableCkmItems *data_table_ckm_ptr = nullptr;
    ObTableCkmItems index_table_ckm{};
    if (last_table_ckm_items_.is_inited()) { // use cached data table ckm
      if (OB_UNLIKELY(last_table_ckm_items_.get_table_id() != data_table_id)) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        data_table_ckm_ptr = &last_table_ckm_items_;
        ++statistics_.use_cached_ckm_cnt_;
      }
    }
    if (nullptr != data_table_ckm_ptr || OB_FAIL(ret)) {
    } else if (FALSE_IT(data_table_ckm_ptr = &data_table_ckm)) {
    } else if (OB_FAIL(data_table_ckm.build(data_table_id, get_compaction_scn(),
                                     *schema_guard_))) {
    } else {
      ++statistics_.query_ckm_sql_cnt_;
    }
    if (FAILEDx(index_table_ckm.build(*schema_guard_, index_simple_schema, cur_tablet_ids_,
                                      local_ckm_items_))) {
    } else {
      const bool is_global_index = index_simple_schema.is_global_index_table();
      if (OB_FAIL(ObTableCkmItems::validate_ckm_func[is_global_index](
          freeze_info_,
          *sql_proxy_,
          *data_table_ckm_ptr,
          index_table_ckm))) {
      }
    }
  }
  if (OB_FAIL(ret)) {
    if (OB_ITEM_NOT_MATCH == ret) {
      (void) uncompact_info_.add_skip_verify_table(table_id_);
      index_compaction_info.set_can_skip_verifying();
      ret = OB_SUCCESS; // clear errno
    }
  } else {
    index_compaction_info.set_index_ckm_verified();
  }
  return ret;
}

int ObChecksumValidator::get_local_ckm(const bool include_larger_than/* = false*/)
{
  int ret = OB_SUCCESS;
  ++statistics_.query_ckm_sql_cnt_;
  return ObTabletLocalChecksumOperator::batch_get(
      cur_tablet_ids_, get_compaction_scn(),
      local_ckm_items_, include_larger_than);
}

/***************************************** FTS Checksum Section ******************************************/

int ObChecksumValidator::build_ckm_item_for_fts(const int64_t table_id,
                                                ObTableCkmItems &ckm_item,
                                                ObIArray<int64_t> &finish_table_ids)
{
  int ret = OB_SUCCESS;
  bool skip_verify = false;
  ObTableCompactionInfo table_compaction_info;
  if (OB_FAIL(get_table_compaction_info(table_id, table_compaction_info))) {
  } else if (OB_UNLIKELY(!table_compaction_info.is_compacted())) {
    skip_verify = true;
  } else if (OB_FAIL(ckm_item.build(table_id, get_compaction_scn(),
                                    *schema_guard_))) {
    if (OB_TABLE_NOT_EXIST == ret || OB_STATE_NOT_MATCH == ret || OB_ITEM_NOT_MATCH == ret) {
      skip_verify = true;
      ret = OB_SUCCESS;
    } else {
      LOG_ERROR("fail to prepare schema checksum items", KR(ret), K(table_id));
    }
  } else if (OB_FAIL(finish_table_ids.push_back(table_id))) {
  } else {
    ckm_item.set_is_fts_index(true);
  }

  if (OB_FAIL(ret) || !skip_verify) {
  } else if (OB_FAIL(finish_verify_fts_ckm(table_id))) {
  } else {
    LOG_INFO("skip verify fts ckm", KR(ret), K(table_id));
  }
  return ret;
}

int ObChecksumValidator::finish_verify_fts_ckm(const int64_t table_id)
{
  int ret = OB_SUCCESS;
  ObTableCompactionInfo table_compaction_info;
  if (OB_FAIL(get_table_compaction_info(table_id, table_compaction_info))) {
  } else if (FALSE_IT(table_compaction_info.need_check_fts_ = false)) {
  } else if (table_compaction_info.unfinish_index_cnt_ <= 0) {
    // for data table, may exist other index
    table_compaction_info.set_index_ckm_verified();
  }
  if (FAILEDx(table_compaction_map_.set_refactored(table_id, table_compaction_info, true /*overwrite*/))) {
  }
  return ret;
}

#define VALIDATE_CKM(data_ckm, index_ckm)                                      \
  if (OB_FAIL(ret) || !data_ckm.is_inited() || !index_ckm.is_inited()) {       \
  } else if (OB_FAIL(ObTableCkmItems::validate_ckm_func[0](                    \
                 freeze_info_, *sql_proxy_, data_ckm, index_ckm))) {           \
    LOG_ERROR("failed to validate ckm func", KR(ret), K(data_ckm),             \
              K(index_ckm));                                                   \
  }

int ObChecksumValidator::handle_fts_checksum(
  share::schema::ObSchemaGetterGuard &schema_guard,
  const ObFTSGroupArray &fts_group_array)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(fts_group_array.count() <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    schema_guard_ = &schema_guard;
    ObSEArray<int64_t, 16> finish_table_ids;
    finish_table_ids.set_attr(ObMemAttr("FTS_CKM_VER"));
    for (int64_t arr_idx = 0; OB_SUCC(ret) && arr_idx < fts_group_array.count(); ++arr_idx) {
      const ObFTSGroup &fts_group = fts_group_array.at(arr_idx);
      if (OB_FAIL(validate_rowkey_doc_indexs(fts_group, finish_table_ids))) {
      }
      for (int64_t idx = 0; OB_SUCC(ret) && idx < fts_group.count(); ++idx) {
        if (OB_FAIL(validate_fts_indexs(fts_group.at(idx), finish_table_ids))) {
        } else {
          LOG_INFO("validate index info", K(ret), K(fts_group), K(idx), K(fts_group.at(idx)), K(finish_table_ids));
        }
      } // for of fts_group
    } // for of fts_group_array
    for (int64_t idx = 0; OB_SUCC(ret) && idx < finish_table_ids.count(); ++idx) {
      if (OB_FAIL(finish_verify_fts_ckm(finish_table_ids.at(idx)))) {
      }
    } // for
    schema_guard_ = NULL;
  }

  return ret;
}

int ObChecksumValidator::validate_rowkey_doc_indexs(const ObFTSGroup &fts_group, ObIArray<int64_t> &finish_table_ids)
{
  int ret = OB_SUCCESS;
  ObArenaAllocator tmp_allocator(lib::ObMemAttr("ckmvfydoc"));
  ObTableCkmItems* ckm_item[3];
  for (int64_t i = 0; OB_SUCC(ret) && i < 3; ++i) {
    void *buf = nullptr;
    if (OB_ISNULL(buf = tmp_allocator.alloc(sizeof(ObTableCkmItems)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else {
      ObTableCkmItems *ptr = new (buf) ObTableCkmItems();
      ckm_item[i] = ptr;
    }
  }

  if (FAILEDx(build_ckm_item_for_fts(fts_group.data_table_id_, *ckm_item[0], finish_table_ids))) {
    LOG_WARN_RET(ret, "failed to build ckm", K(fts_group.data_table_id_));
  } else if (OB_FAIL(build_ckm_item_for_fts(fts_group.rowkey_doc_index_id_, *ckm_item[1], finish_table_ids))) {
    LOG_WARN_RET(ret, "failed to build ckm", K(fts_group.rowkey_doc_index_id_));
  } else if (OB_FAIL(build_ckm_item_for_fts(fts_group.doc_rowkey_index_id_, *ckm_item[2], finish_table_ids))) {
    LOG_WARN_RET(ret, "failed to build ckm", K(fts_group.doc_rowkey_index_id_));
  }
  // all fts index is local index now
  VALIDATE_CKM((*ckm_item[0]), (*ckm_item[1]));
  VALIDATE_CKM((*ckm_item[1]), (*ckm_item[2]));

  for (int64_t i = 0; i < 3; ++i) {
    ObTableCkmItems *ptr = ckm_item[i];
    if (OB_NOT_NULL(ptr)) {
      ptr->~ObTableCkmItems();
      tmp_allocator.free(ptr);
      ckm_item[i] = nullptr;
    }
  }
  return ret;
}

int ObChecksumValidator::validate_fts_indexs(const ObFTSIndexInfo &index_info, ObIArray<int64_t> &finish_table_ids)
{
  int ret = OB_SUCCESS;
  ObTableCkmItems ckm_item[2];
  if (OB_FAIL(build_ckm_item_for_fts(index_info.fts_index_id_, ckm_item[0], finish_table_ids))) {
    LOG_WARN_RET(ret, "failed to build ckm", K(index_info.fts_index_id_));
  } else if (OB_FAIL(build_ckm_item_for_fts(index_info.doc_word_index_id_, ckm_item[1], finish_table_ids))) {
    LOG_WARN_RET(ret, "failed to build ckm", K(index_info.doc_word_index_id_));
  }
  VALIDATE_CKM(ckm_item[0], ckm_item[1]);
  return ret;
}
#undef VALIDATE_CKM

} // end namespace rootserver
} // end namespace oceanbase
