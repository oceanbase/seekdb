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

#pragma once

#include "observer/virtual_table/ob_virtual_table_scanner_iterator.h"

namespace oceanbase
{
namespace observer
{

template <typename Iterator>
class DtlVirtualTableScanner : public common::ObVirtualTableScannerIterator
{
public:
  DtlVirtualTableScanner()
    : ipstr_(), port_(0), arena_allocator_(common::ObModIds::OB_SQL_DTL), iter_(&arena_allocator_)
  {}

  ~DtlVirtualTableScanner() override { destroy(); }

  void destroy()
  {
    iter_.reset();
    arena_allocator_.reuse();
    arena_allocator_.reset();
  }

  void reset() override
  {
    reset_server_scan(ipstr_, port_, iter_, &arena_allocator_);
  }

  int inner_open() override
  {
    return init_server_scan(ipstr_, port_, [this]() { return iter_.init(); });
  }

protected:
  template <typename RowInfo, typename FillRow>
  int next_dtl_row(common::ObNewRow *&row, int (Iterator::*next)(RowInfo &), FillRow fill_row)
  {
    RowInfo info;
    int ret = (iter_.*next)(info);
    if (common::OB_ITER_END == ret) {
      arena_allocator_.reuse();
    } else if (OB_SUCC(ret)) {
      ret = fill_row(info, row);
    }
    return ret;
  }

  template <typename FillCell>
  int fill_dtl_row(common::ObNewRow *&row, FillCell fill_cell)
  {
    int ret = common::OB_SUCCESS;
    common::ObObj *cells = cur_row_.cells_;
    for (int64_t i = 0; OB_SUCC(ret) && i < output_column_ids_.count(); ++i) {
      const uint64_t column_id = output_column_ids_.at(i);
      ret = fill_cell(column_id, cells[i]);
    }
    if (OB_SUCC(ret)) {
      row = &cur_row_;
    }
    return ret;
  }

  common::ObString ipstr_;
  int32_t port_;

private:
  common::ObArenaAllocator arena_allocator_;
  Iterator iter_;
};

}  // namespace observer
}  // namespace oceanbase
