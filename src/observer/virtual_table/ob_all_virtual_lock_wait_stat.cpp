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

#include "observer/virtual_table/ob_all_virtual_lock_wait_stat.h"
#include "share/rc/ob_server_runtime.h"

#include "storage/memtable/ob_lock_wait_mgr.h"
#include "observer/ob_server_utils.h"

using namespace oceanbase::rpc;
using namespace oceanbase::common;
using namespace oceanbase::memtable;
using namespace oceanbase::storage;
namespace oceanbase
{
namespace observer
{

void ObAllVirtualLockWaitStat::reset()
{
  rowkey_[0] = '\0';
  start_to_read_ = false;
  ObVirtualTableScannerIterator::reset();
}

int ObAllVirtualLockWaitStat::inner_get_next_row(ObNewRow *&row)
{
  int ret = OB_SUCCESS;
  auto *manager = ::oceanbase::share::server_service<ObLockWaitMgr>();
  if (OB_ISNULL(manager)) {
    ret = OB_NOT_INIT;
  } else if (!manager->next(cur_node_, !start_to_read_)) {
    ret = OB_ITER_END;
  } else {
    start_to_read_ = true;
    const int64_t col_count = output_column_ids_.count();
    for (int64_t i = 0; OB_SUCC(ret) && i < col_count; ++i) {
      uint64_t col_id = output_column_ids_.at(i);
      switch (col_id) {
        case TABLET_ID:
          cur_row_.cells_[i].set_int(cur_node_.tablet_id_);
          break;
        case ROWKEY:
          {
            snprintf(rowkey_, sizeof(rowkey_), "%s", cur_node_.key_);
            cur_row_.cells_[i].set_varchar(rowkey_);
            cur_row_.cells_[i].set_collation_type(ObCharset::get_default_collation(ObCharset::get_default_charset()));
            break;
          }
        case ADDR:
          cur_row_.cells_[i].set_uint64((uint64_t)cur_node_.addr_);
          break;
        case NEED_WAIT:
          cur_row_.cells_[i].set_bool(cur_node_.need_wait_);
          break;
        case RECV_TS:
          cur_row_.cells_[i].set_int(cur_node_.recv_ts_);
          break;
        case LOCK_TS:
          cur_row_.cells_[i].set_int(cur_node_.lock_ts_);
          break;
        case ABS_TIMEOUT:
          cur_row_.cells_[i].set_int(cur_node_.abs_timeout_);
          break;
        case TRY_LOCK_TIMES:
          cur_row_.cells_[i].set_int(cur_node_.try_lock_times_);
          break;
        case TIME_AFTER_RECV:
          {
            int64_t cur_ts = ObTimeUtility::current_time();
            cur_row_.cells_[i].set_int(cur_ts - cur_node_.recv_ts_);
            break;
          }
        case SESSION_ID:
          {
            cur_row_.cells_[i].set_int(cur_node_.sessid_);
            break;
          }
        case BLOCK_SESSION_ID:
          cur_row_.cells_[i].set_int(cur_node_.block_sessid_);
          break;
        case TYPE:
          // Native row conflicts are tracked by the blocking transaction.
          cur_row_.cells_[i].set_int(2);
          break;
        case LMODE:
          cur_row_.cells_[i].set_null();
          break;
        case LAST_COMPACT_CNT:
          cur_row_.cells_[i].set_int(cur_node_.last_compact_cnt_);
          break;
        case TOTAL_UPDATE_CNT:
          cur_row_.cells_[i].set_int(cur_node_.total_update_cnt_);
          break;
        case TRANS_ID:
          cur_row_.cells_[i].set_int(cur_node_.tx_id_);
          break;
        case HOLDER_TRANS_ID:
          cur_row_.cells_[i].set_int(cur_node_.holder_tx_id_);
          break;
        case HOLDER_SESSION_ID:
          cur_row_.cells_[i].set_int(cur_node_.holder_sessid_);
          break;
        default:
          ret = OB_ERR_UNEXPECTED;
          SERVER_LOG(WARN, "invalid col_id", K(ret), K(col_id));
          break;
      }
    }
    if (OB_SUCC(ret)) {
      row = &cur_row_;
    }
  }
  return ret;
}

}/* ns observer*/
}/* ns oceanbase */
