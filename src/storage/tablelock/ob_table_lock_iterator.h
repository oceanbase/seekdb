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

#ifndef OCEANBASE_STORAGE_OB_TABLE_LOCK_ITERATOR
#define OCEANBASE_STORAGE_OB_TABLE_LOCK_ITERATOR

#include "storage/memtable/ob_memtable_iterator.h"
#include "storage/tx/ob_trans_define.h"
#include "storage/tx_table/tx_table_local_buffer.h"

namespace oceanbase
{

namespace transaction
{
namespace tablelock
{
class ObLockMemtable;
struct ObTableLockOp;
}  // namespace tablelock
}  // namespace transaction

namespace storage
{

struct ObTableLockBuffer : public LocalBuffer
{
  ObTableLockBuffer(common::ObIAllocator &allocator) : LocalBuffer(allocator) {}
  OB_INLINE int reserve(const int64_t buf_len)
  {
    const int ret = reserve_buffer(buf_len);
    if (OB_INVALID_ARGUMENT == ret) {
      STORAGE_LOG(WARN, "Invalid argument to reserve local buffer", K(buf_len));
    } else if (OB_ALLOCATE_MEMORY_FAILED == ret) {
      STORAGE_LOG(WARN, "Failed to alloc memory", K(ret), K(buf_len));
    }
    return ret;
  }
};

static const int64_t TABLE_LOCK_KEY_COLUMN = 0;
static const int64_t TABLE_LOCK_VAL_COLUMN = 3;

/**
 * @brief Using for dump table lock memtable
 */
class ObTableLockScanIterator : public memtable::ObIMemtableIterator
{
public:
  ObTableLockScanIterator()
    : allocator_(), row_(), buf_(allocator_), idx_(0), table_lock_store_info_(), is_inited_(false)
  {}

  ~ObTableLockScanIterator() {}

  virtual int init(ObLockMemtable *lock_memtable_);

  virtual int inner_get_next_row(const blocksstable::ObDatumRow *&row);
  virtual void reset();
  virtual void reuse();

private:
  const static int64_t TABLE_LOCK_BUF_LENGTH = 1000;
  const static int64_t TABLE_LOCK_ARRAY_LENGTH = 20;
  const static int64_t COLUMN_CNT = 4;

  ObArenaAllocator allocator_;
  blocksstable::ObDatumRow row_;
  ObTableLockBuffer buf_;
  int64_t idx_;
  ObSEArray<oceanbase::transaction::tablelock::ObTableLockOp, TABLE_LOCK_ARRAY_LENGTH> table_lock_store_info_;
  bool is_inited_;
};

}  // namespace storage

}  // namespace oceanbase

#endif
