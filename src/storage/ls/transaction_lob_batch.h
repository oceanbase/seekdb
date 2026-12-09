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

#include <functional>
#include "data_plane/transaction/ob_tx_control.h"
#include "storage/ls/transaction_row_batch.h"

namespace oceanbase::storage
{
class TransactionLobBatch
{
public:
  using StagePiece = std::function<int(const TransactionRowBatch &)>;

  TransactionLobBatch(common::ObTabletID tablet, data_plane::LocalWriteSchema schema,
                      const transaction::ObTxReadSnapshot &snapshot, int64_t deadline);
  TransactionLobBatch(common::ObTabletID tablet, common::ObTabletID meta_tablet,
                      int64_t inrow_threshold, int64_t deadline);
  int prepare(int64_t index, data_plane::LocalWriteMode mode,
              const common::ObIArray<share::schema::ObColDesc> &columns, int64_t key_count,
              const blocksstable::ObDatumRow *old_row, const blocksstable::ObDatumRow *&row,
              blocksstable::ObDatumRow &replacement, const StagePiece &stage_piece = {});
  int prepare_backfill(const common::ObIArray<share::schema::ObColDesc> &columns, int64_t key_count,
                       const blocksstable::ObDatumRow *&row, blocksstable::ObDatumRow &replacement,
                       const StagePiece &stage_piece);
  static bool writes_column(data_plane::LocalWriteMode mode, data_plane::LocalWriteSchema schema,
                            const share::schema::ObColDesc &column);
  void keep_applied(int64_t count);
  const TransactionRowBatch &added() const { return added_; }
  const TransactionRowBatch &erased() const { return erased_; }
  transaction::transaction_rs::WriteTarget target() const { return {meta_tablet_.id(), 0}; }

private:
  int init_meta();
  int store(const share::schema::ObColDesc &column, blocksstable::ObStorageDatum &datum,
            const StagePiece &stage_piece);
  int erase(const common::ObString &disk);
  struct Counts { int64_t owner; int64_t added; int64_t erased; };
  common::ObTabletID tablet_;
  data_plane::LocalWriteSchema schema_;
  const transaction::ObTxReadSnapshot *snapshot_ = nullptr;
  const int64_t inrow_threshold_;
  int64_t deadline_;
  common::ObTabletID meta_tablet_;
  common::ObSEArray<share::schema::ObColDesc, 8> columns_;
  TransactionRowBatch added_;
  TransactionRowBatch erased_;
  common::ObSEArray<Counts, 8> counts_;
  common::ObArenaAllocator arena_;
};
}
