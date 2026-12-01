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

#ifndef OCEANBASE_TRANSACTION_OB_TX_STAT_
#define OCEANBASE_TRANSACTION_OB_TX_STAT_

#include "ob_transaction_types.h"
#include <inttypes.h>
#include "common/ob_range.h"
#include "common/ob_simple_iterator.h"
#include "lib/utility/ob_print_utils.h"

namespace oceanbase
{
namespace memtable
{
struct ObTxCallbackListStat
{
  int id_;
  share::SCN sync_scn_;
  int length_;
  int logged_;
  int removed_;
  int branch_removed_;
  void reset() {}
  DECLARE_TO_STRING
  {
    int64_t pos = 0;
    BUF_PRINTF("[%d,%d,%d,%d,%d,%" PRId64 "]",
               id_,
               length_,
               logged_,
               removed_,
               branch_removed_,
               (sync_scn_.is_valid() ? sync_scn_.get_val_for_inner_table_field() : 0));
    return pos;
  }
};

} // memtable namespace

namespace transaction
{

struct ObTxStat
{
  ObTxStat() { reset(); }
  ~ObTxStat() { }
  void reset();
  int init(const common::ObAddr &addr, const ObTransID &tx_id,  const bool has_decided,
           const bool has_write_state,
           const int64_t tx_ctx_create_time, const int64_t tx_expired_time,
           const int64_t ref_cnt, const int64_t last_op_sn,
           const int64_t pending_write, const int64_t state,
           const int64_t part_tx_action,
           const void* const tx_ctx_addr,
           const int64_t pending_log_size, const int64_t flushed_log_size,
           const int64_t session_id,
           const bool is_exiting,
           const int64_t last_request_ts,
           share::SCN start_scn, share::SCN end_scn, share::SCN rec_scn,
           const int busy_cbs_cnt,
           int replay_completeness,
           share::SCN serial_final_scn);
  TO_STRING_KV(K_(addr), K_(tx_id),
               K_(has_decided), K_(has_write_state),
               K_(tx_ctx_create_time), K_(tx_expired_time), K_(ref_cnt),
               K_(last_op_sn), K_(pending_write), K_(state),
               KP_(tx_ctx_addr),
               K_(pending_log_size), K_(flushed_log_size),
               K_(session_id),
               K_(is_exiting), K_(last_request_ts),
               K_(start_scn), K_(end_scn), K_(rec_scn),
               K_(busy_cbs_cnt),
               K_(serial_final_scn),
               K_(replay_completeness),
               K_(callback_list_stats));
public:
  bool is_inited_;
  common::ObAddr addr_;
  ObTransID tx_id_;
  bool has_decided_;
  bool has_write_state_;
  bool explicit_start_;
  bool read_only_;
  bool has_read_version_;
  uint64_t read_version_;
  int64_t tx_ctx_create_time_;
  int64_t tx_expired_time_;
  int64_t ref_cnt_;
  int64_t last_op_sn_;
  int64_t pending_write_;
  int64_t state_;
  int64_t part_tx_action_;
  const void *tx_ctx_addr_;
  int64_t pending_log_size_;
  int64_t flushed_log_size_;
  int64_t session_id_;
  bool is_exiting_;
  int64_t last_request_ts_;
  share::SCN start_scn_;
  share::SCN end_scn_;
  share::SCN rec_scn_;
  int busy_cbs_cnt_;
  int replay_completeness_;
  share::SCN serial_final_scn_;
  ObSEArray<memtable::ObTxCallbackListStat, 1> callback_list_stats_;
  struct CLStatsDisplay {
    CLStatsDisplay(ObSEArray<memtable::ObTxCallbackListStat, 1> &stats): stats_(stats) {}
    ObSEArray<memtable::ObTxCallbackListStat, 1> &stats_;
    DECLARE_TO_STRING
    {
      int64_t pos = 0;
      if (stats_.count() > 0) {
        J_ARRAY_START();
        BUF_PRINTF("\"id, length, logged, removed, branch_removed, sync_scn\"");
        for (int i =0; i < stats_.count(); i++) {
          if (stats_.at(i).id_ >= 0) {
            J_COMMA();
            BUF_PRINTO(stats_.at(i));
          }
        }
        J_ARRAY_END();
      }
      return pos;
    }
  };
  CLStatsDisplay get_callback_list_stats_displayer()
  {
    return CLStatsDisplay(callback_list_stats_);
  }
};

using ObTxStatIterator = common::ObSimpleIterator<ObTxStat,
    ObModIds::OB_TRANS_VIRTUAL_TABLE_TRANS_STAT, 16>;

} // transaction

namespace data_plane
{
int iterate_local_observer_tx_stat(transaction::ObTxStatIterator &iter);
}

} // oceanbase
#endif // OCEANABAE_TRANSACTION_OB_TX_STAT_
