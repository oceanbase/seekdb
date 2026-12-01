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

#ifndef OB_ALL_VIRTUAL_OB_OBJ_LOCK_H_
#define OB_ALL_VIRTUAL_OB_OBJ_LOCK_H_

#include "storage/tablelock/ob_table_lock_common.h"
#include "observer/virtual_table/ob_virtual_table_scanner_iterator.h"

namespace oceanbase
{
namespace observer
{

class ObAllVirtualObjLock : public common::ObVirtualTableScannerIterator
{
public:
  ObAllVirtualObjLock() = default;
  int inner_get_next_row(common::ObNewRow *&row) override;
  void reset() override;
private:
  int prepare_start_to_read();

private:
  enum
  {
    LOCK_ID = OB_APP_MIN_COLUMN_ID,
    LOCK_MODE,
    OWNER_ID,
    CREATE_TRANS_ID,
    OP_TYPE,
    OP_STATUS,
    TRANS_VERSION,
    CREATE_TIMESTAMP,
    CREATE_SCHEMA_VERSION,
    EXTRA_INFO,
    TIME_AFTER_CREATE,
    OBJ_TYPE,
    OBJ_ID,
    OWNER_TYPE,
    PRIORITY,
    WAIT_SEQ
  };
private:
  common::ObSEArray<transaction::tablelock::ObTableLockOp, 16> native_locks_;
  int64_t native_lock_index_ = 0;
  char lock_id_buf_[common::MAX_LOCK_ID_BUF_LENGTH];
  char lock_mode_buf_[common::MAX_LOCK_MODE_BUF_LENGTH];
  char lock_obj_type_buf_[common::MAX_LOCK_OBJ_TYPE_BUF_LENGTH];
  char lock_op_type_buf_[common::MAX_LOCK_OP_TYPE_BUF_LENGTH];
  char lock_op_status_buf_[common::MAX_LOCK_OP_STATUS_BUF_LENGTH];
  char lock_op_extra_info_[common::MAX_LOCK_OP_EXTRA_INFO_LENGTH];
  char lock_op_priority_buf_[common::MAX_LOCK_OP_PRIORITY_BUF_LENGTH];
private:
  DISALLOW_COPY_AND_ASSIGN(ObAllVirtualObjLock);
};

} // observer
} // oceanbase
#endif
