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

#include "common/ob_simple_iterator.h"
#include "lib/utility/ob_mod_define.h"
#include "share/transaction/ob_tx_id.h"

namespace oceanbase
{
namespace transaction
{

struct ObTxStat
{
  ObTransID tx_id_;
  int64_t session_id_ = 0;
  bool has_write_state_ = false;
  bool explicit_start_ = false;
  bool read_only_ = false;
  bool has_read_version_ = false;
  uint64_t read_version_ = 0;
  int64_t last_op_sn_ = 0;

  TO_STRING_KV(K_(tx_id), K_(session_id), K_(has_write_state), K_(explicit_start),
               K_(read_only), K_(has_read_version), K_(read_version), K_(last_op_sn));
};

using ObTxStatIterator = common::ObSimpleIterator<ObTxStat,
    common::ObModIds::OB_TRANS_VIRTUAL_TABLE_TRANS_STAT, 16>;

} // transaction

namespace data_plane
{
int iterate_local_observer_tx_stat(transaction::ObTxStatIterator &iter);
}

} // oceanbase
#endif // OCEANABAE_TRANSACTION_OB_TX_STAT_
