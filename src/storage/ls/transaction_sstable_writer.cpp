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

#define USING_LOG_PREFIX STORAGE

#include "storage/ls/transaction_sstable_writer.h"
#include "rust/tablet_storage.h"

#include "common/ob_version_def.h"
#include "data_plane/lob/ob_lob_value.h"
#include "data_plane/transaction/ob_tx_read_snapshot.h"
#include "share/rc/ob_server_runtime.h"
#include "share/schema/ob_multi_version_schema_service.h"
#include "share/schema/ob_schema_runtime_service.h"
#include "storage/access/ob_multiple_get_merge.h"
#include "storage/blocksstable/index_block/ob_index_block_builder.h"
#include "storage/blocksstable/ob_macro_block_writer.h"
#include "storage/compaction/ob_medium_compaction_func.h"
#include "storage/ls/transaction_row_batch.h"
#include "storage/ob_storage_schema.h"
#include "storage/tablet/ob_tablet.h"
#include "storage/tablet/ob_tablet_create_delete_helper.h"

#include <memory>
#include <string_view>
#include <vector>

namespace oceanbase::storage
{
namespace
{
namespace native_tx = transaction::transaction_rs;
namespace tablet_rs = tablet_storage_rs;

int frozen_tablet_error(native_tx::Code code)
{
  using native_tx::Code;
  switch (code) {
    case Code::Ok: return OB_SUCCESS;
    case Code::ApplyPending: return OB_EAGAIN;
    case Code::Fenced:
    case Code::LocalAppendDisabled: return OB_NOT_MASTER;
    case Code::InvalidHandle:
    case Code::InvalidBatch:
    case Code::InvalidVersion: return OB_INVALID_ARGUMENT;
    case Code::PhysicalMergeRequired: return OB_NOT_SUPPORTED;
    case Code::WalError: return OB_IO_ERROR;
    default: return OB_ERR_UNEXPECTED;
  }
}

int resolve_frozen_schema(
    const ObStorageSchema &storage_schema,
    common::ObArenaAllocator &allocator,
    const share::schema::ObTableSchema *table,
    ObStorageSchema &updated_schema,
    const int64_t validated_physical_version)
{
  using namespace common;
  using namespace share::schema;
  int ret = OB_SUCCESS;
  if (table == nullptr || table->get_schema_version() < storage_schema.get_schema_version()
      || table->get_rowkey_column_num() != storage_schema.get_rowkey_column_num()) {
    ret = OB_NOT_SUPPORTED;
  } else if (storage_schema.get_schema_version() == 0 && is_inner_table(table->get_table_id())) {
    // Bootstrap creates these Tablets before their catalog schemas receive versions.
    // Use the pinned physical layout. The writer validates the logical projection against it.
    if (table->get_table_type() != storage_schema.get_table_type()
        || table->get_index_type() != storage_schema.get_index_type()) {
      ret = OB_NOT_SUPPORTED;
    }
  } else if (table->get_schema_version() > storage_schema.get_schema_version()) {
    if (validated_physical_version != 0) {
      return validated_physical_version == storage_schema.get_schema_version()
          ? updated_schema.init(allocator, *table) : OB_STATE_NOT_MATCH;
    }
    auto *runtime = share::server_service<ObSchemaRuntimeService>();
    auto *service = runtime == nullptr ? nullptr : runtime->get_schema_service();
    ObSchemaGetterGuard older_guard;
    const ObTableSchema *older = nullptr;
    const auto storage_version = storage_schema.get_schema_version();
    if (service == nullptr) {
      ret = OB_NOT_INIT;
    } else if (OB_FAIL(service->get_runtime_schema_guard(older_guard, storage_version))) {
    } else if (OB_FAIL(older_guard.get_table_schema(table->get_table_id(), older))) {
    } else if (older == nullptr || older->get_schema_version() != storage_version
        || table->get_column_count() < older->get_column_count()
        || table->get_table_type() != older->get_table_type()) {
      ret = OB_NOT_SUPPORTED;
    } else {
      // Existing SSTables require every stored column and key to keep its ordinal.
      for (int64_t i = 0; OB_SUCC(ret) && i < older->get_column_count(); ++i) {
        const auto *prev = *(older->column_begin() + i);
        const auto *next = *(table->column_begin() + i);
        // Virtual columns have no stored ordinal to preserve. A rebuilt
        // index can assign a new ID to a virtual column at the same position.
        if (prev != nullptr && next != nullptr
            && !prev->is_column_stored_in_sstable() && !next->is_column_stored_in_sstable()
            && prev->get_rowkey_position() == 0 && next->get_rowkey_position() == 0) {
          continue;
        }
        bool same_type = false;
        if (prev == nullptr || next == nullptr || prev->get_column_id() != next->get_column_id()
            || prev->get_rowkey_position() != next->get_rowkey_position()
            || prev->get_order_in_rowkey() != next->get_order_in_rowkey()
            || prev->is_column_stored_in_sstable() != next->is_column_stored_in_sstable()) {
          ret = OB_NOT_SUPPORTED;
        } else if (OB_FAIL(ObTableSchema::check_is_exactly_same_type(*prev, *next, same_type))) {
        } else if (!same_type && !ObTableSchema::preserves_column_storage_encoding(*prev, *next)) {
          ret = OB_NOT_SUPPORTED;
        }
      }
      if (OB_SUCC(ret)) {
        ret = updated_schema.init(allocator, *table);
      }
    }
  }
  return ret == OB_TABLE_IS_DELETED || ret == OB_ERR_SCHEMA_HISTORY_EMPTY ? OB_NOT_SUPPORTED : ret;
}

int build_logical_projection(
    const share::schema::ObTableSchema &table,
    const common::ObIArray<share::schema::ObColDesc> &physical_columns,
    common::ObIArray<share::schema::ObColDesc> &logical_columns)
{
  using namespace common;
  using namespace share::schema;
  int ret = OB_SUCCESS;
  // Physical column IDs are storage-schema ordinals. The catalog can move
  // rowkey columns within its column array when it reloads a table, including
  // index-organized tables with an implicit primary key. Match the shared
  // stored row order: rowkey, MVCC columns, then stored non-key columns.
  if (OB_FAIL(table.check_column_array_sorted_by_column_id(true /* skip_rowkey */))) {
  } else if (OB_FAIL(table.get_multi_version_column_descs(logical_columns))) {
  } else if (logical_columns.count() != physical_columns.count()) {
    ret = OB_NOT_SUPPORTED;
  } else {
    const int64_t rowkey_count = table.get_rowkey_column_num();
    for (int64_t i = 0; OB_SUCC(ret) && i < physical_columns.count(); ++i) {
      const auto &physical = physical_columns.at(i);
      const auto &logical = logical_columns.at(i);
      if (physical.col_type_.get_type() != logical.col_type_.get_type()
          || physical.col_type_.get_collation_type() != logical.col_type_.get_collation_type()
          || (i < rowkey_count && physical.col_order_ != logical.col_order_)
          || ((i == rowkey_count || i == rowkey_count + 1) && physical.col_id_ != logical.col_id_)) {
        ret = OB_NOT_SUPPORTED;
      }
    }
  }
  return ret;
}

int append_frozen_version(blocksstable::ObMacroBlockWriter &writer,
                          blocksstable::ObDatumRow &row, blocksstable::ObDatumRow *shadow,
                          const int64_t key_count,
                          const bool emit_shadow)
{
  int ret = OB_SUCCESS;
  if (emit_shadow) {
    // A complete shadow serves readers at the newest commit. A sparse
    // version below it still participates in reads at older snapshots.
    auto &image = shadow == nullptr ? row : *shadow;
    const int64_t sql_sequence_index = key_count + 1;
    if (!image.is_compacted_multi_version_row()) {
      ret = OB_INVALID_DATA;
    } else if (OB_FAIL(blocksstable::ObShadowRowUtil::make_shadow_row(sql_sequence_index, image))) {
    } else if (OB_FAIL(writer.append_row(image, nullptr))) {
    } else {
      row.mvcc_row_flag_.set_shadow_row(false);
      row.mvcc_row_flag_.set_first_multi_version_row(false);
      row.storage_datums_[sql_sequence_index].set_int(0);
    }
  }
  if (OB_SUCC(ret)) {
    ret = writer.append_row(row, nullptr);
  }
  return ret;
}

int read_frozen_predecessors(ObLS &ls,
                             const ObTabletHandle &pinned,
                             const int64_t deadline_us,
                             const uint64_t table_id,
                             const int64_t key_count,
                             const ObStorageSchema &schema,
                             const common::ObIArray<share::schema::ObColDesc> &columns,
                             native_tx::FrozenTabletHandle &frozen,
                             const tablet_rs::FrozenSstablePage &page,
                             common::ObIAllocator &allocator,
                             std::vector<std::unique_ptr<blocksstable::ObDatumRow>> &predecessors)
{
  using namespace common;
  using namespace blocksstable;
  if (page.predecessors.empty()) {
    return OB_SUCCESS;
  }

  int ret = OB_SUCCESS;
  ObArenaAllocator read_allocator("FreezeBaseRead");
  ObTableReadInfo read_info;
  ObSEArray<int32_t, 16> storage_indexes;
  int64_t stored_columns = 0;
  if (OB_FAIL(schema.get_store_column_count(stored_columns, true))) {
    return ret;
  }
  for (int64_t col = 0; OB_SUCC(ret) && col < columns.count(); ++col) {
    const int32_t index = col < key_count ? col : col < key_count + 2 ? -1 : col - 2;
    ret = storage_indexes.push_back(index);
  }
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(read_info.init(read_allocator, stored_columns, key_count, columns,
                                    &storage_indexes, nullptr, nullptr, true /* need_truncate_filter */))) {
  }
  if (OB_FAIL(ret)) {
    return ret;
  }

