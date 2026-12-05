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

#ifndef OCEANBASE_DATA_PLANE_API_BLOCKSSTABLE_OB_DATUM_ROW_ITERATOR_H_
#define OCEANBASE_DATA_PLANE_API_BLOCKSSTABLE_OB_DATUM_ROW_ITERATOR_H_

#include <cstdint>
#include "lib/ob_errno.h"
#include "lib/utility/ob_macro_utils.h"
#include "lib/utility/ob_print_utils.h"
#include "share/allocator/ob_reserve_arena.h"

namespace oceanbase
{
namespace blocksstable
{

class ObDatumRow;

class ObDatumRowIterator
{
public:
  typedef common::ObReserveArenaAllocator<1024> ObStorageReserveAllocator;
  ObDatumRowIterator() {}
  virtual ~ObDatumRowIterator() {}
  virtual int get_next_row(ObDatumRow *&row) = 0;
  virtual int get_next_rows(ObDatumRow *&rows, int64_t &row_count)
  {
    int ret = common::OB_SUCCESS;
    if (OB_FAIL(get_next_row(rows))) {
    } else {
      row_count = 1;
    }
    return ret;
  }
  virtual void reset() {}
  TO_STRING_EMPTY();
};

class ObSingleDatumRowIteratorWrapper : public ObDatumRowIterator
{
public:
  ObSingleDatumRowIteratorWrapper() : row_(nullptr), iter_end_(false) {}
  explicit ObSingleDatumRowIteratorWrapper(ObDatumRow *row)
      : row_(row), iter_end_(false) {}
  virtual ~ObSingleDatumRowIteratorWrapper() {}

  void set_row(ObDatumRow *row) { row_ = row; }
  int get_next_row(ObDatumRow *&row) override
  {
    int ret = common::OB_SUCCESS;
    if (OB_ISNULL(row_)) {
      ret = common::OB_NOT_INIT;
    } else if (iter_end_) {
      ret = common::OB_ITER_END;
    } else {
      row = row_;
      iter_end_ = true;
    }
    return ret;
  }
  void reset() override { iter_end_ = false; }

private:
  DISALLOW_COPY_AND_ASSIGN(ObSingleDatumRowIteratorWrapper);
  ObDatumRow *row_;
  bool iter_end_;
};

class DatumRowUpdatePair final : public ObDatumRowIterator
{
public:
  DatumRowUpdatePair(ObDatumRow &before, ObDatumRow &after) : rows_{&before, &after} {}

  int get_next_row(ObDatumRow *&row) override
  {
    if (position_ == 2) {
      return common::OB_ITER_END;
    }
    row = rows_[position_++];
    return common::OB_SUCCESS;
  }

private:
  ObDatumRow *rows_[2];
  int position_ = 0;
};

} // namespace blocksstable
} // namespace oceanbase

#endif // OCEANBASE_DATA_PLANE_API_BLOCKSSTABLE_OB_DATUM_ROW_ITERATOR_H_
