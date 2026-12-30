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

#define USING_LOG_PREFIX SHARE
#include "observer/vector_index/delta_checkpoint.h"
#include "observer/vector_index/delta_checkpoint_identity.h"
#include <charconv>
#include <string_view>
#include "lib/checksum/ob_crc64.h"
#include "observer/vector_index/delta_checkpoint_store.h"
#include "observer/vector_index/ob_plugin_vector_index_service.h"
#include "observer/vector_index/ob_plugin_vector_index_utils.h"
#include "rust/config.h"
#include "share/rc/ob_server_runtime.h"
#include "share/roaringbitmap/ob_rb_memory_mgr.h"
#include "storage/access/ob_table_scan_iterator.h"
#include "storage/tx/ob_trans_service.h"

namespace oceanbase
{
namespace share
{
namespace
{
using observer::DeltaCheckpointKey;
using observer::DeltaCheckpointStore;
using namespace roaring::api;

constexpr int64_t CHECKPOINT_BYTES = DeltaCheckpointStore::MAX_BLOB_SIZE;
constexpr int64_t DIRTY_AGE_US = 60 * 1000 * 1000;
constexpr uint64_t DIRTY_ROWS = 1000;

// The format version covers the native VSAG stream as well. No field is a
// committed replay frontier. Observed visibility is never installed on restart.
struct DeltaHeader
{
  static constexpr uint64_t FORMAT = 1;
  uint64_t format_ = FORMAT;
  uint64_t fingerprint_ = 0;
  uint64_t observed_scn_ = 0;
  uint64_t last_dml_scn_ = 0;
  uint64_t last_read_scn_ = 0;
  int64_t nodes_ = 0;
  int64_t min_vid_ = INT64_MAX;
  int64_t max_vid_ = 0;
  int64_t graph_bytes_ = 0;
  int64_t member_bytes_ = 0;
  int64_t insert_bytes_ = 0;
  int64_t delete_bytes_ = 0;
};

// DAS may reach this code before loading the Base. Read the durable key at
// the same version as the query, never the adapter's temporary prefix.
int read_checkpoint_key(ObPluginVectorIndexAdaptor &adapter, SCN scn, DeltaCheckpointKey &key)
{
  int ret = OB_SUCCESS;
  ObArenaAllocator arena("VecCkptKey");
  storage::ObTableScanParam scan;
  schema::ObTableParam table(arena);
  ObNewRowIterator *iter = nullptr;
  auto *access = server_service<storage::ObAccessService>();
  auto &param = *static_cast<ObVectorIndexParam *>(adapter.get_algo_data());
  key.index_id_ = adapter.get_inc_table_id();
  key.tablet_id_ = adapter.get_inc_tablet_id().id();
  uint64_t prefix_checksum = 0;
  if (OB_ISNULL(access)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(ObPluginVectorIndexUtils::read_local_tablet(&adapter, scn,
                 schema::INDEX_TYPE_VEC_INDEX_SNAPSHOT_DATA_LOCAL, arena, arena, scan, table, iter))) {
  } else {
    blocksstable::ObDatumRow *row = nullptr;
    auto *table_scan_iter = static_cast<storage::ObTableScanIterator *>(iter);
    if (OB_FAIL(ObPluginVectorIndexUtils::next_base_row(*table_scan_iter, row))) {
      if (ret == OB_ITER_END) {
        key.base_version_ = 0; // Bound to the empty Base by table and tablet IDs below.
        ret = OB_SUCCESS;
      }
    } else {
      const ObString raw = row->storage_datums_[0].get_string();
      const std::string_view part(raw.ptr(), raw.length());
      const auto separator = part.find('_');
      const auto end = part.find("_hnsw_");
      if (separator == part.npos || end == part.npos || end <= separator + 1) {
        ret = OB_INVALID_DATA;
      } else {
        const auto parsed = std::from_chars(part.data() + separator + 1,
                                            part.data() + end, key.base_version_);
        if (parsed.ec != std::errc{} || parsed.ptr != part.data() + end || key.base_version_ <= 0) {
          ret = OB_INVALID_DATA;
        } else {
          prefix_checksum = ob_crc64(part.data(), end);
        }
      }
    }
  }
  if (iter != nullptr && access != nullptr) {
    access->revert_scan_iter(iter);
  }
  if (OB_SUCC(ret)) {
    const uint64_t fields[] = {
      key.index_id_, key.tablet_id_, adapter.get_snapshot_table_id(), adapter.get_snap_tablet_id().id(),
      adapter.get_data_table_id(), adapter.get_data_tablet_id().id(), adapter.get_vbitmap_tablet_id().id(),
      prefix_checksum, static_cast<uint64_t>(param.type_), static_cast<uint64_t>(param.dist_algorithm_),
      static_cast<uint64_t>(param.dim_), static_cast<uint64_t>(param.m_),
      static_cast<uint64_t>(param.ef_construction_), static_cast<uint64_t>(param.ef_search_),
      static_cast<uint64_t>(param.sync_mode_async_), static_cast<uint64_t>(adapter.get_is_need_vid())
    };
    key.fingerprint_ = ob_crc64(fields, sizeof(fields));
  }
  return ret;
}

// Reconstruct a query-local view from both durable tables at one SCN. The
// refresh worker can move older rows after a newer Index ID row is visible.
int scan_checkpoint_view(ObPluginVectorIndexAdaptor &adapter, SCN scn,
                         ObVectorQueryAdaptorResultContext &view, TailRebuildProgress *progress = nullptr)
{
  int ret = OB_SUCCESS;
  const auto *param = static_cast<ObVectorIndexParam *>(adapter.get_algo_data());
  const bool skip_buffer = param->sync_mode_async_ && !adapter.get_is_need_vid();
  auto *access = server_service<storage::ObAccessService>();
  if (OB_ISNULL(access)) {
    ret = OB_NOT_INIT;
  } else if (skip_buffer && OB_FAIL(view.init_bitmaps())) {
  }
  for (int i = skip_buffer ? 1 : 0; OB_SUCC(ret) && i < 2; ++i) {
    ObArenaAllocator arena("VecCkptScan");
    storage::ObTableScanParam scan;
    schema::ObTableParam table(arena);
    ObNewRowIterator *iter = nullptr;
    const auto type = i == 0 ? schema::INDEX_TYPE_VEC_DELTA_BUFFER_LOCAL : schema::INDEX_TYPE_VEC_INDEX_ID_LOCAL;
    const SCN *after = progress != nullptr ? &progress->last_id_scn_ : nullptr;
    if (OB_FAIL(ObPluginVectorIndexUtils::read_local_tablet(&adapter, scn, type, arena, arena, scan, table, iter,
                                                           nullptr, false, false, after))) {
    } else if (i == 0) {
      ret = adapter.check_delta_buffer_table_readnext_status(&view, iter, scn);
    } else {
      blocksstable::ObDatumRow *row = nullptr;
      if (OB_FAIL(static_cast<storage::ObTableScanIterator *>(iter)->get_next_row(row))) {
        if (ret == OB_ITER_END) {
          ret = OB_SUCCESS;
        }
      } else {
        ret = adapter.build_temp_bitmap_from_index_id_table(&view, iter, scn, row, progress);
      }
    }
    if (iter != nullptr) {
      access->revert_scan_iter(iter);
    }
  }
  return ret;
}

// Filter each incoming batch before it consumes the rebuild budget. Async
// DML may already have indexed its inserts between scheduler ticks.
// Keep the full visibility bitmap intact for checkpoint publication.
int select_tail_batch(ObVectorIndexMemData &data, const ObVectorIndexRoaringBitMap &changes,
                      roaring64_bitmap_t *batch)
{
  int ret = OB_SUCCESS;
  constexpr int64_t BATCH_SIZE = 64;
  auto &progress = data.tail_rebuild_;
  auto &pending = progress.pending_;
  lib::ObMallocHookAttrGuard guard(lib::ObMemAttr("VIBitmapCkpt"));
  if (pending == nullptr || !roaring64_bitmap_is_empty(changes.insert_bitmap_)) {
    roaring64_bitmap_t *missing = nullptr;
    if (data.is_inited()) {
      TCRLockGuard members(data.bitmap_rwlock_);
      CROARING_TRY_CATCH(missing = roaring64_bitmap_andnot(changes.insert_bitmap_, data.bitmap_->insert_bitmap_));
    } else {
      CROARING_TRY_CATCH(missing = roaring64_bitmap_copy(changes.insert_bitmap_));
    }
    if (OB_FAIL(ret)) {
    } else if (OB_ISNULL(missing)) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (pending == nullptr) {
      pending = missing;
    } else {
      CROARING_TRY_CATCH(roaring64_bitmap_or_inplace(pending, missing));
      roaring64_bitmap_free(missing);
    }
  }
  if (OB_SUCC(ret) && !roaring64_bitmap_is_empty(changes.delete_bitmap_)) {
    CROARING_TRY_CATCH(roaring64_bitmap_andnot_inplace(pending, changes.delete_bitmap_));
  }
  // Consume NULLs too. They have a VID but never become graph members.
  for (int64_t i = 0; OB_SUCC(ret) && i < BATCH_SIZE && !roaring64_bitmap_is_empty(pending); ++i) {
    const uint64_t vid = roaring64_bitmap_minimum(pending);
    CROARING_TRY_CATCH(roaring64_bitmap_add(batch, vid));
    if (OB_SUCC(ret)) {
      CROARING_TRY_CATCH(roaring64_bitmap_remove(pending, vid));
    }
  }
  ++progress.batches_;
  return ret;
}

int fill_missing_vectors(ObPluginVectorIndexAdaptor &adapter, SCN scn,
                         ObVectorIndexRoaringBitMap &visible, int64_t &missing_count,
                         TailRebuildProgress *progress = nullptr)
{
  int ret = OB_SUCCESS;
  ObArenaAllocator arena("VecCkptFill");
  ObVectorQueryAdaptorResultContext replay(0, &arena, &arena);
  ObArray<uint64_t> no_extra_ids;
  if (OB_FAIL(replay.init_bitmaps())) {
  } else {
    auto *live = replay.get_bitmaps()->insert_bitmap_;
    lib::ObMallocHookAttrGuard guard(lib::ObMemAttr("VIBitmapCkpt"));
    if (progress != nullptr) {
      ret = select_tail_batch(*adapter.get_incr_data(), visible, live);
    } else {
      CROARING_TRY_CATCH(roaring64_bitmap_or_inplace(live, visible.insert_bitmap_));
      if (OB_SUCC(ret)) {
        CROARING_TRY_CATCH(roaring64_bitmap_andnot_inplace(live, visible.delete_bitmap_));
      }
    }
    if (OB_SUCC(ret)) {
      ret = adapter.prepare_delta_mem_data(live, no_extra_ids, &replay);
    }
  }
  if (OB_SUCC(ret) && (missing_count = replay.get_count()) > 0) {
    if (progress != nullptr) {
      progress->materialized_ += missing_count;
    }
    int64_t null_vector_count = 0;
    ret = ObPluginVectorIndexUtils::read_vector_info(&adapter, arena, scn, replay, &null_vector_count);
    if (OB_SUCC(ret)) {
      missing_count -= null_vector_count;
    }
  }
  return ret;
}

// Visibility belongs to a private committed read view. Only the graph and its
// membership need writer exclusion. No SQL, allocations or checksums here.
int encode_graph(ObVectorIndexMemData &data, DeltaHeader &header, char *out,
                 int64_t capacity, int64_t &required, uint64_t &changes)
{
  int ret = OB_SUCCESS;
  int64_t written = 0;
  if (!data.checkpoint_lock_.try_wrlock()) {
    return OB_EAGAIN;
  }
  const int64_t start = ObTimeUtility::current_time();
  int64_t size_us = 0;
  if (!data.is_inited() || data.index_ == nullptr || data.bitmap_ == nullptr) {
    ret = OB_EAGAIN;
  } else if (OB_FAIL(obvectorutil::get_index_number(data.index_, header.nodes_))) {
  } else if (OB_FAIL(obvectorutil::get_serialize_size(data.index_, header.graph_bytes_))) {
  } else {
    size_us = ObTimeUtility::current_time() - start;
    auto *members = data.bitmap_->insert_bitmap_;
    header.member_bytes_ = roaring64_bitmap_portable_size_in_bytes(members);
    changes = ATOMIC_LOAD(&data.checkpoint_changes_);
    header.min_vid_ = data.vid_bound_.min_vid_;
    header.max_vid_ = data.vid_bound_.max_vid_;
    header.last_dml_scn_ = data.last_dml_scn_.get_val_for_inner_table_field();
    header.last_read_scn_ = data.last_read_scn_.get_val_for_inner_table_field();
    required = sizeof(header) + header.graph_bytes_ + header.member_bytes_
        + header.insert_bytes_ + header.delete_bytes_;
    if (header.graph_bytes_ < 0 || header.graph_bytes_ > CHECKPOINT_BYTES || required > capacity) {
      ret = OB_SIZE_OVERFLOW;
    } else if (header.nodes_ > 0 && OB_FAIL(obvectorutil::serialize_to_buffer(
                   data.index_, out + sizeof(header), header.graph_bytes_, written))) {
    } else if (written != header.graph_bytes_ ||
               roaring64_bitmap_portable_serialize(members, out + sizeof(header) + written)
                   != header.member_bytes_) {
      ret = OB_INVALID_DATA;
    }
  }
  data.checkpoint_lock_.wrunlock();
  const int64_t hold_us = ObTimeUtility::current_time() - start;
  LOG_INFO("HNSW delta checkpoint capture", K(ret), K(hold_us), K(size_us), K(required), K(header.nodes_), K(changes));
  return ret;
}

bool exceeds_vector_budget(int64_t nodes, const ObVectorIndexParam &param)
{
  // Even without graph links and bitmaps, the header and FP32 values must fit.
  return nodes > (CHECKPOINT_BYTES - static_cast<int64_t>(sizeof(DeltaHeader)))
                 / (param.dim_ * static_cast<int64_t>(sizeof(float)));
}

int encode_checkpoint(ObPluginVectorIndexAdaptor &adapter, ObVectorIndexRoaringBitMap &visible,
                      DeltaHeader &header, ObArenaAllocator &buffer, ObString &blob, uint64_t &changes)
{
  int ret = OB_SUCCESS;
  int64_t count = 0;
  const auto *param = static_cast<ObVectorIndexParam *>(adapter.get_algo_data());
  header.insert_bytes_ = roaring64_bitmap_portable_size_in_bytes(visible.insert_bitmap_);
  header.delete_bytes_ = roaring64_bitmap_portable_size_in_bytes(visible.delete_bitmap_);
  const int64_t row_bytes = param->dim_ * sizeof(float) + 2 * param->m_ * sizeof(uint32_t) + 64;
  if (OB_FAIL(adapter.get_inc_index_row_cnt(count))) {
  } else if (exceeds_vector_budget(count, *param)) {
    ret = OB_SIZE_OVERFLOW;
  } else {
    int64_t capacity = std::min<int64_t>(CHECKPOINT_BYTES,
        count * row_bytes + header.insert_bytes_ + header.delete_bytes_ + 65536);
    for (int attempt = 0; attempt < 2; ++attempt) {
      char *out = static_cast<char *>(buffer.alloc(capacity));
      int64_t required = 0;
      if (OB_ISNULL(out)) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else {
        // Fault pages in before excluding writers.
        volatile char *pages = out;
        for (int64_t offset = 0; offset < capacity; offset += 4096) {
          pages[offset] = 0;
        }
        pages[capacity - 1] = 0;
        ret = encode_graph(*adapter.get_incr_data(), header, out, capacity, required, changes);
        if (OB_SIZE_OVERFLOW == ret && required > CHECKPOINT_BYTES) {
          adapter.get_incr_data()->checkpoint_oversized_changes_ = changes;
        } else if (OB_SIZE_OVERFLOW == ret && required > capacity) {
          buffer.reset();
          capacity = required;
          continue;
        } else if (OB_SUCC(ret)) {
          MEMCPY(out, &header, sizeof(header));
          char *visibility = out + sizeof(header) + header.graph_bytes_ + header.member_bytes_;
          if (roaring64_bitmap_portable_serialize(visible.insert_bitmap_, visibility) != header.insert_bytes_
              || roaring64_bitmap_portable_serialize(visible.delete_bitmap_, visibility + header.insert_bytes_)
                     != header.delete_bytes_) {
            ret = OB_INVALID_DATA;
          } else {
            blob.assign_ptr(out, static_cast<int32_t>(required));
          }
        }
      }
      break;
    }
  }
  return ret;
}

int decode_graph(ObVectorIndexMemData &data, const DeltaCheckpointKey &key, SCN scn,
                 const ObString &blob, int64_t &nodes)
{
  int ret = OB_SUCCESS;
  DeltaHeader header;
  if (blob.length() < sizeof(header)) {
    return OB_INVALID_DATA;
  }
  MEMCPY(&header, blob.ptr(), sizeof(header));
  int64_t remaining = blob.length() - sizeof(header);
  if (header.format_ != DeltaHeader::FORMAT || header.fingerprint_ != key.fingerprint_
      || header.observed_scn_ > scn.get_val_for_inner_table_field()
      || header.nodes_ < 0 || (header.graph_bytes_ == 0) != (header.nodes_ == 0)
      || header.graph_bytes_ < 0 || header.graph_bytes_ > remaining) {
    return OB_INVALID_DATA;
  }
  remaining -= header.graph_bytes_;
  const char *graph = blob.ptr() + sizeof(header);
  const char *members = graph + header.graph_bytes_;
  const char *segment = members;
  for (const int64_t size : {header.member_bytes_, header.insert_bytes_, header.delete_bytes_}) {
    if (size <= 0 || size > remaining || roaring64_bitmap_portable_deserialize_size(segment, size) != size) {
      return OB_INVALID_DATA;
    }
    segment += size;
    remaining -= size;
  }
  if (remaining != 0) {
    ret = OB_INVALID_DATA;
  } else if (header.nodes_ > 0 && OB_FAIL(obvectorutil::deserialize_from_buffer(
                 data.index_, graph, header.graph_bytes_))) {
  } else if (OB_FAIL(obvectorutil::get_index_number(data.index_, nodes))) {
  } else if (nodes != header.nodes_) {
    ret = OB_INVALID_DATA;
  } else {
    // The in-memory membership bitmap can also contain NULL placeholders.
    // Only physical nodes may suppress a subsequent vector lookup.
    lib::ObMallocHookAttrGuard guard(lib::ObMemAttr("VIBitmapCkpt"));
    roaring64_bitmap_t *saved = nullptr;
    roaring64_iterator_t *iter = nullptr;
    CROARING_TRY_CATCH(saved = roaring64_bitmap_portable_deserialize_safe(members, header.member_bytes_));
    if (OB_SUCC(ret) && saved != nullptr) {
      CROARING_TRY_CATCH(iter = roaring64_iterator_create(saved));
    }
    if (OB_SUCC(ret) && OB_ISNULL(iter)) {
      ret = OB_INVALID_DATA;
    }
    while (OB_SUCC(ret) && roaring64_iterator_has_value(iter)) {
      const uint64_t vid = roaring64_iterator_value(iter);
      bool exists = false;
      if (OB_FAIL(obvectorutil::check_id_exists(data.index_, vid, exists))) {
      } else if (exists) {
        CROARING_TRY_CATCH(roaring64_bitmap_add(data.bitmap_->insert_bitmap_, vid));
      }
      roaring64_iterator_advance(iter);
    }
    if (iter != nullptr) {
      roaring64_iterator_free(iter);
    }
    if (saved != nullptr) {
      roaring64_bitmap_free(saved);
    }
    data.vid_bound_ = ObVidBound(header.min_vid_, header.max_vid_);
  }
  return ret;
}
} // namespace

void TailRebuildProgress::reset()
{
  if (pending_ != nullptr) {
    lib::ObMallocHookAttrGuard guard(lib::ObMemAttr("VIBitmapCkpt"));
    roaring64_bitmap_free(pending_);
  }
  *this = TailRebuildProgress{};
}

int DeltaCheckpoint::capture(ObPluginVectorIndexMgr &manager, ObPluginVectorIndexAdaptor &adapter,
                             bool rebuild_only)
{
  int ret = OB_SUCCESS;
  ObArenaAllocator arena("VecCkptView");
  ObArenaAllocator buffer("VecCkptBuffer");
  ObVectorQueryAdaptorResultContext view(0, &arena, &arena);
  ObPluginVectorIndexAdapterGuard current;
  DeltaCheckpointKey key;
  DeltaHeader header;
  ObString blob;
  SCN scn;
  auto *data = adapter.get_incr_data();
  auto *txs = server_service<transaction::ObTransService>();
  int64_t missing_count = 0;
  uint64_t changes = 0;
  const uint64_t observed = ATOMIC_LOAD(&data->checkpoint_changes_);
  auto *progress = supports_flat_tail(adapter) ? &data->tail_rebuild_ : nullptr;
  // Only a continuation may use a partial view. Publication always needs
  // a complete scan. Discard the worklist on error so retries lose no IDs.
  if (progress != nullptr && !rebuild_only) {
    progress->reset();
  }
  DEFER(if (progress != nullptr && (OB_SUCCESS != ret || progress->pending_ == nullptr
             || roaring64_bitmap_is_empty(progress->pending_))) { progress->reset(); });
  int64_t nodes = 0;
  if (OB_ISNULL(txs)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(adapter.get_inc_index_row_cnt(nodes))) {
  } else if (!rebuild_only && exceeds_vector_budget(nodes, *static_cast<ObVectorIndexParam *>(adapter.get_algo_data()))) {
    // Skip the two auxiliary scans and buffer allocation for a known oversize
    // graph. Preserve the previous generation and its saved change counter.
    data->checkpoint_oversized_changes_ = observed;
    ret = OB_SIZE_OVERFLOW;
  } else if (OB_FAIL(txs->get_read_snapshot_version(
                 ObTimeUtility::current_time() + config::internal_sql_execute_timeout(), scn))) {
  } else if (!rebuild_only && OB_FAIL(read_checkpoint_key(adapter, scn, key))) {
  } else if (OB_FAIL(scan_checkpoint_view(adapter, scn, view, progress))) {
  } else if (OB_FAIL(fill_missing_vectors(adapter, scn, *view.get_bitmaps(), missing_count, progress))) {
  } else if (progress != nullptr && !roaring64_bitmap_is_empty(progress->pending_)) {
    // A regular checkpoint may also discover an unindexed tail. Do not
    // publish an intermediate graph or spend another batch in this tick.
    ATOMIC_STORE(&data->tail_rebuild_requested_, true);
  } else if (rebuild_only) {
    LOG_INFO("HNSW background tail rebuilt", K(scn), K(missing_count), K(progress->batches_),
             K(progress->id_rows_), K(progress->materialized_), K(adapter.get_inc_tablet_id()));
  } else {
    header.fingerprint_ = key.fingerprint_;
    header.observed_scn_ = scn.get_val_for_inner_table_field();
    const int64_t generation = static_cast<int64_t>(header.observed_scn_);
    if (OB_FAIL(encode_checkpoint(adapter, *view.get_bitmaps(), header, buffer, blob, changes))) {
    } else if (adapter.has_doing_vector_index_task()) {
      ret = OB_EAGAIN;
    } else {
      // Serialize snapshot tablet writers with OPTIMIZE. Recheck after acquiring
      // the task slot in case Base was replaced while the graph was encoded.
      if (OB_FAIL(manager.get_adapter_inst_guard(adapter.get_inc_tablet_id(), current))) {
      } else if (current.get_adatper() != &adapter || data != adapter.get_incr_data()
                 || !manager.is_leader()) {
        ret = OB_EAGAIN;
      } else {
        ret = DeltaCheckpointStore::publish(adapter, key, generation, blob);
      }
      adapter.vector_index_task_finish(false /* clear_optimize_request */);
    }
    if (OB_SUCC(ret)) {
      ATOMIC_STORE(&data->checkpoint_saved_changes_, changes);
      ATOMIC_STORE(&data->checkpoint_dirty_since_, 0);
      if (changes != ATOMIC_LOAD(&data->checkpoint_changes_)) {
        ATOMIC_BCAS(&data->checkpoint_dirty_since_, 0, ObTimeUtility::fast_current_time());
      }
      LOG_INFO("HNSW delta checkpoint published", K(key.index_id_), K(key.tablet_id_),
               K(key.base_version_), K(generation), K(header.nodes_), K(missing_count), K(blob.length()));
    }
  }
  return ret;
}

// OPTIMIZE has built the Base at base_scn and has not published its transaction.
// Compute differences between two committed views, so a row moved between
// auxiliary tables during the build cannot be counted as new.
int DeltaCheckpoint::catch_up(ObPluginVectorIndexAdaptor &previous,
                              ObPluginVectorIndexAdaptor &replacement, SCN base_scn)
{
  int ret = OB_SUCCESS;
  if (!supports(replacement) || !replacement.is_complete()) {
    return ret;
  }
  const auto &param = *static_cast<ObVectorIndexParam *>(replacement.get_algo_data());
  if (param.sync_mode_async_) {
    // Consumption can lag the Base snapshot. Keep its existing replay protocol.
    return ret;
  }
  auto *txs = server_service<transaction::ObTransService>();
  auto *old_data = previous.get_incr_data();
  ObArenaAllocator base_arena("VecCkptBase");
  ObVectorQueryAdaptorResultContext base(0, &base_arena, &base_arena);
  if (OB_ISNULL(txs) || OB_ISNULL(old_data)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(scan_checkpoint_view(replacement, base_scn, base))) {
  } else {
    // Avoid starving the switch under continuous writes. An in-flight DML can
    // still commit after this scan, so never inherit the old read watermark.
    for (int round = 0; OB_SUCC(ret) && round < 3; ++round) {
      const uint64_t observed = ATOMIC_LOAD(&old_data->checkpoint_changes_);
      ObArenaAllocator arena("VecCkptTail");
      ObVectorQueryAdaptorResultContext tail(0, &arena, &arena);
      SCN read_scn;
      int64_t missing_count = 0;
      if (OB_FAIL(txs->get_read_snapshot_version(
                     ObTimeUtility::current_time() + config::internal_sql_execute_timeout(), read_scn))) {
      } else if (OB_FAIL(scan_checkpoint_view(replacement, read_scn, tail))) {
      } else {
        auto *inserted = tail.get_bitmaps()->insert_bitmap_;
        {
          lib::ObMallocHookAttrGuard guard(lib::ObMemAttr("VIBitmapCkpt"));
          CROARING_TRY_CATCH(roaring64_bitmap_andnot_inplace(inserted, base.get_bitmaps()->insert_bitmap_));
        }
        if (OB_SUCC(ret) && !roaring64_bitmap_is_empty(inserted)) {
          ret = fill_missing_vectors(replacement, read_scn, *tail.get_bitmaps(), missing_count);
        }
      }
      if (OB_SUCC(ret)) {
        LOG_INFO("HNSW delta caught up before Base switch", K(base_scn), K(read_scn), K(round), K(missing_count));
        if (observed == ATOMIC_LOAD(&old_data->checkpoint_changes_)) {
          break;
        }
      }
    }
  }
  return ret;
}

void DeltaCheckpoint::run(ObPluginVectorIndexMgr &manager)
{
  if (!manager.is_leader()) {
    return;
  }
  int ret = OB_SUCCESS;
  ObSEArray<obcall::ObTabletPair, 16> complete;
  ObSEArray<obcall::ObTabletPair, 16> partial;
  if (OB_FAIL(manager.get_snapshot_tablet_ids(complete, partial))) {
    LOG_WARN("cannot enumerate HNSW delta checkpoints", K(ret));
    return;
  }
  // The index scheduler runs serially. Its map contains several aliases for
  // one adapter. Only the Delta tablet admits a task and only one buffer lives
  // at a time. The reference guard does not hold the map lock.
  for (int64_t i = 0; i < complete.count(); ++i) {
    ObPluginVectorIndexAdapterGuard guard;
    const auto &tablet = complete.at(i).tablet_id_;
    if (manager.get_adapter_inst_guard(tablet, guard) != OB_SUCCESS || !guard.is_valid()) {
      continue;
    }
    auto &adapter = *guard.get_adatper();
    auto *data = adapter.get_incr_data();
    if (adapter.get_inc_tablet_id() != tablet || data == nullptr || !adapter.is_complete()
        || !supports(adapter)) {
      continue;
    }
    // Rebuild even if no new DML has arrived or the graph exceeds the
    // checkpoint budget. Use a new committed snapshot, never a reader's IDs.
    if (ATOMIC_LOAD(&data->tail_rebuild_requested_) && supports_flat_tail(adapter)) {
      // has_doing_vector_index_task() reserves the task slot on success.
      // Release it after every batch, including failures, preserving OPTIMIZE.
      if (!adapter.has_doing_vector_index_task()) {
        ATOMIC_STORE(&data->tail_rebuild_requested_, false);
        ret = capture(manager, adapter, true /* rebuild_only */);
        adapter.vector_index_task_finish(false /* clear_optimize_request */);
        if (OB_FAIL(ret)) {
          ATOMIC_STORE(&data->tail_rebuild_requested_, true);
          LOG_WARN("HNSW background tail rebuild deferred", K(ret), K(tablet));
        }
      }
      continue;
    }
    const int64_t since = ATOMIC_LOAD(&data->checkpoint_dirty_since_);
    const uint64_t changes = ATOMIC_LOAD(&data->checkpoint_changes_);
    if (changes == data->checkpoint_oversized_changes_) {
      continue;
    }
    const uint64_t pending = changes - ATOMIC_LOAD(&data->checkpoint_saved_changes_);
    const int64_t age_us = ObTimeUtility::fast_current_time() - since;
    if (pending > 0 && (pending >= DIRTY_ROWS || (since > 0 && age_us >= DIRTY_AGE_US))) {
      if (OB_FAIL(capture(manager, adapter))) {
        LOG_WARN("HNSW delta checkpoint deferred", K(ret), K(tablet), K(pending), K(age_us));
      }
    }
  }
}

bool DeltaCheckpoint::supports(ObPluginVectorIndexAdaptor &adapter)
{
  const auto *param = static_cast<const ObVectorIndexParam *>(adapter.get_algo_data());
  return param != nullptr && param->type_ == VIAT_HNSW && param->dim_ > 0
      && param->extra_info_actual_size_ == 0 && !adapter.is_hybrid_index()
      && adapter.is_inc_tablet_valid() && adapter.is_vbitmap_tablet_valid()
      && adapter.is_data_tablet_valid() && adapter.is_snap_tablet_valid();
}

bool DeltaCheckpoint::supports_flat_tail(ObPluginVectorIndexAdaptor &adapter)
{
  const auto *param = static_cast<const ObVectorIndexParam *>(adapter.get_algo_data());
  return supports(adapter) && !adapter.get_is_need_vid()
      && param->sync_mode_async_ && param->dist_algorithm_ == VIDA_L2;
}

bool DeltaCheckpoint::needs_replay(ObPluginVectorIndexAdaptor &adapter)
{
  auto *data = adapter.get_incr_data();
  return data != nullptr && !data->is_inited() && !ATOMIC_LOAD(&data->checkpoint_probed_)
      && supports(adapter);
}

int DeltaCheckpoint::init_async_delta(ObPluginVectorIndexAdaptor &adapter)
{
  auto *data = adapter.get_incr_data();
  if (OB_ISNULL(data)) {
    return OB_NOT_INIT;
  } else if (data->is_inited()) {
    return OB_SUCCESS;
  } else if (adapter.get_create_type() != CreateTypeInc && !supports_flat_tail(adapter)) {
    return adapter.try_init_mem_data(VIRT_INC);
  }

  // A query can publish the adapter before it starts loading the graph. Let
  // the first reader or change-stream batch install it, then append normally.
  lib::ObMutexGuard restore_guard(data->checkpoint_restore_lock_);
  ObPluginVectorIndexAdapterGuard current;
  auto *target = &adapter;
  if (!data->is_inited() && adapter.get_create_type() == CreateTypeInc) {
    // A writer may have acquired the partial adapter before a merge and
    // waited here through publication. Only borrow the new adapter's table
    // identities if it still owns the very same Delta.
    auto *service = server_service<ObPluginVectorIndexService>();
    if (service != nullptr && OB_SUCCESS == service->get_index_mgr().get_adapter_inst_guard(
            adapter.get_inc_tablet_id(), current)
        && current.is_valid() && current.get_adatper()->get_incr_data() == data) {
      target = current.get_adatper();
    }
  }
  if (needs_replay(*target) && supports_flat_tail(*target)) {
    SCN scn;
    auto *txs = server_service<transaction::ObTransService>();
    if (txs != nullptr && OB_SUCCESS == txs->get_read_snapshot_version(
            ObTimeUtility::current_time() + config::internal_sql_execute_timeout(), scn)) {
      restore(*target, nullptr, scn, RestoreTarget::LIVE_DELTA);
    }
  }
  // A checkpoint is optional. Missing or damaged data must not fail DML.
  return adapter.try_init_mem_data(VIRT_INC);
}

int DeltaCheckpoint::acquire_for_read(ObPluginVectorIndexMgr &manager, ObPluginVectorIndexAdaptor &adapter,
                                      ObPluginVectorIndexAdapterGuard &guard)
{
  auto *data = adapter.get_incr_data();
  if (adapter.get_create_type() != CreateTypeComplete || data == nullptr || !data->is_inited()
      || ATOMIC_LOAD(&data->checkpoint_probed_) || ATOMIC_LOAD(&data->checkpoint_saved_changes_) != 0
      || !supports(adapter) || !adapter.get_snapshot_key_prefix().empty()
      || static_cast<ObVectorIndexParam *>(adapter.get_algo_data())->sync_mode_async_) {
    return guard.set_adapter(&adapter);
  }
  // Maintenance can assemble a cold Complete adapter before the first DML.
  // In that order there is no later partial merge. Keep checkpoint I/O on
  // the first read and never replace the writer's graph in place.
  lib::ObMutexGuard restore_guard(data->checkpoint_restore_lock_);
  const auto tablet = adapter.get_inc_tablet_id();
  if (!ATOMIC_LOAD(&data->checkpoint_probed_)) {
    int ret = OB_SUCCESS;
    auto *allocator = adapter.get_allocator();
    SCN scn;
    auto *txs = server_service<transaction::ObTransService>();
    ObPluginVectorIndexAdapterGuard owner;
    auto *fresh = OB_NEWx(ObPluginVectorIndexAdaptor, allocator, allocator, adapter.parent_mem_ctx_);
    if (OB_ISNULL(fresh)) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_FAIL(owner.set_adapter(fresh))) {
    } else if (OB_FALSE_IT(fresh->set_create_type(CreateTypeComplete))) {
    } else if (OB_FAIL(fresh->copy_meta_info(adapter))) {
    } else if (OB_FAIL(fresh->init(adapter.parent_mem_ctx_, adapter.all_vsag_use_mem_))) {
    } else if (OB_FAIL(fresh->set_index_identity(adapter.get_index_identity()))) {
    } else if (OB_ISNULL(txs)) {
      ret = OB_NOT_INIT;
    } else if (OB_FAIL(txs->get_read_snapshot_version(
                   ObTimeUtility::current_time() + config::internal_sql_execute_timeout(), scn))) {
    } else if (restore(*fresh, nullptr, scn, RestoreTarget::PRIVATE_ADAPTER)) {
      RWLock::WLockGuard map_guard(manager.get_adapter_map_lock());
      ObPluginVectorIndexAdaptor *current = nullptr;
      if (OB_FAIL(manager.get_complete_adapter_map().get_refactored(tablet, current))) {
      } else if (current == &adapter) {
        ret = manager.replace_old_adapter(fresh);
      }
    }
    if (OB_FAIL(ret)) {
      LOG_WARN("cannot prepare HNSW checkpoint after initial writes", K(ret), K(tablet));
    }
    ATOMIC_STORE(&data->checkpoint_probed_, true);
  }
  return manager.get_adapter_inst_guard(tablet, guard);
}

void DeltaCheckpoint::restore_on_merge(ObPluginVectorIndexMgr &manager, ObPluginVectorIndexAdaptor &merged,
                                       ObPluginVectorIndexAdaptor &partial)
{
  // A cold query can assemble the three partial adapters before schema
  // maintenance. Their default VID mapping is incorrect for heap tables.
  // Resolve the tables needed by both readers and the change stream before
  // publishing this adapter, so neither has to fill in the bitmap table ID.
  if (merged.get_create_type() == CreateTypeFullPartial && supports(merged)
      && static_cast<ObVectorIndexParam *>(merged.get_algo_data())->sync_mode_async_) {
    ObPluginVectorIndexAdaptor metadata(merged.get_allocator(), merged.parent_mem_ctx_);
    int ret = OB_SUCCESS;
    if (OB_FAIL(resolve_checkpoint_identity(merged, metadata))) {
      LOG_WARN("cannot identify cold HNSW heap table", K(ret));
    } else if (supports_flat_tail(metadata)) {
      if (OB_FAIL(merged.set_table_id(VIRT_INC, metadata.get_inc_table_id()))) {
      } else if (OB_FAIL(merged.set_table_id(VIRT_BITMAP, metadata.get_vbitmap_table_id()))) {
      } else if (OB_FAIL(merged.set_table_id(VIRT_DATA, metadata.get_data_table_id()))) {
      } else {
        merged.set_is_need_vid(false);
      }
    }
  }
  // A write before the first query initializes an insert-only adapter. It
  // knows only the Delta tablet, so it cannot look up the checkpoint itself.
  if (partial.get_create_type() != CreateTypeInc
      || !merged.is_mem_data_init_atomic(VIRT_INC) || !supports(merged)
      || (static_cast<ObVectorIndexParam *>(merged.get_algo_data())->sync_mode_async_
          && !supports_flat_tail(merged))) {
    return;
  }
  int ret = OB_SUCCESS;
  SCN scn;
  ObPluginVectorIndexAdapterGuard current;
  auto *txs = server_service<transaction::ObTransService>();
  if (OB_ISNULL(txs) || OB_FAIL(manager.get_adapter_inst_guard(merged.get_inc_tablet_id(), current))
      || current.get_adatper() != &partial) {
    // Another reader or the scheduler already published the winning adapter.
    return;
  } else if (OB_FAIL(txs->get_read_snapshot_version(
                 ObTimeUtility::current_time() + config::internal_sql_execute_timeout(), scn))) {
    LOG_WARN("cannot get HNSW checkpoint merge snapshot", K(ret));
  } else {
    restore(merged, nullptr, scn, RestoreTarget::PRIVATE_ADAPTER);
  }
}

bool DeltaCheckpoint::try_restore(ObPluginVectorIndexAdaptor &adapter,
                                  ObVectorQueryAdaptorResultContext &view, SCN read_scn)
{
  if (!needs_replay(adapter) || view.get_bitmaps() == nullptr) {
    return false;
  }
  auto &data = *adapter.get_incr_data();
  lib::ObMutexGuard restore_guard(data.checkpoint_restore_lock_);
  return needs_replay(adapter) && restore(adapter, &view, read_scn, RestoreTarget::LIVE_DELTA);
}

bool DeltaCheckpoint::restore(ObPluginVectorIndexAdaptor &adapter,
                              ObVectorQueryAdaptorResultContext *query, SCN read_scn, RestoreTarget target)
{
  auto &data = *adapter.get_incr_data();
  int ret = OB_SUCCESS;
  DeltaCheckpointKey key;
  ObPluginVectorIndexAdaptor metadata(adapter.get_allocator(), adapter.parent_mem_ctx_);
  if (OB_FAIL(resolve_checkpoint_identity(adapter, metadata))) {
    LOG_WARN("cannot resolve HNSW delta checkpoint partition", K(ret), K(read_scn));
    return false;
  } else if (OB_FAIL(read_checkpoint_key(metadata, read_scn, key))) {
    LOG_WARN("cannot verify HNSW delta checkpoint base", K(ret), K(read_scn));
    return false;
  }
  if (target == RestoreTarget::LIVE_DELTA && query != nullptr) {
    // A pinned reader can race the first load after OPTIMIZE. Its snapshot
    // and checkpoint agree with each other, but not necessarily with live.
    // Do not consume the live adapter's one-shot probe on a mismatch.
    auto *txs = server_service<transaction::ObTransService>();
    SCN latest;
    DeltaCheckpointKey current;
    if (OB_ISNULL(txs) || OB_FAIL(txs->get_read_snapshot_version(THIS_WORKER.get_timeout_ts(), latest))
        || OB_FAIL(read_checkpoint_key(metadata, latest, current))
        || current.base_version_ != key.base_version_ || current.fingerprint_ != key.fingerprint_) {
      return false;
    }
  }
  // A cold heap query installs Base in the shared slot. Its parallel Delta
  // read can proceed even before Base has published its prefix.
  if (key.base_version_ > 0 && adapter.get_create_type() == CreateTypeComplete
      && !supports_flat_tail(adapter) && (query == nullptr || query->get_flag() == PVQP_SECOND)
      && adapter.get_snapshot_key_prefix().empty()) {
    // On write-first acquisition a fresh, empty adapter lets the normal
    // Base refresh restore both graphs at the query's read version. Never
    // defer on a merge that still shares the writer's initialized Delta.
    return query != nullptr || !data.is_inited();
  }
  if (target == RestoreTarget::PRIVATE_ADAPTER && supports_flat_tail(adapter)) {
    // A writer got to the partial Delta first. Keep that graph when no
    // checkpoint matches. Otherwise publish empty, private state and let
    // the first reader or writer decode the LOB concurrently with Base.
    if (!DeltaCheckpointStore::has_candidate(metadata, read_scn, key)) {
      return false;
    }
    ObPluginVectorIndexAdaptor fresh(adapter.get_allocator(), adapter.parent_mem_ctx_);
    fresh.all_vsag_use_mem_ = adapter.all_vsag_use_mem_;
    if (OB_FAIL(fresh.init(adapter.parent_mem_ctx_, adapter.all_vsag_use_mem_))) {
      LOG_WARN("cannot defer HNSW delta restore", K(ret));
      return false;
    }
    fresh.incr_data_->recheck_async_dml_ = true;
    std::swap(adapter.vbitmap_data_, fresh.vbitmap_data_);
    std::swap(adapter.incr_data_, fresh.incr_data_);
    return true;
  }
  bool restored = false;
  int64_t before = INT64_MAX;
  for (int attempt = 0; attempt < 2 && !restored; ++attempt) {
    ObArenaAllocator arena("VecCkptLoad");
    ObString blob;
    int64_t generation = 0;
    int64_t nodes = 0;
    int64_t missing_count = 0;
    int64_t final_nodes = 0;
    ret = DeltaCheckpointStore::load(metadata, read_scn, key, before, arena, blob, generation);
    if (OB_ENTRY_NOT_EXIST == ret && generation == 0) {
      LOG_INFO("no matching HNSW delta checkpoint", K(key.index_id_), K(key.tablet_id_),
               K(key.base_version_), K(key.fingerprint_), K(before));
      break;
    }
    ObPluginVectorIndexAdaptor candidate(adapter.get_allocator(), adapter.parent_mem_ctx_);
    candidate.all_vsag_use_mem_ = adapter.all_vsag_use_mem_;
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(candidate.copy_meta_info(metadata))) {
    } else if (OB_FAIL(candidate.init(adapter.parent_mem_ctx_, adapter.all_vsag_use_mem_))) {
    } else if (OB_FAIL(candidate.set_index_identity(metadata.get_index_identity()))) {
    } else if (OB_FAIL(candidate.init_mem_data(VIRT_INC))) {
    } else if (OB_FAIL(decode_graph(*candidate.incr_data_, key, read_scn, blob, nodes))) {
    }
    // Both VSAG and the membership bitmap now own their decoded data.
    // Release the checkpoint LOB before fetching any missing vectors.
    blob.reset();
    arena.reset();
    ObVectorQueryAdaptorResultContext merged_view(0, &arena, &arena);
    auto &view = query != nullptr ? *query : merged_view;
    if (OB_FAIL(ret)) {
    } else if (supports_flat_tail(adapter)) {
      // Even if a writer or merge won the race, the query will reconcile
      // its own Index ID view. Never build the missing tail on this path.
      final_nodes = nodes;
    } else if (query == nullptr && OB_FAIL(scan_checkpoint_view(candidate, read_scn, view))) {
    } else if (OB_FAIL(fill_missing_vectors(candidate, read_scn, *view.get_bitmaps(), missing_count))) {
    } else if (OB_FAIL(candidate.get_inc_index_row_cnt(final_nodes))) {
    } else if (final_nodes - nodes != missing_count) {
      // Explicit SQL NULLs have been excluded. A missing row or skipped
      // non-NULL vector must still prevent installing an incomplete graph.
      ret = OB_INVALID_DATA;
    }
    if (OB_FAIL(ret)) {
    } else if (target == RestoreTarget::PRIVATE_ADAPTER) {
      // Only change the unpublished adapter's reference. Writers keep their
      // original graph. The first query still reconciles its own snapshot,
      // including transactions that commit after our scan.
      candidate.incr_data_->can_skip_ = NOT_SKIP;
      candidate.incr_data_->checkpoint_restored_ = true;
      candidate.incr_data_->checkpoint_probed_ = true;
      std::swap(adapter.incr_data_, candidate.incr_data_);
      restored = true;
    } else {
      // Never replace an initialized handler. A concurrent insert may have
      // initialized the target while this private graph was being decoded.
      TCWLockGuard graph_guard(data.checkpoint_lock_);
      TCWLockGuard mem_guard(data.mem_data_rwlock_);
      if (adapter.get_incr_data() != &data || data.is_inited() || data.index_ != nullptr
          || data.bitmap_ != nullptr) {
        break;
      }
      auto &source = *candidate.incr_data_;
      std::swap(data.mem_ctx_, source.mem_ctx_);
      std::swap(data.bitmap_, source.bitmap_);
      std::swap(data.index_, source.index_);
      data.vid_bound_ = source.vid_bound_;
      ATOMIC_STORE(&data.checkpoint_changes_, source.checkpoint_changes_);
      ATOMIC_STORE(&data.checkpoint_dirty_since_, source.checkpoint_dirty_since_);
      // Do not install saved SCNs or visibility bitmaps. This query owns the
      // authoritative read view, including deletes and rolled-back writes.
      ATOMIC_STORE(&data.can_skip_, NOT_SKIP);
      data.checkpoint_restored_ = true;
      data.set_inited();
      restored = true;
    }
    if (restored) {
      LOG_INFO("HNSW delta checkpoint restored", K(key.index_id_), K(key.tablet_id_),
               K(key.base_version_), K(generation), K(nodes));
      const int64_t added_nodes = final_nodes - nodes;
      LOG_INFO("HNSW delta checkpoint replay", K(added_nodes), K(generation), K(missing_count));
    } else {
      LOG_WARN("HNSW delta checkpoint rejected", K(ret), K(key.index_id_), K(generation));
      if (generation <= 0 || generation >= before) {
        break;
      }
      before = generation;
    }
  }
  if (target == RestoreTarget::LIVE_DELTA) {
    ATOMIC_STORE(&data.checkpoint_probed_, true);
  }
  return restored;
}

} // namespace share
} // namespace oceanbase