  predecessors.resize(page.rows.size());
  for (const auto &batch : page.predecessors) {
    const ::rust::Slice<const size_t> indices{
        page.indices.data() + batch.indices.offset, batch.indices.len};
    const uint64_t version = batch.version;
    if (OB_FAIL(ret)) {
      break;
    }
    ObArenaAllocator keys_allocator("FreezeBaseKeys");
    ObSEArray<ObDatumRowkey, 16> keys;
    ObDatumRow delta;
    for (const auto index : indices) {
      const auto payload = page.rows[index].payload;
      ObDatumRowkey key;
      ObDatumRowkey owned_key;
      if (OB_FAIL(TransactionRowBatch::decode_row_borrowed(
              {page.bytes.data() + payload.offset, payload.len}, columns, keys_allocator, delta))) {
      } else if (OB_FAIL(key.assign(delta.storage_datums_, key_count))) {
      } else if (OB_FAIL(key.deep_copy(owned_key, keys_allocator))) {
      } else if (OB_FAIL(keys.push_back(owned_key))) {
      }
      if (OB_FAIL(ret)) {
        break;
      }
    }
    transaction::ObTxReadSnapshot snapshot;
    PinnedSSTableReader reader;
    // The pinned root cannot contain the exported mutation. Its preceding
    // published pending row may already be visible at this same commit SCN.
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(data_plane::open_frozen_local_snapshot(frozen, version, snapshot))) {
    } else if (OB_FAIL(reader.open(pinned, ls, table_id, read_info, keys, snapshot, deadline_us))) {
    } else {
      for (size_t i = 0; OB_SUCC(ret) && i < indices.size(); ++i) {
        ObDatumRow *row = nullptr;
        if (OB_FAIL(reader.get_next_row(row))) {
          ret = OB_ITER_END == ret ? OB_INVALID_DATA : ret;
        } else if (row == nullptr || row->scan_index_ != static_cast<int64_t>(i)
                   || !row->row_flag_.is_exist_without_delete() || row->count_ != columns.count()) {
          // Missing and deleted predecessors cannot initialize a live update.
          ret = OB_INVALID_DATA;
        } else {
          auto predecessor = std::make_unique<ObDatumRow>();
          if (OB_FAIL(predecessor->init(columns.count()))) {
          } else if (OB_FAIL(predecessor->deep_copy(*row, allocator))) {
          } else {
            predecessors[indices[i]] = std::move(predecessor);
          }
        }
      }
    }
  }
  return ret;
}

