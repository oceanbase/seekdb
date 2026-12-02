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

class CharsetMetadataScanner : public common::ObVirtualTableScannerIterator
{
public:
  ~CharsetMetadataScanner() override { reset(); }

  int inner_get_next_row(common::ObNewRow *&row) override
  {
    return next_scanner_row(row, [this]() { return fill_scanner(); });
  }

protected:
  template <typename Record, typename Include, typename FillCell, typename LogInvalid>
  int fill_metadata_scanner(const Record *records, int64_t count, int64_t expected_count,
                            bool require_cells, Include include, FillCell fill_cell, LogInvalid log_invalid)
  {
    int ret = common::OB_SUCCESS;
    common::ObObj *cells = nullptr;
    if (OB_ISNULL(allocator_)) {
      ret = common::OB_NOT_INIT;
    } else if ((require_cells || output_column_ids_.count() > 0)
               && OB_ISNULL(cells = cur_row_.cells_)) {
      ret = common::OB_ERR_UNEXPECTED;
    } else if (OB_ISNULL(records) || OB_UNLIKELY(count != expected_count)) {
      ret = common::OB_ERR_UNEXPECTED;
      log_invalid(ret);
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < count; ++i) {
      const Record record = records[i];
      if (include(record)) {
        for (int64_t j = 0; OB_SUCC(ret) && j < output_column_ids_.count(); ++j) {
          const int64_t column_id = output_column_ids_.at(j);
          ret = fill_cell(record, column_id, cells[j]);
          if (common::OB_ERR_UNEXPECTED == ret) {
            SERVER_LOG(ERROR, "invalid column id", K(ret), "cell_idx", static_cast<int>(j), K(j),
                       K(output_column_ids_), "col_id", column_id);
          }
        }
        if (OB_SUCC(ret)) {
          ret = scanner_.add_row(cur_row_);
        }
      }
    }
    if (OB_SUCC(ret)) {
      scanner_it_ = scanner_.begin();
      start_to_read_ = true;
    }
    return ret;
  }

  static void set_metadata_string(common::ObObj &cell, const char *value)
  {
    cell.set_varchar(common::ObString::make_string(value));
    cell.set_collation_type(common::ObCharset::get_default_collation(common::ObCharset::get_default_charset()));
  }

private:
  virtual int fill_scanner() = 0;
};

}  // namespace observer
}  // namespace oceanbase
