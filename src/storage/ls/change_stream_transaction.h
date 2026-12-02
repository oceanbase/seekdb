/*
 * Copyright (c) 2026 OceanBase.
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

#include <memory>

#include "data_plane/transaction/ob_tx_control.h"

namespace oceanbase::transaction::transaction_rs
{
struct ChangeBatchCheckpointHandle;
struct LoadedChangePosition;
}

namespace oceanbase::data_plane
{

class IChangeStreamTransaction : public ILocalWritableTransaction
{
public:
  virtual int commit_change_batch(
      const common::ObTabletID &tablet, const common::ObString &key,
      const transaction::transaction_rs::ChangeBatchCheckpointHandle &checkpoint,
      const transaction::transaction_rs::LoadedChangePosition &expected) = 0;
};

int begin_change_stream_transaction(int64_t deadline_us, transaction::ObTxReadSnapshot &snapshot,
                                    ILocalStatementWriter *&writer,
                                    std::unique_ptr<IChangeStreamTransaction> &tx);

}
