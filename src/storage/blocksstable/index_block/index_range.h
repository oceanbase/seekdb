/*
 * Copyright (c) 2026 OceanBase.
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

#pragma once

#include "rust/tablet_storage.h"
#include "storage/blocksstable/ob_datum_range.h"

namespace oceanbase::blocksstable
{
inline int locate_block_range(storage::tablet_storage_rs::IIndexRangeReader &reader,
                              const ObDatumRange &range,
                              int64_t rows,
                              bool left_border,
                              bool right_border,
                              storage::tablet_storage_rs::IndexRangeEnd end_rule,
                              bool precise_end,
                              int64_t &begin_idx,
                              int64_t &end_idx)
{
  using namespace storage::tablet_storage_rs;
  const IndexRangeInput input{
      rows,
      left_border && !range.get_start_key().is_min_rowkey(),
      right_border && !range.get_end_key().is_max_rowkey(),
      range.get_border_flag().inclusive_start(),
      range.get_border_flag().inclusive_end(),
      precise_end,
      end_rule};
  const IndexRangeResult result = locate_index_range(input, reader);
  begin_idx = result.begin;
  end_idx = result.end;
  switch (result.code) {
    case IndexRangeCode::Ok: return common::OB_SUCCESS;
    case IndexRangeCode::Beyond: return common::OB_BEYOND_THE_RANGE;
    case IndexRangeCode::ProbeFailed: return result.probe_error;
    default: return common::OB_ERR_UNEXPECTED;
  }
}
} // namespace oceanbase::blocksstable