int append_frozen_tablet_rows(ObLS &ls,
                              const ObTabletHandle &pinned,
                              const int64_t deadline_us,
                              const uint64_t table_id,
                              const int64_t key_count,
                              const ObStorageSchema &schema,
                              const common::ObIArray<share::schema::ObColDesc> &physical_columns,
                              const common::ObIArray<share::schema::ObColDesc> &columns,
                              const bool allow_null_keys,
                              native_tx::FrozenTabletHandle &frozen,
                              blocksstable::ObMacroBlockWriter &writer,
                              bool &has_rows)
{
  constexpr size_t MAX_ROWS = 256;
  constexpr size_t TARGET_BYTES = 1024 * 1024;
  common::ObArenaAllocator datum_allocator("FrozenRowDatum");
  blocksstable::ObDatumRow row;
  blocksstable::ObDatumRow shadow;
  common::ObArenaAllocator default_allocator("FrozenDefaults");
  blocksstable::ObDatumRow defaults;
  common::ObSqlString decoded_key;
  int ret = OB_SUCCESS;

  const auto decode_row = [&](const tablet_rs::FrozenSstablePage &page, const tablet_rs::ByteRange &payload,
                              const blocksstable::ObDatumRow *predecessor, const bool sparse,
                              const bool deleted, const std::string_view key, blocksstable::ObDatumRow &output) {
    int ret = OB_SUCCESS;
    if (OB_FAIL(TransactionRowBatch::decode_row(
            {page.bytes.data() + payload.offset, payload.len},
            columns, datum_allocator, output, true /* require_full_projection */))) {
      return ret;
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < columns.count(); ++i) {
      auto &datum = output.storage_datums_[i];
      if (i >= key_count + 2 && predecessor != nullptr && datum.is_nop()) {
        ret = datum.deep_copy(predecessor->storage_datums_[i], datum_allocator);
      }
      if (OB_FAIL(ret)) {
      } else if (i < key_count) {
        if (datum.is_ext() || (!allow_null_keys && datum.is_null())) {
          ret = OB_NOT_SUPPORTED;
        }
      } else if (i >= key_count + 2 && !deleted && !sparse && datum.is_nop()) {
        if (!defaults.is_valid()) {
          if (OB_FAIL(defaults.init(default_allocator, physical_columns.count()))) {
          } else if (OB_FAIL(schema.get_orig_default_row(physical_columns, true /* need_trim */, defaults))) {
          } else if (OB_FAIL(data_plane::fill_lob_header(default_allocator, physical_columns, defaults))) {
          }
        }
        if (OB_FAIL(ret)) {
        } else if (defaults.storage_datums_[i].is_nop()) {
          ret = OB_NOT_SUPPORTED;
        } else {
          datum = defaults.storage_datums_[i];
        }
      } else if (i >= key_count + 2 && deleted && !datum.is_nop()) {
        ret = OB_NOT_SUPPORTED;
      }
      if (OB_SUCC(ret) && datum.has_lob_header()) {
        datum.set_flag_none();
      }
    }
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(TransactionRowBatch::encode_key(output.storage_datums_, key_count, columns, decoded_key))) {
    } else if (key != std::string_view(decoded_key.ptr(), decoded_key.length())) {
      ret = OB_INVALID_ARGUMENT;
    }
    return ret;
  };

  while (OB_SUCC(ret)) {
    auto page = tablet_rs::next_frozen_sstable_page(frozen, MAX_ROWS, TARGET_BYTES);
    if (OB_FAIL(frozen_tablet_error(page.code))) {
    } else if (page.rows.empty()) {
      break;
    } else {
      common::ObArenaAllocator predecessor_allocator("FrozenBase");
      std::vector<std::unique_ptr<blocksstable::ObDatumRow>> predecessors;
      if (OB_FAIL(read_frozen_predecessors(ls, pinned, deadline_us, table_id, key_count,
                                          schema, columns, frozen, page,
                                          predecessor_allocator, predecessors))) {
        break;
      }
      for (size_t page_index = 0; OB_SUCC(ret) && page_index < page.rows.size(); ++page_index) {
        using tablet_rs::FrozenRowAction;
        const auto &entry = page.rows[page_index];
        const auto key = std::string_view(
            reinterpret_cast<const char *>(page.bytes.data() + entry.key.offset), entry.key.len);
        const bool deleted = entry.action == FrozenRowAction::Delete
            || entry.action == FrozenRowAction::DeleteWithoutCount;
        const bool has_shadow = entry.shadow.len != 0;
        row.reuse();
        shadow.reuse();
        datum_allocator.reuse();
        if (OB_FAIL(decode_row(page, entry.payload,
                               entry.needs_predecessor ? predecessors[page_index].get() : nullptr,
                               entry.sparse, deleted, key, row))) {
          break;
        } else if (has_shadow && OB_FAIL(decode_row(page, entry.shadow,
                       entry.shadow_needs_predecessor ? predecessors[page_index].get() : nullptr,
                       false, false, key, shadow))) {
          break;
        }
        row.storage_datums_[key_count].set_int(entry.physical_version);
        row.storage_datums_[key_count + 1].set_int(entry.physical_sequence);
        row.trans_id_ = entry.transaction;
        row.mvcc_row_flag_.set_uncommitted_row(entry.transaction != 0);
        // Microblock statistics charge only the first version of each key.
        const auto flag = deleted ? blocksstable::DF_DELETE
            : entry.action == FrozenRowAction::Insert ? blocksstable::DF_INSERT : blocksstable::DF_UPDATE;
        const auto flag_type = entry.action == FrozenRowAction::DeleteWithoutCount
            ? blocksstable::DF_TYPE_INSERT_DELETE : blocksstable::DF_TYPE_NORMAL;
        row.row_flag_.set_flag(flag, flag_type);
        row.mvcc_row_flag_.set_first_multi_version_row(entry.first);
        row.mvcc_row_flag_.set_last_multi_version_row(entry.last);
        row.mvcc_row_flag_.set_compacted_multi_version_row(!entry.sparse);
        if (has_shadow) {
          shadow.row_flag_ = row.row_flag_;
          shadow.mvcc_row_flag_ = row.mvcc_row_flag_;
          shadow.set_compacted_multi_version_row();
          shadow.storage_datums_[key_count].set_int(entry.physical_version);
          shadow.storage_datums_[key_count + 1].set_int(0);
        }
        if (OB_FAIL(append_frozen_version(writer, row, has_shadow ? &shadow : nullptr,
                                          key_count, entry.emit_shadow))) {
        } else {
          has_rows = true;
        }
      }
    }
  }
  return ret;
}
}

