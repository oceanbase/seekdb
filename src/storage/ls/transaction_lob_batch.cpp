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
#include "storage/ls/transaction_lob_batch.h"
#include "storage/lob/ob_lob_manager.h"
#include "storage/lob/ob_lob_persistent_adaptor.h"
#include "storage/lob/ob_lob_persistent_iterator.h"
#include "storage/blocksstable/ob_datum_rowkey.h"
#include "storage/ob_tablet_autoincrement_service.h"
#include "share/schema/ob_schema_runtime_service.h"
#include "share/rc/ob_server_runtime.h"

namespace oceanbase::storage
{
using namespace common;
using namespace blocksstable;
using namespace share;
using namespace data_plane;
using schema::ObColDesc;

TransactionLobBatch::TransactionLobBatch(ObTabletID tablet, LocalWriteSchema schema,
    const transaction::ObTxReadSnapshot &snapshot, int64_t deadline)
  : tablet_(tablet), schema_(schema), snapshot_(&snapshot),
    inrow_threshold_(schema.dml_table.get_lob_inrow_threshold()), deadline_(deadline),
    added_(columns_, 2, TransactionRowBatch::WriteKind::Insert, false, -1, {}),
    erased_(columns_, 2, TransactionRowBatch::WriteKind::Delete, false, -1, {}),
    arena_("TxnLobRows")
{}

TransactionLobBatch::TransactionLobBatch(ObTabletID tablet, ObTabletID meta_tablet,
    int64_t inrow_threshold, int64_t deadline)
  : tablet_(tablet), schema_{}, inrow_threshold_(inrow_threshold), deadline_(deadline), meta_tablet_(meta_tablet),
    added_(columns_, 2, TransactionRowBatch::WriteKind::Insert, false, -1, {}),
    erased_(columns_, 2, TransactionRowBatch::WriteKind::Delete, false, -1, {}),
    arena_("TxnLobRows")
{}

int TransactionLobBatch::init_meta()
{
  if (!columns_.empty()) return OB_SUCCESS;
  int ret = OB_SUCCESS;
  ObLobAccessParam param;
  param.tablet_id_ = tablet_;
  param.timeout_ = deadline_;
  ObPersistentLobApator adaptor;
  HEAP_VAR(schema::ObTableSchema, meta_schema, &arena_) {
    if (!meta_tablet_.is_valid()) {
      if (OB_ISNULL(snapshot_)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(param.snapshot_.assign(*snapshot_))) {
      } else if (OB_FAIL(adaptor.prepare_lob_tablet_id(param))) {
      } else {
        meta_tablet_ = param.lob_meta_tablet_id_;
      }
    }
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(ObInnerTableSchema::all_column_aux_lob_meta_schema(meta_schema))) {
    } else if (OB_FAIL(meta_schema.get_column_ids(columns_, true))) {
    }
  }
  return ret;
}

int TransactionLobBatch::store(const ObColDesc &column, ObStorageDatum &datum, const StagePiece &stage_piece)
{
  int ret = OB_SUCCESS;
  uint64_t id = 0;
  ObTabletCacheInterval interval;
  ObLobStorageParam storage;
  storage.inrow_threshold_ = inrow_threshold_;
  ObArenaAllocator scratch("TxnLobChunk");
  ObLobMetaWriteIter iter(&scratch, ObLobMetaUtil::LOB_OPER_PIECE_DATA_SIZE);
  ObDatumRow meta_row;
  if (OB_FAIL(ObTabletAutoincrementService::get_instance().get_autoinc_seq(meta_tablet_, id,
              ObTabletAutoincrementService::LOB_CACHE_SIZE))) {
  } else if (FALSE_IT(interval.set(id, id))) {
  } else if (OB_FAIL(ObInsertLobColumnHelper::insert_lob_column(arena_, scratch, interval,
            tablet_, meta_tablet_, column.col_type_.get_type(), column.col_type_.get_collation_type(),
            storage, datum, deadline_, datum.has_lob_header(), iter))) {
  } else if (OB_FAIL(meta_row.init(ObLobMetaUtil::LOB_META_COLUMN_CNT))) {
  } else {
    datum.set_has_lob_header();
    ObLobMetaWriteResult piece;
    while (OB_SUCC(ret) && OB_SUCC(iter.get_next_row(piece))) {
      ObPersistentLobApator::set_lob_meta_row(meta_row, piece.info_);
      ret = added_.append(meta_row, nullptr, deadline_);
      if (OB_SUCC(ret) && stage_piece) {
        ret = stage_piece(added_);
        added_.reuse();
      }
    }
    if (ret == OB_ITER_END) ret = OB_SUCCESS;
  }
  return ret;
}

