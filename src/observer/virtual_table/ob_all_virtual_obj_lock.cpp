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

#include "observer/virtual_table/ob_all_virtual_obj_lock.h"
#include "data_plane/transaction/ob_tx_control.h"
#include <cinttypes>

using namespace oceanbase::common;
namespace oceanbase
{
namespace observer
{

void ObAllVirtualObjLock::reset()
{
  native_locks_.reset();
  native_lock_index_ = 0;
  ObVirtualTableScannerIterator::reset();
}

int ObAllVirtualObjLock::prepare_start_to_read()
{
  int ret = data_plane::collect_local_object_locks(native_locks_);
  if (OB_SUCC(ret)) {
    start_to_read_ = true;
  }
  return ret;
}

int ObAllVirtualObjLock::inner_get_next_row(ObNewRow *&row)
{
  int ret = OB_SUCCESS;
  if (!start_to_read_ && OB_FAIL(prepare_start_to_read())) {
    SERVER_LOG(WARN, "prepare start to read failed", K(ret));
  } else if (native_lock_index_ == native_locks_.count()) {
    ret = OB_ITER_END;
  } else {
    const auto &lock_op = native_locks_.at(native_lock_index_++);
    const bool durable = lock_op.op_type_ == transaction::tablelock::OUT_TRANS_LOCK;
    const int64_t col_count = output_column_ids_.count();
    for (int64_t i = 0; OB_SUCC(ret) && i < col_count; ++i) {
      uint64_t col_id = output_column_ids_.at(i);
      switch (col_id) {
        case LOCK_ID: {
          lock_op.lock_id_.to_string(lock_id_buf_, sizeof(lock_id_buf_));
          lock_id_buf_[MAX_LOCK_ID_BUF_LENGTH - 1] = '\0';
          cur_row_.cells_[i].set_varchar(lock_id_buf_);
          cur_row_.cells_[i].set_collation_type(ObCharset::get_default_collation(ObCharset::get_default_charset()));
          break;
        }
        case LOCK_MODE: {
          if (OB_FAIL(transaction::tablelock::lock_mode_to_string(lock_op.lock_mode_,
                                          lock_mode_buf_,
                                          sizeof(lock_mode_buf_)))) {
          } else {
            lock_mode_buf_[MAX_LOCK_MODE_BUF_LENGTH - 1] = '\0';
            cur_row_.cells_[i].set_varchar(lock_mode_buf_);
            cur_row_.cells_[i].set_collation_type(ObCharset::get_default_collation(ObCharset::get_default_charset()));
          }
          break;
        }
        case OWNER_ID:
          if (durable) {
            cur_row_.cells_[i].set_int(lock_op.owner_id_.id());
          } else {
            cur_row_.cells_[i].set_null();
          }
          break;
        case CREATE_TRANS_ID:
          cur_row_.cells_[i].set_int(lock_op.create_trans_id_.get_id());
          break;
        case OP_TYPE: {
          if (OB_FAIL(lock_op_type_to_string(lock_op.op_type_,
                                             lock_op_type_buf_,
                                             sizeof(lock_op_type_buf_)))) {
          } else {
            lock_op_type_buf_[MAX_LOCK_OP_TYPE_BUF_LENGTH - 1] = '\0';
            cur_row_.cells_[i].set_varchar(lock_op_type_buf_);
            cur_row_.cells_[i].set_collation_type(ObCharset::get_default_collation(ObCharset::get_default_charset()));
          }
          break;
        }
        case OP_STATUS: {
          if (OB_FAIL(lock_op_status_to_string(lock_op.lock_op_status_,
                                               lock_op_status_buf_,
                                               sizeof(lock_op_status_buf_)))) {
          } else {
            lock_op_status_buf_[MAX_LOCK_OP_STATUS_BUF_LENGTH - 1] = '\0';
            cur_row_.cells_[i].set_varchar(lock_op_status_buf_);
            cur_row_.cells_[i].set_collation_type(ObCharset::get_default_collation(ObCharset::get_default_charset()));
          }
          break;
        }
        case TRANS_VERSION: {
          if (durable) {
            cur_row_.cells_[i].set_uint64(lock_op.commit_version_.get_val_for_inner_table_field());
          } else {
            cur_row_.cells_[i].set_null();
          }
          break;
        }
        case CREATE_TIMESTAMP: {
          if (durable) {
            cur_row_.cells_[i].set_int(lock_op.create_timestamp_);
          } else {
            cur_row_.cells_[i].set_null();
          }
          break;
        }
        case TIME_AFTER_CREATE: {
          if (durable) {
            cur_row_.cells_[i].set_int(ObTimeUtility::current_time() - lock_op.create_timestamp_);
          } else {
            cur_row_.cells_[i].set_null();
          }
          break;
        }
        case OBJ_TYPE: {
          if (OB_FAIL(lock_obj_type_to_string(lock_op.lock_id_.obj_type_,
                                              lock_obj_type_buf_,
                                              sizeof(lock_obj_type_buf_)))) {
          } else {
            lock_obj_type_buf_[MAX_LOCK_OBJ_TYPE_BUF_LENGTH - 1] = '\0';
            cur_row_.cells_[i].set_varchar(lock_obj_type_buf_);
            cur_row_.cells_[i].set_collation_type(ObCharset::get_default_collation(ObCharset::get_default_charset()));
          }
          break;
        }
        case OBJ_ID: {
          cur_row_.cells_[i].set_int(lock_op.lock_id_.obj_id_);
          break;
        }
        case OWNER_TYPE: {
          if (durable) {
            cur_row_.cells_[i].set_int(lock_op.owner_id_.type());
          } else {
            cur_row_.cells_[i].set_null();
          }
          break;
        }
        case CREATE_SCHEMA_VERSION:
        case EXTRA_INFO:
        case PRIORITY:
        case WAIT_SEQ:
          // The lock directory doesn't retain wait-queue or schema diagnostics.
          cur_row_.cells_[i].set_null();
          break;
        default:
          ret = OB_ERR_UNEXPECTED;
          SERVER_LOG(WARN, "invalid col_id", K(ret), K(col_id));
          break;
      }
    }
  }
  if (OB_SUCC(ret)) {
    row = &cur_row_;
  }

  return ret;
}

}  // namespace observer
}  // namespace oceanbase