static int lookup_transaction_tablet_schema(const common::ObTabletID &tablet_id,
                                            share::schema::ObSchemaGetterGuard &guard,
                                            const share::schema::ObTableSchema *&table)
{
  using namespace common;
  int ret = OB_SUCCESS;
  auto *runtime = share::server_service<share::schema::ObSchemaRuntimeService>();
  auto *service = runtime == nullptr ? nullptr : runtime->get_schema_service();
  int64_t version = 0;
  uint64_t table_id = OB_INVALID_ID;
  if (service == nullptr) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(service->get_runtime_schema_guard(guard))) {
  } else if (OB_FAIL(guard.get_schema_version(version))) {
  } else if (OB_FAIL(compaction::ObMediumCompactionScheduleFunc::get_table_id(
      *service, tablet_id, version, table_id))) {
  } else if (OB_FAIL(guard.get_table_schema(table_id, table))) {
  }
  return ret == OB_TABLE_IS_DELETED || ret == OB_ERR_SCHEMA_HISTORY_EMPTY ? OB_NOT_SUPPORTED : ret;
}

int prepare_transaction_effect_schema(const ObTablet &tablet,
                                      share::schema::ObSchemaGetterGuard &guard,
                                      const share::schema::ObTableSchema *&table,
                                      int64_t &physical_schema_version)
{
  int ret = OB_SUCCESS;
  common::ObArenaAllocator allocator("ForkSchema");
  ObStorageSchema *physical = nullptr;
  ObStorageSchema updated;
  if (OB_FAIL(tablet.load_storage_schema(allocator, physical))) {
  } else if (OB_FAIL(lookup_transaction_tablet_schema(tablet.get_tablet_id(), guard, table))) {
  } else if (OB_FAIL(resolve_frozen_schema(*physical, allocator, table, updated, 0))) {
  } else {
    physical_schema_version = physical->get_schema_version();
  }
  ObTabletObjLoadHelper::free(allocator, physical);
  return ret;
}

