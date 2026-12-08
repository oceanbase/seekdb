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

#define USING_LOG_PREFIX STORAGE
#include "ob_table_estimator.h"
#include "ob_index_sstable_estimator.h"

namespace oceanbase
{
using namespace blocksstable;
namespace storage
{

int ObTableEstimator::estimate_row_count_for_get(
    ObTableEstimateBaseInput &base_input,
    const ObExtSRowkeyArray &rowkeys,
    ObPartitionEst &part_estimate)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(base_input.is_table_invalid() || rowkeys.count() <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    part_estimate.logical_row_count_ = part_estimate.physical_row_count_ = rowkeys.count();
  }
  return ret;
}

int ObTableEstimator::estimate_row_count_for_scan(
    ObTableEstimateBaseInput &base_input,
    const ObExtSRangeArray &ranges,
    ObPartitionEst &part_estimate,
    ObEstRCRecArray &est_records)
{
  int ret = OB_SUCCESS;
  part_estimate.reset();
  est_records.reuse();
  if (OB_UNLIKELY(base_input.is_table_invalid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (ranges.empty()) {
    part_estimate.logical_row_count_ = 0;
    part_estimate.physical_row_count_ = 0;
  } else {
    ObPartitionEst table_est;
    ObEstRowCountRecord record;
    for (int64_t i = 0; OB_SUCC(ret) && i < base_input.tables_.count(); ++i) {
      int64_t start_time = common::ObTimeUtility::current_time();
      table_est.reset();
      ObITable *table = base_input.tables_.at(i);
      if (OB_ISNULL(table)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_UNLIKELY(table->is_empty())) {
        continue;
      } else if (OB_FAIL(estimate_multi_scan_row_count(base_input, table, ranges, table_est))) {
      } else if (FALSE_IT(fix_invalid_logic_row(part_estimate, table_est))) {
      } else if (OB_FAIL(part_estimate.add(table_est))) {
      } else {
        record.table_id_ = base_input.table_id_;
        record.table_type_ = table->get_key().table_type_;
        record.logical_row_count_ = table_est.logical_row_count_;
        record.physical_row_count_ = table_est.physical_row_count_;
        if (OB_FAIL(est_records.push_back(record))) {
        } else {
          LOG_DEBUG("table estimate row count", K(ret), K(table->get_key()), K(table_est),
             "cost time", common::ObTimeUtility::current_time() - start_time);
        }
      }
    }

    part_estimate.logical_row_count_ =
        part_estimate.logical_row_count_ < 0 ? 1 : part_estimate.logical_row_count_;
    part_estimate.physical_row_count_ =
        part_estimate.physical_row_count_ < 0 ? 1 : part_estimate.physical_row_count_;
    if (part_estimate.logical_row_count_ > part_estimate.physical_row_count_) {
      part_estimate.logical_row_count_ = part_estimate.physical_row_count_;
    }
  }
  return ret;
}

int ObTableEstimator::estimate_multi_scan_row_count(
    const ObTableEstimateBaseInput &base_input,
    ObITable *current_table,
    const ObExtSRangeArray &ranges,
    ObPartitionEst &part_est)
{
  int ret = OB_SUCCESS;
  ObPartitionEst tmp_cost;
  const ObITableReadInfo &rowkey_read_info = base_input.tablet_handle_.get_obj()->get_rowkey_read_info();
  for (int64_t i = 0; OB_SUCC(ret) && i < ranges.count(); ++i) {
    const ObDatumRange &range = ranges.at(i);
    bool is_single_rowkey = false;
    if (OB_FAIL(range.is_single_rowkey(rowkey_read_info.get_datum_utils(), is_single_rowkey))) {
    } else if (is_single_rowkey) {
      // Back off to get mode if range contains single row key.
      tmp_cost.logical_row_count_ = tmp_cost.physical_row_count_ = 1;
    } else if (current_table->is_sstable()) {
      ObSSTable *sstable = static_cast<ObSSTable *>(current_table);
      if (OB_FAIL(estimate_sstable_scan_row_count(base_input, sstable, range, tmp_cost))) {
      }
    } else {
      ret = OB_ERR_UNEXPECTED;
    }
    if (OB_SUCC(ret)) {
      part_est.add(tmp_cost);
    }
  }
  return ret;
}

int ObTableEstimator::estimate_sstable_scan_row_count(
    const ObTableEstimateBaseInput &base_input,
    ObSSTable *sstable,
    const ObDatumRange &key_range,
    ObPartitionEst &part_est)
{
  int ret = OB_SUCCESS;
  part_est.reset();
  if (OB_UNLIKELY(!sstable->is_valid())) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!is_valid_id(base_input.table_id_))) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const ObIndexSSTableEstimateContext context(base_input.tablet_handle_, base_input.query_flag_);
    ObIndexBlockScanEstimator scan_estimator(context);
    if (OB_FAIL(scan_estimator.estimate_row_count(*sstable, key_range, part_est))) {
    } else {
    }
  }
  return ret;
}

void ObTableEstimator::fix_invalid_logic_row(
    const ObPartitionEst &part_estimate,
    ObPartitionEst &table_est)
{
  if (table_est.logical_row_count_ < 0) {
    if (part_estimate.logical_row_count_ <= 0) {
      table_est.logical_row_count_ = 0;
    } else if (table_est.logical_row_count_ < -part_estimate.logical_row_count_) {
      table_est.logical_row_count_ = -0.5 * part_estimate.logical_row_count_;
    }
  }
}


} /* namespace storage */
} /* namespace oceanbase */