int TransactionLobBatch::erase(const ObString &disk)
{
  int ret = OB_SUCCESS;
  ObLobLocatorV2 locator(disk);
  ObLobAccessParam param;
  ObArenaAllocator scratch("TxnLobErase");
  param.tablet_id_ = tablet_;
  param.timeout_ = deadline_;
  param.allocator_ = &scratch;
  param.coll_type_ = CS_TYPE_BINARY;
  ObLobMetaIterator *pieces = nullptr;
  ObPersistentLobApator adaptor;
  ObDatumRow row;
  if (OB_FAIL(param.set_lob_locator(&locator))) {
  } else if (OB_FAIL(locator.get_lob_data_byte_len(param.byte_size_))) {
  } else if (OB_ISNULL(snapshot_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(param.snapshot_.assign(*snapshot_))) {
  } else if (OB_FAIL(row.init(ObLobMetaUtil::LOB_META_COLUMN_CNT))) {
  } else if (OB_FAIL(adaptor.scan_lob_meta(param, pieces))) {
  } else {
    ObLobMetaInfo piece;
    while (OB_SUCC(ret) && OB_SUCC(pieces->get_next_row(piece))) {
      ObPersistentLobApator::set_lob_meta_row(row, piece);
      ret = erased_.append(row, nullptr, deadline_);
    }
    if (ret == OB_ITER_END) ret = OB_SUCCESS;
    adaptor.revert_scan_iter(pieces);
  }
  return ret;
}

bool TransactionLobBatch::writes_column(LocalWriteMode mode, LocalWriteSchema schema, const ObColDesc &column)
{
  return column.col_type_.is_lob_storage()
      && (mode != LocalWriteMode::UPDATE || schema.updated_column_ids == nullptr
          || has_exist_in_array(*schema.updated_column_ids, static_cast<uint64_t>(column.col_id_)));
}

int TransactionLobBatch::prepare(int64_t index, LocalWriteMode mode, const ObIArray<ObColDesc> &columns,
    int64_t key_count, const ObDatumRow *old_row, const ObDatumRow *&row, ObDatumRow &replacement,
    const StagePiece &stage_piece)
{
  const int64_t initial_added = added_.count();
  const int64_t initial_erased = erased_.count();
  const ObDatumRow *before = mode == LocalWriteMode::DELETE ? row : old_row;
  int ret = OB_SUCCESS;
  for (int64_t i = key_count; OB_SUCC(ret) && i < columns.count(); ++i) {
    const ObColDesc &column = columns.at(i);
    if (!writes_column(mode, schema_, column)) continue;
    if (before != nullptr && i < before->count_) {
      const ObString disk = TransactionRowBatch::outrow_locator(before->storage_datums_[i]);
      if (!disk.empty()) {
        if (OB_FAIL(init_meta())) break;
        if (OB_FAIL(erase(disk))) break;
      }
    }
    if (mode == LocalWriteMode::DELETE || i >= row->count_) continue;
    const auto &datum = row->storage_datums_[i];
    if (datum.is_null() || datum.is_nop()) continue;
    const ObString input = datum.get_string();
    ObLobLocatorV2 loc(input, datum.has_lob_header());
    int64_t length = 0;
    if (OB_FAIL(loc.get_lob_data_byte_len(length))) break;
    if (length <= inrow_threshold_ && TransactionRowBatch::outrow_locator(datum).empty()) continue;
    if (OB_FAIL(init_meta())) break;
    if (row != &replacement) {
      if (OB_FAIL(replacement.init(row->count_))) break;
      if (OB_FAIL(replacement.copy_attributes_except_datums(*row))) break;
      for (int64_t f = 0; f < row->count_; ++f) replacement.storage_datums_[f] = row->storage_datums_[f];
      row = &replacement;
    }
    ret = store(column, replacement.storage_datums_[i], stage_piece);
  }
  if (OB_SUCC(ret) && (added_.count() != initial_added || erased_.count() != initial_erased)) {
    ret = counts_.push_back({index, added_.count(), erased_.count()});
  }
  return ret;
}

int TransactionLobBatch::prepare_backfill(const ObIArray<ObColDesc> &columns, int64_t key_count,
    const ObDatumRow *&row, ObDatumRow &replacement, const StagePiece &stage_piece)
{
  arena_.reuse();
  return prepare(0, LocalWriteMode::INSERT, columns, key_count, nullptr, row, replacement, stage_piece);
}

void TransactionLobBatch::keep_applied(int64_t count)
{
  while (!counts_.empty() && counts_.at(counts_.count()-1).owner >= count) counts_.pop_back();
  const auto applied = counts_.empty() ? Counts{} : counts_.at(counts_.count()-1);
  added_.keep_prefix(applied.added);
  erased_.keep_prefix(applied.erased);
}
}
