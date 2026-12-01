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

#define USING_LOG_PREFIX SQL_DAS
#include "sql/das/ob_das_lock_op.h"
#include "data_plane/transaction/ob_tx_control.h"
#include "share/rc/ob_server_runtime.h"
#include "sql/engine/dml/ob_dml_service.h"
namespace oceanbase
{
using namespace common;
using namespace storage;
namespace sql
{
ObDASLockOp::ObDASLockOp(ObIAllocator &op_alloc)
  : ObIDASTaskOp(op_alloc),
    lock_ctdef_(nullptr),
    lock_rtdef_(nullptr),
    lock_buffer_(),
    affected_rows_(0)
{
}

int ObDASLockOp::open_op()
{
  int ret = OB_SUCCESS;
  int64_t affected_rows = 0;

  ObDASDMLIterator dml_iter(
      lock_ctdef_, lock_buffer_, op_alloc_, srs_provider_,
      lob_read_options_);
  if (local_write_ == nullptr) {
    return OB_STATE_NOT_MATCH;
  }
  blocksstable::ObDatumRow *rows = nullptr;
  int64_t count = 0;
  while (OB_SUCC(ret)) {
    if (OB_FAIL(dml_iter.get_next_rows(rows, count))) {
    } else if (OB_FAIL(local_write_->write_rows(data_plane::LocalWriteMode::LOCK, tablet_id_,
        data_plane::LocalWriteSchema::from(lock_ctdef_->table_param_.get_data_table()), *snapshot_, lock_rtdef_->timeout_ts_,
            lock_ctdef_->table_param_.get_col_descs(),
        lock_ctdef_->rowkey_cnt_, rows, count, nullptr, lock_rtdef_->for_upd_wait_time_))) {
    } else {
      affected_rows += count;
    }
  }
  if (ret == OB_ITER_END) {
    affected_rows_ = affected_rows;
    ret = OB_SUCCESS;
  }
  return ret;
}

int ObDASLockOp::release_op()
{
  int ret = OB_SUCCESS;
  return ret;
}

int ObDASLockOp::record_task_result_to_rtdef()
{
  int ret = OB_SUCCESS;
  lock_rtdef_->affected_rows_ += affected_rows_;
  return ret;
}

int ObDASLockOp::init_task_info(uint32_t row_extend_size)
{
  int ret = OB_SUCCESS;
  if (!lock_buffer_.is_inited()
      && OB_FAIL(lock_buffer_.init(CURRENT_CONTEXT->get_allocator(),
                                   row_extend_size,
                                   "DASLockBuffer"))) {
  }
  return ret;
}

int ObDASLockOp::write_row(const ExprFixedArray &row,
                           ObEvalCtx &eval_ctx,
                           ObChunkDatumStore::StoredRow *&stored_row)
{
  int ret = OB_SUCCESS;
  if (!lock_buffer_.is_inited()) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(lock_buffer_.add_row(row, &eval_ctx, stored_row, true))) {
  }
  return ret;
}

}  // namespace sql
}  // namespace oceanbase
