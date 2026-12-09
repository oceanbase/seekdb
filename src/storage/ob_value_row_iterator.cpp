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
#include "storage/ob_table_dml_param.h"
#include "storage/ob_table_dml_param.h"
#include "share/rc/ob_server_runtime.h"
#include "storage/ob_relative_table.h"
#include "storage/access/ob_single_merge.h"
#include "storage/access/ob_multiple_get_merge.h"
#include "storage/tablet/ob_tablet.h"
#include "storage/ob_value_row_iterator.h"
namespace oceanbase
{
using namespace oceanbase::common;
using namespace blocksstable;
namespace storage
{
ObValueRowIterator::ObValueRowIterator()
    : ObDatumRowIterator(),
      is_inited_(false),
      allocator_("ObValueRowAlloc"),
      rows_(),
      cur_idx_(0)
{
}

ObValueRowIterator::~ObValueRowIterator()
{
}

int ObValueRowIterator::init()
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(is_inited_)) {
    ret = OB_INIT_TWICE;
    STORAGE_LOG(WARN, "ObValueRowIterator is already initialized", K(ret));
  } else {
    
    is_inited_ = true;
    cur_idx_ = 0;
  }
  return ret;
}

int ObValueRowIterator::add_row(ObDatumRow &row)
{
  int ret = OB_SUCCESS;
  if (!row.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
    STORAGE_LOG(WARN, "invalid row", K(ret), K(row));
  } else if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
    STORAGE_LOG(WARN, "ObValueRowIterator is not initialized", K(ret));
  } else {
    ObDatumRow *cur_row = nullptr;
    void *buff = nullptr;
    if (OB_ISNULL(buff = allocator_.alloc(sizeof(ObDatumRow)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
      STORAGE_LOG(WARN, "alloc memory for datum row error", K(ret));
    } else if (FALSE_IT(cur_row = new (buff) ObDatumRow())) {
    } else if (OB_FAIL(cur_row->init(allocator_, row.count_))) {
    } else if (OB_FAIL(cur_row->deep_copy(row, allocator_))) {
    } else if (OB_FAIL(rows_.push_back(cur_row))) {
    }
  }
  return ret;
}

int ObValueRowIterator::add_row(ObDatumRow &row,  const ObIArray<int32_t> &projector)
{
  int ret = OB_SUCCESS;
  if (!row.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
    STORAGE_LOG(WARN, "invalid row", K(ret), K(row));
  } else if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
    STORAGE_LOG(WARN, "ObValueRowIterator is not initialized", K(ret));
  } else {
    ObDatumRow *cur_row = nullptr;
    void *buff = nullptr;
    if (OB_ISNULL(buff = allocator_.alloc(sizeof(ObDatumRow)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
      STORAGE_LOG(WARN, "alloc memory for datum row error", K(ret));
    } else if (FALSE_IT(cur_row = new (buff) ObDatumRow())) {
    } else if (OB_FAIL(cur_row->init(allocator_, projector.count()))) {
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < projector.count(); ++i) {
      int64_t project_idx = projector.at(i);
      if (OB_FAIL(cur_row->storage_datums_[i].deep_copy(row.storage_datums_[project_idx], allocator_))) {
      }
    }
    if (OB_SUCC(ret)) {
      if (OB_FAIL(rows_.push_back(cur_row))) {
      }
    }
  }
  return ret;
}

int ObValueRowIterator::get_next_row(ObDatumRow *&row)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
    STORAGE_LOG(WARN, "ObValueRowIterator is not initialized", K(ret));
  } else if (cur_idx_ < rows_.count()) {
    row = rows_.at(cur_idx_++);
  } else {
    ret = OB_ITER_END;
  }
  return ret;
}

void ObValueRowIterator::reset()
{
  rows_.reset();
  allocator_.reset();
  is_inited_ = false;
  cur_idx_ = 0;
}

} // end namespace storage
} // end namespace oceanbase