int build_transaction_sstable(ObLS &ls,
                              const ObTabletHandle &pinned,
                              const int64_t deadline_us,
                              const ObStorageSchema &tablet_schema,
                              ObStorageSchema &updated_schema,
                              const share::SCN &start_scn,
                              const share::SCN &end_scn,
                              transaction::transaction_rs::FrozenTabletHandle &frozen,
                              common::ObArenaAllocator &allocator,
                              ObTableHandleV2 &sstable,
                              const share::schema::ObTableSchema *effect_schema,
                              const int64_t effect_storage_schema_version)
{
  using namespace blocksstable;
  int ret = OB_SUCCESS;
  if (!pinned.is_valid() || pinned.get_obj() == nullptr) {
    return OB_INVALID_ARGUMENT;
  }
  auto &tablet = *pinned.get_obj();
  const auto tablet_id = tablet.get_tablet_id();
  if (!tablet_id.is_valid() || !tablet_schema.is_valid() || updated_schema.is_valid() || sstable.is_valid()
      || !start_scn.is_valid() || !end_scn.is_valid() || start_scn > end_scn) {
    return OB_INVALID_ARGUMENT;
  }
  if (OB_FAIL(frozen_tablet_error(frozen.status()))) {
    return ret;
  }
  if (tablet.is_empty_shell() || tablet_id.is_ls_inner_tablet() || tablet_schema.is_column_info_simplified()) {
    return OB_NOT_SUPPORTED;
  }
  if (!frozen.at_start() || frozen.tablet_id() != tablet_id.id() || start_scn.get_val_for_tx() < 0
      || frozen.lower_exclusive() < static_cast<uint64_t>(start_scn.get_val_for_tx())
      || frozen.replay_scn() != end_scn.get_val_for_logservice()
      || end_scn.get_val_for_tx() <= 0 || frozen.latest_version() > INT64_MAX) {
    return OB_INVALID_ARGUMENT;
  }

  if (frozen.is_empty()) {
    return OB_SUCCESS;
  }
  share::schema::ObSchemaGetterGuard guard;
  const auto *table = effect_schema;
  if (table == nullptr && OB_FAIL(lookup_transaction_tablet_schema(tablet_id, guard, table))) {
    return ret;
  } else if (OB_FAIL(resolve_frozen_schema(tablet_schema, allocator, table, updated_schema,
                                           effect_storage_schema_version))) {
    return ret;
  }
  const auto &schema = updated_schema.is_valid() ? updated_schema : tablet_schema;
  const auto snapshot_version = static_cast<int64_t>(frozen.latest_version());
  const int64_t key_count = schema.get_rowkey_column_num();
  ObWholeDataStoreDesc data_desc;
  ObSSTableIndexBuilder index_builder(false);
  ObMacroBlockWriter writer;
  // MINI publication releases resident versions. Let readers admit data
  // blocks on demand; the macro writer still prewarms the index blocks.
  share::ObPreWarmerParam pre_warm;
  pre_warm.type_ = share::PRE_WARM_TYPE_NONE;
  ObMacroSeqParam macro_seq;
  macro_seq.seq_type_ = ObMacroSeqParam::SEQ_TYPE_INC;
  macro_seq.start_ = ObMacroDataSeq(0).macro_data_seq_;
  bool has_rows = false;
  common::ObSEArray<share::schema::ObColDesc, 16> logical_columns;

  if (key_count <= 0) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(data_desc.init(ls.block_file(), false, schema, tablet_id, compaction::MINI_MERGE,
                                    snapshot_version, DATA_CURRENT_VERSION,
                                    tablet.get_tablet_meta().micro_index_clustered_, 1, end_scn))) {
  } else if (!data_desc.get_desc().contain_full_col_descs()
             || data_desc.get_desc().get_rowkey_column_count() != key_count + 2) {
    ret = OB_NOT_SUPPORTED;
  } else if (OB_FAIL(build_logical_projection(
      *table, data_desc.get_desc().get_full_stored_col_descs(), logical_columns))) {
  } else if (OB_FAIL(index_builder.init(data_desc.get_desc(), ObSSTableIndexBuilder::DISABLE))) {
  } else {
    data_desc.get_desc().sstable_index_builder_ = &index_builder;
    if (OB_FAIL(writer.open(data_desc.get_desc(), 0, macro_seq, pre_warm))) {
    } else if (OB_FAIL(append_frozen_tablet_rows(ls, pinned, deadline_us, table->get_table_id(),
                                                key_count, schema,
                                                data_desc.get_desc().get_full_stored_col_descs(), logical_columns,
                                                schema.is_storage_index_table(), frozen, writer, has_rows))) {
    } else if (OB_FAIL(writer.close())) {
    } else if (has_rows) {
      ObSSTableMergeRes merge_res;
      ObTabletCreateSSTableParam param;
      if (OB_FAIL(index_builder.close(merge_res))) {
      } else if (OB_FAIL(param.init_for_frozen_rows(tablet_id, start_scn, end_scn,
                                                    schema, snapshot_version, merge_res))) {
      } else {
        if (!merge_res.contain_uncommitted_row_) {
          param.logical_row_delta_ = frozen.logical_row_delta();
        }
        if (OB_FAIL(ObTabletCreateDeleteHelper::create_sstable(ls.block_file(), param, allocator, sstable))) {
        }
      }
    }
  }
  return ret;
}
}
