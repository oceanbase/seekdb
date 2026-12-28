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

#include "rust/config.h"
#include "observer/vector_index/base_snapshot_reader.h"
#include "observer/vector_index/delta_checkpoint.h"
#include "observer/vector_index/delta_checkpoint_identity.h"
#include "storage/tx/ob_trans_service.h"
#include "observer/vector_index/heap_vector_reader.h"
#include <algorithm>
#include <atomic>
#include <chrono>
#include <condition_variable>
#include <mutex>
#include <optional>
#include "lib/thread/threads.h"
#include <inttypes.h>
#include "query/vector/ob_vector_index_adaptor.h"
#include "storage/tx/ob_ts_mgr.h"
#include "share/rc/ob_server_runtime.h"
#include "storage/access/ob_table_scan_iterator.h"
#include "observer/vector_index/ob_vector_index_util.h"
#include "sql/das/ob_das_dml_vec_iter.h"
#include "share/roaringbitmap/ob_rb_memory_mgr.h"
#include "observer/vector_index/ob_plugin_vector_index_utils.h"
#include "storage/allocator/ob_vector_allocator.h"
#include "share/schema/ob_multi_version_schema_service.h"
#include "share/schema/ob_schema_getter_guard.h"
#include "share/tablet/ob_tablet_mapping_operator.h"
#include "share/ob_server_struct.h"
#include "share/ob_share_util.h"
#include "common/ob_timeout_ctx.h"
#include "storage/tx/ob_ts_mgr.h"

namespace oceanbase
{
namespace share
{

ObVectorIndexInfo::ObVectorIndexInfo()
  : rowkey_vid_table_id_(common::OB_INVALID_ID),
    vid_rowkey_table_id_(common::OB_INVALID_ID),
    inc_index_table_id_(common::OB_INVALID_ID),
    vbitmap_table_id_(common::OB_INVALID_ID),
    snapshot_index_table_id_(common::OB_INVALID_ID),
    data_table_id_(common::OB_INVALID_ID),
    rowkey_vid_tablet_id_(common::ObTabletID::INVALID_TABLET_ID),
    vid_rowkey_tablet_id_(common::ObTabletID::INVALID_TABLET_ID),
    inc_index_tablet_id_(common::ObTabletID::INVALID_TABLET_ID),
    vbitmap_tablet_id_(common::ObTabletID::INVALID_TABLET_ID),
    snapshot_index_tablet_id_(common::ObTabletID::INVALID_TABLET_ID),
    data_tablet_id_(common::ObTabletID::INVALID_TABLET_ID),
    statistics_(),
    sync_info_()
{
  MEMSET(statistics_, '\0', sizeof(statistics_));
  MEMSET(sync_info_, '\0', sizeof(sync_info_));
}

void ObVectorIndexInfo::reset()
{
  rowkey_vid_table_id_ = common::OB_INVALID_ID;
  vid_rowkey_table_id_ = common::OB_INVALID_ID;
  inc_index_table_id_ = common::OB_INVALID_ID;
  vbitmap_table_id_ = common::OB_INVALID_ID;
  snapshot_index_table_id_ = common::OB_INVALID_ID;
  data_table_id_ = common::OB_INVALID_ID;
  rowkey_vid_tablet_id_ = common::ObTabletID::INVALID_TABLET_ID;
  vid_rowkey_tablet_id_ = common::ObTabletID::INVALID_TABLET_ID;
  inc_index_tablet_id_ = common::ObTabletID::INVALID_TABLET_ID;
  vbitmap_tablet_id_ = common::ObTabletID::INVALID_TABLET_ID;
  snapshot_index_tablet_id_ = common::ObTabletID::INVALID_TABLET_ID;
  data_tablet_id_ = common::ObTabletID::INVALID_TABLET_ID;
  MEMSET(statistics_, '\0', sizeof(statistics_));
  MEMSET(sync_info_, '\0', sizeof(sync_info_));
}

void ObPluginVectorIndexAdaptor::deallocate_query_distances(
    const float *distances,
    bool is_snap)
{
  ObVectorIndexMemData *mem_data = is_snap ? snap_data_ : incr_data_;
  if (nullptr != distances && nullptr != mem_data && nullptr != mem_data->mem_ctx_) {
    mem_data->mem_ctx_->Deallocate(const_cast<float *>(distances));
  }
}

OB_DEF_SERIALIZE_SIZE(ObVectorIndexParam)
{
  int64_t len = 0;
  int ret = OB_SUCCESS;
  LST_DO_CODE(OB_UNIS_ADD_LEN,
              type_,
              lib_,
              dist_algorithm_,
              dim_,
              m_,
              ef_construction_,
              ef_search_,
              extra_info_max_size_,
              extra_info_actual_size_,
              refine_type_,
              bq_bits_query_,
              refine_k_,
              bq_use_fht_,
              sync_interval_type_,
              sync_interval_value_,
              prune_,
              refine_,
              ob_sparse_drop_ratio_build_,
              window_size_,
              ob_sparse_drop_ratio_search_);
  OB_UNIS_ADD_LEN_ARRAY(endpoint_, OB_MAX_ENDPOINT_LENGTH);
  return len;
}

OB_DEF_SERIALIZE(ObVectorIndexParam)
{
  int ret = OB_SUCCESS;
  LST_DO_CODE(OB_UNIS_ENCODE,
              type_,
              lib_,
              dist_algorithm_,
              dim_,
              m_,
              ef_construction_,
              ef_search_,
              extra_info_max_size_,
              extra_info_actual_size_,
              refine_type_,
              bq_bits_query_,
              refine_k_,
              bq_use_fht_,
              sync_interval_type_,
              sync_interval_value_,
              prune_,
              refine_,
              ob_sparse_drop_ratio_build_,
              window_size_,
              ob_sparse_drop_ratio_search_);
  OB_UNIS_ENCODE_ARRAY(endpoint_, OB_MAX_ENDPOINT_LENGTH);
  return ret;
}

OB_DEF_DESERIALIZE(ObVectorIndexAlgorithmHeader)
{
  int ret = OB_SUCCESS;
  OB_UNIS_DECODE(type_);
  return ret;
}

OB_DEF_DESERIALIZE(ObVectorIndexParam)
{
  int ret = OB_SUCCESS;
  LST_DO_CODE(OB_UNIS_DECODE,
              type_,
              lib_,
              dist_algorithm_,
              dim_,
              m_,
              ef_construction_,
              ef_search_,
              extra_info_max_size_,
              extra_info_actual_size_,
              refine_type_,
              bq_bits_query_,
              refine_k_,
              bq_use_fht_,
              sync_interval_type_,
              sync_interval_value_,
              prune_,
              refine_,
              ob_sparse_drop_ratio_build_,
              window_size_,
              ob_sparse_drop_ratio_search_);
  OB_UNIS_DECODE_ARRAY(endpoint_, OB_MAX_ENDPOINT_LENGTH);
  return ret;
}

bool can_load_initial_base(ObPluginVectorIndexAdaptor &adapter)
{
  auto *data = adapter.get_snap_data_();
  return data != nullptr && !data->is_inited() && ATOMIC_LOAD(&data->rb_flag_)
      && adapter.get_snapshot_key_prefix().empty()
      && (adapter.get_create_type() == CreateTypeComplete || adapter.get_create_type() == CreateTypeFullPartial)
      && DeltaCheckpoint::supports_flat_tail(adapter);
}

namespace
{
bool same_base(const ObString &key, const ObString &prefix)
{
  return !prefix.empty() && key.length() > prefix.length() && key.ptr()[prefix.length()] == '_'
      && key.prefix_match(prefix);
}
} // namespace

// Decode privately: try_init_snap_data publishes is_init_ before VSAG has
// consumed its stream. Readers of the live graph must never see that state.
class InitialBaseLoad final : public lib::Threads
{
public:
  explicit InitialBaseLoad(ObPluginVectorIndexAdaptor &adapter)
      : slot_(*adapter.snap_data_), candidate_(adapter.get_allocator(), adapter.parent_mem_ctx_),
        deadline_(THIS_WORKER.get_timeout_ts())
  {
    set_run_wrapper(server_run_wrapper());
  }

  ~InitialBaseLoad()
  {
    ATOMIC_STORE(&cancelled_, true);
    join_reader();
    if (owns_slot_) {
      ATOMIC_STORE(&slot_.loading_base_, false);
    }
    if (owns_worker_) {
      worker_busy_.clear();
    }
  }

  static bool needs_version_check(ObVectorIndexMemData &data, SCN scn)
  {
    return data.is_inited() && !data.initial_base_prefix_.empty() && scn < data.initial_base_visible_at_;
  }

  static void *query_index(ObPluginVectorIndexAdaptor &adapter, ObVectorQueryAdaptorResultContext &ctx)
  {
    auto *view = ctx.get_bitmaps();
    if (view != nullptr) {
      if (view->base_missing_) {
        return nullptr;
      }
      if (view->initial_base_ != nullptr && view->initial_base_->historical_) {
        return view->initial_base_->candidate_.get_snap_index();
      }
    }
    return adapter.is_mem_data_init_atomic(VIRT_SNAP) ? adapter.get_snap_index() : nullptr;
  }

  static ObPluginVectorIndexAdaptor &select(ObPluginVectorIndexAdaptor &live, VectorQueryBitmapView *view)
  {
    auto *load = view != nullptr ? view->initial_base_ : nullptr;
    return load != nullptr && load->historical_ ? load->candidate_ : live;
  }

  // A snapshot predating the first Base still needs a private Delta. In
  // particular, a pre-filter retry must not materialize those VIDs in live.
  static int use_empty_base(ObPluginVectorIndexAdaptor &live, ObVectorQueryAdaptorResultContext &ctx)
  {
    auto &load = ctx.get_bitmaps()->initial_base_;
    if (load != nullptr && load->historical_) {
      return OB_SUCCESS;
    }
    void *storage = ctx.get_tmp_allocator()->alloc(sizeof(InitialBaseLoad));
    if (storage == nullptr) {
      return OB_ALLOCATE_MEMORY_FAILED;
    }
    load = new (storage) InitialBaseLoad(live);
    const int ret = load->prepare(live);
    load->historical_ = OB_SUCCESS == ret;
    return ret;
  }

  static void release(VectorQueryBitmapView *view)
  {
    if (view != nullptr && view->initial_base_ != nullptr) {
      view->initial_base_->~InitialBaseLoad();
      view->initial_base_ = nullptr;
    }
  }

  static void start_early(ObPluginVectorIndexAdaptor &adapter, ObVectorQueryAdaptorResultContext &ctx, SCN scn)
  {
    auto *view = ctx.get_bitmaps();
    if (ctx.get_ls_leader() && view->initial_base_ == nullptr && scn.is_valid_and_not_min()
        && can_load_initial_base(adapter) && !ATOMIC_LOAD(&adapter.snap_data_->saw_empty_base_)
        && !worker_busy_.test_and_set()) {
      void *storage = ctx.get_tmp_allocator()->alloc(sizeof(InitialBaseLoad));
      if (nullptr == storage) {
        worker_busy_.clear();
      } else {
        auto *task = new (storage) InitialBaseLoad(adapter);
        task->owns_worker_ = true;
        task->scn_ = scn;
        if (task->claim() && can_load_initial_base(adapter)
            && OB_SUCCESS == task->prepare(adapter) && task->start_reader()) {
          view->initial_base_ = task;
        } else {
          task->~InitialBaseLoad();
        }
      }
    }
  }

  static int load_for_query(ObPluginVectorIndexAdaptor &adapter, ObVectorQueryAdaptorResultContext &ctx,
                            ObVectorQueryConditions &query, blocksstable::ObDatumRow &row)
  {
    auto *view = ctx.get_bitmaps();
    if (view->initial_base_ == nullptr) {
      void *storage = ctx.get_tmp_allocator()->alloc(sizeof(InitialBaseLoad));
      if (storage == nullptr) {
        return OB_ALLOCATE_MEMORY_FAILED;
      }
      view->initial_base_ = new (storage) InitialBaseLoad(adapter);
    }
    auto &loader = *view->initial_base_;
    if (loader.historical_) {
      return OB_SUCCESS;
    }
    const int status = loader.complete(adapter, query, row, false);
    if (!loader.historical_) {
      release(view);
    }
    return status;
  }

  int complete(ObPluginVectorIndexAdaptor &adapter, ObVectorQueryConditions &query,
               blocksstable::ObDatumRow &row, bool background)
  {
    int ret = OB_SUCCESS;
    const ObString key = row.storage_datums_[0].get_string();
    if (started_) {
      {
        std::unique_lock<std::mutex> guard(mutex_);
        while (!finished_) {
          done_.wait_for(guard, std::chrono::milliseconds(10));
          if (OB_FAIL(THIS_WORKER.check_status())) {
            ATOMIC_STORE(&cancelled_, true);
            break;
          }
        }
      }
      join_reader();
      LOG_INFO("HNSW early Base read", K_(result), K_(read_us), K_(scn));
    } else {
      // A sync task can defer to an active query. Other readers need the
      // graph before returning, but must still respect their SQL deadlines.
      while (!slot_.is_inited() && !claim()) {
        if (background) {
          return OB_SUCCESS;
        } else if (OB_FAIL(THIS_WORKER.check_status())) {
          return ret;
        }
        ob_usleep(1000);
      }
    }
    const bool installed = slot_.is_inited();
    if (OB_FAIL(THIS_WORKER.check_status())) {
    } else if (installed && (background || same_base(key, adapter.get_snapshot_key_prefix()))) {
      // Another owner published this generation during the Index ID scan.
    } else if (!installed && (!owns_slot_ || !can_load_initial_base(adapter))) {
      ret = OB_SCHEMA_EAGAIN;
    } else if (!owns_worker_ && OB_FAIL(prepare(adapter))) {
    } else if (!owns_worker_ && OB_FAIL(candidate_.deserialize_snap_data(&query, &row))) {
    } else if (owns_worker_ && OB_FAIL(result_)) {
    } else if (owns_worker_ && !same_base(key, candidate_.get_snapshot_key_prefix())) {
      // Only the speculative reader used an independent iterator. The
      // synchronous decoder already copied the key before advancing row.
      ret = OB_SCHEMA_EAGAIN;
    } else if (installed) {
      historical_ = true;
    } else {
      // Matching the SQL snapshot alone is insufficient for historical
      // reads. Only publish a generation still visible at the latest SCN.
      SCN latest;
      auto *txs = server_service<transaction::ObTransService>();
      if (OB_ISNULL(txs)) {
        ret = OB_NOT_INIT;
      } else if (OB_FAIL(txs->get_read_snapshot_version(deadline_, latest))) {
      } else if (OB_FAIL(read_snapshot(latest, false))) {
        if (ret == OB_STATE_NOT_MATCH) {
          // A pinned reader can still search its own historical graph, but
          // must not publish it or make newer readers wait for its lifetime.
          historical_ = !background;
          ret = OB_SUCCESS;
        }
      } else if (OB_FAIL(THIS_WORKER.check_status())) {
      } else {
        ret = publish(adapter, latest);
      }
    }
    if (historical_ && owns_slot_) {
      ATOMIC_STORE(&slot_.loading_base_, false);
      owns_slot_ = false;
    }
    return ret;
  }

private:
  bool claim()
  {
    owns_slot_ = ATOMIC_BCAS(&slot_.loading_base_, false, true);
    return owns_slot_;
  }

  int prepare(ObPluginVectorIndexAdaptor &adapter)
  {
    int ret = OB_SUCCESS;
    candidate_.set_create_type(CreateTypeComplete);
    candidate_.all_vsag_use_mem_ = adapter.all_vsag_use_mem_;
    if (OB_FAIL(resolve_checkpoint_identity(adapter, candidate_))) {
    } else if (OB_FAIL(candidate_.init(adapter.parent_mem_ctx_, adapter.all_vsag_use_mem_))) {
    }
    return ret;
  }

  bool start_reader()
  {
    if (OB_SUCCESS != start()) {
      return false;
    }
    // Thread::start can report success before ThreadRoot is initialized.
    // Wait only for entry into run1, not for the LOB read. The caller
    // destroys an unacknowledged task and joins it before releasing the slot.
    started_ = true;
    std::unique_lock<std::mutex> guard(mutex_);
    return done_.wait_for(guard, std::chrono::milliseconds(100), [this] { return entered_; });
  }

  void join_reader()
  {
    if (started_) {
      wait();
      started_ = false;
    }
  }

  void run1() override
  {
    {
      std::lock_guard<std::mutex> guard(mutex_);
      entered_ = true;
      done_.notify_one();
    }
    if (ATOMIC_LOAD(&cancelled_)) {
      return;
    }
    THIS_WORKER.set_timeout_ts(deadline_);
    const int64_t begin = ObTimeUtility::current_time();
    result_ = read_snapshot(scn_, true);
    read_us_ = ObTimeUtility::current_time() - begin;
    std::lock_guard<std::mutex> guard(mutex_);
    finished_ = true;
    done_.notify_one();
  }

  int read_snapshot(SCN scn, bool decode)
  {
    int ret = OB_SUCCESS;
    ObArenaAllocator arena("VecColdBase");
    storage::ObTableScanParam scan;
    schema::ObTableParam table(arena);
    ObNewRowIterator *iter = nullptr;
    auto *access = server_service<storage::ObAccessService>();
    auto *lob = server_service<common::ObILobReadService>();
    if (OB_ISNULL(access) || OB_ISNULL(lob)) {
      ret = OB_NOT_INIT;
    } else if (OB_FAIL(ObPluginVectorIndexUtils::read_local_tablet(&candidate_, scn,
                   schema::INDEX_TYPE_VEC_INDEX_SNAPSHOT_DATA_LOCAL, arena, arena, scan, table, iter))) {
    } else {
      blocksstable::ObDatumRow *row = nullptr;
      auto *rows = static_cast<storage::ObTableScanIterator *>(iter);
      if (OB_FAIL(ObPluginVectorIndexUtils::next_base_row(*rows, row))) {
        if (ret == OB_ITER_END) {
          ret = decode ? OB_SCHEMA_EAGAIN : OB_STATE_NOT_MATCH;
        }
      } else if (decode) {
        ObVectorQueryConditions query;
        const common::ObLobReadOptions options(*lob, deadline_);
        query.lob_read_options_ = &options;
        query.scan_param_ = &scan;
        query.row_iter_ = iter;
        ret = candidate_.deserialize_snap_data(&query, row, &cancelled_);
      } else if (!same_base(row->storage_datums_[0].get_string(), candidate_.get_snapshot_key_prefix())) {
        ret = OB_STATE_NOT_MATCH;
      }
    }
    if (iter != nullptr && access != nullptr) {
      access->revert_scan_iter(iter);
    }
    return ret;
  }

  int publish(ObPluginVectorIndexAdaptor &adapter, SCN verified_at)
  {
    int ret = OB_SUCCESS;
    auto &source = *candidate_.snap_data_;
    const auto &prefix = candidate_.get_snapshot_key_prefix();
    TCWLockGuard lock(slot_.mem_data_rwlock_);
    if (adapter.snap_data_ != &slot_ || !can_load_initial_base(adapter) || slot_.index_ != nullptr) {
      ret = OB_SCHEMA_EAGAIN;
    } else if (!source.is_inited() || source.index_ == nullptr || prefix.empty()
               || prefix.length() > sizeof(slot_.base_key_)) {
      ret = OB_INVALID_DATA;
    } else {
      MEMCPY(slot_.base_key_, prefix.ptr(), prefix.length());
      slot_.initial_base_prefix_.assign_ptr(slot_.base_key_, prefix.length());
      std::swap(slot_.mem_ctx_, source.mem_ctx_);
      std::swap(slot_.index_, source.index_);
      ATOMIC_STORE(&source.is_init_, false);
      slot_.initial_base_visible_at_ = verified_at;
      slot_.set_inited();
      adapter.close_snap_data_rb_flag();
      LOG_INFO("HNSW initial Base installed", K(prefix), KP(&slot_));
    }
    return ret;
  }

  ObVectorIndexMemData &slot_;
  ObPluginVectorIndexAdaptor candidate_;
  const int64_t deadline_;
  SCN scn_{};
  int result_ = OB_NOT_RUNNING;
  int64_t read_us_ = 0;
  bool owns_slot_ = false;
  bool owns_worker_ = false;
  bool started_ = false;
  bool cancelled_ = false;
  bool historical_ = false;
  std::mutex mutex_;
  std::condition_variable done_;
  bool entered_ = false;
  bool finished_ = false;
  inline static std::atomic_flag worker_busy_ = ATOMIC_FLAG_INIT;
};

int sync_initial_base(ObPluginVectorIndexAdaptor &adapter, ObVectorQueryConditions &query,
                      blocksstable::ObDatumRow &first_row)
{
  InitialBaseLoad loader(adapter);
  return loader.complete(adapter, query, first_row, true);
}

ObPluginVectorIndexAdaptor &ObPluginVectorIndexAdaptor::query_adapter(ObVectorQueryAdaptorResultContext &ctx)
{
  return InitialBaseLoad::select(*this, ctx.get_bitmaps());
}

ObVectorQueryAdaptorResultContext::~ObVectorQueryAdaptorResultContext() {
  status_ = PVQ_START;
  flag_ = PVQP_MAX;
  if (OB_NOT_NULL(bitmaps_)) {
    if (OB_NOT_NULL(bitmaps_->insert_bitmap_)) {
      lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapADPA"));
      roaring::api::roaring64_bitmap_free(bitmaps_->insert_bitmap_);
    }
    if (OB_NOT_NULL(bitmaps_->delete_bitmap_)) {
      lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapADPB"));
      roaring::api::roaring64_bitmap_free(bitmaps_->delete_bitmap_);
    }
  }
  if (OB_NOT_NULL(pre_filter_)) {
    pre_filter_->reset();
  }
  if (OB_NOT_NULL(incr_iter_ctx_)) {
    obvectorutil::delete_iter_ctx(incr_iter_ctx_);
  }
  if (OB_NOT_NULL(snap_iter_ctx_)) {
    obvectorutil::delete_iter_ctx(snap_iter_ctx_);
  }

  InitialBaseLoad::release(bitmaps_);
  batch_allocator_.reset();
  search_allocator_.reset();
};

uint64_t ObVectorQueryAdaptorResultContext::select_tail_batch(uint64_t after_vid, int64_t limit)
{
  // IDs are ordered. Advance even over NULLs, which never become graph members.
  while (if_next_batch() && after_vid != 0 && get_vids()[get_curr_idx()].get_uint64() <= after_vid) {
    ++vec_data_.curr_idx_;
  }
  uint64_t next_cursor = 0;
  if (get_count() - get_curr_idx() > limit) {
    vec_data_.count_ = get_curr_idx() + limit;
    next_cursor = get_vids()[get_count() - 1].get_uint64();
  }
  return next_cursor;
}

int ObVectorQueryAdaptorResultContext::init_bitmaps()
{
  INIT_SUCC(ret);
  if (OB_ISNULL(tmp_allocator_)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_NOT_NULL(bitmaps_)) {
    // bitmap has already been initialized
  } else {
    VectorQueryBitmapView *bitmaps = nullptr;
    void *storage = tmp_allocator_->alloc(sizeof(VectorQueryBitmapView));
    if (OB_ISNULL(storage)) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else {
      bitmaps = new (storage) VectorQueryBitmapView{};
      lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapADPC"));
      CROARING_TRY_CATCH(bitmaps->insert_bitmap_ = roaring::api::roaring64_bitmap_create());
      if (OB_SUCC(ret) && OB_ISNULL(bitmaps->insert_bitmap_)) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else if (ret == OB_ALLOCATE_MEMORY_FAILED) {
        bitmaps->insert_bitmap_ = nullptr;
      }
      CROARING_TRY_CATCH(bitmaps->delete_bitmap_ = roaring::api::roaring64_bitmap_create());
      if (OB_SUCC(ret) && OB_ISNULL(bitmaps->delete_bitmap_)) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else if (ret == OB_ALLOCATE_MEMORY_FAILED) {
        bitmaps->delete_bitmap_ = nullptr;
      }
    }
    if (OB_FAIL(ret)) {
      if (OB_NOT_NULL(bitmaps)) {
        if (OB_NOT_NULL(bitmaps->insert_bitmap_)) {
          lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapADPA"));
          roaring::api::roaring64_bitmap_free(bitmaps->insert_bitmap_);
          bitmaps->insert_bitmap_ = nullptr;
        }
        if (OB_NOT_NULL(bitmaps->delete_bitmap_)) {
          lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapADPB"));
          roaring::api::roaring64_bitmap_free(bitmaps->delete_bitmap_);
          bitmaps->delete_bitmap_ = nullptr;
        }
        tmp_allocator_->free(bitmaps);
        bitmaps = nullptr;
      }
      bitmaps_ = nullptr;
    } else {
      bitmaps_ = bitmaps;
    }
  }
  return ret;
}

int ObVectorQueryAdaptorResultContext::init_prefilter(const int64_t &min, const int64_t &max)
{
  INIT_SUCC(ret);
  if (OB_ISNULL(tmp_allocator_)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObHnswBitmapFilter *vsag_filter = nullptr;
    if (OB_ISNULL(vsag_filter = OB_NEWx(ObHnswBitmapFilter, tmp_allocator_, ObHnswBitmapFilter::FilterType::BYTE_ARRAY, 0, tmp_allocator_))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_FAIL(vsag_filter->init(min, max))) {
    } else {
      pre_filter_ = vsag_filter;
    }
  }
  return ret;
}

int ObVectorQueryAdaptorResultContext::init_prefilter(void *adaptor, double selectivity,
                                                      const ObIArray<const ObNewRange *> &range,
                                                      const sql::ExprFixedArray &rowkey_exprs,
                                                      const ObIArray<int64_t> &extra_in_rowkey_idxs)
{
  INIT_SUCC(ret);
  if (OB_ISNULL(tmp_allocator_)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObHnswBitmapFilter *vsag_filter = nullptr;
    if (OB_ISNULL(vsag_filter = OB_NEWx(ObHnswBitmapFilter, tmp_allocator_, ObHnswBitmapFilter::FilterType::BYTE_ARRAY, 0, tmp_allocator_))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_FAIL(vsag_filter->init(adaptor, selectivity, range, rowkey_exprs, extra_in_rowkey_idxs))) {
    } else {
      pre_filter_ = vsag_filter;
    }
  }
  return ret;
}


bool ObVectorQueryAdaptorResultContext::is_prefilter_valid()
{
  bool bret = false;
  if (OB_NOT_NULL(pre_filter_)) {
    bret = pre_filter_->is_valid();
  }
  return bret;
}

bool ObVectorQueryAdaptorResultContext::is_range_prefilter()
{
  bool bret = false;
  if (OB_NOT_NULL(pre_filter_)) {
    bret = pre_filter_->is_valid() && pre_filter_->is_range_filter();
  }
  return bret;
}

// int ObVectorQueryAdaptorResultContext::set_vector(int64_t index, ObString &str)
int ObVectorQueryAdaptorResultContext::set_vector(int64_t index, const char *ptr, common::ObString::obstr_size_t size)
{
  INIT_SUCC(ret);
  char *copy_str = nullptr;
  if (index >= get_count()) {
    ret = OB_ERR_UNEXPECTED;
  } else if (size == 0 || OB_ISNULL(ptr)) {
    vec_data_.vectors_[index].reset();
  } else if (!is_sparse_vector() && size / sizeof(float) != get_dim()) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(copy_str = static_cast<char *>(batch_allocator_.alloc(size)))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    memcpy(copy_str, ptr, size);
    vec_data_.vectors_[index].reset();
    vec_data_.vectors_[index].set_string(ObVarcharType, copy_str, size);
  }

  return ret;
}

int ObVectorQueryAdaptorResultContext::set_extra_info(int64_t index, const ObRowkey &rowkey,
                                                      const ObIArray<int64_t> &extra_in_rowkey_idxs)
{
  INIT_SUCC(ret);
  int64_t extra_column_count = rowkey.get_obj_cnt();
  if (index >= get_count()) {
    ret = OB_ERR_UNEXPECTED;
  } else if (vec_data_.extra_column_count_ != extra_column_count) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(vec_data_.extra_info_objs_)) {
    ret = OB_ERR_UNEXPECTED;
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < extra_column_count; ++i) {
    vec_data_.extra_info_objs_[index * extra_column_count + i].reset();
    int64_t in_rowkey_idx = extra_in_rowkey_idxs.at(i);
    if (OB_FAIL(vec_data_.extra_info_objs_[index * extra_column_count + i].from_obj(
            rowkey.get_obj_ptr()[in_rowkey_idx], &batch_allocator_))) {
    }
  }

  return ret;
}

void free_memdata_resource(ObVectorIndexRecordType type,
                           ObVectorIndexMemData *&memdata,
                           ObIAllocator *allocator)
{
  LOG_INFO("free memdata", K(type), KP(memdata), K(allocator), K(lbt())); // remove later
  if (OB_NOT_NULL(memdata->bitmap_)) {
    if (OB_NOT_NULL(memdata->bitmap_->insert_bitmap_)) {
      lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapADPD"));
      roaring::api::roaring64_bitmap_free(memdata->bitmap_->insert_bitmap_);
      memdata->bitmap_->insert_bitmap_ = nullptr;
    }
    if (OB_NOT_NULL(memdata->bitmap_->delete_bitmap_)) {
      lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapADPE"));
      roaring::api::roaring64_bitmap_free(memdata->bitmap_->delete_bitmap_);
      memdata->bitmap_->delete_bitmap_ = nullptr;
    }
    if (OB_NOT_NULL(memdata->bitmap_)) {
      allocator->free(memdata->bitmap_);
      memdata->bitmap_ = nullptr;
    }
  }
  if (OB_NOT_NULL(memdata->index_)) {
    obvectorutil::delete_index(memdata->index_);
    LOG_INFO("delete vector index", K(type), KP(memdata->index_), K(lbt())); // remove later
    memdata->index_ = nullptr;
  }
  free_hnswsq_array_data(memdata, allocator);
  memdata->initial_base_prefix_.reset();
  ATOMIC_STORE(&memdata->is_init_, false);
}

void free_hnswsq_array_data(ObVectorIndexMemData *&memdata, ObIAllocator *allocator)
{
  if (OB_NOT_NULL(memdata->vid_array_)) {
    memdata->vid_array_->~ObArray();
    allocator->free(memdata->vid_array_);
    memdata->vid_array_ = nullptr;
  }
  if (OB_NOT_NULL(memdata->vec_array_)) {
    memdata->vec_array_->~ObArray();
    allocator->free(memdata->vec_array_);
    memdata->vec_array_ = nullptr;
  }
  if (OB_NOT_NULL(memdata->extra_info_buf_)) {
    memdata->extra_info_buf_->~ObVecExtraInfoBuffer();
    allocator->free(memdata->extra_info_buf_);
    memdata->extra_info_buf_ = nullptr;
  }
}

int try_free_memdata_resource(ObVectorIndexRecordType type,
                              ObVectorIndexMemData *&memdata,
                              ObIAllocator *allocator)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(memdata)) {
    // do nothing
  } else if (OB_ISNULL(allocator)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (memdata->dec_ref_and_check_release()) {
    free_memdata_resource(type, memdata, allocator);
    if (OB_NOT_NULL(memdata->mem_ctx_)) {
      memdata->mem_ctx_->~ObVsagMemContext();
      allocator->free(memdata->mem_ctx_);
      memdata->mem_ctx_ = nullptr;
    }
    allocator->free(memdata);
    memdata = nullptr;
  } else {
    // do nothing
  }
  return ret;
}

// The adapter guard pins the adapter, and the adapter retains its shared
// Delta. Writers can run concurrently until a checkpoint acquires exclusivity.
class ObPluginVectorIndexAdaptor::DeltaMutationGuard
{
public:
  explicit DeltaMutationGuard(ObVectorIndexMemData &data) : data_(data), lock_(data.checkpoint_lock_) {}

  void record_changes(uint64_t count)
  {
    if (count > 0) {
      ATOMIC_AAF(&data_.checkpoint_changes_, count);
      if (0 == ATOMIC_LOAD(&data_.checkpoint_dirty_since_)) {
        ATOMIC_BCAS(&data_.checkpoint_dirty_since_, 0, ObTimeUtility::fast_current_time());
      }
    }
  }

private:
  ObVectorIndexMemData &data_;
  TCRLockGuard lock_;
};

ObPluginVectorIndexAdaptor::ObPluginVectorIndexAdaptor(common::ObIAllocator *allocator,
                                                       lib::MemoryContext &entity)
  : create_type_(CreateTypeMax), type_(VIAT_MAX),
    algo_data_(nullptr), incr_data_(nullptr), snap_data_(nullptr), vbitmap_data_(nullptr),
    snapshot_tablet_id_(ObTabletID(ObTabletID::INVALID_TABLET_ID)),
    inc_tablet_id_(ObTabletID(ObTabletID::INVALID_TABLET_ID)),
    vbitmap_tablet_id_(ObTabletID(ObTabletID::INVALID_TABLET_ID)),
    data_tablet_id_(ObTabletID(ObTabletID::INVALID_TABLET_ID)),
    rowkey_vid_tablet_id_(ObTabletID(ObTabletID::INVALID_TABLET_ID)),
    vid_rowkey_tablet_id_(ObTabletID(ObTabletID::INVALID_TABLET_ID)),
    embedded_tablet_id_(ObTabletID(ObTabletID::INVALID_TABLET_ID)),
    inc_table_id_(OB_INVALID_ID), vbitmap_table_id_(OB_INVALID_ID),
    snapshot_table_id_(OB_INVALID_ID), data_table_id_(OB_INVALID_ID),
    embedded_table_id_(OB_INVALID_ID),
    rowkey_vid_table_id_(OB_INVALID_ID), vid_rowkey_table_id_(OB_INVALID_ID),
    ref_cnt_(0), idle_cnt_(0), mem_check_cnt_(0), is_mem_limited_(false), all_vsag_use_mem_(nullptr), allocator_(allocator),
    parent_mem_ctx_(entity), index_identity_(), follower_sync_statistics_(), is_in_opt_task_(false), need_be_optimized_(false), extra_info_column_count_(0),
    query_lock_(), reload_finish_(false), sparse_vector_type_(nullptr), is_need_vid_(true), last_embedding_time_(ObTimeUtility::fast_current_time())
{
}

ObPluginVectorIndexAdaptor::~ObPluginVectorIndexAdaptor()
{
  int ret = OB_SUCCESS;
  LOG_INFO("destruct adaptor and free resources", K(is_complete()), K(this), KPC(this), K(lbt())); // remove later
  // inc
  if (OB_NOT_NULL(incr_data_)
      && (OB_FAIL(try_free_memdata_resource(VIRT_INC, incr_data_, allocator_)))) {
  }

  if (OB_SUCC(ret)
      && OB_NOT_NULL(vbitmap_data_)
      && OB_FAIL(try_free_memdata_resource(VIRT_BITMAP, vbitmap_data_, allocator_))) {
  }

  if (OB_SUCC(ret)
      && OB_NOT_NULL(snap_data_)
      && OB_FAIL(try_free_memdata_resource(VIRT_SNAP, snap_data_, allocator_))) {
  }

  free_sparse_vector_type_mem();

  // use another memdata struct for the following?
  if (OB_NOT_NULL(allocator_)) {
    if(!index_identity_.empty()) {
      allocator_->free(index_identity_.ptr());
      index_identity_.reset();
    }
    if (OB_NOT_NULL(algo_data_)) {
      allocator_->free(algo_data_);
      algo_data_ = nullptr;
    }
    if(!snapshot_key_prefix_.empty()) {
      allocator_->free(snapshot_key_prefix_.ptr());
      snapshot_key_prefix_.reset();
    }
  }
}

int ObPluginVectorIndexAdaptor::init_mem(ObVectorIndexMemData *&table_info)
{
  INIT_SUCC(ret);
  ObVectorIndexMemData *data = nullptr;
  if (OB_NOT_NULL(table_info)) {
    // do nothing
  } else if (OB_ISNULL(get_allocator())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_ISNULL(data = OB_NEWx(ObVectorIndexMemData, get_allocator()))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_ISNULL(data->mem_ctx_ = OB_NEWx(ObVsagMemContext, get_allocator(), all_vsag_use_mem_))) {
    data->~ObVectorIndexMemData();
    get_allocator()->free(data);
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    // The adapter destructor must only see fully owned references.
    data->scn_.set_min();
    data->inc_ref();
    table_info = data;
  }
  return ret;
}

bool ObPluginVectorIndexAdaptor::is_mem_data_init_atomic(ObVectorIndexRecordType type)
{
  bool bret = false;
  if (type == VIRT_INC) {
    bret = (OB_NOT_NULL(incr_data_) && incr_data_->is_inited());
  } else if (type == VIRT_BITMAP) {
    bret = (OB_NOT_NULL(vbitmap_data_) && vbitmap_data_->is_inited());
  } else if (type == VIRT_SNAP) {
    bret = (OB_NOT_NULL(snap_data_) && snap_data_->is_inited());
  }
  return bret;
}

int ObPluginVectorIndexAdaptor::init(lib::MemoryContext &parent_mem_ctx, uint64_t *all_vsag_use_mem)
{
  INIT_SUCC(ret);

  if (OB_ISNULL(get_allocator())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(init_mem(incr_data_))) {
  } else if (OB_FAIL(init_mem(vbitmap_data_))) {
  } else if (OB_FAIL(init_mem(snap_data_))) {
  } else if (OB_FAIL(init_sparse_vector_type())) {
  } else {
    parent_mem_ctx_ = parent_mem_ctx;
    all_vsag_use_mem_ = all_vsag_use_mem;
  }
  // fail in middle success inited mem resouce should be released by the caller
  return ret;
}

int ObPluginVectorIndexAdaptor::init(ObString init_str, int64_t dim, lib::MemoryContext &parent_mem_ctx, uint64_t *all_vsag_use_mem)
{
  INIT_SUCC(ret);
  ObVectorIndexAlgorithmType type;

  if (OB_ISNULL(get_allocator())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(init_mem(incr_data_))) {
  } else if (OB_FAIL(init_mem(vbitmap_data_))) {
  } else if (OB_FAIL(init_mem(snap_data_))) {
  } else if (OB_FAIL(set_param(init_str, dim))){
  } else if (OB_FAIL(init_sparse_vector_type())) {
  } else {
    parent_mem_ctx_ = parent_mem_ctx;
    all_vsag_use_mem_ = all_vsag_use_mem;
  }
  // fail in middle success inited mem resouce should be released by the caller
  return ret;
}

int ObPluginVectorIndexAdaptor::set_param(ObString init_str, int64_t dim)
{
  INIT_SUCC(ret);
  ObVectorIndexParam *hnsw_param = nullptr;
  if (OB_NOT_NULL(algo_data_)) {
    // do nothing
  } else if (OB_ISNULL(get_allocator())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_ISNULL(hnsw_param = static_cast<ObVectorIndexParam *>
                            (get_allocator()->alloc(sizeof(ObVectorIndexParam))))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_FALSE_IT(hnsw_param->reset())) {
  } else if (OB_FAIL(ObVectorIndexUtil::parser_params_from_string(init_str, ObVectorIndexType::VIT_HNSW_INDEX, *hnsw_param))) {
  } else {
    type_ = hnsw_param->type_;
    algo_data_ = hnsw_param;
    hnsw_param->dim_ = dim;
    LOG_INFO("init vector index adapter with param", KPC(hnsw_param)); // change log to debug level later
  }

  if (OB_FAIL(ret)) {
    if (OB_NOT_NULL(hnsw_param)) {
      get_allocator()->free(hnsw_param);
      hnsw_param = nullptr;
    }
  }
  return ret;
}


int ObPluginVectorIndexAdaptor::get_dim(int64_t &dim)
{
  INIT_SUCC(ret);
  // TODO [WORKDOC] work document NO.1
  if (type_ == VIAT_HNSW ||
      type_ == VIAT_HNSW_SQ ||
      type_ == VIAT_HGRAPH ||
      type_ == VIAT_HNSW_BQ ||
      type_ == VIAT_IPIVF) {
    ObVectorIndexParam *param = nullptr;
    if (OB_ISNULL(param = static_cast<ObVectorIndexParam*>(algo_data_))) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      dim = param->dim_;
    }
  } else {
    ret = OB_NOT_SUPPORTED;
  }
  return ret;
}

int ObPluginVectorIndexAdaptor::get_extra_info_actual_size(int64_t &extra_info_actual_size)
{
  INIT_SUCC(ret);
  if (type_ == VIAT_HNSW ||
     type_ == VIAT_HNSW_SQ ||
     type_ == VIAT_HGRAPH ||
     type_ == VIAT_HNSW_BQ ||
     type_ == VIAT_IPIVF) {
    ObVectorIndexParam *param = nullptr;
    if (OB_ISNULL(param = static_cast<ObVectorIndexParam*>(algo_data_))) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      extra_info_actual_size = param->extra_info_actual_size_;
    }
  } else {
    ret = OB_NOT_SUPPORTED;
  }
  return ret;
}

int ObPluginVectorIndexAdaptor::get_hnsw_param(ObVectorIndexParam *&param)
{
  INIT_SUCC(ret);
  if (type_ == VIAT_HNSW ||
      type_ == VIAT_HNSW_SQ ||
      type_ == VIAT_HNSW_BQ ||
      type_ == VIAT_HGRAPH ||
      type_ == VIAT_IPIVF) {
    if (OB_ISNULL(param = static_cast<ObVectorIndexParam*>(algo_data_))) {
      ret = OB_ERR_UNEXPECTED;
    }
  } else {
    ret = OB_NOT_SUPPORTED;
  }
  return ret;
}

int ObPluginVectorIndexAdaptor::fill_vector_index_info(ObVectorIndexInfo &info)
{
  int ret = OB_SUCCESS;
  // table_id
  info.rowkey_vid_table_id_ = rowkey_vid_table_id_;
  info.vid_rowkey_table_id_ = vid_rowkey_table_id_;
  info.inc_index_table_id_ = inc_table_id_;
  info.vbitmap_table_id_ = vbitmap_table_id_;
  info.snapshot_index_table_id_ = snapshot_table_id_;
  info.data_table_id_ = data_table_id_;
  // tablet_id
  info.rowkey_vid_tablet_id_ = rowkey_vid_tablet_id_.id();
  info.vid_rowkey_tablet_id_ = vid_rowkey_tablet_id_.id();
  info.inc_index_tablet_id_ = inc_tablet_id_.id();
  info.vbitmap_tablet_id_ = vbitmap_tablet_id_.id();
  info.snapshot_index_tablet_id_ = snapshot_tablet_id_.id();
  info.data_tablet_id_ = data_tablet_id_.id();
  info.embedded_tablet_id_ = embedded_tablet_id_.id();
  ObVectorIndexParam *param;
  int64_t pos = 0;

  if (OB_FAIL(databuff_printf(info.statistics_,
                 sizeof(info.statistics_), pos,
                 "is_complete=%d;", is_complete()))) {
  } else if (type_ == VIAT_MAX) {
    // partial adapter without index configuration
  } else if (OB_FAIL(get_hnsw_param(param))) {
  } else {
    ObCStringHelper helper;
    if (OB_FAIL(databuff_printf(info.statistics_,
                   sizeof(info.statistics_), pos,
                   "param=%s;", helper.convert(*param)))) {
    }
  }
  if (OB_FAIL(ret)) {
    // do nothing
  } else if (OB_FAIL(databuff_printf(info.statistics_,
                      sizeof(info.statistics_), pos,
                      "snap_index_type=%d;", int(get_snap_index_type())))) {
  }
  if (FAILEDx(databuff_printf(info.statistics_,
                 sizeof(info.statistics_), pos,
                 "ref_cnt=%" PRId64 ";",  ATOMIC_LOAD(&ref_cnt_) - 1))) { // delete the virtual table ref
  } else if (OB_FAIL(databuff_printf(info.statistics_,
             sizeof(info.statistics_), pos, "idle_cnt=%" PRId64 ";", idle_cnt_))) {
  } else if (!index_identity_.empty()) {
    ObCStringHelper helper;
    if (OB_FAIL(databuff_printf(
               info.statistics_, sizeof(info.statistics_), pos,
               "index=%s;", helper.convert(index_identity_)))) {
    }
  }
  if (OB_FAIL(ret)) {
    // do nothing
  } else if (nullptr != incr_data_ && OB_FAIL(databuff_printf(
             info.statistics_, sizeof(info.statistics_), pos,
             "incr_data.scn=%" PRIu64 ";", incr_data_->scn_.get_val_for_inner_table_field()))) {
  } else if (nullptr != vbitmap_data_ && OB_FAIL(databuff_printf(
             info.statistics_, sizeof(info.statistics_), pos,
             "vbitmap_data.scn=%" PRIu64 ";", vbitmap_data_->scn_.get_val_for_inner_table_field()))) {
  } else if (nullptr != snap_data_ && OB_FAIL(databuff_printf(
             info.statistics_, sizeof(info.statistics_), pos,
             "snap_data.scn=%" PRIu64 ";", snap_data_->scn_.get_val_for_inner_table_field()))) {
  } else if (nullptr != all_vsag_use_mem_ && OB_FAIL(databuff_printf(
             info.statistics_, sizeof(info.statistics_), pos,
             "all_index_mem_used=%" PRIu64 ";", ATOMIC_LOAD(all_vsag_use_mem_)))) {
  } else {
    ObRbMemMgr *mem_mgr = nullptr;
    
    if (OB_ISNULL(mem_mgr = ::oceanbase::share::server_service<::oceanbase::common::ObRbMemMgr>())) {
      int ret = OB_ERR_UNEXPECTED;
      LOG_ERROR("mem_mgr is null");
    } else if (OB_FAIL(databuff_printf(
               info.statistics_, sizeof(info.statistics_), pos,
               "all_index_bitmap_used=%" PRIu64 ";", mem_mgr->get_vec_idx_used()))) {
    }
  }
  // The follower watermark can lag the last small batch indefinitely.
  // Report physical Delta nodes without moving that scheduling watermark.
  uint64_t incr_count = follower_sync_statistics_.incr_count_;
  if (OB_SUCC(ret) && DeltaCheckpoint::supports(*this) && is_mem_data_init_atomic(VIRT_INC)) {
    int64_t nodes = 0;
    TCRLockGuard guard(incr_data_->mem_data_rwlock_);
    if (OB_SUCCESS == get_inc_index_row_cnt(nodes)) {
      incr_count = nodes;
    }
  }
  pos = 0;
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(databuff_printf(info.sync_info_, sizeof(info.sync_info_), pos,
             "incr_cnt=%" PRIu64 ";", incr_count))) {
  } else if (OB_FAIL(databuff_printf(info.sync_info_, sizeof(info.sync_info_), pos,
             "vbitmap_cnt=%" PRIu64 ";", follower_sync_statistics_.vbitmap_count_))) {
  } else if (OB_FAIL(databuff_printf(info.sync_info_, sizeof(info.sync_info_), pos,
             "snap_cnt=%" PRIu64 ";", follower_sync_statistics_.snap_count_))) {
  } else if (OB_FAIL(databuff_printf(info.sync_info_, sizeof(info.sync_info_), pos,
             "sync_total_cnt=%" PRIu64 ";", follower_sync_statistics_.sync_count_))) {
  } else if (OB_FAIL(databuff_printf(info.sync_info_, sizeof(info.sync_info_), pos,
             "sync_fail_cnt=%" PRIu64 ";", follower_sync_statistics_.sync_fail_))) {
  }
  return ret;
}

int ObPluginVectorIndexAdaptor::init_mem_data(ObVectorIndexRecordType type, ObVectorIndexAlgorithmType enforce_type)
{
  INIT_SUCC(ret);
  ObVectorIndexParam *param = nullptr;
  const char* const DATATYPE_FLOAT32 = "float32";
  const char* DATATYPE_SPARSE = "sparse";
  if (OB_FAIL(get_hnsw_param(param))) {
  } else if (type == VIRT_INC) {
    DeltaMutationGuard mutation(*incr_data_);
    TCWLockGuard lock_guard(incr_data_->mem_data_rwlock_);
    if (!incr_data_->is_inited()) {
      if (OB_FAIL(incr_data_->mem_ctx_->init(parent_mem_ctx_, all_vsag_use_mem_))) {
      } else if (param->type_ == VIAT_IPIVF) {
        lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIndexVsagADP"));
        if (OB_FAIL(obvectorutil::create_index(incr_data_->index_,
                                                      param->type_,
                                                      DATATYPE_SPARSE,
                                                      VEC_INDEX_ALGTH[param->dist_algorithm_],
                                                      param->refine_,
                                                      param->ob_sparse_drop_ratio_build_,
                                                      param->window_size_,
                                                      incr_data_->mem_ctx_,
                                                      param->extra_info_actual_size_))) {
        }
      } else {
        ObVectorIndexAlgorithmType build_type = enforce_type == VIAT_MAX ? param->type_ : enforce_type;
        // Note. sq/bq must use hgraph to build incr index.
        build_type = build_type == VIAT_HNSW_SQ || build_type == VIAT_HNSW_BQ ? VIAT_HGRAPH : build_type;
        lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIndexVsagADP"));
        if (OB_FAIL(obvectorutil::create_index(incr_data_->index_,
                                                      build_type,
                                                      DATATYPE_FLOAT32,
                                                      VEC_INDEX_ALGTH[param->dist_algorithm_],
                                                      param->dim_,
                                                      param->m_,
                                                      param->ef_construction_,
                                                      param->ef_search_,
                                                      incr_data_->mem_ctx_,
                                                      param->extra_info_actual_size_,
                                                      param->refine_type_,
                                                      param->bq_bits_query_,
                                                      param->bq_use_fht_))) {
        }
      }
      if (OB_FAIL(ret)) {
      } else if (OB_ISNULL(incr_data_->bitmap_ = static_cast<ObVectorIndexRoaringBitMap *>
                  (get_allocator()->alloc(sizeof(ObVectorIndexRoaringBitMap))))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else {
        lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapADPF"));
        CROARING_TRY_CATCH(incr_data_->bitmap_->insert_bitmap_ = roaring::api::roaring64_bitmap_create());
        if (OB_FAIL(ret)) {
        } else if (OB_ISNULL(incr_data_->bitmap_->insert_bitmap_)) {
          ret = OB_ALLOCATE_MEMORY_FAILED;
        } else {
          incr_data_->bitmap_->delete_bitmap_ = nullptr;
          incr_data_->set_inited(); // should release memory if fail
        }
        LOG_INFO("create incr index success.", K(ret), KP(incr_data_->index_), K(lbt())); // remove later
      }

      if (OB_FAIL(ret)) {
        free_memdata_resource(type, incr_data_, get_allocator());
        if (incr_data_->mem_ctx_->is_inited()) {
          incr_data_->mem_ctx_->~ObVsagMemContext();
        }
      }
    }
  } else if (type == VIRT_BITMAP) {
    DeltaMutationGuard mutation(*incr_data_);
    TCWLockGuard lock_guard(vbitmap_data_->mem_data_rwlock_);
    if (!vbitmap_data_->is_inited()) {
      if (OB_ISNULL(vbitmap_data_->bitmap_ = static_cast<ObVectorIndexRoaringBitMap *>
                                          (get_allocator()->alloc(sizeof(ObVectorIndexRoaringBitMap))))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else {
        lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapADPG"));
        CROARING_TRY_CATCH(vbitmap_data_->bitmap_->insert_bitmap_ = roaring::api::roaring64_bitmap_create());
        if (OB_FAIL(ret)) {
        } else if (OB_ISNULL(vbitmap_data_->bitmap_->insert_bitmap_)) {
          ret = OB_ALLOCATE_MEMORY_FAILED;
        }
        CROARING_TRY_CATCH(vbitmap_data_->bitmap_->delete_bitmap_ = roaring::api::roaring64_bitmap_create());
        if (OB_FAIL(ret)) {
        } else if (OB_ISNULL(vbitmap_data_->bitmap_->delete_bitmap_)) {
          ret = OB_ALLOCATE_MEMORY_FAILED;
        }
        if (OB_SUCC(ret)) {
          vbitmap_data_->set_inited();
        }
      }

      if (OB_FAIL(ret)) {
        free_memdata_resource(type, vbitmap_data_, get_allocator());
      }
    }
  } else if (type == VIRT_SNAP) {
    TCWLockGuard lock_guard(snap_data_->mem_data_rwlock_);
    if (!snap_data_->is_inited()) {
      if (OB_FAIL(snap_data_->mem_ctx_->init(parent_mem_ctx_, all_vsag_use_mem_))) {
      } else {
        ObVectorIndexAlgorithmType build_type = enforce_type == VIAT_MAX ? param->type_ : enforce_type;
        int64_t build_metric = param->type_ == VIAT_HNSW_SQ ? ObVectorIndexUtil::get_hnswsq_type_metric(param->m_) : param->m_;
        lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIndexVsagADP"));
        if(is_sparse_vector_index_type()) {
          if (OB_FAIL(obvectorutil::create_index(snap_data_->index_,
                  param->type_,
                  DATATYPE_SPARSE,
                  VEC_INDEX_ALGTH[param->dist_algorithm_],
                  param->refine_,
                  param->ob_sparse_drop_ratio_build_,
                  param->window_size_,
                  snap_data_->mem_ctx_,
                  param->extra_info_actual_size_))) {
          }
        } else if (OB_FAIL(obvectorutil::create_index(snap_data_->index_,
                                               build_type,
                                               DATATYPE_FLOAT32,
                                               VEC_INDEX_ALGTH[param->dist_algorithm_],
                                               param->dim_,
                                               build_metric,
                                               param->ef_construction_,
                                               param->ef_search_,
                                               snap_data_->mem_ctx_,
                                               param->extra_info_actual_size_,
                                               param->refine_type_,
                                               param->bq_bits_query_,
                                               param->bq_use_fht_))) {
        }
      }

      if (OB_SUCC(ret)) {
        snap_data_->set_inited();
        LOG_INFO("create snap data success.", K(ret), KP(snap_data_->index_), K(lbt())); // remove later
      }
      if (OB_FAIL(ret)) {
        free_memdata_resource(type, snap_data_, get_allocator());
        if (snap_data_->mem_ctx_->is_inited()) {
          snap_data_->mem_ctx_->~ObVsagMemContext();
        }
      }
    }
  }
  return ret;
}

int ObPluginVectorIndexAdaptor::init_snap_data_without_lock(ObVectorIndexAlgorithmType enforce_type)
{
  INIT_SUCC(ret);
  ObVectorIndexParam *param = nullptr;
  const char* const DATATYPE_FLOAT32 = "float32";
  if (OB_FAIL(get_hnsw_param(param))) {
  } else if (!snap_data_->is_inited()) {
    if (OB_FAIL(snap_data_->mem_ctx_->init(parent_mem_ctx_, all_vsag_use_mem_))) {
    } else {
      ObVectorIndexAlgorithmType build_type = enforce_type == VIAT_MAX ? param->type_ : enforce_type;
      int64_t build_metric = param->type_ == VIAT_HNSW_SQ ? ObVectorIndexUtil::get_hnswsq_type_metric(param->m_) : param->m_;
      lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIndexVsagADP"));

      if (is_sparse_vector_index_type()) {
        const char* DATATYPE_SPARSE = "sparse";
        if (OB_FAIL(obvectorutil::create_index(snap_data_->index_,
                                               param->type_,
                                               DATATYPE_SPARSE,
                                               VEC_INDEX_ALGTH[param->dist_algorithm_],
                                               param->refine_,
                                               param->ob_sparse_drop_ratio_build_,
                                               param->window_size_,
                                               snap_data_->mem_ctx_,
                                               param->extra_info_actual_size_))) {
        }
      } else if (OB_FAIL(obvectorutil::create_index(snap_data_->index_,
                                             build_type,
                                             DATATYPE_FLOAT32,
                                             VEC_INDEX_ALGTH[param->dist_algorithm_],
                                             param->dim_,
                                             build_metric,
                                             param->ef_construction_,
                                             param->ef_search_,
                                             snap_data_->mem_ctx_,
                                             param->extra_info_actual_size_,
                                             param->refine_type_,
                                             param->bq_bits_query_,
                                             param->bq_use_fht_))) {
      }
    }

    if (OB_SUCC(ret)) {
      snap_data_->set_inited();
      LOG_INFO("create snap data success.", K(ret), KP(snap_data_->index_));
    }
    if (OB_FAIL(ret)) {
      free_memdata_resource(VIRT_SNAP, snap_data_, get_allocator());
      if (snap_data_->mem_ctx_->is_inited()) {
        snap_data_->mem_ctx_->~ObVsagMemContext();
      }
    }
  }
  return ret;
}

int ObPluginVectorIndexAdaptor::init_hnswsq_mem_data()
{
  INIT_SUCC(ret);
  if (OB_ISNULL(ATOMIC_LOAD(&(snap_data_->vid_array_)))) {
    TCWLockGuard lock_guard(snap_data_->mem_data_rwlock_);
    if (OB_NOT_NULL(ATOMIC_LOAD(&(snap_data_->vid_array_)))) {
      // do nothing
    } else if (OB_ISNULL(snap_data_->vid_array_ = OB_NEWx(ObVecIdxVidArray, allocator_))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_ISNULL(snap_data_->vec_array_ = OB_NEWx(ObVecIdxVecArray, allocator_))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_ISNULL(snap_data_->extra_info_buf_ = OB_NEWx(ObVecExtraInfoBuffer, allocator_))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else {
      snap_data_->vid_array_->set_attr(ObMemAttr("VecIdxHNSWSQ"));
      snap_data_->vec_array_->set_attr(ObMemAttr("VecIdxHNSWSQ"));
      snap_data_->set_inited();
    }
    if (OB_FAIL(ret)) {
      free_hnswsq_array_data(snap_data_, get_allocator());
    }
  }

  return ret;
}

void *ObPluginVectorIndexAdaptor::get_incr_index()
{
  void *res = nullptr;
  if (OB_NOT_NULL(incr_data_)) {
    res = incr_data_->index_;
  }
  return res;
}

void *ObPluginVectorIndexAdaptor::get_snap_index()
{
  void *res = nullptr;
  if (OB_NOT_NULL(snap_data_)) {
    res = snap_data_->index_;
  }
  return res;
}


const roaring::api::roaring64_bitmap_t *ObPluginVectorIndexAdaptor::get_vbitmap_ibitmap()
{
  roaring::api::roaring64_bitmap_t *res = nullptr;
  if (OB_NOT_NULL(vbitmap_data_) && OB_NOT_NULL(vbitmap_data_->bitmap_)) {
    res = vbitmap_data_->bitmap_->insert_bitmap_;
  }
  return res;
}

const roaring::api::roaring64_bitmap_t *ObPluginVectorIndexAdaptor::get_vbitmap_dbitmap()
{
  roaring::api::roaring64_bitmap_t *res = nullptr;
  if (OB_NOT_NULL(vbitmap_data_) && OB_NOT_NULL(vbitmap_data_->bitmap_)) {
    res = vbitmap_data_->bitmap_->delete_bitmap_;
  }
  return res;
}

int ObPluginVectorIndexAdaptor::check_tablet_valid(ObVectorIndexRecordType type)
{
  INIT_SUCC(ret);
  if (type == VIRT_INC) {
    if (!is_inc_tablet_valid()) {
      ret = OB_ERR_UNEXPECTED;
    }
  } else if (type == VIRT_SNAP) {
    if (!is_snap_tablet_valid()) {
      ret = OB_ERR_UNEXPECTED;
    }
  } else if (type == VIRT_BITMAP) {
    if (!is_vbitmap_tablet_valid()) {
      ret = OB_ERR_UNEXPECTED;
    }
  } else if (type == VIRT_EMBEDDED) {
    if (!is_embedded_tablet_valid()) {
      ret = OB_ERR_UNEXPECTED;
    }
  } else {
    ret = OB_ERR_UNEXPECTED;
  }

  return ret;
}

int ObPluginVectorIndexAdaptor::get_current_scn(share::SCN &current_scn)
{
  int ret = OB_SUCCESS;
  
  transaction::ObTransService *txs = ::oceanbase::share::server_service<::oceanbase::transaction::ObTransService>();

  current_scn.set_invalid();
  int64_t start_us = ObTimeUtility::fast_current_time();
  const transaction::MonotonicTs stc = transaction::MonotonicTs(start_us);
  transaction::MonotonicTs rts(0);

  if (OB_ISNULL(txs)) {
    ret = OB_ERR_SYS;
  } else if (OB_FAIL(txs->get_ts_mgr()->get_gts(stc, current_scn, rts))) {
  }
  return ret;
}

bool ObPluginVectorIndexAdaptor::is_hybrid_index()
{
  ObVectorIndexParam *param = static_cast<ObVectorIndexParam*>(algo_data_);
  return OB_NOT_NULL(param) && strlen(param->endpoint_) > 0;
}

bool ObPluginVectorIndexAdaptor::check_need_embedding()
{
  bool bret = false;
  const int64_t DEFAULT_INTERVAL = 10 * 1000 * 1000; // 10s
  ObVectorIndexParam *param = static_cast<ObVectorIndexParam*>(algo_data_);
  if (OB_NOT_NULL(param)) {
    if (param->sync_interval_type_ == ObVectorIndexSyncIntervalType::VSIT_IMMEDIATE) {
      bret = ObTimeUtility::fast_current_time() - last_embedding_time_ > DEFAULT_INTERVAL;
    } else if (param->sync_interval_type_ == ObVectorIndexSyncIntervalType::VSIT_NUMERIC) {
      bret = ObTimeUtility::fast_current_time() - last_embedding_time_ > param->sync_interval_value_ * 1000 * 1000;
    }
  }
  if (bret) {
    last_embedding_time_ = ObTimeUtility::fast_current_time();
  }
  return bret;
}

bool ObPluginVectorIndexAdaptor::is_sync_index()
{
  ObVectorIndexParam *param = static_cast<ObVectorIndexParam*>(algo_data_);
  return OB_NOT_NULL(param) && param->sync_interval_type_ == ObVectorIndexSyncIntervalType::VSIT_IMMEDIATE;
}

void ObPluginVectorIndexAdaptor::update_index_id_dml_scn(share::SCN &current_scn)
{
  if (OB_NOT_NULL(incr_data_)) {
    DeltaMutationGuard mutation(*incr_data_);
    incr_data_->last_dml_scn_.inc_update(current_scn);
  }
}

void ObPluginVectorIndexAdaptor::update_index_id_read_scn()
{
  int ret = OB_SUCCESS;

  share::SCN current_scn;
  if (OB_FAIL(get_current_scn(current_scn))) {
    ret = OB_SUCCESS;
  } else {
    DeltaMutationGuard mutation(*incr_data_);
    incr_data_->last_read_scn_.atomic_set(current_scn);
  }
}

int ObPluginVectorIndexAdaptor::init_vbitmap_scn_after_snapshot_build(const share::SCN &snapshot_scn)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(vbitmap_data_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (!snapshot_scn.is_valid_and_not_min()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    DeltaMutationGuard mutation(*incr_data_);
    TCWLockGuard lock_guard(vbitmap_data_->mem_data_rwlock_);
    vbitmap_data_->scn_ = snapshot_scn;
  }
  return ret;
}



bool ObPluginVectorIndexAdaptor::is_pruned_read_index_id()
{
  bool b_ret = false;
  if (incr_data_->last_read_scn_ > incr_data_->last_dml_scn_) {
    b_ret = true;
  }
  return b_ret;
}

int ObPluginVectorIndexAdaptor::handle_insert_incr_table_rows(blocksstable::ObDatumRow *rows,
                                                              const int64_t vid_idx,
                                                              const int64_t type_idx,
                                                              int64_t row_count)
{
  INIT_SUCC(ret);
  if (OB_ISNULL(rows)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(check_tablet_valid(VIRT_INC))) {
  } else if (row_count <= 0) {
    // do nothing
  } else {
    uint64_t del_vid_count = 0;
    uint64_t *del_vids = nullptr;
    ObArenaAllocator tmp_allocator("VectorAdaptor", OB_MALLOC_NORMAL_BLOCK_SIZE);
    if (OB_ISNULL(del_vids = static_cast<uint64_t *>(tmp_allocator.alloc(sizeof(uint64_t) * row_count)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    }
    for (int i = 0; OB_SUCC(ret) && i < row_count; i++) {
      ObDatum &vid_datum = rows[i].storage_datums_[vid_idx];
      ObDatum &op_datum = rows[i].storage_datums_[type_idx];
      int64_t vid = vid_datum.get_int();
      ObString op_str = op_datum.get_string();
      if (op_str.ptr()[0] == sql::ObVecIndexDMLIterator::VEC_DELTA_DELETE[0]) {
        // D type, only record vid
        del_vids[del_vid_count++] = vid;
      }
    }
    if (OB_SUCC(ret)) {
      DeltaMutationGuard mutation(*incr_data_);
      lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapADPH"));
      TCWLockGuard lock_guard(incr_data_->bitmap_rwlock_);
      for (int64_t i = 0; OB_SUCC(ret) && i < del_vid_count; i++) {
        CROARING_TRY_CATCH(roaring::api::roaring64_bitmap_remove(incr_data_->bitmap_->insert_bitmap_, del_vids[i]));
      }
      if (OB_SUCC(ret)) {
        mutation.record_changes(del_vid_count);
      }
    }
  }

  return ret;
}

int ObPluginVectorIndexAdaptor::handle_insert_embedded_table_rows(blocksstable::ObDatumRow *rows,
                                                                 const int64_t vid_idx,
                                                                 const int64_t vector_idx,
                                                                 const ObIArray<ObExtraIdxType>& extra_info_id_types,
                                                                 int64_t row_count)
{
  INIT_SUCC(ret);
  int64_t dim = 0;
  int64_t extra_info_actual_size = 0;
  int64_t extra_info_column_count = extra_info_id_types.count();
  ObArenaAllocator tmp_allocator("VectorAdaptor", OB_MALLOC_NORMAL_BLOCK_SIZE);
  if (OB_ISNULL(rows)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(check_tablet_valid(VIRT_EMBEDDED))) {
  } else if (OB_FAIL(try_init_mem_data(VIRT_INC))) {
  } else if (row_count <= 0) {
    // do nothing
  } else if (OB_FAIL(get_dim(dim))) {
  } else if (OB_FAIL(get_extra_info_actual_size(extra_info_actual_size))) {
  } else if ((extra_info_actual_size > 0 && extra_info_id_types.count() == 0) || (extra_info_actual_size == 0 && extra_info_id_types.count() > 0)) {
    ret = OB_ERR_UNEXPECTED;
    LOG_WARN("extra info type count not match.", K(extra_info_actual_size), K(extra_info_id_types.count()), K(ret));
  } else {
    uint64_t incr_vid_count = 0;
    uint64_t null_vid_count = 0;
    int64_t *incr_vids = nullptr;
    uint64_t *null_vids = nullptr;
    float *vectors = nullptr;
    ObVidBound vid_bound = ObVidBound();
    ObVecExtraInfoObj *extra_objs = nullptr;

    if (OB_ISNULL(incr_vids = static_cast<int64_t *>(tmp_allocator.alloc(sizeof(int64_t) * row_count)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_ISNULL(null_vids = static_cast<uint64_t *>(tmp_allocator.alloc(sizeof(uint64_t) * row_count)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_ISNULL(vectors = static_cast<float *>(tmp_allocator.alloc(sizeof(float) * row_count * dim)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (extra_info_id_types.count() > 0) {
      char *extra_obj_buf = nullptr;
      if (OB_ISNULL(extra_obj_buf = static_cast<char *>(
                        tmp_allocator.alloc(sizeof(ObVecExtraInfoObj) * row_count * extra_info_column_count)))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else if (OB_FALSE_IT(extra_objs = new (extra_obj_buf) ObVecExtraInfoObj[row_count * extra_info_column_count])) {
      }
    }

    for (int i = 0; OB_SUCC(ret) && i < row_count; i++) {
      float *vector = nullptr;
      ObDatum &vid_datum = rows[i].storage_datums_[vid_idx];
      ObDatum &vector_datum = rows[i].storage_datums_[vector_idx];
      int64_t vid = vid_datum.get_int();
      ObString vector_str = vector_datum.get_string();

      if (vector_datum.len_ == 0) {
        null_vids[null_vid_count++] = vid;
      } else if (vector_datum.len_ / sizeof(float) != dim) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_ISNULL(vector = reinterpret_cast<float *>(vector_str.ptr()))) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        if (extra_info_id_types.count() > 0) {
          for (int extra_idx = 0; OB_SUCC(ret) && extra_idx < extra_info_column_count; extra_idx++) {
            ObDatum &extra_datum = rows[i].storage_datums_[extra_info_id_types.at(extra_idx).idx_];
            if (OB_FAIL(extra_objs[incr_vid_count * extra_info_column_count + extra_idx].from_datum(extra_datum, extra_info_id_types.at(extra_idx).type_))) {
            }
          }
        }
        if (OB_SUCC(ret)) {
          for (int j = 0; j < dim; j++) {
            vectors[incr_vid_count * dim + j] = vector[j];
          }
          incr_vids[incr_vid_count++] = vid;
          vid_bound.set_vid(vid);
        }
      }
    }
    char *extra_info_buf_ptr = nullptr;
    if (OB_SUCC(ret) && OB_NOT_NULL(extra_objs) && incr_vid_count > 0 && extra_info_column_count > 0) {
      if (OB_FAIL(ObVecExtraInfo::extra_infos_to_buf(tmp_allocator, extra_objs, extra_info_column_count,
                                                     extra_info_actual_size, incr_vid_count, extra_info_buf_ptr))) {
      }
    }
    DeltaMutationGuard mutation(*incr_data_);
    if (OB_SUCC(ret) && incr_vid_count > 0) {
      lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIndexVsagADP"));
      if (OB_FAIL(obvectorutil::add_index(incr_data_->index_,
                                              vectors,
                                              incr_vids,
                                              dim,
                                              extra_info_buf_ptr,
                                              incr_vid_count))) {
      }
    }
    if (OB_SUCC(ret)) {
      lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapADPH"));
      TCWLockGuard lock_guard(incr_data_->bitmap_rwlock_);
      incr_data_->set_vid_bound(vid_bound);
      for (int64_t i = 0; OB_SUCC(ret) && i < incr_vid_count; i++) {
        CROARING_TRY_CATCH(roaring::api::roaring64_bitmap_add(incr_data_->bitmap_->insert_bitmap_, incr_vids[i]));
      }
      for (int64_t i = 0; OB_SUCC(ret) && i < null_vid_count; i++) {
        CROARING_TRY_CATCH(roaring::api::roaring64_bitmap_add(incr_data_->bitmap_->insert_bitmap_, null_vids[i]));
      }
      if (OB_SUCC(ret)) {
        mutation.record_changes(incr_vid_count + null_vid_count);
      }
    }

  }

  return ret;
}

void ObPluginVectorIndexAdaptor::update_can_skip(ObCanSkip3rdAnd4thVecIndex can_skip)
{
  DeltaMutationGuard mutation(*incr_data_);
  ATOMIC_STORE(&incr_data_->can_skip_, can_skip);
}

ObCanSkip3rdAnd4thVecIndex ObPluginVectorIndexAdaptor::get_can_skip()
{
  return DeltaCheckpoint::needs_replay(*this) ? NOT_SKIP : ATOMIC_LOAD(&incr_data_->can_skip_);
}

void ObPluginVectorIndexAdaptor::free_sparse_vector_type_mem()
{
  if (OB_NOT_NULL(allocator_)) {
    if (sparse_vector_type_) {
      if (sparse_vector_type_->key_type_) {
        ObCollectionArrayType *key_type = (ObCollectionArrayType *)sparse_vector_type_->key_type_;
        if (key_type->element_type_) {
          allocator_->free(key_type->element_type_);
        }
        allocator_->free(sparse_vector_type_->key_type_);
      }
      if(sparse_vector_type_->value_type_) {
        ObCollectionArrayType *vector_type = (ObCollectionArrayType *)sparse_vector_type_->value_type_;
        if(vector_type->element_type_) {
          allocator_->free(vector_type->element_type_);
        }
        allocator_->free(sparse_vector_type_->value_type_);
      }
      allocator_->free(sparse_vector_type_);
      sparse_vector_type_ = nullptr;
    }
  }
}

int ObPluginVectorIndexAdaptor::init_sparse_vector_type()
{
  int ret = OB_SUCCESS;
  ObCollectionArrayType *key_array_type = nullptr;
  ObCollectionBasicType *key_elem_type = nullptr;

  void *key_elem_buf = allocator_->alloc(sizeof(ObCollectionBasicType));
  void *key_array_buf = allocator_->alloc(sizeof(ObCollectionArrayType));

  if (OB_ISNULL(sparse_vector_type_ = OB_NEWx(ObCollectionMapType, allocator_, *allocator_))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_ISNULL(key_elem_buf) || OB_ISNULL(key_array_buf)) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    key_elem_type = new (key_elem_buf) ObCollectionBasicType();
    key_elem_type->type_id_ = ObNestedType::OB_BASIC_TYPE;
    key_elem_type->basic_meta_.meta_.set_uint32();
    key_array_type = new (key_array_buf) ObCollectionArrayType(*allocator_);
    key_array_type->type_id_ = ObNestedType::OB_ARRAY_TYPE;
    key_array_type->element_type_ = key_elem_type;
    ObCollectionArrayType *value_array_type = nullptr;
    ObCollectionBasicType *value_elem_type = nullptr;

    void *value_elem_buf = allocator_->alloc(sizeof(ObCollectionBasicType));
    void *value_array_buf = allocator_->alloc(sizeof(ObCollectionArrayType));

    if (OB_ISNULL(value_elem_buf) || OB_ISNULL(value_array_buf)) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else {
      value_elem_type = new (value_elem_buf) ObCollectionBasicType();
      value_elem_type->type_id_ = ObNestedType::OB_BASIC_TYPE;
      value_elem_type->basic_meta_.meta_.set_float();
      value_array_type = new (value_array_buf) ObCollectionArrayType(*allocator_);
      value_array_type->type_id_ = ObNestedType::OB_ARRAY_TYPE;
      value_array_type->element_type_ = value_elem_type;
      sparse_vector_type_->type_id_ = ObNestedType::OB_SPARSE_VECTOR_TYPE;
      sparse_vector_type_->key_type_ = key_array_type;
      sparse_vector_type_->value_type_ = value_array_type;
    }
  }
  return ret;
}

int ObPluginVectorIndexAdaptor::insert_rows(blocksstable::ObDatumRow *rows,
                                            const int64_t vid_idx,
                                            const int64_t type_idx,
                                            const int64_t vector_idx,
                                            const ObIArray<ObExtraIdxType>& extra_info_id_types,
                                            int64_t row_count)
{
  INIT_SUCC(ret);
  int64_t dim = 0;
  int64_t extra_info_actual_size = 0;
  int64_t extra_info_column_count = extra_info_id_types.count();
  ObArenaAllocator tmp_allocator("VectorAdaptor", OB_MALLOC_NORMAL_BLOCK_SIZE);
  ObVectorIndexParam *param = nullptr;
  if (OB_ISNULL(rows)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(check_tablet_valid(VIRT_INC))) {
  } else if (OB_FAIL(try_init_mem_data(VIRT_INC))) {
  } else if (row_count <= 0) {
    // do nothing
  } else if (OB_FAIL(get_dim(dim))) {
  } else if (OB_FAIL(get_extra_info_actual_size(extra_info_actual_size))) {
  } else if ((extra_info_actual_size > 0 && extra_info_id_types.count() == 0) || (extra_info_actual_size == 0 && extra_info_id_types.count() > 0)) {
    ret = OB_ERR_UNEXPECTED;
    LOG_WARN("extra info type count not match.", K(extra_info_actual_size), K(extra_info_id_types.count()), K(ret));
  } else if (OB_ISNULL(param = static_cast<ObVectorIndexParam*>(algo_data_))) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    uint64_t incr_vid_count = 0;
    uint64_t del_vid_count = 0;
    uint64_t null_vid_count = 0;
    int64_t *incr_vids = nullptr;
    uint64_t *del_vids = nullptr;
    uint64_t *null_vids = nullptr;
    float *vectors = nullptr;
    uint32_t *lens = nullptr;
    uint32_t *dims = nullptr;
    float *vals = nullptr;
    ObVidBound vid_bound = ObVidBound();
    ObVecExtraInfoObj *extra_objs = nullptr;

    if (OB_ISNULL(incr_vids = static_cast<int64_t *>(tmp_allocator.alloc(sizeof(int64_t) * row_count)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_ISNULL(del_vids = static_cast<uint64_t *>(tmp_allocator.alloc(sizeof(uint64_t) * row_count)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_ISNULL(null_vids = static_cast<uint64_t *>(tmp_allocator.alloc(sizeof(uint64_t) * row_count)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (!is_sparse_vector_index_type() && OB_ISNULL(vectors = static_cast<float *>(tmp_allocator.alloc(sizeof(float) * row_count * dim)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (extra_info_id_types.count() > 0) {
      char *extra_obj_buf = nullptr;
      if (OB_ISNULL(extra_obj_buf = static_cast<char *>(
                        tmp_allocator.alloc(sizeof(ObVecExtraInfoObj) * row_count * extra_info_column_count)))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else if (OB_FALSE_IT(extra_objs = new (extra_obj_buf) ObVecExtraInfoObj[row_count * extra_info_column_count])) {
      }
    } else if (is_sparse_vector_index_type()) {
      uint32_t total_length = 0;
      uint32_t sparse_count = 0;
      for(int i = 0; OB_SUCC(ret) && i < row_count; i++) {
        ObDatum &vector_datum = rows[i].storage_datums_[vector_idx];
        ObDatum &op_datum = rows[i].storage_datums_[type_idx];
        if (op_datum.get_string().ptr()[0] != sql::ObVecIndexDMLIterator::VEC_DELTA_DELETE[0] && vector_datum.len_ != 0) {
          ObString vec_str = vector_datum.get_string();
          uint32_t length = *(uint32_t*)(vec_str.ptr());
          total_length += length;
          sparse_count++;
        }
      }
      // for null sparse vector
      if (total_length == 0) {
        total_length = 1;
      }
      if (OB_FAIL(ret)) {
      } else if (sparse_count == 0) { // delete op
      } else if (OB_ISNULL(lens = static_cast<uint32_t *>(tmp_allocator.alloc(sizeof(uint32_t) * sparse_count)))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else if (OB_ISNULL(dims = static_cast<uint32_t *>(tmp_allocator.alloc(sizeof(uint32_t) * total_length)))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else if (OB_ISNULL(vals = static_cast<float *>(tmp_allocator.alloc(sizeof(float) * total_length)))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      }
    }
    uint32_t curr_pos = 0;
    for (int i = 0; OB_SUCC(ret) && i < row_count; i++) {
      int64_t vid = 0;
      ObString op_str;
      ObString vector_str;
      float *vector = nullptr;
      ObDatum &vid_datum = rows[i].storage_datums_[vid_idx];
      ObDatum &op_datum = rows[i].storage_datums_[type_idx];
      ObDatum &vector_datum = rows[i].storage_datums_[vector_idx];

      if (FALSE_IT(vid = vid_datum.get_int())) {
      } else if (FALSE_IT(op_str = op_datum.get_string())) {
      } else if (op_str.ptr()[0] == sql::ObVecIndexDMLIterator::VEC_DELTA_DELETE[0]) {
        // D type, only record vid
        del_vids[del_vid_count++] = vid;
      } else if (vector_datum.len_ == 0) {
        null_vids[null_vid_count++] = vid;
      } else if (!is_sparse_vector_index_type() && vector_datum.len_ / sizeof(float) != dim) {
        ret = OB_ERR_UNEXPECTED;
      } else if (FALSE_IT(vector_str = vector_datum.get_string())) {
      } else if (OB_ISNULL(vector = reinterpret_cast<float *>(vector_str.ptr()))) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        if (extra_info_id_types.count() > 0) {
          for (int extra_idx = 0; OB_SUCC(ret) && extra_idx < extra_info_column_count; extra_idx++) {
            ObDatum &extra_datum = rows[i].storage_datums_[extra_info_id_types.at(extra_idx).idx_];
            if (OB_FAIL(extra_objs[incr_vid_count * extra_info_column_count + extra_idx].from_datum(extra_datum, extra_info_id_types.at(extra_idx).type_))) {
            }
          }
        }
        if (OB_SUCC(ret)) {
          if (is_sparse_vector_index_type()) { // parse sparse vector
            ObIArrayType *arr = nullptr;
            if (OB_FAIL(ObArrayTypeObjFactory::construct(tmp_allocator, *sparse_vector_type_, arr, true))) {
            } else if (OB_NOT_NULL(arr) && OB_FAIL(arr->init(vector_str))) {
            }
            ObMapType *qvec = static_cast<ObMapType*>(arr);
            ObArrayFixedSize<uint32_t> *keys_arr = dynamic_cast<ObArrayFixedSize<uint32_t> *>(qvec->get_key_array());
            ObArrayFixedSize<float> *values_arr = dynamic_cast<ObArrayFixedSize<float> *>(qvec->get_value_array());
            if (OB_ISNULL(keys_arr) || OB_ISNULL(values_arr)) {
              ret = OB_ERR_UNEXPECTED;
            } else {
              uint32_t *keys = reinterpret_cast<uint32_t *>(keys_arr->get_data());
              float *values = reinterpret_cast<float *>(values_arr->get_data());
              uint32_t length = *(uint32_t *)(vector_str.ptr());
              lens[incr_vid_count] = length;
              MEMCPY(dims + curr_pos, keys, length * sizeof(uint32_t));
              MEMCPY(vals + curr_pos, values, length * sizeof(float));
              curr_pos += length;
            }
          } else {
            for (int j = 0; j < dim; j++) {
              vectors[incr_vid_count * dim + j] = vector[j];
            }
          }
          incr_vids[incr_vid_count++] = vid;
          vid_bound.set_vid(vid);
        }
      }
    }
    char *extra_info_buf_ptr = nullptr;
    if (OB_SUCC(ret) && OB_NOT_NULL(extra_objs) && incr_vid_count > 0 && extra_info_column_count > 0) {
      if (OB_FAIL(ObVecExtraInfo::extra_infos_to_buf(tmp_allocator, extra_objs, extra_info_column_count,
                                                     extra_info_actual_size, incr_vid_count, extra_info_buf_ptr))) {
      }
    }
    DeltaMutationGuard mutation(*incr_data_);
    if (OB_SUCC(ret) && incr_vid_count > 0) {
      lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIndexVsagADP"));
      if (is_sparse_vector_index_type()) {
        if (OB_FAIL(obvectorutil::add_index(incr_data_->index_,
                                              lens,
                                              dims,
                                              vals,
                                              incr_vids,
                                              incr_vid_count,
                                              extra_info_buf_ptr
                                              ))) {
        }
      } else {
        if (OB_FAIL(obvectorutil::add_index(incr_data_->index_,
                                              vectors,
                                              incr_vids,
                                              dim,
                                              extra_info_buf_ptr,
                                              incr_vid_count))) {
        }
      }
    }
    if (OB_SUCC(ret)) {
      lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapADPH"));
      TCWLockGuard lock_guard(incr_data_->bitmap_rwlock_);
      incr_data_->set_vid_bound(vid_bound);
      for (int64_t i = 0; OB_SUCC(ret) && i < incr_vid_count; i++) {
        CROARING_TRY_CATCH(roaring::api::roaring64_bitmap_add(incr_data_->bitmap_->insert_bitmap_, incr_vids[i]));
      }
      for (int64_t i = 0; OB_SUCC(ret) && i < del_vid_count; i++) {
        CROARING_TRY_CATCH(roaring::api::roaring64_bitmap_remove(incr_data_->bitmap_->insert_bitmap_, del_vids[i]));
      }
      for (int64_t i = 0; OB_SUCC(ret) && i < null_vid_count; i++) {
        CROARING_TRY_CATCH(roaring::api::roaring64_bitmap_add(incr_data_->bitmap_->insert_bitmap_, null_vids[i]));
      }
      if (OB_SUCC(ret)) {
        mutation.record_changes(incr_vid_count + del_vid_count + null_vid_count);
      }
    }

  }

  return ret;
}

int ObPluginVectorIndexAdaptor::add_extra_valid_vid(
    ObVectorQueryAdaptorResultContext *ctx,
    int64_t vid)
{
  INIT_SUCC(ret);

  if (OB_ISNULL(ctx)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapADPI"));
    ret = ctx->pre_filter_->add(vid);
  }

  return ret;
}

int ObPluginVectorIndexAdaptor::add_extra_valid_vid_without_malloc_guard(
    ObVectorQueryAdaptorResultContext *ctx,
    int64_t vid)
{
  INIT_SUCC(ret);

  if (OB_ISNULL(ctx)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ret = ctx->pre_filter_->add(vid);
  }

  return ret;
}

int ObPluginVectorIndexAdaptor::parse_sparse_vector(char *data, int num, uint32_t *sparse_byte_lens, ObArenaAllocator *allocator, uint32_t **lens,
    uint32_t **dims, float **vals)
{
  int ret = OB_SUCCESS;
  char *data_ptr = (char *)data;
  uint32_t total_length = 0;

  for (int i = 0; OB_SUCC(ret) && i < num; i++) {
    if (sparse_byte_lens[i] > 0) {
      ObString data_str(sparse_byte_lens[i], (char *)data_ptr);
      uint32_t length = *(uint32_t *)(data_str.ptr());
      total_length += length;
    }
    data_ptr += sparse_byte_lens[i];
  }
  // alloc memory for null sparse vector
  if (total_length == 0) {
    total_length = 1;
  }

  if (OB_FAIL(ret)) {
  } else if (OB_ISNULL(allocator)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    uint32_t *lens_ptr = nullptr;
    uint32_t *dims_ptr = nullptr;
    float *vals_ptr = nullptr;
    ObIArrayType *arr = nullptr;

    if (OB_ISNULL(lens_ptr = static_cast<uint32_t *>(allocator->alloc(sizeof(uint32_t) * num)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_ISNULL(dims_ptr = static_cast<uint32_t *>(allocator->alloc(sizeof(uint32_t) * total_length)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_ISNULL(vals_ptr = static_cast<float *>(allocator->alloc(sizeof(float) * total_length)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_FAIL(ObArrayTypeObjFactory::construct(*allocator, *sparse_vector_type_, arr, true))) {
    } else if (OB_ISNULL(arr)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      data_ptr = (char *)data;
      uint32_t curr_pos = 0;
      for (int i = 0; OB_SUCC(ret) && i < num; i++) {
        if (sparse_byte_lens[i] > 0) {
          ObString data_str(sparse_byte_lens[i], (char *)data_ptr);
          uint32_t length = *(uint32_t *)(data_str.ptr());
          data_ptr += sparse_byte_lens[i];
          if (length > 0) {
            if (OB_NOT_NULL(arr) && OB_FAIL(arr->init(data_str))) {
            } else {
              ObMapType *qvec = static_cast<ObMapType *>(arr);
              ObArrayFixedSize<uint32_t> *keys_arr = dynamic_cast<ObArrayFixedSize<uint32_t> *>(qvec->get_key_array());
              ObArrayFixedSize<float> *values_arr = dynamic_cast<ObArrayFixedSize<float> *>(qvec->get_value_array());

              if (OB_ISNULL(keys_arr) || OB_ISNULL(values_arr)) {
                ret = OB_ERR_UNEXPECTED;
              } else {
                uint32_t *keys = reinterpret_cast<uint32_t *>(keys_arr->get_data());
                float *values = reinterpret_cast<float *>(values_arr->get_data());
                lens_ptr[i] = length;
                MEMCPY(dims_ptr + curr_pos, keys, length * sizeof(uint32_t));
                MEMCPY(vals_ptr + curr_pos, values, length * sizeof(float));
                curr_pos += length;
              }
            }
          } else {
            lens_ptr[i] = 0;
          }
        } else {
          lens_ptr[i] = 0;
        }
      }
      if (OB_SUCC(ret)) {
        *lens = lens_ptr;
        *dims = dims_ptr;
        *vals = vals_ptr;
        // print_sparse_vectors(*lens, *dims, *vals, num);
      }
    }
  }
  return ret;
}

/**************************************************************************
* Note:
*  The number of vids must be equal to num;
*  There cannot be null pointers in vectors;
*  The number of floats in vectors must be equal to num * dim;

*  If you want to verify the above content in the add_snap_index interface, you need to traverse vectors and vids.
   In the scenario where a large amount of data is written, there will be a lot of unnecessary performance consumption,
   so the caller needs to ensure this.
**************************************************************************/
int ObPluginVectorIndexAdaptor::add_snap_index(float *vectors, int64_t *vids, ObVecExtraInfoObj *extra_objs, int64_t extra_column_count, int num, uint32_t *sparse_byte_lens /* nullptr */)
{
  INIT_SUCC(ret);
  int64_t dim = 0;
  int64_t extra_info_actual_size = 0;
  ObVectorIndexParam *param = nullptr;
  ObArenaAllocator tmp_allocator("VectorAdaptor", OB_MALLOC_NORMAL_BLOCK_SIZE);
  if (OB_ISNULL(snap_data_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(check_tablet_valid(VIRT_SNAP))) {
  } else if (OB_ISNULL(param = static_cast<ObVectorIndexParam*>(algo_data_))) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FALSE_IT(dim = param->dim_)) {
  } else if (OB_FAIL(get_extra_info_actual_size(extra_info_actual_size))) {
  } else {
    if (param->type_ == ObVectorIndexAlgorithmType::VIAT_HNSW ||
        param->type_ == ObVectorIndexAlgorithmType::VIAT_HGRAPH ||
        param->type_ == ObVectorIndexAlgorithmType::VIAT_IPIVF) {
      if (OB_FAIL(try_init_mem_data(VIRT_SNAP))) {
      } else if (num == 0 || OB_ISNULL(vectors)) {
        // do nothing
      } else if (OB_ISNULL(vids)) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        uint32_t *lens = nullptr;
        uint32_t *dims = nullptr;
        float *vals = nullptr;
        if (is_sparse_vector_index_type()) {
          parse_sparse_vector((char*)vectors, num, sparse_byte_lens, &tmp_allocator, &lens, &dims, &vals);
        }

        char* extra_info_buf = nullptr;
        if (OB_NOT_NULL(extra_objs) && extra_column_count > 0 && param->extra_info_actual_size_ > 0 &&
            OB_FAIL(ObVecExtraInfo::extra_infos_to_buf(tmp_allocator, extra_objs, extra_column_count,
                                                       param->extra_info_actual_size_, num, extra_info_buf))) {
        } else {
          lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIndexVsagADP"));
          if (!is_sparse_vector_index_type()) {
            if (OB_FAIL(obvectorutil::add_index(snap_data_->index_, vectors, vids, dim, extra_info_buf, num))) {
            }
          } else {
            if (OB_FAIL(obvectorutil::add_index(snap_data_->index_, lens, dims, vals, vids, num, extra_info_buf))) {
            }
          }
        }
      }
    } else if (param->type_ == ObVectorIndexAlgorithmType::VIAT_HNSW_SQ || param->type_ == ObVectorIndexAlgorithmType::VIAT_HNSW_BQ) {
      if (OB_FAIL(init_hnswsq_mem_data())) {
      } else if (num == 0 || OB_ISNULL(vectors)) {
        // do nothing
      } else if (OB_ISNULL(vids)) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        char *extra_info_buf = nullptr;
        if (OB_NOT_NULL(extra_objs) && extra_column_count > 0 && param->extra_info_actual_size_ > 0 &&
            OB_FAIL(ObVecExtraInfo::extra_infos_to_buf(tmp_allocator, extra_objs, extra_column_count,
                                                       param->extra_info_actual_size_, num, extra_info_buf))) {
        } else {
          if (snap_data_->has_build_sq_) {
            // directly write into index
            lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIndexVsagADP"));
            if (OB_FAIL(obvectorutil::add_index(snap_data_->index_, vectors, vids, dim, extra_info_buf, num))) {
            } else {
              LOG_INFO("HgraphIndex add into hnswsq index success", K(ret), K(dim), K(num), K(vids[0]), K(vids[num - 1]));
            }
          } else {
            TCWLockGuard lock_guard(snap_data_->mem_data_rwlock_);
            if (OB_ISNULL(snap_data_->index_)) {
              // snap_data_->vid_array_ may be released by other thread.
              if (OB_ISNULL(snap_data_->vid_array_) || OB_ISNULL(snap_data_->vec_array_) || (OB_NOT_NULL(extra_info_buf) && OB_ISNULL(snap_data_->extra_info_buf_))) {
                ret = OB_ERR_UNEXPECTED;
              }
              // frist: write into cache
              for (int i = 0; OB_SUCC(ret) && i < num; i++) {
                if (OB_FAIL(snap_data_->vid_array_->push_back(vids[i]))) {
                }
              }
              for (int i = 0; OB_SUCC(ret) && i < num * dim; i++) {
                if (OB_FAIL(snap_data_->vec_array_->push_back(vectors[i]))) {
                }
              }
              if (OB_SUCC(ret) && OB_NOT_NULL(extra_info_buf)) {
                if (OB_FAIL(snap_data_->extra_info_buf_->append(extra_info_buf, num * param->extra_info_actual_size_))) {
                }
              }
              LOG_INFO("HgraphIndex add into cache array success", K(ret), K(dim), K(num), K(vids[0]), K(vids[num - 1]), KPC(snap_data_->vid_array_));

              // second: construct hnsw+sq index
              ObVecIdxVidArray *vids_array = snap_data_->vid_array_;
              if (OB_SUCC(ret) && OB_NOT_NULL(vids_array)
                  && vids_array->count() > VEC_INDEX_HNSWSQ_BUILD_COUNT_THRESHOLD
                  && OB_ISNULL(snap_data_->index_)) {
                if (OB_FAIL(build_hnswsq_index(param))) {
                }
              }
            } else {
              /* In a multithreading scenario, it is possible for threads a and b to simultaneously acquire a lock_guard.
                 If thread a acquires the lock_guard and creates an index (i.e., snap_data_->index_ != null),
                 then when thread b waits for thread a to release the lock_guard, it will find that snap_data_->index_ != null.
                 At this point, thread a should call add_index to write the data; otherwise, the data will be lost. */
              lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIndexVsagADP"));
              if (OB_FAIL(obvectorutil::add_index(snap_data_->index_, vectors, vids, dim, extra_info_buf, num))) {
              } else {
                LOG_INFO("HgraphIndex add into hnswsq index success", K(ret), K(dim), K(num), K(vids[0]), K(vids[num - 1]));
              }
            }
          } // end for No sq index was built
          // here is the ending for snap_data_ write lock
        }
      }
    } else {
      ret = OB_NOT_SUPPORTED;
    }
  }

  return ret;
}

int ObPluginVectorIndexAdaptor::build_hnswsq_index(ObVectorIndexParam *param)
{
  INIT_SUCC(ret);
  const char* const DATATYPE_FLOAT32 = "float32";
  ObVecIdxVidArray *vid_array = snap_data_->vid_array_;
  ObVecIdxVecArray *vec_array = snap_data_->vec_array_;
  ObVecExtraInfoBuffer *extra_info_buf = snap_data_->extra_info_buf_;
  if (OB_ISNULL(ATOMIC_LOAD(&(snap_data_->index_)))) {
    if (OB_NOT_NULL(ATOMIC_LOAD(&(snap_data_->index_)))) {
      // do nothing
    } else if (OB_FAIL(snap_data_->mem_ctx_->init(parent_mem_ctx_, all_vsag_use_mem_))) {
    } else {
      LOG_INFO("HgraphIndex build hnswsq index success", K(ret), K(param->dim_), K(vid_array->count()));
      lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIndexVsagADP"));
      if (OB_FAIL(ret)) {
      }else if (OB_FAIL(obvectorutil::create_index(snap_data_->index_,
                                             param->type_,
                                             DATATYPE_FLOAT32,
                                             VEC_INDEX_ALGTH[param->dist_algorithm_],
                                             param->dim_,
                                             param->m_,
                                             param->ef_construction_,
                                             param->ef_search_,
                                             snap_data_->mem_ctx_,
                                             param->extra_info_actual_size_,
                                             param->refine_type_,
                                             param->bq_bits_query_,
                                             param->bq_use_fht_))) {
      } else if (OB_FAIL(obvectorutil::build_index(snap_data_->index_,
                                                   vec_array->get_data(),
                                                   vid_array->get_data(),
                                                   param->dim_,
                                                   vid_array->count(),
                                                   extra_info_buf->ptr()))) {
      }
      if (OB_SUCC(ret)) {
        snap_data_->set_inited();
        snap_data_->has_build_sq_ = true;
        free_hnswsq_array_data(snap_data_, get_allocator());
      }
      if (OB_FAIL(ret)) {
        free_memdata_resource(VIRT_SNAP, snap_data_, get_allocator());
        if (snap_data_->mem_ctx_->is_inited()) {
          snap_data_->mem_ctx_->~ObVsagMemContext();
          new (snap_data_->mem_ctx_) ObVsagMemContext(all_vsag_use_mem_);
        }
      }
    }
  }
  return ret;
}

ObVectorIndexAlgorithmType ObPluginVectorIndexAdaptor::get_snap_index_type()
{
  ObVectorIndexAlgorithmType index_type = VIAT_MAX;
  if (OB_NOT_NULL(snap_data_)) {
    if (OB_NOT_NULL(snap_data_->index_)) {
      int type = obvectorutil::get_index_type(snap_data_->index_);
      index_type = static_cast<ObVectorIndexAlgorithmType>(type);
    }
  }
  return index_type;
}

int ObPluginVectorIndexAdaptor::check_if_need_optimize(ObVectorQueryAdaptorResultContext *ctx)
{
  int ret = OB_SUCCESS;
  int64_t snap_count = follower_sync_statistics_.snap_count_;
  int64_t incr_count = follower_sync_statistics_.incr_count_;
  int64_t bitmap_count = follower_sync_statistics_.vbitmap_count_;
  bitmap_count = MAX(incr_count, bitmap_count);
  if (!need_be_optimized_) {
    int64_t delete_count = 0;
    int64_t insert_count = 0;
    if (OB_NOT_NULL(ctx) && OB_NOT_NULL(ctx->bitmaps_)) {
      if (OB_NOT_NULL(ctx->bitmaps_->delete_bitmap_)) {
        delete_count = roaring64_bitmap_get_cardinality(ctx->bitmaps_->delete_bitmap_);
      }
      if (OB_NOT_NULL(ctx->bitmaps_->insert_bitmap_)) {
        insert_count = roaring64_bitmap_get_cardinality(ctx->bitmaps_->insert_bitmap_);
      }
    }
    if (snap_count + incr_count + insert_count == 0) {
    } else if (static_cast<double_t>(delete_count + insert_count + bitmap_count) / static_cast<double_t>(snap_count + incr_count + insert_count) > VEC_INDEX_OPTIMIZE_RATIO) {
      need_be_optimized_ = true;
    }
  }
  return ret;
}

int ObPluginVectorIndexAdaptor::set_snapshot_key_prefix(uint64_t tablet_id, uint64_t scn, uint64_t max_length)
{
  int ret = OB_SUCCESS;
  int64_t pos = 0;

  if (OB_ISNULL(get_allocator())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    char *key_prefix_str = static_cast<char*>(get_allocator()->alloc(max_length));
    if (OB_ISNULL(key_prefix_str)) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_FAIL(databuff_printf(key_prefix_str, max_length, pos, "%" PRIu64 "_%" PRIu64 "", tablet_id, scn))) {
    } else {
      if(!snapshot_key_prefix_.empty()) {
        allocator_->free(snapshot_key_prefix_.ptr());
        snapshot_key_prefix_.reset();
      }
      snapshot_key_prefix_.assign(key_prefix_str, pos);
    }
  }
  return ret;
}

int ObPluginVectorIndexAdaptor::set_snapshot_key_prefix(const ObString &snapshot_key_prefix)
{
  int ret = OB_SUCCESS;
  if (!snapshot_key_prefix_.empty() && snapshot_key_prefix_ == snapshot_key_prefix) {
    // do nothing
    LOG_INFO("try to change same vector index snapshot_key_prefix", K(snapshot_key_prefix), K(*this));
  } else if (snapshot_key_prefix.empty()) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(allocator_)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    if (!snapshot_key_prefix_.empty()) {
      allocator_->free(snapshot_key_prefix_.ptr());
      snapshot_key_prefix_.reset();
    }
    if (OB_FAIL(ob_write_string(*allocator_, snapshot_key_prefix, snapshot_key_prefix_))) {
    } else {
      LOG_INFO("change vector index snapshot_key_prefix success", K(snapshot_key_prefix), K(*this));
    }
  }
  return ret;
}

int ObPluginVectorIndexAdaptor::copy_meta_info(ObPluginVectorIndexAdaptor &other)
{
  int ret = OB_SUCCESS;
  ObVectorIndexParam *hnsw_param = nullptr;
  snapshot_tablet_id_ = other.snapshot_tablet_id_;
  inc_tablet_id_ = other.inc_tablet_id_;
  vbitmap_tablet_id_ = other.vbitmap_tablet_id_;
  data_tablet_id_ = other.data_tablet_id_;
  rowkey_vid_tablet_id_ = other.rowkey_vid_tablet_id_;
  vid_rowkey_tablet_id_ = other.vid_rowkey_tablet_id_;
  snapshot_table_id_ = other.snapshot_table_id_;
  inc_table_id_ = other.inc_table_id_;
  vbitmap_table_id_ = other.vbitmap_table_id_;
  data_table_id_ = other.data_table_id_;
  rowkey_vid_table_id_ = other.rowkey_vid_table_id_;
  vid_rowkey_table_id_ = other.vid_rowkey_table_id_;
  embedded_table_id_ = other.embedded_table_id_;
  embedded_tablet_id_ = other.embedded_tablet_id_;
  type_ = other.type_;
  follower_sync_statistics_.sync_count_ = other.follower_sync_statistics_.sync_count_;
  follower_sync_statistics_.sync_fail_ = other.follower_sync_statistics_.sync_fail_;
  is_need_vid_ = other.is_need_vid_;
  if (OB_NOT_NULL(algo_data_)) {
    // do nothing
  } else if (OB_ISNULL(get_allocator())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_ISNULL(hnsw_param = static_cast<ObVectorIndexParam *>
                            (get_allocator()->alloc(sizeof(ObVectorIndexParam))))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    hnsw_param->reset();
    algo_data_ = hnsw_param;
    ObVectorIndexParam *other_param = static_cast<ObVectorIndexParam *>(other.algo_data_);
    if (OB_NOT_NULL(other_param) && OB_FAIL(hnsw_param->assign(*other_param))) {
    }
  }
  return ret;
}

int ObPluginVectorIndexAdaptor::inherit_index_id_watermarks_from(ObPluginVectorIndexAdaptor &other)
{
  int ret = OB_SUCCESS;
  ObVectorIndexMemData *old_incr_data = other.get_incr_data();
  SCN old_last_dml_scn;
  SCN old_last_read_scn;

  if (OB_ISNULL(old_incr_data) || OB_ISNULL(incr_data_)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    {
      TCRLockGuard old_incr_lock_guard(old_incr_data->mem_data_rwlock_);
      old_last_dml_scn = old_incr_data->last_dml_scn_;
      old_last_read_scn = old_incr_data->last_read_scn_;
    }
    {
      DeltaMutationGuard mutation(*incr_data_);
      TCWLockGuard new_incr_lock_guard(incr_data_->mem_data_rwlock_);
      if (old_last_dml_scn.is_valid() && old_last_dml_scn > incr_data_->last_dml_scn_) {
        incr_data_->last_dml_scn_.inc_update(old_last_dml_scn);
      }
      // A private replacement may have a different set of Delta nodes. The
      // first read must verify durable rows committed during the switch.
      if (!DeltaCheckpoint::supports(*this) && old_last_read_scn.is_valid()
          && old_last_read_scn > incr_data_->last_read_scn_) {
        incr_data_->last_read_scn_.atomic_set(old_last_read_scn);
      }
    }
  }
  return ret;
}

int ObPluginVectorIndexAdaptor::check_snap_hnswsq_index()
{
  INIT_SUCC(ret);
  const char* const DATATYPE_FLOAT32 = "float32";
  ObVectorIndexParam *param = nullptr;
  ObVecIdxVidArray *vid_array = snap_data_->vid_array_;
  ObVecIdxVecArray *vec_array = snap_data_->vec_array_;
  ObVecExtraInfoBuffer *extra_info_buf = snap_data_->extra_info_buf_;
  if (OB_ISNULL(snap_data_) || OB_ISNULL(algo_data_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(param = static_cast<ObVectorIndexParam*>(algo_data_))) {
    ret = OB_ERR_UNEXPECTED;
  } else if (param->type_ == VIAT_HNSW || param->type_ == VIAT_HGRAPH || snap_data_->has_build_sq_ || param->type_ == VIAT_IPIVF) {
    // do nothing
  } else if (OB_ISNULL(snap_data_->index_)) {
    TCWLockGuard lock_guard(snap_data_->mem_data_rwlock_);
    if (OB_FAIL(snap_data_->mem_ctx_->init(parent_mem_ctx_, all_vsag_use_mem_))) {
    } else if (OB_ISNULL(vid_array) || OB_ISNULL(vec_array)) {
      // do nothing :maybe null data
    } else {
      ObVectorIndexAlgorithmType build_type = param->extra_info_actual_size_ > 0 ?  VIAT_HGRAPH : VIAT_HNSW;
      int64_t build_metric = param->type_ == VIAT_HNSW_SQ ? ObVectorIndexUtil::get_hnswsq_type_metric(param->m_) : param->m_;
      lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIndexVsagADP"));
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(obvectorutil::create_index(snap_data_->index_,
                                             build_type,
                                             DATATYPE_FLOAT32,
                                             VEC_INDEX_ALGTH[param->dist_algorithm_],
                                             param->dim_,
                                             build_metric,
                                             param->ef_construction_,
                                             param->ef_search_,
                                             snap_data_->mem_ctx_,
                                             param->extra_info_actual_size_,
                                             param->refine_type_,
                                             param->bq_bits_query_,
                                             param->bq_use_fht_))) {
      } else if (OB_FAIL(obvectorutil::add_index(snap_data_->index_,
                                                 vec_array->get_data(),
                                                 vid_array->get_data(),
                                                 param->dim_,
                                                 extra_info_buf->ptr(),
                                                 vid_array->count()))) {
      } else {
        LOG_INFO("HNSW build index success", K(ret), K(param->dim_), K(vid_array->count()));
      }
      if (OB_SUCC(ret)) {
        snap_data_->set_inited();
      }
      if (OB_FAIL(ret)) {
        free_memdata_resource(VIRT_SNAP, snap_data_, get_allocator());
        if (snap_data_->mem_ctx_->is_inited()) {
          snap_data_->mem_ctx_->~ObVsagMemContext();
        }
      }
      free_hnswsq_array_data(snap_data_, get_allocator());
    }
  } else {
    // maybe retry
    int64_t snap_index_size = 0;
    if (OB_FAIL(obvectorutil::get_index_number(snap_data_->index_, snap_index_size))) {
    } else {
      LOG_INFO("get snap index element and array", K(ret), K(snap_index_size));
    }
    free_hnswsq_array_data(snap_data_, get_allocator());
  }

  return ret;
}

// Query Processor first
int ObPluginVectorIndexAdaptor::check_delta_buffer_table_readnext_status(ObVectorQueryAdaptorResultContext *ctx,
                                                                         common::ObNewRowIterator *row_iter,
                                                                         SCN query_scn)
{
  INIT_SUCC(ret);
  SCN min_delta_scn;
  bool can_skip = true;
  // TODO First determine if waiting for PVQ_WAIT is needed
  if (OB_ISNULL(ctx) || OB_ISNULL(row_iter)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(ctx->init_bitmaps())) {
  } else {
    ObTableScanIterator *table_scan_iter = static_cast<ObTableScanIterator *>(row_iter);
    while (OB_SUCC(ret)) {
      blocksstable::ObDatumRow *datum_row = nullptr;
      int64_t vid = 0;
      ObString op;
      if (OB_FAIL(table_scan_iter->get_next_row(datum_row))) {
        if (OB_ITER_END != ret) {
        }
      } else if (OB_ISNULL(datum_row) || !datum_row->is_valid()) {
        ret = OB_ERR_UNEXPECTED;
      } else if (datum_row->get_column_count() != 3) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FALSE_IT(vid = datum_row->storage_datums_[0].get_int())) {
      } else if (OB_FALSE_IT(op = datum_row->storage_datums_[1].get_string())) {
      } else if (op.length() != 1) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapADPI"));
        if (op.ptr()[0] == sql::ObVecIndexDMLIterator::VEC_DELTA_INSERT[0]) {
          // if vid is not in delete_bitmap, add to insert_bitmap
          if (!roaring::api::roaring64_bitmap_contains(ctx->bitmaps_->delete_bitmap_, vid)) {
            CROARING_TRY_CATCH(roaring::api::roaring64_bitmap_add(ctx->bitmaps_->insert_bitmap_, vid));
          }
        } else if (op.ptr()[0] == sql::ObVecIndexDMLIterator::VEC_DELTA_DELETE[0]) {
          CROARING_TRY_CATCH(roaring::api::roaring64_bitmap_remove(ctx->bitmaps_->insert_bitmap_, vid));
          CROARING_TRY_CATCH(roaring::api::roaring64_bitmap_add(ctx->bitmaps_->delete_bitmap_, vid));

        } else {
          ret = OB_ERR_UNEXPECTED;
        }
        can_skip = false;
      }
    }

    if (ret == OB_ITER_END) {
      ret = OB_SUCCESS;
      if (get_can_skip() != NOT_SKIP && !can_skip) {
        update_can_skip(NOT_SKIP);
      }
    }

#ifndef NDEBUG
    output_bitmap(ctx->bitmaps_->insert_bitmap_);
    output_bitmap(ctx->bitmaps_->delete_bitmap_);
#endif

    if (OB_SUCC(ret)) {
      ctx->status_ = PVQ_LACK_SCN;
    }
  }
  return ret;
}

int ObPluginVectorIndexAdaptor::write_into_delta_mem(ObVectorQueryAdaptorResultContext *ctx,
                                                     int count,
                                                     float *vectors,
                                                     uint64_t *vids,
                                                     ObVecExtraInfoObj *extra_objs,
                                                     int64_t extra_column_count,
                                                     ObVidBound vid_bound,
                                                     uint32_t *sparse_byte_lens /* nullptr */)
{
  INIT_SUCC(ret);
  if (count == 0) {
    // do nothing
  } else if (!is_mem_data_init_atomic(VIRT_INC)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    DeltaMutationGuard mutation(*incr_data_);
    TCWLockGuard lock_guard(incr_data_->mem_data_rwlock_);
    if (check_if_complete_delta(ctx->bitmaps_->insert_bitmap_, count)) {
      char *extra_info_buf = nullptr;
      ObArenaAllocator tmp_allocator("VectorAdaptor", OB_MALLOC_NORMAL_BLOCK_SIZE);
      if (OB_SUCC(ret) && OB_NOT_NULL(extra_objs) && extra_column_count > 0) {
        int64_t extra_info_actual_size = 0;
        if (OB_FAIL(get_extra_info_actual_size(extra_info_actual_size))) {
        } else if (extra_info_actual_size > 0 &&
                   OB_FAIL(ObVecExtraInfo::extra_infos_to_buf(tmp_allocator, extra_objs, extra_column_count,
                                                              extra_info_actual_size, count, extra_info_buf))) {
        }
      }
      lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIndexVsagADP"));
      if (OB_SUCC(ret)) {
        if (!is_sparse_vector_index_type()) {
          if (OB_FAIL(obvectorutil::add_index(incr_data_->index_,
                                             vectors,
                                             reinterpret_cast<int64_t *>(vids),
                                             ctx->get_dim(),
                                             extra_info_buf,
                                             count))) {
          }
        } else {
          // For sparse vector, we need to parse the vectors first
          uint32_t *lens = nullptr;
          uint32_t *dims = nullptr;
          float *vals = nullptr;
          if (OB_FAIL(parse_sparse_vector((char*)vectors, count, sparse_byte_lens, &tmp_allocator, &lens, &dims, &vals))) {
          } else if (OB_FAIL(obvectorutil::add_index(incr_data_->index_, lens, dims, vals, reinterpret_cast<int64_t *>(vids), count, extra_info_buf))) {
          }
        }
      }
      if (OB_SUCC(ret)) {
        lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapADPJ"));
        TCWLockGuard lock_guard(incr_data_->bitmap_rwlock_);
        for (int64_t i = 0; OB_SUCC(ret) && i < count; i++) {
          CROARING_TRY_CATCH(roaring::api::roaring64_bitmap_add(incr_data_->bitmap_->insert_bitmap_, vids[i]));
        }
        if (OB_SUCC(ret)) {
          incr_data_->set_vid_bound(vid_bound);
          mutation.record_changes(count);
        }
      }
      LOG_TRACE("write into delta mem.", K(ret), K(ctx->get_dim()), K(count));
    }
  }

  return ret;
}

int ObPluginVectorIndexAdaptor::complete_delta_buffer_table_data(ObVectorQueryAdaptorResultContext *ctx)
{
  INIT_SUCC(ret);
  float *vectors = nullptr;
  uint64_t *vids = nullptr;
  ObVecExtraInfoObj *extra_info_objs = nullptr;
  ObVidBound vid_bound;

  int count = 0;
  ObArenaAllocator tmp_allocator("VectorAdaptor", OB_MALLOC_NORMAL_BLOCK_SIZE);
  if (OB_ISNULL(ctx)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (ctx->get_vec_cnt() == 0) {
    // do nothing
  } else if (OB_FAIL(try_init_mem_data(VIRT_INC))) {
  } else if (!is_sparse_vector_index_type() && OB_ISNULL(vectors = static_cast<float *>(tmp_allocator.alloc(sizeof(float) * ctx->get_dim() * ctx->get_vec_cnt())))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_ISNULL(vids = static_cast<uint64_t *>(tmp_allocator.alloc(sizeof(uint64_t) * ctx->get_vec_cnt())))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_NOT_NULL(ctx->vec_data_.extra_info_objs_)) {
    if (OB_ISNULL(extra_info_objs = static_cast<ObVecExtraInfoObj *>(tmp_allocator.alloc(sizeof(ObVecExtraInfoObj) * ctx->get_extra_column_count() * ctx->get_vec_cnt())))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    }
  }
  uint32_t sparse_total_length = 0;
  if (OB_FAIL(ret)) {
  } else {
    int64_t dim = ctx->get_dim();
    int64_t extra_column_count = ctx->get_extra_column_count();
    int64_t ctx_vec_cnt = ctx->get_vec_cnt();
    for (int i = 0; OB_SUCC(ret) && i < ctx_vec_cnt; i++) {
      float *vector = nullptr;
      if (ctx->vec_data_.vectors_[i].is_null() || ctx->vec_data_.vectors_[i].get_string().empty()) {
        // do nothing
      } else if (!is_sparse_vector_index_type() && ctx->vec_data_.vectors_[i].get_string().length() != dim * sizeof(float)) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        uint64_t vid = ctx->get_vids()[i + ctx->get_curr_idx()].get_int();
        vids[count] = vid;
        if (OB_NOT_NULL(extra_info_objs)) {
          for (int j = 0; OB_SUCC(ret) && j < extra_column_count; j++) {
            extra_info_objs[count * extra_column_count + j] = ctx->vec_data_.extra_info_objs_[i * extra_column_count + j];
          }
        }
        vid_bound.set_vid(vid);

        if (!is_sparse_vector_index_type()) {
          if (OB_ISNULL(vector = reinterpret_cast<float *>(ctx->vec_data_.vectors_[i].get_string().ptr()))) {
            ret = OB_ERR_UNEXPECTED;
          } else {
            for (int j = 0; OB_SUCC(ret) && j < dim; j++) {
              vectors[count * dim + j] = vector[j];
            }
          }
        } else {
          sparse_total_length += ctx->vec_data_.vectors_[i].get_string().length();
        }

        if (OB_SUCC(ret)) {
          count++;
        }
      }
    }
    LOG_INFO("SYCN_DELTA_complete_data", K(ctx->vec_data_));
    // print_vids(vids, ctx_vec_cnt);
    // print_vectors(vectors, ctx_vec_cnt, dim);
  }

  if (OB_FAIL(ret)) {
  } else {
    if (!is_sparse_vector_index_type()) {
      if (OB_FAIL(write_into_delta_mem(ctx, count, vectors, vids, extra_info_objs, ctx->get_extra_column_count(), vid_bound))) {
      }
    } else {
      // For sparse vectors, we need to handle the raw data differently
      // Create a buffer to hold the sparse vector data
      char *sparse_vectors = nullptr;
      uint32_t *sparse_byte_lens = nullptr;
      if (count == 0 || sparse_total_length == 0) {
        // do nothing
      } else if (OB_ISNULL(sparse_vectors = static_cast<char *>(tmp_allocator.alloc(sparse_total_length * sizeof(char))))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else if (OB_ISNULL(sparse_byte_lens = static_cast<uint32_t *>(tmp_allocator.alloc(count * sizeof(uint32_t))))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else {
        char *sparse_curr_pos = sparse_vectors;
        int j = 0;
        // Copy the raw sparse vector data
        for (int i = 0; OB_SUCC(ret) && i < ctx->get_vec_cnt(); i++) {
          if (!ctx->vec_data_.vectors_[i].is_null() && !ctx->vec_data_.vectors_[i].get_string().empty()) {
            ObString vec_str = ctx->vec_data_.vectors_[i].get_string();
            MEMCPY(sparse_curr_pos, vec_str.ptr(), vec_str.length());
            sparse_curr_pos += vec_str.length();
            sparse_byte_lens[j++] = vec_str.length();
          }
        }

        if (OB_SUCC(ret)) {
          // For sparse vectors, we pass the raw data to write_into_delta_mem
          // The function will handle the parsing internally
          if (OB_FAIL(write_into_delta_mem(ctx,
                  count,
                  reinterpret_cast<float *>(sparse_vectors),
                  vids,
                  extra_info_objs,
                  ctx->get_extra_column_count(),
                  vid_bound,
                  sparse_byte_lens))) {
          }
        }
      }
    }

    if (OB_SUCC(ret)) {
      ctx->batch_allocator_.reuse();
      ctx->do_next_batch();
      if (ctx->if_next_batch()) {
        ctx->status_ = PVQ_COM_DATA;
        LOG_INFO("SYCN_DELTA_next_batch", K(ctx->vec_data_));
      } else {
        ctx->status_ = PVQ_LACK_SCN;
        LOG_INFO("SYCN_DELTA_batch_end", K(ctx->vec_data_));
      }
    }
  }

  return ret;
}

// Query Processor second
int ObPluginVectorIndexAdaptor::check_index_id_table_readnext_status(ObVectorQueryAdaptorResultContext *ctx,
                                                                     common::ObNewRowIterator *row_iter,
                                                                     SCN query_scn,
                                                                     bool is_async_mode)
{
  LOG_INFO("check_index_id_table_readnext_status");
  INIT_SUCC(ret);
  blocksstable::ObDatumRow *datum_row = nullptr;
  int64_t read_num = 0;
  SCN read_scn = SCN::min_scn();
  ObArray<uint64_t> i_vids;
  ObTableScanIterator *table_scan_iter = static_cast<ObTableScanIterator *>(row_iter);
  bool is_skip_4th_index = false;
  // TODO First determine if waiting for PVQ_WAIT is needed
  if (OB_ISNULL(ctx) || OB_ISNULL(table_scan_iter)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (ATOMIC_LOAD(&snap_data_->rb_flag_)) {
    ctx->status_ = PVQ_LACK_SCN;
    ctx->flag_ = PVQP_SECOND;
  } else {
    ctx->status_ = PVQ_OK;
    ctx->flag_ = PVQP_FIRST;
  }

  // Freeze a reusable bitmap while its watermark and contents are protected by
  // the same lock order as write_into_index_mem. Later queries must not change
  // this query's candidates after its index-id scan has finished.
  if (OB_SUCC(ret) && !is_async_mode) {
    if (OB_ISNULL(ctx->bitmaps_) || OB_ISNULL(ctx->bitmaps_->insert_bitmap_) ||
        OB_ISNULL(ctx->bitmaps_->delete_bitmap_)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (is_mem_data_init_atomic(VIRT_BITMAP)) {
      lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapADPQ"));
      TCRLockGuard rd_mem_lock_guard(vbitmap_data_->mem_data_rwlock_);
      TCRLockGuard rd_bitmap_lock_guard(vbitmap_data_->bitmap_rwlock_);
      if (vbitmap_data_->scn_ <= query_scn && !DeltaCheckpoint::needs_replay(*this) && is_pruned_read_index_id()) {
        CROARING_TRY_CATCH(roaring64_bitmap_or_inplace(ctx->bitmaps_->insert_bitmap_,
                                                   vbitmap_data_->bitmap_->insert_bitmap_));
        CROARING_TRY_CATCH(roaring64_bitmap_or_inplace(ctx->bitmaps_->delete_bitmap_,
                                                   vbitmap_data_->bitmap_->delete_bitmap_));
        is_skip_4th_index = OB_SUCC(ret);
      }
    }
  }

  if (OB_FAIL(ret)) {
  } else if (is_skip_4th_index) {
    if (ctx->vec_data_.count_ > 0) {
      ctx->status_ = PVQ_COM_DATA;
    }
  } else if (is_async_mode) {
    // Async mode: branch early, no read_scn parsing at all
    ret = check_index_id_table_readnext_status_async(ctx, row_iter, query_scn);
  } else if (OB_FAIL(table_scan_iter->get_next_row(datum_row))) {
    if (ret == OB_ITER_END) {
      ret = OB_SUCCESS;
      if (get_can_skip() == NOT_INITED) {
        update_can_skip(SKIP);
      }
    } else {
    }
  } else {
    if (!datum_row->is_valid()) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FALSE_IT(read_num = datum_row->storage_datums_[0].get_int())) {
    } else if (OB_FAIL(read_scn.convert_for_gts(read_num))) {
    }
  }

  if (OB_FAIL(ret)) {
  } else if (is_skip_4th_index) {
    // already handled above
  } else if (!is_async_mode) {
    // Original logic: non-async mode (sync mode or non-heap table: no incremental path)
    bool bitmap_from_cache = false;
    if (is_mem_data_init_atomic(VIRT_BITMAP)) {
      lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapADPQ"));
      TCRLockGuard rd_mem_lock_guard(vbitmap_data_->mem_data_rwlock_);
      TCRLockGuard rd_bitmap_lock_guard(vbitmap_data_->bitmap_rwlock_);
      if (!DeltaCheckpoint::needs_replay(*this) && read_scn <= vbitmap_data_->scn_ && vbitmap_data_->scn_ <= query_scn) {
        CROARING_TRY_CATCH(roaring64_bitmap_or_inplace(ctx->bitmaps_->insert_bitmap_,
                                                   vbitmap_data_->bitmap_->insert_bitmap_));
        CROARING_TRY_CATCH(roaring64_bitmap_or_inplace(ctx->bitmaps_->delete_bitmap_,
                                                   vbitmap_data_->bitmap_->delete_bitmap_));
        bitmap_from_cache = OB_SUCC(ret);
      }
    }
    // A shared bitmap newer than this snapshot cannot be rewound. Read the
    // existing snapshot-bound iterator into the query's own bitmaps instead.
    if (OB_FAIL(ret)) {
    } else if (!bitmap_from_cache && OB_NOT_NULL(datum_row) &&
        OB_FAIL(complete_index_mem_data(read_scn, row_iter, datum_row, i_vids, ctx))) {
    } else if (OB_ISNULL(ctx->bitmaps_) || OB_ISNULL(ctx->bitmaps_->insert_bitmap_)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      bool need_check_if_complete_delta = is_hybrid_index() ? is_sync_index() : true;
      if (need_check_if_complete_delta && !DeltaCheckpoint::try_restore(*this, *ctx, query_scn)
          && check_if_complete_delta(ctx->bitmaps_->insert_bitmap_, i_vids.count())) {
        if (OB_FAIL(prepare_delta_mem_data(ctx->bitmaps_->insert_bitmap_, i_vids, ctx))) {
        } else if (ctx->vec_data_.count_ > 0) {
          ctx->status_ = PVQ_COM_DATA;
        }
      }
    }
  }

  // Async path handles update_index_id_read_scn internally
  if (OB_SUCC(ret) && !is_async_mode && check_if_complete_index(read_scn) && !is_skip_4th_index) {
    update_index_id_read_scn();
  }
  if (OB_SUCC(ret)) {
    if (is_async_mode) {
      ctx->bitmaps_->read_scn_ = query_scn;
    }
    ctx->bitmap_view_ready_ = true;
  }

  return ret;
}

int ObPluginVectorIndexAdaptor::check_index_id_table_readnext_status_async(
    ObVectorQueryAdaptorResultContext *ctx,
    common::ObNewRowIterator *row_iter,
    SCN query_scn)
{
  // Async mode: no read_scn parsing. Use complete_index_mem_data_incremental for both
  // full/incremental (no check_if_complete_index, no complete_index_mem_data)
  INIT_SUCC(ret);
  blocksstable::ObDatumRow *datum_row = nullptr;
  ObArray<uint64_t> i_vids;
  ObTableScanIterator *table_scan_iter = static_cast<ObTableScanIterator *>(row_iter);
  SCN bitmap_scn = SCN::min_scn();
  {
    TCRLockGuard rd_mem_lock_guard(vbitmap_data_->mem_data_rwlock_);
    bitmap_scn = vbitmap_data_->scn_;
  }

  if (OB_ISNULL(ctx) || OB_ISNULL(table_scan_iter)) {
    ret = OB_ERR_UNEXPECTED;
  } else if ((OB_ISNULL(ctx->bitmaps_) || OB_ISNULL(ctx->bitmaps_->insert_bitmap_)) &&
             OB_FAIL(ctx->init_bitmaps())) {
  } else if (query_scn >= bitmap_scn) {
    // No need for datum_row: complete_index_mem_data_incremental reads index_id_table directly
    if ((OB_ISNULL(ctx->bitmaps_) || OB_ISNULL(ctx->bitmaps_->insert_bitmap_)) &&
        OB_FAIL(ctx->init_bitmaps())) {
    } else {
      InitialBaseLoad::start_early(*this, *ctx, query_scn);
      ret = complete_index_mem_data_incremental(ctx, query_scn, i_vids);
      if (OB_FAIL(ret)) {
      } else {
        update_index_id_read_scn();
      }
      if (OB_SUCC(ret)) {
        // In async mode, completeness should not depend on snapshot rb_flag.
        // Manual refresh expects current query to see all refresh-visible rows.
        if (OB_NOT_NULL(ctx->bitmaps_) && OB_NOT_NULL(ctx->bitmaps_->insert_bitmap_) &&
            !DeltaCheckpoint::supports_flat_tail(*this) &&
            !DeltaCheckpoint::try_restore(*this, *ctx, query_scn) &&
            check_if_complete_delta(ctx->bitmaps_->insert_bitmap_, i_vids.count())) {
          if (OB_FAIL(prepare_delta_mem_data(ctx->bitmaps_->insert_bitmap_, i_vids, ctx))) {
          } else if (ctx->vec_data_.count_ > 0) {
            ctx->status_ = PVQ_COM_DATA;
          }
        }
        if (OB_SUCC(ret) && ctx->status_ != PVQ_COM_DATA) {
          if (ATOMIC_LOAD(&snap_data_->rb_flag_)) {
            ctx->status_ = PVQ_LACK_SCN;
            ctx->flag_ = PVQP_SECOND;
          } else {
            ctx->status_ = PVQ_OK;
            ctx->flag_ = PVQP_FIRST;
          }
        }
      }
    }
  } else {
    // query_scn < bitmap_scn: need datum_row for build_temp_bitmap_from_index_id_table
    if (OB_FAIL(table_scan_iter->get_next_row(datum_row))) {
      if (ret == OB_ITER_END) {
        ret = OB_SUCCESS;
        if (get_can_skip() == NOT_INITED) {
          update_can_skip(SKIP);
        }
      } else {
      }
    } else if (!datum_row->is_valid()) {
      ret = OB_ERR_UNEXPECTED;
    } else if ((OB_ISNULL(ctx->bitmaps_) || OB_ISNULL(ctx->bitmaps_->insert_bitmap_)) &&
               OB_FAIL(ctx->init_bitmaps())) {
    } else if (OB_FAIL(build_temp_bitmap_from_index_id_table(ctx, row_iter, query_scn, datum_row))) {
    } else if (OB_ISNULL(ctx->bitmaps_) || OB_ISNULL(ctx->bitmaps_->insert_bitmap_)) {
      ret = OB_ERR_UNEXPECTED;
    }
    if (OB_SUCC(ret)) {
      if (OB_NOT_NULL(ctx->bitmaps_) && OB_NOT_NULL(ctx->bitmaps_->insert_bitmap_) &&
          !DeltaCheckpoint::supports_flat_tail(*this) &&
          !DeltaCheckpoint::try_restore(*this, *ctx, query_scn) &&
          check_if_complete_delta(ctx->bitmaps_->insert_bitmap_, i_vids.count())) {
        if (OB_FAIL(prepare_delta_mem_data(ctx->bitmaps_->insert_bitmap_, i_vids, ctx))) {
        } else if (ctx->vec_data_.count_ > 0) {
          ctx->status_ = PVQ_COM_DATA;
        }
      }
      if (OB_SUCC(ret) && ctx->status_ != PVQ_COM_DATA) {
        if (ATOMIC_LOAD(&snap_data_->rb_flag_)) {
          ctx->status_ = PVQ_LACK_SCN;
          ctx->flag_ = PVQP_SECOND;
        } else {
          ctx->status_ = PVQ_OK;
          ctx->flag_ = PVQP_FIRST;
        }
      }
    }
  }

  // An old snapshot can predate either a cold publication or OPTIMIZE.
  // Its private Index ID bitmap must be paired with the Base visible at
  // the same SCN, including when no Base existed at that point.
  if (OB_SUCC(ret) && DeltaCheckpoint::supports_flat_tail(*this)
      && (query_scn < bitmap_scn || InitialBaseLoad::needs_version_check(*snap_data_, query_scn))) {
    ctx->bitmaps_->verify_base_version_ = true;
    ctx->status_ = PVQ_LACK_SCN;
    ctx->flag_ = PVQP_SECOND;
  }
  return ret;
}

int ObPluginVectorIndexAdaptor::build_temp_bitmap_from_index_id_table(
    ObVectorQueryAdaptorResultContext *ctx,
    common::ObNewRowIterator *row_iter,
    SCN query_scn,
    blocksstable::ObDatumRow *first_row)
{
  INIT_SUCC(ret);
  blocksstable::ObDatumRow *datum_row = nullptr;
  ObTableScanIterator *table_scan_iter = static_cast<ObTableScanIterator *>(row_iter);
  if (OB_ISNULL(ctx) || OB_ISNULL(table_scan_iter) || OB_ISNULL(first_row)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(ctx->bitmaps_) || OB_ISNULL(ctx->bitmaps_->insert_bitmap_) ||
             OB_ISNULL(ctx->bitmaps_->delete_bitmap_)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapAsync"));

    // First process the first_row which has already been read
    if (first_row->get_column_count() < 3) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      int64_t vid = first_row->storage_datums_[1].get_int();
      ObString op = first_row->storage_datums_[2].get_string();
      if (op.length() != 1) {
        ret = OB_ERR_UNEXPECTED;
      } else if (op.ptr()[0] == sql::ObVecIndexDMLIterator::VEC_DELTA_INSERT[0]) {
        if (!roaring::api::roaring64_bitmap_contains(ctx->bitmaps_->delete_bitmap_, vid)) {
          CROARING_TRY_CATCH(roaring::api::roaring64_bitmap_add(ctx->bitmaps_->insert_bitmap_, vid));
        }
      } else if (op.ptr()[0] == sql::ObVecIndexDMLIterator::VEC_DELTA_DELETE[0]) {
        CROARING_TRY_CATCH(roaring::api::roaring64_bitmap_remove(ctx->bitmaps_->insert_bitmap_, vid));
        CROARING_TRY_CATCH(roaring::api::roaring64_bitmap_add(ctx->bitmaps_->delete_bitmap_, vid));
      } else {
        ret = OB_ERR_UNEXPECTED;
      }
    }

    // Then process remaining rows
    while (OB_SUCC(ret)) {
      if (OB_FAIL(table_scan_iter->get_next_row(datum_row))) {
        if (OB_ITER_END != ret) {
        }
        break;
      } else if (OB_ISNULL(datum_row) || !datum_row->is_valid()) {
        ret = OB_ERR_UNEXPECTED;
      } else if (datum_row->get_column_count() < 3) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        int64_t vid = datum_row->storage_datums_[1].get_int();
        ObString op = datum_row->storage_datums_[2].get_string();
        if (op.length() != 1) {
          ret = OB_ERR_UNEXPECTED;
        } else if (op.ptr()[0] == sql::ObVecIndexDMLIterator::VEC_DELTA_INSERT[0]) {
          if (!roaring::api::roaring64_bitmap_contains(ctx->bitmaps_->delete_bitmap_, vid)) {
            CROARING_TRY_CATCH(roaring::api::roaring64_bitmap_add(ctx->bitmaps_->insert_bitmap_, vid));
          }
        } else if (op.ptr()[0] == sql::ObVecIndexDMLIterator::VEC_DELTA_DELETE[0]) {
          CROARING_TRY_CATCH(roaring::api::roaring64_bitmap_remove(ctx->bitmaps_->insert_bitmap_, vid));
          CROARING_TRY_CATCH(roaring::api::roaring64_bitmap_add(ctx->bitmaps_->delete_bitmap_, vid));
        } else {
          ret = OB_ERR_UNEXPECTED;
        }
      }
    }

    if (ret == OB_ITER_END) {
      ret = OB_SUCCESS;
    }

#ifndef NDEBUG
    output_bitmap(ctx->bitmaps_->insert_bitmap_);
    output_bitmap(ctx->bitmaps_->delete_bitmap_);
#endif

  }
  return ret;
}

// Query Processor third
int ObPluginVectorIndexAdaptor::check_snapshot_table_wait_status(ObVectorQueryAdaptorResultContext *ctx)
{
  INIT_SUCC(ret);
  // TODO Determine if waiting for PVQ_WAIT is needed
  ctx->status_ = PVQ_OK;

  return ret;
}

int ObPluginVectorIndexAdaptor::write_into_index_mem(int64_t dim, SCN read_scn,
                                                     ObArray<uint64_t> &i_vids,
                                                     ObArray<uint64_t> &d_vids)
{
  INIT_SUCC(ret);
  DeltaMutationGuard mutation(*incr_data_);
  TCWLockGuard lock_guard(vbitmap_data_->mem_data_rwlock_);
  if (read_scn > vbitmap_data_->scn_) {
    lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapADPK"));
    TCWLockGuard wr_vbit_bitmap_lock_guard(vbitmap_data_->bitmap_rwlock_);
    roaring::api::roaring64_bitmap_t *ibitmap = vbitmap_data_->bitmap_->insert_bitmap_;
    roaring::api::roaring64_bitmap_t *dbitmap = vbitmap_data_->bitmap_->delete_bitmap_;
    for (int64_t i = 0; OB_SUCC(ret) && i < i_vids.count(); i++) {
      CROARING_TRY_CATCH(roaring::api::roaring64_bitmap_add(ibitmap, i_vids[i]));
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < d_vids.count(); i++) {
      CROARING_TRY_CATCH(roaring::api::roaring64_bitmap_add(dbitmap, d_vids[i]));
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < d_vids.count(); i++) {
      CROARING_TRY_CATCH(roaring::api::roaring64_bitmap_remove(ibitmap, d_vids.at(i)));
    }

#ifndef NDEBUG
    output_bitmap(ibitmap);
    output_bitmap(dbitmap);
#endif

    vbitmap_data_->scn_ = read_scn;
    LOG_TRACE("write into index mem.", K(ret), K(i_vids.count()), K(d_vids.count()), K(read_scn));
  }

  return ret;
}

bool ObPluginVectorIndexAdaptor::check_if_complete_index(SCN read_scn)
{
  bool res = false;
  SCN bitmap_scn = vbitmap_data_->scn_;
  if (read_scn > bitmap_scn) {
    res = true;
  }

  return res;
}

bool ObPluginVectorIndexAdaptor::check_if_complete_data(ObVectorQueryAdaptorResultContext *ctx)
{
  bool res = false;

  if (OB_ISNULL(ctx) || OB_ISNULL(ctx->pre_filter_)) {
  } else {
    int64_t gene_vid_cnt = ctx->pre_filter_->get_valid_cnt();

    if (is_mem_data_init_atomic(VIRT_INC)) {
      TCRLockGuard members_guard(incr_data_->bitmap_rwlock_);
      auto *delta_bitmap = incr_data_->bitmap_->insert_bitmap_;
      if (!ctx->pre_filter_->is_subset(delta_bitmap)) {
        res = true;
      } else if (is_mem_data_init_atomic(VIRT_BITMAP)) {
        TCRLockGuard index_guard(vbitmap_data_->bitmap_rwlock_);
        auto *index_bitmap = vbitmap_data_->bitmap_->insert_bitmap_;
        if (!roaring64_bitmap_is_subset(index_bitmap, delta_bitmap)) {
          res = true;
        }
      } else {
        res = gene_vid_cnt > 0;
      }
    } else {
      res = gene_vid_cnt > 0;
    }
  }

  return res;
}

int ObPluginVectorIndexAdaptor::add_datum_row_into_array(blocksstable::ObDatumRow *datum_row,
                                                         ObArray<uint64_t> &i_vids,
                                                         ObArray<uint64_t> &d_vids)
{
  INIT_SUCC(ret);
  int64_t vid = 0;
  ObString op;
  if (OB_ISNULL(datum_row)|| !datum_row->is_valid()) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FALSE_IT(vid = datum_row->storage_datums_[1].get_int())) {
  } else if (OB_FALSE_IT(op = datum_row->storage_datums_[2].get_string())) {
  } else if (op.length() != 1) {
    ret = OB_ERR_UNEXPECTED;
  } else if (op.ptr()[0] == sql::ObVecIndexDMLIterator::VEC_DELTA_INSERT[0]) {
    if (OB_FAIL(i_vids.push_back(vid))) {
    }
  } else if (op.ptr()[0] == sql::ObVecIndexDMLIterator::VEC_DELTA_DELETE[0]) {
    if (OB_FAIL(d_vids.push_back(vid))) {
    }
  } else {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

int ObPluginVectorIndexAdaptor::complete_index_mem_data(SCN read_scn,
                                                        common::ObNewRowIterator *row_iter,
                                                        blocksstable::ObDatumRow *last_row,
                                                        ObArray<uint64_t> &i_vids,
                                                        ObVectorQueryAdaptorResultContext *ctx)
{
  INIT_SUCC(ret);
  int64_t dim = 0;
  ObArray<uint64_t> d_vids;
  if (OB_ISNULL(row_iter) || OB_ISNULL(ctx) || OB_ISNULL(ctx->bitmaps_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(try_init_mem_data(VIRT_BITMAP))) {
  } else if (OB_FAIL(add_datum_row_into_array(last_row, i_vids, d_vids))) {
  } else {
    ObTableScanIterator *table_scan_iter = static_cast<ObTableScanIterator *>(row_iter);
    while (OB_SUCC(ret)) {
      blocksstable::ObDatumRow *datum_row = nullptr;
      int64_t vid = 0;
      ObString op;
      if (OB_FAIL(table_scan_iter->get_next_row(datum_row))) {
        if (OB_ITER_END != ret) {
        }
      } else if (OB_FAIL(add_datum_row_into_array(datum_row, i_vids, d_vids))) {
      }
    }

    if (ret == OB_ITER_END) {
      ret = OB_SUCCESS;
    }

    if (OB_SUCC(ret)) {
      lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapADPQ"));
      for (int64_t i = 0; OB_SUCC(ret) && i < i_vids.count(); ++i) {
        CROARING_TRY_CATCH(roaring64_bitmap_add(ctx->bitmaps_->insert_bitmap_, i_vids.at(i)));
      }
      for (int64_t i = 0; OB_SUCC(ret) && i < d_vids.count(); ++i) {
        CROARING_TRY_CATCH(roaring64_bitmap_add(ctx->bitmaps_->delete_bitmap_, d_vids.at(i)));
      }
    }

    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(get_dim(dim))) {
    } else if (OB_FAIL(write_into_index_mem(dim, read_scn, i_vids, d_vids))) {
    }
  }

  return ret;
}

int ObPluginVectorIndexAdaptor::complete_index_mem_data_incremental(ObVectorQueryAdaptorResultContext *ctx,
                                                                   SCN query_scn,
                                                                   ObArray<uint64_t> &i_vids)
{
  INIT_SUCC(ret);
  ObArray<uint64_t> d_vids;
  common::ObNewRowIterator *incr_iter = nullptr;
  ObAccessService *tsc_service = ::oceanbase::share::server_service<::oceanbase::storage::ObAccessService>();
  SCN last_row_scn = SCN::min_scn();
  SCN base_scn = SCN::min_scn();
  roaring::api::roaring64_bitmap_t *ibitmap = nullptr;
  roaring::api::roaring64_bitmap_t *dbitmap = nullptr;

  if (OB_ISNULL(allocator_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(ctx) || OB_ISNULL(ctx->bitmaps_) ||
             OB_ISNULL(ctx->bitmaps_->insert_bitmap_) || OB_ISNULL(ctx->bitmaps_->delete_bitmap_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(try_init_mem_data(VIRT_BITMAP))) {
  }

  // Fix for async index: ensure table_id is initialized before reading index_id_table
  // In async mode, adapter may be created by insert before scheduler sets table_id
  if (OB_SUCC(ret) && vbitmap_table_id_ == common::OB_INVALID_ID) {
    if (!vbitmap_tablet_id_.is_valid()) {
      ret = common::OB_INVALID_ARGUMENT;
    } else if (OB_ISNULL(GCTX.sql_proxy_)) {
      ret = common::OB_ERR_UNEXPECTED;
    } else {
      // Query legacy tablet mapping to get table_id by tablet_id.
      common::ObSEArray<common::ObTabletID, 1> tablet_ids;
      common::ObSEArray<::oceanbase::share::ObTabletTablePair, 1> tablet_infos;
      if (OB_FAIL(tablet_ids.push_back(vbitmap_tablet_id_))) {
      } else if (OB_FAIL(::oceanbase::share::ObTabletMappingTableOperator::batch_get(
                     *GCTX.sql_proxy_, tablet_ids, tablet_infos))) {
        if (common::OB_ITEM_NOT_MATCH == ret) {
          // Tablet mapping is not visible yet (table just created), retry later.
          ret = common::OB_EAGAIN;
        } else {
        }
      } else if (tablet_infos.count() != 1) {
        ret = common::OB_ERR_UNEXPECTED;
      } else {
        const uint64_t vbitmap_table_id = tablet_infos.at(0).get_table_id();
        schema::ObSchemaGetterGuard schema_guard;
        const schema::ObSimpleTableSchemaV2 *table_schema = nullptr;
        if (OB_FAIL(schema::ObMultiVersionSchemaService::get_instance().get_runtime_schema_guard(
                schema_guard))) {
        } else if (OB_FAIL(schema_guard.get_simple_table_schema( vbitmap_table_id, table_schema))) {
        } else if (OB_ISNULL(table_schema)) {
          ret = common::OB_TABLE_NOT_EXIST;
        } else {
          const uint64_t data_table_id = table_schema->get_data_table_id();
          LOG_INFO("sync table_id from schema for async index adapter",
                   K(vbitmap_tablet_id_), K(vbitmap_table_id), K(data_table_id));
          // Set table_ids from schema
          if (OB_FAIL(set_table_id(VIRT_BITMAP, vbitmap_table_id))) {
          } else if (OB_FAIL(set_table_id(VIRT_DATA, data_table_id))) {
          }
        }
      }
    }
  }

  if (OB_SUCC(ret)) {
    // Per-call short-lived arena for scan resources (table_param, scan_param,
    // scan iterator internals). Avoids page fragmentation on the adapter's
    // long-lived ObFIFOAllocator (tagged VecIdxSrv) under high-frequency
    // async query path. Must outlive revert_scan_iter() below; declared at the
    // very top of this scope so it covers the iterator lifecycle.
    // Declared before the malloc hook guard so its chunks keep their own tag.
    ObArenaAllocator tmp_allocator("VecIdxQryScan", OB_MALLOC_NORMAL_BLOCK_SIZE);
    lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapADPK"));
    const SCN last_dml_scn = OB_NOT_NULL(incr_data_) ? incr_data_->last_dml_scn_ : SCN();
    // 1. Read lock and copy out vbitmap_data_ (scn + bitmap) first, use copy for all subsequent ops
    {
      TCRLockGuard rd_mem_lock_guard(vbitmap_data_->mem_data_rwlock_);
      TCRLockGuard rd_bitmap_lock_guard(vbitmap_data_->bitmap_rwlock_);
      // The shared view may have advanced since the async path chose this
      // helper. A newer view cannot seed this snapshot's incremental scan.
      if (!DeltaCheckpoint::needs_replay(*this) && vbitmap_data_->scn_ <= query_scn) {
        base_scn = vbitmap_data_->scn_;
        CROARING_TRY_CATCH(ibitmap = roaring::api::roaring64_bitmap_copy(vbitmap_data_->bitmap_->insert_bitmap_));
        CROARING_TRY_CATCH(dbitmap = roaring::api::roaring64_bitmap_copy(vbitmap_data_->bitmap_->delete_bitmap_));
      } else {
        CROARING_TRY_CATCH(ibitmap = roaring::api::roaring64_bitmap_create());
        CROARING_TRY_CATCH(dbitmap = roaring::api::roaring64_bitmap_create());
      }
    }
    if (OB_SUCC(ret) && (OB_ISNULL(ibitmap) || OB_ISNULL(dbitmap))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    }

    const bool can_omit_4th_table_scan =
        base_scn.is_valid_and_not_min() &&
        last_dml_scn.is_valid() &&
        base_scn >= last_dml_scn &&
        // A change stream writer may still hold the adapter that preceded
        // this checkpoint. Its watermark cannot cover that writer's commit.
        !(incr_data_ != nullptr && incr_data_->recheck_async_dml_);
    if (REACH_TIME_INTERVAL(5 * 1000 * 1000)) {
      FLOG_INFO("check_scan", K(can_omit_4th_table_scan), K(base_scn), K(last_dml_scn), K(base_scn>=last_dml_scn));
    }

    if (OB_SUCC(ret) && !can_omit_4th_table_scan) {
      storage::ObTableScanParam scan_param;
      schema::ObTableParam table_param(tmp_allocator);
      // Read index_id_table using copied base_scn (thread-safe)
      if (OB_FAIL(ObPluginVectorIndexUtils::read_local_tablet(this,
                                                              query_scn,
                                                              INDEX_TYPE_VEC_INDEX_ID_LOCAL,
                                                              tmp_allocator,
                                                              tmp_allocator,
                                                              scan_param,
                                                              table_param,
                                                              incr_iter,
                                                              nullptr,
                                                              false,
                                                              false,
                                                              &base_scn))) {
      } else {
        ObTableScanIterator *table_scan_iter = static_cast<ObTableScanIterator *>(incr_iter);
        while (OB_SUCC(ret)) {
          blocksstable::ObDatumRow *datum_row = nullptr;
          if (OB_FAIL(table_scan_iter->get_next_row(datum_row))) {
            if (OB_ITER_END != ret) {
            }
          } else {
            // Only process rows up to query snapshot (index_id_table PK SCN).
            uint64_t row_scn_val = datum_row->storage_datums_[0].get_uint64();
            SCN row_scn;
            if (OB_FAIL(row_scn.convert_for_inner_table_field(row_scn_val))) {
            } else if (row_scn > query_scn) {
              // Skip rows newer than query snapshot.
            } else if (OB_FAIL(add_datum_row_into_array(datum_row, i_vids, d_vids))) {
            } else if (row_scn > last_row_scn) {
              // Track max SCN from merged rows for next incremental progress.
              last_row_scn = row_scn;
            }
          }
        }

        if (ret == OB_ITER_END) {
          ret = OB_SUCCESS;
        }

        if (OB_FAIL(ret)) {
        } else if (!last_row_scn.is_valid_and_not_min() || last_row_scn <= base_scn) {
          // No rows read or nothing to merge
        } else {
          // 2. Apply incremental to copies (no lock)
          for (int64_t i = 0; OB_SUCC(ret) && i < i_vids.count(); i++) {
            CROARING_TRY_CATCH(roaring::api::roaring64_bitmap_add(ibitmap, i_vids[i]));
          }
          for (int64_t i = 0; OB_SUCC(ret) && i < d_vids.count(); i++) {
            CROARING_TRY_CATCH(roaring::api::roaring64_bitmap_add(dbitmap, d_vids[i]));
          }
          for (int64_t i = 0; OB_SUCC(ret) && i < d_vids.count(); i++) {
            CROARING_TRY_CATCH(roaring::api::roaring64_bitmap_remove(ibitmap, d_vids.at(i)));
          }
        }
      }
    }

    if (OB_SUCC(ret)) {
      // Keep the complete copied view even if the incremental scan was empty.
      roaring::api::roaring64_bitmap_free(ctx->bitmaps_->insert_bitmap_);
      roaring::api::roaring64_bitmap_free(ctx->bitmaps_->delete_bitmap_);
      ctx->bitmaps_->insert_bitmap_ = ibitmap;
      ctx->bitmaps_->delete_bitmap_ = dbitmap;
      ibitmap = nullptr;
      dbitmap = nullptr;
      if (last_row_scn.is_valid_and_not_min()) {
        DeltaMutationGuard mutation(*incr_data_);
        incr_data_->last_dml_scn_.inc_update(last_row_scn);
        TCWLockGuard lock_guard(vbitmap_data_->mem_data_rwlock_);
        TCWLockGuard wr_vbit_bitmap_lock_guard(vbitmap_data_->bitmap_rwlock_);
        if (last_row_scn > vbitmap_data_->scn_) {
          CROARING_TRY_CATCH(roaring::api::roaring64_bitmap_or_inplace(vbitmap_data_->bitmap_->insert_bitmap_, ctx->bitmaps_->insert_bitmap_));
          CROARING_TRY_CATCH(roaring::api::roaring64_bitmap_or_inplace(vbitmap_data_->bitmap_->delete_bitmap_, ctx->bitmaps_->delete_bitmap_));
          if (OB_SUCC(ret)) {
            vbitmap_data_->scn_ = last_row_scn;
          }
        }
      }
    }

    // Centralized cleanup: free ibitmap/dbitmap if not transferred to ctx
    if (OB_NOT_NULL(ibitmap)) {
      roaring::api::roaring64_bitmap_free(ibitmap);
    }
    if (OB_NOT_NULL(dbitmap)) {
      roaring::api::roaring64_bitmap_free(dbitmap);
    }

    if (OB_NOT_NULL(incr_iter) && OB_NOT_NULL(tsc_service)) {
      int tmp_ret = tsc_service->revert_scan_iter(incr_iter);
      if (tmp_ret != OB_SUCCESS) {
      }
    }
  }
  return ret;
}

// ---------------------------------------------------------------------------
// refresh_bitmap_background(): background bitmap refresh that mirrors the
// query-time path (complete_index_mem_data_incremental) without a live query
// context. The result bitmaps written into the synthetic ctx
// are discarded; the valuable side-effect is the update to vbitmap_data_.
// ---------------------------------------------------------------------------
int ObPluginVectorIndexAdaptor::refresh_bitmap_background()
{
  INIT_SUCC(ret);
  common::ObArenaAllocator tmp_alloc(common::ObMemAttr("BGBitmapRefresh"));
  ObVectorQueryAdaptorResultContext ctx(0, &tmp_alloc, &tmp_alloc);
  ObArray<uint64_t> i_vids;
  share::SCN snapshot_scn;
  const int64_t DEFAULT_TIMEOUT = config::internal_sql_execute_timeout();
  transaction::ObTransService *txs = ::oceanbase::share::server_service<::oceanbase::transaction::ObTransService>();
  ObTimeoutCtx timeout_ctx;
  if (OB_ISNULL(txs)) {
    ret = OB_ERR_SYS;
  } else if (OB_FAIL(ObShareUtil::set_default_timeout_ctx(timeout_ctx, DEFAULT_TIMEOUT))) {
  } else if (OB_FAIL(txs->get_read_snapshot_version(timeout_ctx.get_abs_timeout(), snapshot_scn))) {
  } else if (OB_FAIL(ctx.init_bitmaps())) {
  } else if (OB_FAIL(complete_index_mem_data_incremental(&ctx, snapshot_scn, i_vids))) {
  } else {
    FLOG_INFO("refresh_bitmap_background", K(snapshot_scn), K(i_vids.count()));
  }
  return ret;
}

int ObPluginVectorIndexAdaptor::apply_async_delta(const SCN &dml_scn, int64_t event_count,
                                                 float *vectors, int64_t *vids,
                                                 int64_t insert_count, int64_t dim)
{
  INIT_SUCC(ret);
  if (event_count <= 0 || insert_count < 0 || insert_count > event_count ||
      (insert_count > 0 && (OB_ISNULL(vectors) || OB_ISNULL(vids) || dim <= 0))) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(DeltaCheckpoint::init_async_delta(*this))) {
  } else {
    DeltaMutationGuard mutation(*incr_data_);
    incr_data_->last_dml_scn_.inc_update(dml_scn);
    if (insert_count > 0) {
      lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("CSVsagAdd"));
      if (OB_FAIL(obvectorutil::add_index(incr_data_->index_, vectors, vids, dim, nullptr, insert_count))) {
      } else {
        lib::ObMallocHookAttrGuard bitmap_guard(lib::ObMemAttr("VIBitmapADPH"));
        TCWLockGuard lock_guard(incr_data_->bitmap_rwlock_);
        for (int64_t i = 0; OB_SUCC(ret) && i < insert_count; i++) {
          CROARING_TRY_CATCH(roaring::api::roaring64_bitmap_add(
              incr_data_->bitmap_->insert_bitmap_, static_cast<uint64_t>(vids[i])));
          incr_data_->vid_bound_.set_vid(vids[i]);
        }
      }
    }
    if (OB_SUCC(ret)) {
      // Delete-only batches change visibility even without a graph insertion.
      mutation.record_changes(event_count);
    }
  }
  return ret;
}

bool ObPluginVectorIndexAdaptor::check_if_complete_delta(roaring::api::roaring64_bitmap_t *gene_bitmap, int64_t count)
{
  bool res = false;
  int64_t gene_vid_cnt = roaring64_bitmap_get_cardinality(gene_bitmap);
  if (gene_vid_cnt == 0 && count > 0) {
    res = true;
  } else if (is_mem_data_init_atomic(VIRT_INC)) {
    TCRLockGuard members_guard(incr_data_->bitmap_rwlock_);
    auto *delta_bitmap = incr_data_->bitmap_->insert_bitmap_;
    if (!roaring64_bitmap_is_subset(gene_bitmap, delta_bitmap)) {
      res = true;
    } else if (count > 0 && is_mem_data_init_atomic(VIRT_BITMAP)) { // andnot_bitmap is null, if count = 0, do nothing
      TCRLockGuard index_guard(vbitmap_data_->bitmap_rwlock_);
      auto *index_bitmap = vbitmap_data_->bitmap_->insert_bitmap_;
      if (!roaring64_bitmap_is_subset(index_bitmap, delta_bitmap)) {
        res = true;
      }
    }
  } else if (roaring64_bitmap_get_cardinality(gene_bitmap) > 0) {
    res = true;
  }
  return res;
}

int ObPluginVectorIndexAdaptor::prepare_delta_mem_data(roaring::api::roaring64_bitmap_t *gene_bitmap,
                                                       ObArray<uint64_t> &i_vids,
                                                       ObVectorQueryAdaptorResultContext *ctx)
{
  INIT_SUCC(ret);
  roaring::api::roaring64_bitmap_t *delta_bitmap = nullptr;
  if (OB_FAIL(try_init_mem_data(VIRT_INC))) {
  } else if (OB_ISNULL(gene_bitmap) || OB_ISNULL(delta_bitmap = incr_data_->bitmap_->insert_bitmap_)
            || OB_ISNULL(ctx) || OB_ISNULL(ctx->tmp_allocator_)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    roaring::api::roaring64_bitmap_t *andnot_bitmap = nullptr;
    if (OB_SUCC(ret)) {
      lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapADPL"));
      TCRLockGuard rd_bitmap_lock_guard(incr_data_->bitmap_rwlock_);
      CROARING_TRY_CATCH(andnot_bitmap = roaring64_bitmap_andnot(gene_bitmap, delta_bitmap));
      if (OB_FAIL(ret)) {
      } else if (OB_ISNULL(andnot_bitmap)) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      }
    }
    if (OB_FAIL(ret)) {
    } else {
      // Index ID rows may list the entire restored generation again. Only
      // missing live nodes should reach VSAG, including on a concurrent first read.
      if (incr_data_->checkpoint_restored_) {
        TCRLockGuard bitmap_guard(incr_data_->bitmap_rwlock_);
        lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapADPL"));
        for (int64_t i = 0; OB_SUCC(ret) && i < i_vids.count(); ++i) {
          if (!roaring64_bitmap_contains(delta_bitmap, i_vids.at(i))) {
            CROARING_TRY_CATCH(roaring64_bitmap_add(andnot_bitmap, i_vids.at(i)));
          }
        }
        if (OB_SUCC(ret) && ctx->bitmaps_ != nullptr) {
          CROARING_TRY_CATCH(roaring64_bitmap_andnot_inplace(andnot_bitmap, ctx->bitmaps_->delete_bitmap_));
        }
      } else {
        // The query bitmap may already contain IDs read from the index table.
        // Materialize the union once, retaining all explicitly requested IDs.
        lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapADPL"));
        for (int64_t i = 0; OB_SUCC(ret) && i < i_vids.count(); ++i) {
          CROARING_TRY_CATCH(roaring64_bitmap_add(andnot_bitmap, i_vids.at(i)));
        }
      }
    }
    if (OB_FAIL(ret)) {
    } else if (0 == roaring64_bitmap_get_cardinality(andnot_bitmap)) {
      ctx->vec_data_.count_ = 0;
    } else {
      uint64_t bitmap_cnt = roaring64_bitmap_get_cardinality(andnot_bitmap);
      // uint64_t use roaring64_bitmap_to_uint64_array(andnot_bitmap, bitmap_out);
      bool is_continue = true;
      int index = 0;
      int64_t dim = 0;
      int64_t extra_column_count = ctx->get_extra_column_count();
      ObObj *vids = nullptr;
      int64_t vector_cnt = bitmap_cnt > ObVectorParamData::VI_PARAM_DATA_BATCH_SIZE ?
                           ObVectorParamData::VI_PARAM_DATA_BATCH_SIZE : bitmap_cnt;
      roaring::api::roaring64_iterator_t *bitmap_iter = nullptr;
      {
        lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapADPM"));
        CROARING_TRY_CATCH(bitmap_iter = roaring64_iterator_create(andnot_bitmap));
      }
      if (OB_FAIL(ret)) {
      } else if (OB_ISNULL(bitmap_iter)) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else if (OB_FAIL(get_dim(dim))) {
      } else if (OB_ISNULL(vids = static_cast<ObObj *>(ctx->tmp_allocator_->alloc(sizeof(ObObj) * bitmap_cnt)))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else if (OB_ISNULL(ctx->vec_data_.vectors_ = static_cast<ObObj *>(ctx->tmp_allocator_->
                                                      alloc(sizeof(ObObj) * vector_cnt)))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else {
        is_continue = roaring64_iterator_has_value(bitmap_iter);
        for (int64_t i = 0; OB_SUCC(ret) && i < vector_cnt; i++) {
          ctx->vec_data_.vectors_[i].set_null();
        }
        if (OB_SUCC(ret) && extra_column_count > 0) {
          if (OB_ISNULL(ctx->vec_data_.extra_info_objs_ =
                                   static_cast<ObVecExtraInfoObj *>(ctx->tmp_allocator_->alloc(
                                       sizeof(ObVecExtraInfoObj) * vector_cnt * extra_column_count)))) {
            ret = OB_ALLOCATE_MEMORY_FAILED;
          }
        }
      }

      while (OB_SUCC(ret) && is_continue) {
        vids[index].reset();
        vids[index++].set_int(roaring64_iterator_value(bitmap_iter));
        is_continue = roaring64_iterator_advance(bitmap_iter);
      }

      if (OB_FAIL(ret)) {
      } else if (index != bitmap_cnt) {
        ret = OB_ERR_UNEXPECTED;
        LOG_WARN("get invalid vid iter count.", K(ret), K(index), K(roaring64_bitmap_get_cardinality(andnot_bitmap)));
      } else {
        ctx->vec_data_.dim_ = dim;
        ctx->vec_data_.extra_column_count_ = extra_column_count;
        ctx->vec_data_.count_ = bitmap_cnt;
        ctx->vec_data_.vids_ = vids;
        ctx->vec_data_.curr_idx_ = 0;
        if (is_sparse_vector_index_type()) {
          // The actual vector data will be filled later when reading from tables
          // For now, we just initialize the structure
          LOG_INFO("SYCN_DELTA_prepare_data for sparse vector", K(ctx->vec_data_));
        } else {
          LOG_INFO("SYCN_DELTA_prepare_data", K(ctx->vec_data_));
        }
      }

      if (OB_NOT_NULL(bitmap_iter)) {
        lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapADPN"));
        roaring64_iterator_free(bitmap_iter);
        bitmap_iter = nullptr;
      }

    }
    if (OB_NOT_NULL(andnot_bitmap)) {
      lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapADPO"));
      roaring64_bitmap_free(andnot_bitmap);
      andnot_bitmap = nullptr;
    }

  }

  return ret;
}

int ObPluginVectorIndexAdaptor::serialize(ObIAllocator *allocator, ObOStreamBuf::CbParam &cb_param, ObOStreamBuf::Callback &cb)
{
  int ret = OB_SUCCESS;
  int64_t snap_index_size = 0;
  if (!snap_data_->is_inited()) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(obvectorutil::get_index_number(snap_data_->index_, snap_index_size))) {
  } else if (snap_index_size == 0) {
    // do nothing
    LOG_INFO("[vec index] empty snap index, do not need to serialize");
  } else {
    if (get_index_type() == VIAT_HNSW && get_snap_index_type() == VIAT_HNSW) {
      // Each part opens a new LOB scan on restore. Keep the write buffer
      // separate from the locators that outlive serialization during OPTIMIZE.
      ObArenaAllocator stream_allocator("VecSnapWrite");
      ObVectorIndexSerializer serializer(stream_allocator);
      constexpr int64_t MAX_BUFFER_SIZE = 32LL << 20;
      int64_t dim = 0;
      int64_t bytes = 0;
      if (OB_SUCCESS == get_dim(dim) && dim > 0
          && snap_index_size > MAX_BUFFER_SIZE / static_cast<int64_t>(sizeof(float)) / dim) {
        // The vectors alone fill a part. Avoid counting every graph edge.
        ret = serializer.serialize(snap_data_->index_, cb_param, cb, MAX_BUFFER_SIZE);
      } else if (OB_SUCCESS == obvectorutil::get_serialize_size(snap_data_->index_, bytes) && bytes > 0) {
        // ObOStreamBuf reserves one byte for overflow().
        const int64_t capacity = std::min(bytes, MAX_BUFFER_SIZE - 1) + 1;
        ret = serializer.serialize(snap_data_->index_, cb_param, cb, capacity);
      } else {
        ret = serializer.serialize(snap_data_->index_, cb_param, cb);
      }
    } else {
      ObVectorIndexSerializer serializer(*allocator);
      ret = serializer.serialize(snap_data_->index_, cb_param, cb);
    }
    if (OB_SUCC(ret)) {
      // Check the multi-version snapshot on the next query.
      ATOMIC_STORE(&snap_data_->rb_flag_, true);
    }
  }
  return ret;
}

int ObPluginVectorIndexAdaptor::renew_single_snap_index(bool mem_saving_mode)
{
  int ret = OB_SUCCESS;
  ObVectorIndexAlgorithmType index_type = get_snap_index_type();
  if (mem_saving_mode) {
    ObString invalid_prefix("renew");
    if (OB_ISNULL(snap_data_)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      TCWLockGuard lock_guard(snap_data_->mem_data_rwlock_);
      if (OB_FAIL(renew_snapdata_in_lock())) {
      } else if (OB_FAIL(set_snapshot_key_prefix(invalid_prefix))) {
      }
    }
  // snap_data_->index_ is null for empty table
  } else if (OB_NOT_NULL(snap_data_->index_) && OB_FAIL(obvectorutil::immutable_optimize(snap_data_->index_))) {
  } else {
    // do nothing
  }
  return ret;
}

int ObPluginVectorIndexAdaptor::renew_snapdata_in_lock()
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(snap_data_)) {
    // do nothing
  } else if (OB_ISNULL(allocator_)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObVectorIndexAlgorithmType index_type = get_snap_index_type();
    free_memdata_resource(VIRT_SNAP, snap_data_, allocator_);
    if (OB_FAIL(try_init_snap_data(index_type))) {
    }
  }
  return ret;
}

int ObPluginVectorIndexAdaptor::merge_and_generate_bitmap(ObVectorQueryAdaptorResultContext *ctx,
                                                          ObHnswBitmapFilter &iFilter,
                                                          ObHnswBitmapFilter &dFilter)
{
  INIT_SUCC(ret);
  roaring::api::roaring64_bitmap_t *ibitmap = nullptr;
  roaring::api::roaring64_bitmap_t *dbitmap = nullptr;
  if (OB_ISNULL(ctx)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (ctx->is_prefilter_valid()) {
    iFilter = *(ctx->pre_filter_);
    dFilter = iFilter;
  } else if (ctx->bitmap_view_ready_ || !is_mem_data_init_atomic(VIRT_BITMAP)) {
    lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapADPP"));
    ibitmap = ctx->bitmaps_->insert_bitmap_;
    dbitmap = ctx->bitmaps_->delete_bitmap_;
    CROARING_TRY_CATCH(roaring64_bitmap_andnot_inplace(ibitmap, dbitmap));
    iFilter.set_roaring_bitmap(ibitmap);
    dFilter.set_roaring_bitmap(dbitmap);
  } else {
    lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapADPQ"));
    ibitmap = ctx->bitmaps_->insert_bitmap_;
    dbitmap = ctx->bitmaps_->delete_bitmap_;
#ifndef NDEBUG
    output_bitmap(ibitmap);
    output_bitmap(dbitmap);
    output_bitmap(vbitmap_data_->bitmap_->insert_bitmap_);
    output_bitmap(vbitmap_data_->bitmap_->delete_bitmap_);
#endif
    if (OB_SUCC(ret)) {
      TCRLockGuard rd_bitmap_lock_guard(vbitmap_data_->bitmap_rwlock_);
      CROARING_TRY_CATCH(roaring64_bitmap_or_inplace(ibitmap, vbitmap_data_->bitmap_->insert_bitmap_));
      CROARING_TRY_CATCH(roaring64_bitmap_or_inplace(dbitmap, vbitmap_data_->bitmap_->delete_bitmap_));
    }

    CROARING_TRY_CATCH(roaring64_bitmap_andnot_inplace(ibitmap, dbitmap));
    iFilter.set_roaring_bitmap(ibitmap);
    dFilter.set_roaring_bitmap(dbitmap);

#ifndef NDEBUG
    output_bitmap(ibitmap);
    output_bitmap(dbitmap);
#endif
  }

  return ret;
}

// for debug version
int ObPluginVectorIndexAdaptor::print_bitmap(roaring::api::roaring64_bitmap_t *bitmap)
{
  INIT_SUCC(ret);
  if (OB_NOT_NULL(bitmap)) {
    ObArenaAllocator tmp_allocator("VectorAdaptor", OB_MALLOC_NORMAL_BLOCK_SIZE);
    uint64_t bitmap_cnt = roaring64_bitmap_get_cardinality(bitmap);
    uint64_t *nums = nullptr;
    if (bitmap_cnt == 0) {
      // do nothing
    } else if (OB_ISNULL(nums = static_cast<uint64_t *>(tmp_allocator.alloc(sizeof(uint64_t) * bitmap_cnt)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else {
      ObStringBuffer buffer(&tmp_allocator);
      roaring64_bitmap_to_uint64_array(bitmap, nums);
      for (int64_t i = 0; i < bitmap_cnt; i++) {
        char buf[24];
        snprintf(buf, sizeof(buf), "%llu ", static_cast<unsigned long long>(nums[i]));
        buffer.append(buf);
      }
      LOG_INFO("PRINT_BITMAP_DEBUG", K(buffer), KP(buffer.ptr()), K(buffer.string()));
    }
  }
  return ret;
}

void ObPluginVectorIndexAdaptor::print_sparse_vectors(uint32_t *lens, uint32_t *dims, float *vals, int64_t count)
{
  if (count != 0) {
    ObArenaAllocator tmp_allocator("VectorAdaptor", OB_MALLOC_NORMAL_BLOCK_SIZE);
    uint32_t pos = 0;
    for (int i = 0; i < count; i++) {
      ObStringBuffer buffer(&tmp_allocator);
      for (int j = 0; j < lens[i]; j++) {
        char buf[10];
        sprintf(buf, "%d: %.1f ", dims[pos + j], vals[pos + j]);
        buffer.append(buf, -1);
      }
      pos += lens[i];
      LOG_INFO("SYCN_DELTA_vectors", K(buffer), KP(buffer.ptr()), K(buffer.string()));
    }
  }
}

int ObPluginVectorIndexAdaptor::vsag_query_vids(float *vector,
                                                const int64_t *vids,
                                                int64_t count,
                                                const float *&distance,
                                                bool is_snap,
                                                uint32_t sparse_byte_len)
{
  INIT_SUCC(ret);
  void *index = is_snap ? get_snap_index() : get_incr_index();
  if (OB_ISNULL(index)) {
    // its normal, there maybe have no snap index
    distance = nullptr;
  } else {
    if (is_sparse_vector_index_type()) {
      ObArenaAllocator tmp_allocator("VectorAdaptor", OB_MALLOC_NORMAL_BLOCK_SIZE);
      uint32_t sparse_byte_lens[1];
      sparse_byte_lens[0] = sparse_byte_len;
      uint32_t *sparse_lens;
      uint32_t *sparse_dims;
      float *sparse_vals;
      if (OB_FAIL(parse_sparse_vector((char *)vector, 1, sparse_byte_lens, &tmp_allocator,
                                     &sparse_lens, &sparse_dims, &sparse_vals))) {
      } else {
        ret = obvectorutil::cal_distance_by_id(is_snap ? get_snap_index() : get_incr_index(),
                                            *sparse_lens, sparse_dims, sparse_vals,
                                            vids, count, distance);
      }
    } else {
      ret = obvectorutil::cal_distance_by_id(is_snap ? get_snap_index() : get_incr_index(),
                                            vector,
                                            vids, count, distance);
    }
  }
  return ret;
}

int ObPluginVectorIndexAdaptor::get_extra_info_by_ids(const int64_t *vids, int64_t count, char *extra_info_buf_ptr, bool is_snap)
{
  INIT_SUCC(ret);
  void *index = is_snap ? get_snap_index() : get_incr_index();
  if (OB_ISNULL(index)) {
    // its normal, there maybe have no snap index
  } else {
    // const int64_t* ids, int64_t count, char* extra_infos
    if (OB_FAIL(obvectorutil::get_extra_info_by_ids(index, vids, count, extra_info_buf_ptr))) {
    }
  }
  return ret;
}

static int filter_vector_results_by_distance(ObIAllocator *allocator, float distance_threshold,
                                             const int64_t *&vids, const float *&distances, int64_t &result_count)
{
  int ret = OB_SUCCESS;
  int64_t *tmp_vids = nullptr;
  float *tmp_distances = nullptr;
  if (OB_ISNULL(tmp_vids = static_cast<int64_t*>(allocator->alloc(result_count * sizeof(int64_t))))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_ISNULL(tmp_distances = static_cast<float*>(allocator->alloc(result_count * sizeof(float))))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    int64_t tmp_cnt = 0;
    for (int64 i = 0; i < result_count; i++) {
      if (distances[i] <= distance_threshold) {
        tmp_vids[tmp_cnt] = vids[i];
        tmp_distances[tmp_cnt] = distances[i];
        tmp_cnt++;
      }
    }
    distances = tmp_distances;
    vids = tmp_vids;
    result_count = tmp_cnt;
  }
  return ret;
}

// Keep only Top K while reading the tail. The scan row can be unaligned
// and is only valid until the next get_next_row().
class FlatTailSearch final : public IHeapVectorConsumer
{
  struct Neighbor
  {
    int64_t vid_ = 0;
    float distance_ = 0;
    bool operator<(const Neighbor &other) const
    {
      return distance_ < other.distance_ || (distance_ == other.distance_ && vid_ < other.vid_);
    }
  };

public:
  int scan(ObPluginVectorIndexAdaptor &adapter, ObVectorQueryAdaptorResultContext &ctx,
           uint64_t limit, const float *values, ObIAllocator &arena)
  {
    int ret = OB_SUCCESS;
    query_ = values;
    dim_ = ctx.get_dim();
    limit_ = limit;
    capacity_ = std::min<uint64_t>(limit, ctx.get_count());
    int64_t null_count = 0;
    const int64_t start = ObTimeUtility::current_time();
    if (capacity_ <= 0 || capacity_ > INT64_MAX / sizeof(Neighbor)) {
      ret = OB_INVALID_ARGUMENT;
    } else if (OB_ISNULL(heap_ = static_cast<Neighbor *>(arena.alloc(capacity_ * sizeof(Neighbor))))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_FAIL(read_heap_vectors(adapter, arena, ctx.get_bitmaps()->read_scn_, ctx, *this, &null_count))) {
      LOG_WARN("failed to scan HNSW tail", K(ret), K(ctx.get_bitmaps()->read_scn_), K(ctx.get_count()));
    } else {
      const int64_t tail_count = scanned_;
      const int64_t elapsed_us = ObTimeUtility::current_time() - start;
      LOG_INFO("HNSW flat tail search", K(tail_count), K(null_count), K(elapsed_us));
      if (tail_count > 0 && !ATOMIC_LOAD(&adapter.get_incr_data()->tail_rebuild_requested_)) {
        ATOMIC_STORE(&adapter.get_incr_data()->tail_rebuild_requested_, true);
      }
    }
    return ret;
  }

  int merge(ObIAllocator &arena, const int64_t *&vids, const float *&distances, int64_t &count)
  {
    int ret = OB_SUCCESS;
    // The Delta result size is unknown when the two scans run in parallel.
    // Grow only if the tail had fewer candidates than the requested K.
    const int64_t required = std::min<uint64_t>(limit_, size_ + count);
    if (size_ == 0) {
      return ret;
    } else if (required > capacity_) {
      Neighbor *expanded = nullptr;
      if (required > INT64_MAX / sizeof(Neighbor)
          || OB_ISNULL(expanded = static_cast<Neighbor *>(arena.alloc(required * sizeof(Neighbor))))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else {
        MEMCPY(expanded, heap_, size_ * sizeof(Neighbor));
        heap_ = expanded;
        capacity_ = required;
      }
    }
    if (OB_SUCC(ret)) {
      for (int64_t i = 0; i < count; ++i) {
        consider(vids[i], distances[i]);
      }
      auto *output_vids = static_cast<int64_t *>(arena.alloc(sizeof(int64_t) * size_));
      auto *output_distances = static_cast<float *>(arena.alloc(sizeof(float) * size_));
      if (OB_ISNULL(output_vids) || OB_ISNULL(output_distances)) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else {
        std::sort_heap(heap_, heap_ + size_);
        for (int64_t i = 0; i < size_; ++i) {
          output_vids[i] = heap_[i].vid_;
          output_distances[i] = heap_[i].distance_;
        }
        vids = output_vids;
        distances = output_distances;
        count = size_;
      }
    }
    return ret;
  }

  void cancel() { canceled_.store(true); }

  int check_status() const override
  {
    if (canceled_.load()) {
      return OB_CANCELED;
    }
    return THIS_WORKER.is_timeout() ? OB_TIMEOUT : THIS_WORKER.check_status();
  }

  int consume(uint64_t vid, const ObString &vector) override
  {
    if (vector.length() != dim_ * sizeof(float)) {
      return OB_INVALID_DATA;
    }
    // VSAG reports squared L2. Keep the same scale for all three result sets.
    float distance = 0;
    for (int64_t i = 0; i < dim_; ++i) {
      float value;
      MEMCPY(&value, vector.ptr() + i * sizeof(float), sizeof(value));
      const float diff = value - query_[i];
      distance += diff * diff;
    }
    consider(static_cast<int64_t>(vid), distance);
    ++scanned_;
    return OB_SUCCESS;
  }

private:
  void consider(int64_t vid, float distance)
  {
    const Neighbor item{vid, distance};
    if (size_ < capacity_) {
      new (heap_ + size_++) Neighbor(item);
    } else if (item < heap_[0]) {
      std::pop_heap(heap_, heap_ + size_);
      heap_[size_ - 1] = item;
    } else {
      return;
    }
    std::push_heap(heap_, heap_ + size_);
  }

  std::atomic<bool> canceled_{false};
  const float *query_ = nullptr;
  int64_t dim_ = 0;
  uint64_t limit_ = 0;
  Neighbor *heap_ = nullptr;
  int64_t capacity_ = 0;
  int64_t size_ = 0;
  int64_t scanned_ = 0;
};

namespace
{
bool can_scan_tail(ObVectorQueryAdaptorResultContext &ctx, const ObVectorQueryConditions &query)
{
  return !query.only_complete_data_ && !query.is_post_with_filter_ && !ctx.is_prefilter_valid()
      && query.distance_threshold_ == FLT_MAX && query.extra_column_count_ == 0;
}

int prepare_query_tail(ObPluginVectorIndexAdaptor &adapter, ObVectorQueryAdaptorResultContext &ctx,
                       ObVectorQueryConditions &query)
{
  int ret = OB_SUCCESS;
  auto *view = ctx.get_bitmaps();
  ObArray<uint64_t> no_extra_ids;
  if (OB_ISNULL(view) || OB_ISNULL(view->insert_bitmap_) || OB_ISNULL(view->delete_bitmap_)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapADPL"));
    CROARING_TRY_CATCH(roaring64_bitmap_andnot_inplace(view->insert_bitmap_, view->delete_bitmap_));
  }
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(adapter.prepare_delta_mem_data(view->insert_bitmap_, no_extra_ids, &ctx))) {
  } else if (ctx.get_count() == 0) {
  } else if (!can_scan_tail(ctx, query)) {
    // Filters with a cursor and callers requesting a materialized graph must
    // keep using VSAG for all batches.
    const auto status = ctx.get_status();
    ret = ObPluginVectorIndexUtils::read_vector_info(&adapter, *ctx.get_tmp_allocator(), view->read_scn_, ctx);
    ctx.set_status(status);
  } else {
    // Freeze the partition for this query. Concurrent graph fills may add
    // these VIDs before KNN starts, so remove them from its allowlist.
    lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapADPL"));
    for (int64_t i = 0; OB_SUCC(ret) && i < ctx.get_count(); ++i) {
      CROARING_TRY_CATCH(roaring64_bitmap_remove(view->insert_bitmap_, ctx.get_vids()[i].get_uint64()));
    }
  }
  return ret;
}

// The SQL iterator stays on the caller. Only immutable query inputs cross
// threads. Publish the matching allowlist and Top K together after a complete
// scan so a failed worker can be retried with the original visibility view.
class DeltaQueryTask final : public lib::Threads
{
public:
  DeltaQueryTask(ObPluginVectorIndexAdaptor &adapter, VectorQueryBitmapView &view,
                 ObVectorQueryProcessFlag flag, uint32_t limit, const float *values)
      : adapter_(adapter), view_(view), flag_(flag), limit_(limit), values_(values),
        deadline_(THIS_WORKER.get_timeout_ts())
  {
    set_run_wrapper(server_run_wrapper());
  }

  int finish(int base_status, FlatTailSearch *&prefetched)
  {
    int ret = base_status;
    {
      std::unique_lock<std::mutex> guard(mutex_);
      while (running_ && OB_SUCC(ret)) {
        done_.wait_for(guard, std::chrono::milliseconds(10));
        ret = THIS_WORKER.check_status();
      }
    }
    if (OB_SUCCESS != ret) {
      tail_.cancel();
    }
    wait();
    if (OB_SUCCESS == ret) {
      if (result_ == OB_SUCCESS) {
        prefetched = &tail_;
      } else if (result_ == OB_NOT_RUNNING || result_ == OB_ALLOCATE_MEMORY_FAILED) {
        // No partial allowlist is published. Retry with the caller's arena.
        LOG_INFO("retry HNSW delta query on caller", K_(result));
      } else {
        ret = result_;
      }
    }
    return ret;
  }

private:
  void set_running(bool active)
  {
    std::lock_guard<std::mutex> guard(mutex_);
    running_ = active;
    done_.notify_one();
  }

  void run1() override
  {
    set_running(true);
    DEFER(set_running(false));
    THIS_WORKER.set_timeout_ts(deadline_);
    ObArenaAllocator scratch("VecTailTask");
    ObVectorQueryAdaptorResultContext local(0, &scratch, &scratch);
    ObVectorQueryConditions query;
    query.extra_column_count_ = 0;
    query.query_limit_ = limit_;
    local.set_flag(flag_);
    int ret = local.init_bitmaps();
    auto *bits = local.get_bitmaps();
    if (OB_SUCC(ret)) {
      bits->read_scn_ = view_.read_scn_;
      lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapADPL"));
      CROARING_TRY_CATCH(roaring64_bitmap_or_inplace(bits->insert_bitmap_, view_.insert_bitmap_));
      if (OB_SUCC(ret)) {
        CROARING_TRY_CATCH(roaring64_bitmap_or_inplace(bits->delete_bitmap_, view_.delete_bitmap_));
      }
    }
    if (OB_SUCC(ret) && OB_SUCC(tail_.check_status())) {
      DeltaCheckpoint::try_restore(adapter_, local, bits->read_scn_);
      if (DeltaCheckpoint::needs_replay(adapter_)) {
        // A different Base is current. The caller will use its own graphs.
        ret = OB_NOT_RUNNING;
      } else if (OB_FAIL(tail_.check_status())) {
      } else if (OB_FAIL(prepare_query_tail(adapter_, local, query))) {
      } else if (local.if_next_batch() && OB_FAIL(tail_.scan(adapter_, local, limit_, values_, results_))) {
      } else {
        std::swap(view_.insert_bitmap_, bits->insert_bitmap_);
      }
    }
    result_ = ret;
  }

  ObPluginVectorIndexAdaptor &adapter_;
  VectorQueryBitmapView &view_;
  const ObVectorQueryProcessFlag flag_;
  const uint32_t limit_;
  const float *values_;
  const int64_t deadline_;
  ObArenaAllocator results_{"VecTailKnn"};
  FlatTailSearch tail_;
  std::mutex mutex_;
  std::condition_variable done_;
  bool running_ = false;
  int result_ = OB_NOT_RUNNING;
};
} // namespace

int ObPluginVectorIndexAdaptor::vsag_query_vids(ObVectorQueryAdaptorResultContext *ctx,
                                                ObVectorQueryConditions *query_cond,
                                                int64_t dim, float *query_vector,
                                                ObVectorQueryVidIterator *&vids_iter, FlatTailSearch *prefetched)
{
  INIT_SUCC(ret);
  auto base_index = [&] { return InitialBaseLoad::query_index(*this, *ctx); };
  ObHnswBitmapFilter ifilter{};
  ObHnswBitmapFilter dfilter{};

  int64_t *merge_vids = nullptr;
  float *merge_distance = nullptr;
  ObVecExtraInfoPtr merge_extra_info_ptr;
  const int64_t *delta_vids = nullptr;
  const int64_t *snap_vids = nullptr;
  const float *delta_distances = nullptr;
  const float *snap_distances = nullptr;
  ObVecExtraInfoPtr delta_extra_info_ptr;
  const char *delta_extra_info_buf_ptr = nullptr;
  ObVecExtraInfoPtr snap_extra_info_ptr;
  const char *snap_extra_info_buf_ptr = nullptr;
  int64_t delta_res_cnt = 0;
  int64_t snap_res_cnt = 0;
  int64_t extra_info_actual_size = 0;
  int64_t query_ef_search = query_cond->ef_search_ > ObPluginVectorIndexAdaptor::VSAG_MAX_EF_SEARCH ?
                            ObPluginVectorIndexAdaptor::VSAG_MAX_EF_SEARCH : query_cond->ef_search_;
  float ob_sparse_drop_ratio_search = query_cond->ob_sparse_drop_ratio_search_;
  int64_t n_candidate = query_cond->n_candidate_;

  uint32_t *sparse_lens = nullptr;
  uint32_t *sparse_dims = nullptr;
  float *sparse_vals = nullptr;
  ObArenaAllocator tmp_allocator("VectorAdaptor", OB_MALLOC_NORMAL_BLOCK_SIZE);

  if (is_sparse_vector_index_type()) {
    ObString vector_str = query_cond->query_vector_;
    if (vector_str.empty()) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      char *data = const_cast<char*>(vector_str.ptr());
      int num = 1;
      uint32_t sparse_byte_lens[1];
      sparse_byte_lens[0] = vector_str.length();
      if (OB_FAIL(parse_sparse_vector(data, num, sparse_byte_lens, &tmp_allocator,
                                     &sparse_lens, &sparse_dims, &sparse_vals))) {
      }
    }
  }

  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(merge_and_generate_bitmap(ctx, ifilter, dfilter))) {
  } else if (OB_FAIL(get_extra_info_actual_size(extra_info_actual_size))) {
  }

// for dubug
#ifndef NDEBUG
  if (OB_FAIL(ret)) {
  } else if (is_mem_data_init_atomic(VIRT_INC) && OB_NOT_NULL(ctx->bitmaps_) &&
             OB_FAIL(print_bitmap(ctx->bitmaps_->insert_bitmap_))) {
  } else if (is_mem_data_init_atomic(VIRT_INC) && OB_NOT_NULL(ctx->bitmaps_) &&
             OB_FAIL(print_bitmap(ctx->bitmaps_->delete_bitmap_))) {
  } else if (is_mem_data_init_atomic(VIRT_BITMAP) && OB_NOT_NULL(vbitmap_data_->bitmap_) &&
             OB_FAIL(print_bitmap(vbitmap_data_->bitmap_->insert_bitmap_))) {
  } else if (is_mem_data_init_atomic(VIRT_BITMAP) && OB_NOT_NULL(vbitmap_data_->bitmap_) &&
             OB_FAIL(print_bitmap(vbitmap_data_->bitmap_->delete_bitmap_))) {
  }
#endif

  float valid_ratio = 1.0;
  if (OB_SUCC(ret) && ctx->is_prefilter_valid()) {
    float incr_valid_ratio = 1.0;
    float snap_valid_ratio = 1.0;
    int64_t incr_cnt = 0;
    int64_t snap_cnt = 0;
    if (OB_NOT_NULL(get_incr_index()) && OB_FAIL(obvectorutil::get_index_number(get_incr_index(), incr_cnt))) {
    } else if (OB_NOT_NULL(base_index()) && OB_FAIL(obvectorutil::get_index_number(base_index(), snap_cnt))) {
    } else {
      incr_valid_ratio = ctx->pre_filter_->get_valid_ratio(incr_cnt);
      snap_valid_ratio = ctx->pre_filter_->get_valid_ratio(snap_cnt);
      valid_ratio = incr_valid_ratio < snap_valid_ratio ? incr_valid_ratio : snap_valid_ratio;
      valid_ratio = valid_ratio < 1.0f ? valid_ratio : 1.0f;
      // ATTENTION!!!!
      // valid_ratio is relative to VSAG version, after version 0.13.4 need to be reviewed to see if any modifications are required
      // get new_ratio from (1 - new_ratio) * 0.9 = 1 - (1 - old_ratio) * 0.7
      // TOREMOVE : remove this when vsag fix skip_ratio
      // valid_ratio = (6.0f - 7.0f * valid_ratio) / 9.0f;
    }
  }
  bool is_incr_search_with_iter_ctx = query_cond->is_post_with_filter_;
  bool is_snap_search_with_iter_ctx = query_cond->is_post_with_filter_;
  if (is_incr_search_with_iter_ctx || is_snap_search_with_iter_ctx) {
    int64_t incr_cnt = 0;
    int64_t snap_cnt = 0;
    if (OB_NOT_NULL(get_incr_index()) && OB_FAIL(obvectorutil::get_index_number(get_incr_index(), incr_cnt))) {
    } else if (OB_NOT_NULL(base_index()) && OB_FAIL(obvectorutil::get_index_number(base_index(), snap_cnt))) {
    } else {
      is_incr_search_with_iter_ctx = is_incr_search_with_iter_ctx && (incr_cnt > 0);
      is_snap_search_with_iter_ctx = is_snap_search_with_iter_ctx && (snap_cnt > 0);
    }
  }
  ifilter.is_snap_ = false;
  dfilter.is_snap_ = false;
  if (OB_SUCC(ret)) {
    lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIndexVsagADP"));
    TCRLockGuard lock_guard(incr_data_->mem_data_rwlock_);
    if (is_sparse_vector_index_type() && is_mem_data_init_atomic(VIRT_INC) &&
      OB_FAIL(obvectorutil::knn_search(get_incr_index(),
                                         sparse_lens[0],
                                         sparse_dims,
                                         sparse_vals,
                                         query_cond->query_limit_,
                                         delta_distances,
                                         delta_vids,
                                         delta_extra_info_buf_ptr,
                                         delta_res_cnt,
                                         ob_sparse_drop_ratio_search,
                                         n_candidate,
                                         &ifilter,//ibitmap,
                                         true,/*reverse_filter*/
                                         ifilter.is_range_filter(), // use_inner_id_filter
                                         valid_ratio,
                                         &ctx->search_allocator_,
                                         query_cond->extra_column_count_ > 0))) {
    } else if (!is_sparse_vector_index_type() && !is_incr_search_with_iter_ctx && is_mem_data_init_atomic(VIRT_INC)) {
      if (OB_FAIL(obvectorutil::knn_search(get_incr_index(),
                                         query_vector,
                                         dim,
                                         query_cond->query_limit_,
                                         delta_distances,
                                         delta_vids,
                                         delta_extra_info_buf_ptr,
                                         delta_res_cnt,
                                         query_ef_search,
                                         &ifilter, //ibitmap,
                                         true,/*reverse_filter*/
                                         ifilter.is_range_filter(), // use_inner_id_filter
                                         valid_ratio,
                                         &ctx->search_allocator_,
                                         query_cond->extra_column_count_ > 0,
                                         query_cond->distance_threshold_))) {
      } else if (!is_sparse_vector_index_type() && query_cond->distance_threshold_ != FLT_MAX && delta_res_cnt > 0) {
        ret = filter_vector_results_by_distance(ctx->tmp_allocator_, query_cond->distance_threshold_,
            delta_vids, delta_distances, delta_res_cnt);
      }
    } else if (is_incr_search_with_iter_ctx && is_mem_data_init_atomic(VIRT_INC)) {
      if (OB_FAIL(obvectorutil::knn_search(get_incr_index(),
                                           query_vector,
                                           dim,
                                           query_cond->query_limit_,
                                           delta_distances,
                                           delta_vids,
                                           delta_extra_info_buf_ptr,
                                           delta_res_cnt,
                                           query_ef_search,
                                           &ifilter, //ibitmap,
                                           true,/*reverse_filter*/
                                           ifilter.is_range_filter(), // use_inner_id_filter
                                           valid_ratio,
                                           &ctx->search_allocator_,
                                           query_cond->extra_column_count_ > 0,
                                           ctx->incr_iter_ctx_,
                                           query_cond->is_last_search_))) {
      } else if (query_cond->distance_threshold_ != FLT_MAX && delta_res_cnt > 0) {
        ret = filter_vector_results_by_distance(ctx->tmp_allocator_, query_cond->distance_threshold_,
            delta_vids, delta_distances, delta_res_cnt);
      }
    }
  }

  if (OB_SUCC(ret) && prefetched != nullptr) {
    ret = prefetched->merge(tmp_allocator, delta_vids, delta_distances, delta_res_cnt);
  } else if (OB_SUCC(ret) && ctx->if_next_batch() && DeltaCheckpoint::supports_flat_tail(*this)) {
    FlatTailSearch tail;
    if (OB_FAIL(tail.scan(*this, *ctx, query_cond->query_limit_, query_vector, tmp_allocator))) {
    } else {
      ret = tail.merge(tmp_allocator, delta_vids, delta_distances, delta_res_cnt);
    }
  }

  if (OB_SUCC(ret) && delta_res_cnt && query_cond->extra_column_count_ > 0) {
    if (OB_FAIL(delta_extra_info_ptr.init(ctx->tmp_allocator_, delta_extra_info_buf_ptr, extra_info_actual_size, delta_res_cnt))) {
    }
  }
  if (OB_SUCC(ret)) {
    lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIndexVsagADP"));
    TCRLockGuard lock_guard(snap_data_->mem_data_rwlock_);
    ifilter.is_snap_ = true;
    dfilter.is_snap_ = true;
    bool is_pre_filter = ctx->is_prefilter_valid();
    if (is_sparse_vector_index_type() && base_index() != nullptr &&
      OB_FAIL(obvectorutil::knn_search(base_index(),
                                         sparse_lens[0],
                                         sparse_dims,
                                         sparse_vals,
                                         query_cond->query_limit_,
                                         snap_distances,
                                         snap_vids,
                                         snap_extra_info_buf_ptr,
                                         snap_res_cnt,
                                         ob_sparse_drop_ratio_search,
                                         n_candidate,
                                         (!is_pre_filter && dfilter.is_empty()) ? nullptr : &dfilter,
                                         is_pre_filter,/*reverse_filter*/
                                         dfilter.is_range_filter(), // use_inner_id_filter
                                         valid_ratio,
                                         &ctx->search_allocator_,
                                         query_cond->extra_column_count_ > 0))) {
    } else if (!is_sparse_vector_index_type() && !is_snap_search_with_iter_ctx && base_index() != nullptr) {
      if (OB_FAIL(obvectorutil::knn_search(base_index(),
                                         query_vector,
                                         dim,
                                         query_cond->query_limit_,
                                         snap_distances,
                                         snap_vids,
                                         snap_extra_info_buf_ptr,
                                         snap_res_cnt,
                                         query_ef_search,
                                         (!is_pre_filter && dfilter.is_empty()) ? nullptr : &dfilter,
                                         is_pre_filter,/*reverse_filter*/
                                         dfilter.is_range_filter(), // use_inner_id_filter
                                         valid_ratio,
                                         &ctx->search_allocator_,
                                         query_cond->extra_column_count_ > 0,
                                         query_cond->distance_threshold_))) {
      } else if (!is_sparse_vector_index_type() && query_cond->distance_threshold_ != FLT_MAX && snap_res_cnt > 0) {
        ret = filter_vector_results_by_distance(ctx->tmp_allocator_, query_cond->distance_threshold_,
            snap_vids, snap_distances, snap_res_cnt);
      }
    } else if (is_snap_search_with_iter_ctx && base_index() != nullptr) {
      if (OB_FAIL(obvectorutil::knn_search(base_index(),
                                         query_vector,
                                         dim,
                                         query_cond->query_limit_,
                                         snap_distances,
                                         snap_vids,
                                         snap_extra_info_buf_ptr,
                                         snap_res_cnt,
                                         query_ef_search,
                                         (!is_pre_filter && dfilter.is_empty()) ? nullptr : &dfilter,
                                         is_pre_filter,/*reverse_filter*/
                                         dfilter.is_range_filter(), // use_inner_id_filter
                                         valid_ratio,
                                         &ctx->search_allocator_,
                                         query_cond->extra_column_count_ > 0,
                                         ctx->snap_iter_ctx_,
                                         query_cond->is_last_search_))) {
      } else if (query_cond->distance_threshold_ != FLT_MAX && snap_res_cnt > 0) {
        ret = filter_vector_results_by_distance(ctx->tmp_allocator_, query_cond->distance_threshold_,
            snap_vids, snap_distances, snap_res_cnt);
      }
    }
  }
  if (OB_SUCC(ret) && snap_res_cnt && query_cond->extra_column_count_ > 0) {
    if (OB_FAIL(snap_extra_info_ptr.init(ctx->tmp_allocator_, snap_extra_info_buf_ptr, extra_info_actual_size, snap_res_cnt))) {
    }
  }

  if (OB_FAIL(ret)) {
  } else {
    int64_t actual_res_cnt = 0;
    const ObVsagQueryResult delta_data = {delta_res_cnt, delta_vids, delta_distances, delta_extra_info_ptr};
    const ObVsagQueryResult snap_data = {snap_res_cnt, snap_vids, snap_distances, snap_extra_info_ptr};
    uint64_t tmp_result_cnt = delta_res_cnt + snap_res_cnt;
    uint64_t max_res_cnt = 0;
    /*
     *  for iter-filter or BQ, return all result of delta_res and snap_res, the results will be filter later and make sure final res is less than limit K
     *  iter-filter need sort in this function, BQ doesn't need
     */
    ObVectorIndexAlgorithmType index_type = get_snap_index_type();
    bool need_all_result = (query_cond->is_post_with_filter_ || index_type == VIAT_HNSW_BQ);
    if (need_all_result) {
      max_res_cnt = tmp_result_cnt;
    } else {
    // but for other situation, merge and make sure result is less than limit K, cuz its the final res
      max_res_cnt = tmp_result_cnt < query_cond->query_limit_ ? tmp_result_cnt : query_cond->query_limit_;
    }

    if (max_res_cnt == 0) {
      // when max_res_cnt == 0, it means (snap_res_cnt == 0 && delta_res_cnt == 0), there is no data in table, do not need alloc memory for res_vid_array
      actual_res_cnt = 0;
    } else if (OB_ISNULL(merge_vids = static_cast<int64_t*>(ctx->allocator_->alloc /*can't use tmp allocator here, its final result of query*/
                                  (sizeof(int64_t) * max_res_cnt)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_ISNULL(merge_distance = static_cast<float*>(ctx->allocator_->alloc(sizeof(float) * max_res_cnt)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (query_cond->extra_column_count_ > 0) {
      char* buf = nullptr;
      if (OB_ISNULL(buf = static_cast<char *>(ctx->allocator_->alloc(extra_info_actual_size * max_res_cnt)))) { // can't use tmp allocator here, its final result of query
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else if (OB_FAIL(merge_extra_info_ptr.init(ctx->allocator_, buf, extra_info_actual_size, max_res_cnt))) {
      }
    }

    if (OB_FAIL(ret)) {
    } else if (index_type == VIAT_HNSW_BQ) {
      if (OB_FAIL(ObPluginVectorIndexHelper::driect_merge_delta_and_snap_vids(
              delta_data, snap_data, actual_res_cnt, merge_vids, merge_distance, merge_extra_info_ptr))) {
      }
    } else if (OB_FAIL(ObPluginVectorIndexHelper::sort_merge_delta_and_snap_vids(
                   delta_data, snap_data, max_res_cnt, actual_res_cnt, merge_vids, merge_distance, merge_extra_info_ptr))) {
    }

    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(vids_iter->init(actual_res_cnt, merge_vids, merge_distance, merge_extra_info_ptr, ctx->allocator_))) {
    } else if (actual_res_cnt == 0) {
      LOG_INFO("query vector result 0", K(actual_res_cnt), K(delta_res_cnt), K(snap_res_cnt));
    }
  }
  // TODO(ningxin.ning): remove here after sindi support setting allocator in knn_search
  // release memory
  if (is_sparse_vector_index_type()) {
    if (OB_NOT_NULL(snap_vids)) {
      get_snap_data_()->mem_ctx_->Deallocate((void *)snap_vids);
      snap_vids = nullptr;
    }
    if (OB_NOT_NULL(snap_distances)) {
      get_snap_data_()->mem_ctx_->Deallocate((void *)snap_distances);
      snap_distances = nullptr;
    }

    if (OB_NOT_NULL(delta_vids)) {
      get_incr_data()->mem_ctx_->Deallocate((void *)delta_vids);
      delta_vids = nullptr;
    }
    if (OB_NOT_NULL(delta_distances)) {
      get_incr_data()->mem_ctx_->Deallocate((void *)delta_distances);
      delta_distances = nullptr;
    }
  }
  // ibitmap = nullptr;
  // dbitmap = nullptr;

  return ret;
}

// used only for query next result
int ObPluginVectorIndexAdaptor::query_next_result(ObVectorQueryAdaptorResultContext *ctx,
                                                  ObVectorQueryConditions *query_cond,
                                                  ObVectorQueryVidIterator *&vids_iter)
{
  INIT_SUCC(ret);
  auto base_index = [&] { return InitialBaseLoad::query_index(*this, *ctx); };
  vids_iter = nullptr;
  int64_t dim = 0;
  int64_t *merge_vids = nullptr;
  void *iter_buff = nullptr;
  float *query_vector;
  int64_t extra_info_actual_size = 0;

  if (OB_ISNULL(ctx) || OB_ISNULL(query_cond)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (query_cond->query_limit_ <= 0 || query_cond->query_vector_.empty()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(get_dim(dim))) {
  } else if (query_cond->query_vector_.length() / sizeof(float) != dim) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(query_vector = reinterpret_cast<float *>(query_cond->query_vector_.ptr()))) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(iter_buff = ctx->allocator_->alloc(sizeof(ObVectorQueryVidIterator)))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_FAIL(get_extra_info_actual_size(extra_info_actual_size))) {
  } else if (OB_FALSE_IT(vids_iter = new(iter_buff) ObVectorQueryVidIterator(query_cond->extra_column_count_, extra_info_actual_size, query_cond->rel_count_, query_cond->rel_map_ptr_))) {
  } else {
    ObHnswBitmapFilter ifilter{};
    ObHnswBitmapFilter dfilter{};
    if (OB_NOT_NULL(ctx->bitmaps_)) {
      if (OB_FAIL(merge_and_generate_bitmap(ctx, ifilter, dfilter))) {
      }
    }

    int64_t *merge_vids = nullptr;
    float *merge_distance = nullptr;
    ObVecExtraInfoPtr merge_extra_info_ptr;
    const int64_t *delta_vids = nullptr;
    const int64_t *snap_vids = nullptr;
    const float *delta_distances = nullptr;
    const float *snap_distances = nullptr;
    ObVecExtraInfoPtr delta_extra_info_ptr;
    const char *delta_extra_info_buf_ptr = nullptr;
    ObVecExtraInfoPtr snap_extra_info_ptr;
    const char *snap_extra_info_buf_ptr = nullptr;
    int64_t delta_res_cnt = 0;
    int64_t snap_res_cnt = 0;
    float valid_ratio = 1.0;
    int64_t query_ef_search = query_cond->ef_search_ > ObPluginVectorIndexAdaptor::VSAG_MAX_EF_SEARCH ?
                            ObPluginVectorIndexAdaptor::VSAG_MAX_EF_SEARCH : query_cond->ef_search_;

    int64_t incr_cnt = 0;
    int64_t snap_cnt = 0;
    if (OB_FAIL(ret)) {
    } else if (OB_NOT_NULL(get_incr_index()) && OB_FAIL(obvectorutil::get_index_number(get_incr_index(), incr_cnt))) {
    } else if (OB_NOT_NULL(base_index()) && OB_FAIL(obvectorutil::get_index_number(base_index(), snap_cnt))) {
    }

    if (OB_SUCC(ret)) {
      lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIndexVsagADP"));
      TCRLockGuard lock_guard(incr_data_->mem_data_rwlock_);
      if (incr_cnt > 0 && is_mem_data_init_atomic(VIRT_INC)) {
        if (OB_FAIL(obvectorutil::knn_search(get_incr_index(),
                                             query_vector,
                                             dim,
                                             query_cond->query_limit_,
                                             delta_distances,
                                             delta_vids,
                                             delta_extra_info_buf_ptr,
                                             delta_res_cnt,
                                             query_ef_search,
                                             &ifilter,
                                             true,/*reverse_filter*/
                                             ifilter.is_range_filter(), // use_inner_id_filter
                                             valid_ratio,
                                             &ctx->search_allocator_,
                                             query_cond->extra_column_count_ > 0,
                                             ctx->incr_iter_ctx_,
                                             query_cond->is_last_search_))) {
        } else if (query_cond->distance_threshold_ != FLT_MAX && delta_res_cnt > 0) {
          ret = filter_vector_results_by_distance(ctx->tmp_allocator_, query_cond->distance_threshold_,
              delta_vids, delta_distances, delta_res_cnt);
        }
      }
    }
    if (OB_SUCC(ret) && delta_res_cnt && query_cond->extra_column_count_ > 0) {
      if (OB_FAIL(delta_extra_info_ptr.init(ctx->tmp_allocator_, delta_extra_info_buf_ptr, extra_info_actual_size, delta_res_cnt))) {
      }
    }
    if (OB_SUCC(ret)) {
      lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIndexVsagADP"));
      TCRLockGuard lock_guard(snap_data_->mem_data_rwlock_);

      bool is_pre_filter = ctx->is_prefilter_valid();
      if (snap_cnt > 0 && base_index() != nullptr) {
        if (OB_FAIL(obvectorutil::knn_search(base_index(),
                                             query_vector,
                                             dim,
                                             query_cond->query_limit_,
                                             snap_distances,
                                             snap_vids,
                                             snap_extra_info_buf_ptr,
                                             snap_res_cnt,
                                             query_ef_search,
                                             (!is_pre_filter && dfilter.is_empty()) ? nullptr : &dfilter,
                                             is_pre_filter,/*reverse_filter*/
                                             dfilter.is_range_filter(), // use_inner_id_filter
                                             valid_ratio,
                                             &ctx->search_allocator_,
                                             query_cond->extra_column_count_ > 0,
                                             ctx->snap_iter_ctx_,
                                             query_cond->is_last_search_))) {
        } else if (query_cond->distance_threshold_ != FLT_MAX && snap_res_cnt > 0) {
          ret = filter_vector_results_by_distance(ctx->tmp_allocator_, query_cond->distance_threshold_,
              snap_vids, snap_distances, snap_res_cnt);
        }
      }
    }
    if (OB_SUCC(ret) && snap_res_cnt && query_cond->extra_column_count_ > 0) {
      if (OB_FAIL(snap_extra_info_ptr.init(ctx->tmp_allocator_, snap_extra_info_buf_ptr, extra_info_actual_size, snap_res_cnt))) {
      }
    }

    if (OB_FAIL(ret)) {
    } else {
      int64_t actual_res_cnt = 0;
      const ObVsagQueryResult delta_data = {delta_res_cnt, delta_vids, delta_distances, delta_extra_info_ptr};
      const ObVsagQueryResult snap_data = {snap_res_cnt, snap_vids, snap_distances, snap_extra_info_ptr};
      uint64_t max_res_cnt = delta_res_cnt + snap_res_cnt;

      if (max_res_cnt == 0) {
        // when max_res_cnt == 0, it means (snap_res_cnt == 0 && delta_res_cnt == 0), there is no data in table, do not need alloc memory for res_vid_array
        actual_res_cnt = 0;
      } else if (OB_ISNULL(merge_vids = static_cast<int64_t*>(ctx->allocator_->alloc /*can't use tmp allocator here, its final result of query*/
                                    (sizeof(int64_t) * max_res_cnt)))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else if (OB_ISNULL(merge_distance = static_cast<float*>(ctx->allocator_->alloc(sizeof(float) * max_res_cnt)))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else if (query_cond->extra_column_count_ > 0) {
        char* buf = nullptr;
        if (OB_ISNULL(buf = static_cast<char *>(ctx->allocator_->alloc(extra_info_actual_size * max_res_cnt)))) { // can't use tmp allocator here, its final result of query
          ret = OB_ALLOCATE_MEMORY_FAILED;
        } else if (OB_FAIL(merge_extra_info_ptr.init(ctx->allocator_, buf, extra_info_actual_size, max_res_cnt))) {
        }
      }

      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(ObPluginVectorIndexHelper::sort_merge_delta_and_snap_vids(delta_data, snap_data,
                                                                              query_cond->query_limit_,
                                                                              actual_res_cnt,
                                                                              merge_vids, merge_distance, merge_extra_info_ptr))) {
      }

      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(vids_iter->init(actual_res_cnt, merge_vids, merge_distance, merge_extra_info_ptr, ctx->allocator_))) {
      } else if (actual_res_cnt == 0) {
        LOG_INFO("query vector result 0", K(actual_res_cnt), K(delta_res_cnt), K(snap_res_cnt));
      }
    }

  }
  return ret;
}

int ObPluginVectorIndexAdaptor::query_result(ObVectorQueryAdaptorResultContext *ctx,
                                             ObVectorQueryConditions *query_cond,
                                             ObVectorQueryVidIterator *&vids_iter)
{
  INIT_SUCC(ret);
  vids_iter = nullptr;
  int64_t dim = 0;
  int64_t *merge_vids = nullptr;
  void *iter_buff = nullptr;
  float *query_vector;
  int64_t extra_info_actual_size = 0;

  if (OB_ISNULL(ctx) || OB_ISNULL(query_cond)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (query_cond->query_limit_ <= 0 || query_cond->query_vector_.empty()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (!is_sparse_vector_index_type() && OB_FAIL(get_dim(dim))) {
  } else if (!is_sparse_vector_index_type() && query_cond->query_vector_.length() / sizeof(float) != dim) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(query_vector = reinterpret_cast<float *>(query_cond->query_vector_.ptr()))) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(iter_buff = ctx->allocator_->alloc(sizeof(ObVectorQueryVidIterator)))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_FAIL(get_extra_info_actual_size(extra_info_actual_size))) {
  } else if (OB_FALSE_IT(vids_iter = new(iter_buff) ObVectorQueryVidIterator(query_cond->extra_column_count_, extra_info_actual_size, query_cond->rel_count_, query_cond->rel_map_ptr_))) {
  }

  const bool need_load_data_from_table = (ctx->flag_ == PVQP_SECOND || !ctx->get_ls_leader()) ? true : false;
  const bool flat_tail = OB_SUCC(ret) && ctx->bitmap_view_ready_ && ctx->bitmaps_ != nullptr
      && ctx->bitmaps_->read_scn_.is_valid_and_not_min() && DeltaCheckpoint::supports_flat_tail(*this);
  std::optional<DeltaQueryTask> task;
  FlatTailSearch *prefetched = nullptr;
  auto load_base = [&](blocksstable::ObDatumRow *row, bool initial) {
    // A burst of simultaneous first reads must not create one extra
    // storage worker per connection. Busy callers use the serial path.
    static std::atomic_flag busy = ATOMIC_FLAG_INIT;
    const bool acquired = flat_tail && !ctx->bitmaps_->verify_base_version_
        && !is_mem_data_init_atomic(VIRT_SNAP) && can_scan_tail(*ctx, *query_cond)
        && ctx->bitmaps_->insert_bitmap_ != nullptr && ctx->bitmaps_->delete_bitmap_ != nullptr
        && !roaring64_bitmap_is_empty(ctx->bitmaps_->insert_bitmap_) && !busy.test_and_set();
    DEFER(if (acquired) { busy.clear(); });
    if (acquired) {
      task.emplace(*this, *ctx->bitmaps_, ctx->flag_, query_cond->query_limit_, query_vector);
      if (task->start() != OB_SUCCESS) {
        task.reset();
      }
    }
    const int64_t start = ObTimeUtility::current_time();
    int status = OB_SUCCESS;
    if (!initial) {
      status = deserialize_snap_data(query_cond, row);
    } else {
      status = InitialBaseLoad::load_for_query(*this, *ctx, *query_cond, *row);
    }
    if (task) {
      const int64_t base_us = ObTimeUtility::current_time() - start;
      status = task->finish(status, prefetched);
      const int64_t total_us = ObTimeUtility::current_time() - start;
      LOG_INFO("HNSW parallel snapshot load", K(status), K(base_us), K(total_us), KP(prefetched));
    }
    return status;
  };
  if (OB_SUCC(ret) && need_load_data_from_table) {
    if (OB_ISNULL(query_cond->row_iter_) || OB_ISNULL(query_cond->scan_param_)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      blocksstable::ObDatumRow *row = nullptr;
      ObTableScanIterator *table_scan_iter = static_cast<ObTableScanIterator *>(query_cond->row_iter_);
      if (OB_FAIL(ObPluginVectorIndexUtils::next_base_row(*table_scan_iter, row))) {
        if (OB_ITER_END == ret) {
          if (flat_tail) {
            // Suppress only speculative work. Continue to probe for a new
            // Base through DAS even after many reads of a Delta-only index.
            ctx->bitmaps_->base_missing_ = true;
            ATOMIC_STORE(&snap_data_->saw_empty_base_, true);
            InitialBaseLoad::release(ctx->bitmaps_);
          }
          ret = OB_SUCCESS;
        }
      } else if (get_snapshot_key_prefix().empty() ||
          !(flat_tail ? same_base(row->storage_datums_[0].get_string(), get_snapshot_key_prefix())
                      : row->storage_datums_[0].get_string().prefix_match(get_snapshot_key_prefix())))
      {
        const bool initial = flat_tail && ctx->get_ls_leader()
            && (ctx->bitmaps_->initial_base_ != nullptr || can_load_initial_base(*this)
                || ctx->bitmaps_->verify_base_version_);
        if (!initial && get_create_type() == CreateTypeComplete) {
          ctx->status_ = PVQ_REFRESH;
          LOG_INFO("query result need refresh adapter, ls leader",
              K(ret), K(ctx->get_ls_leader()), K(snapshot_tablet_id_), K(get_snapshot_key_prefix()), K(row->storage_datums_[0].get_string()));
        } else if (OB_FAIL(load_base(row, initial))) {
          if (ret == OB_ERR_VSAG_RETURN_ERROR) {
            // snapshot data may be transiently incomplete under concurrent DDL/DML;
            // trigger refresh path and let upper layer retry with refreshed memdata.
            ctx->status_ = PVQ_REFRESH;
            ret = OB_SUCCESS;
            LOG_INFO("deserialize snap data got vsag transient error, mark refresh",
                K(snapshot_tablet_id_), K(get_snapshot_key_prefix()));
          } else {
          }
        }
      }
    }
  }

  if (OB_SUCC(ret) && PVQ_REFRESH != ctx->status_) {
    if (flat_tail && prefetched == nullptr && &query_adapter(*ctx) == this) {
      auto &view = *ctx->bitmaps_;
      if (view.base_missing_ && (view.verify_base_version_ || is_mem_data_init_atomic(VIRT_SNAP))) {
        ret = InitialBaseLoad::use_empty_base(*this, *ctx);
      } else {
        DeltaCheckpoint::try_restore(*this, *ctx, view.read_scn_);
        if (view.base_missing_ && DeltaCheckpoint::needs_replay(*this)) {
          ret = InitialBaseLoad::use_empty_base(*this, *ctx);
        }
      }
    }
    // A completed prefetch partitioned the allowlist against the live
    // Delta. Otherwise keep all graph fills local to the selected Base.
    auto &reader = prefetched != nullptr ? *this : query_adapter(*ctx);
    if (OB_FAIL(ret)) {
    } else if (flat_tail && prefetched == nullptr && reader.check_if_complete_delta(ctx->bitmaps_->insert_bitmap_, 0)
        && OB_FAIL(prepare_query_tail(reader, *ctx, *query_cond))) {
    } else if (query_cond->only_complete_data_) {
      // DAS borrows this same adapter for lookup and distance release.
    } else if (OB_FAIL(reader.vsag_query_vids(ctx, query_cond, dim, query_vector, vids_iter, prefetched))) {
    } else if (need_load_data_from_table) {
      close_snap_data_rb_flag();
    }
  }

  int tmp_ret = OB_SUCCESS;
  if (PVQ_REFRESH == ctx->status_) {
  } else if ((tmp_ret = check_if_need_optimize(ctx)) != OB_SUCCESS) {
  }

  return ret;
}

int ObPluginVectorIndexAdaptor::deserialize_snap_data(ObVectorQueryConditions *query_cond,
                                                     blocksstable::ObDatumRow *row, const bool *cancelled)
{
  int ret = OB_SUCCESS;
  ObVectorIndexAlgorithmType index_type;
  ObString key_prefix;
  ObArenaAllocator allocator;
  if (OB_ISNULL(query_cond) || OB_ISNULL(query_cond->row_iter_) || OB_ISNULL(query_cond->scan_param_)
      || OB_ISNULL(query_cond->lob_read_options_) || OB_ISNULL(query_cond->lob_read_options_->read_service_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(row) || row->get_column_count() < 2) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(ob_write_string(allocator, row->storage_datums_[0].get_string(), key_prefix))) {
  } else {
    TCWLockGuard lock_guard(snap_data_->mem_data_rwlock_);
    ObString target_prefix;
    if (!get_snapshot_key_prefix().empty() && key_prefix.prefix_match(get_snapshot_key_prefix()) && !snap_data_->rb_flag_) {
      // skip deserialize, already been deserialized by other concurrent thread
    } else if (OB_FAIL(deserialize_base_snapshot(*this, snap_data_->index_, *query_cond, *row, cancelled))) {
    } else if (OB_FAIL(obvectorutil::immutable_optimize(snap_data_->index_))) {
    } else if (OB_FALSE_IT(index_type = get_snap_index_type())) {
    } else if (OB_FAIL(ObPluginVectorIndexUtils::get_split_snapshot_prefix(index_type, key_prefix, target_prefix))) {
    } else if (OB_FAIL(set_snapshot_key_prefix(target_prefix))) {
    }
  }
  return ret;
}

int ObPluginVectorIndexAdaptor::try_init_snap_data(ObVectorIndexAlgorithmType actual_type)
{
  INIT_SUCC(ret);
  if (type_ == VIAT_HNSW_SQ || type_ == VIAT_HNSW_BQ || type_ == VIAT_IPIVF) {
    if (actual_type == VIAT_HNSW_SQ || actual_type == VIAT_HNSW_BQ || type_ == VIAT_IPIVF) {
      // actual create hnswsq index
      if (OB_FAIL(init_snap_data_without_lock())) {
      }
    } else if (actual_type == VIAT_HNSW || actual_type == VIAT_HGRAPH) {
      // actual create hnsw index
      if (OB_FAIL(init_snap_data_without_lock(actual_type))) {
      }
    } else {
      ret = OB_ERR_UNEXPECTED;
    }
  } else if (type_ == VIAT_HNSW || type_ == VIAT_HGRAPH) {
    if (OB_FAIL(init_snap_data_without_lock())) {
    }
  } else {
    ret = OB_ERR_UNEXPECTED;
  }
  LOG_INFO("HgraphIndex vector index try init snap data without lock", K(ret), K(type_), K(actual_type));
  return ret;
}


int ObPluginVectorIndexAdaptor::set_tablet_id(ObVectorIndexRecordType type, ObTabletID tablet_id)
{
  int ret = OB_SUCCESS;
  if (tablet_id.is_valid()) {
    ObTabletID *tablet_to_modify = nullptr;

    if (type == VIRT_INC) {
      tablet_to_modify = &inc_tablet_id_;
    } else if (type == VIRT_BITMAP) {
      tablet_to_modify = &vbitmap_tablet_id_;
    } else if (type == VIRT_SNAP) {
      tablet_to_modify = &snapshot_tablet_id_;
    } else if (type == VIRT_DATA) {
      tablet_to_modify = &data_tablet_id_;
    } else if (type == VIRT_EMBEDDED) {
      tablet_to_modify = &embedded_tablet_id_;
    } else {
      ret = OB_ERR_UNEXPECTED;
    }

    if (OB_SUCC(ret)) {
      if (tablet_to_modify->is_valid() && *tablet_to_modify != tablet_id) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        *tablet_to_modify = tablet_id;
      }
    }
  }
  return ret;
}

int ObPluginVectorIndexAdaptor::set_table_id(ObVectorIndexRecordType type, uint64_t table_id)
{
  int ret = OB_SUCCESS;
  if (table_id != OB_INVALID_ID) {
    uint64_t *table_id_to_modify = nullptr;

    if (type == VIRT_INC) {
      table_id_to_modify = &inc_table_id_;
    } else if (type == VIRT_BITMAP) {
      table_id_to_modify = &vbitmap_table_id_;
    } else if ( type == VIRT_SNAP) {
      table_id_to_modify = &snapshot_table_id_;
    } else if (type == VIRT_DATA) {
      table_id_to_modify = &data_table_id_;
    } else if (type == VIRT_EMBEDDED) {
      table_id_to_modify = &embedded_table_id_;
    } else {
      ret = OB_ERR_UNEXPECTED;
    }

    if (OB_SUCC(ret)) {
      if (*table_id_to_modify != OB_INVALID_ID && *table_id_to_modify != table_id) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        *table_id_to_modify = table_id;
      }
    }
  }
  return ret;
}

int ObPluginVectorIndexAdaptor::set_index_identity(ObString &index_identity)
{
  int ret = OB_SUCCESS;
  if (!index_identity_.empty() && index_identity_ == index_identity) {
    // do nothing
    LOG_INFO("try to change same vector index identity", K(index_identity), K(*this));
  } else if (index_identity.empty()) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(allocator_)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    if (!index_identity_.empty()) {
      allocator_->free(index_identity_.ptr());
      index_identity_.reset();
    }
    if (OB_FAIL(ob_write_string(*allocator_, index_identity, index_identity_))) {
    } else {
      LOG_INFO("change vector index identity success", K(index_identity), K(*this));
    }
  }
  return ret;
}

void ObPluginVectorIndexAdaptor::set_vid_rowkey_info(ObVectorIndexSharedTableInfo &info)
{
  rowkey_vid_tablet_id_ = info.rowkey_vid_tablet_id_;
  vid_rowkey_tablet_id_ = info.vid_rowkey_tablet_id_;
  rowkey_vid_table_id_ = info.rowkey_vid_table_id_;
  vid_rowkey_table_id_ = info.vid_rowkey_table_id_;
  data_table_id_ = info.data_table_id_;
}

void ObPluginVectorIndexAdaptor::set_data_table_id(ObVectorIndexSharedTableInfo &info)
{
  data_table_id_ = info.data_table_id_;
}

int ObPluginVectorIndexAdaptor::set_adaptor_ctx_flag(ObVectorQueryAdaptorResultContext *ctx) {
  int ret = OB_SUCCESS;

  if (OB_ISNULL(ctx)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ctx->flag_ = ATOMIC_LOAD(&snap_data_->rb_flag_) ? PVQP_SECOND : PVQP_FIRST;
  }

  return ret;
}

// use init flag instead？
bool ObPluginVectorIndexAdaptor::is_complete()
{
   bool is_vaild = is_inc_tablet_valid()
                  && is_vbitmap_tablet_valid()
                  && is_snap_tablet_valid()
                  && is_data_tablet_valid()
                  && (vbitmap_table_id_ != OB_INVALID_ID)
                  && (inc_table_id_ != OB_INVALID_ID)
                  && (snapshot_table_id_ != OB_INVALID_ID);
  return is_hybrid_index() ? (is_vaild && is_embedded_tablet_valid() && (embedded_table_id_ != OB_INVALID_ID)) : is_vaild;
}

static int ref_memdata(ObVectorIndexMemData *&dst_mem_data, ObVectorIndexMemData *&src_mem_data)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(src_mem_data)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    dst_mem_data = src_mem_data;
    dst_mem_data->inc_ref();
  }
  return ret;
}

int ObPluginVectorIndexAdaptor::merge_mem_data_(ObVectorIndexRecordType type,
                                                ObPluginVectorIndexAdaptor *src_adapter,
                                                ObVectorIndexMemData *&src_mem_data,
                                                ObVectorIndexMemData *&dst_mem_data)
{
  // ToDo: may need lock or atomic access when replace dst mem data!
  int ret = OB_SUCCESS;
  bool is_same_mem_data = false;
  if (OB_ISNULL(src_adapter) || OB_ISNULL(src_mem_data)) {
    ret = OB_ERR_UNEXPECTED;
  } else if ((this == src_adapter) || (src_mem_data == dst_mem_data)) {
    is_same_mem_data = true;
  } else if ((OB_NOT_NULL(dst_mem_data) && dst_mem_data->is_inited())
             && src_mem_data->is_inited()) {
    ret = OB_ERR_UNEXPECTED;
    LOG_WARN("conflict use of src_mem_data", K(type), KPC(src_mem_data), KPC(dst_mem_data), K(lbt()));
  }

  if (OB_FAIL(ret) || is_same_mem_data) {
    // do nothing
  } else if (src_mem_data->is_inited()) {
    if (OB_NOT_NULL(dst_mem_data) && OB_FAIL(try_free_memdata_resource(type, dst_mem_data, allocator_))) {
    } else {
      dst_mem_data = nullptr;
    }
    (void)ref_memdata(dst_mem_data, src_mem_data);
  } else if (OB_NOT_NULL(dst_mem_data) && dst_mem_data->is_inited()) {
    // do nothing
  } else {
    // both mem data not used, decide by type
    if (((type == VIRT_INC) && (src_adapter->get_create_type() == CreateTypeInc))
        || ((type == VIRT_INC) && (src_adapter->get_create_type() == CreateTypeEmbedded))
        || ((type == VIRT_BITMAP) && (src_adapter->get_create_type() == CreateTypeBitMap))
        || ((type == VIRT_SNAP) && (src_adapter->get_create_type() == CreateTypeSnap))) {
      if (OB_NOT_NULL(dst_mem_data) && OB_FAIL(try_free_memdata_resource(type, dst_mem_data, allocator_))) {
      } else {
        (void)ref_memdata(dst_mem_data, src_mem_data);
      }
    } else if (OB_ISNULL(dst_mem_data)) {
      // when full partial merge to complete
      (void)ref_memdata(dst_mem_data, src_mem_data);
    } else {
      ret = OB_ERR_UNEXPECTED;
    }
  }
  return ret;
}

// if merge failed, caller should release resources
int ObPluginVectorIndexAdaptor::merge_parital_index_adapter(ObPluginVectorIndexAdaptor *partial_idx_adpt)
{
  int ret = OB_SUCCESS;

  if (OB_ISNULL(partial_idx_adpt)) {
    // do nothing
  } else if (partial_idx_adpt == this) {
    // merge self, do nothing
  } else {
    if (partial_idx_adpt->is_inc_tablet_valid()) {
      if (OB_FAIL(set_tablet_id(VIRT_INC, partial_idx_adpt->get_inc_tablet_id()))) {
      } else if (OB_FAIL(set_table_id(VIRT_INC, partial_idx_adpt->get_inc_table_id()))) {
      } else if (OB_FAIL(set_tablet_id(VIRT_DATA, partial_idx_adpt->get_data_tablet_id()))) {
      } else if (partial_idx_adpt->get_data_table_id() != OB_INVALID_ID
                 && OB_FAIL(set_table_id(VIRT_DATA, partial_idx_adpt->get_data_table_id()))) {
      } else if (!partial_idx_adpt->is_hybrid_index() && OB_FAIL(merge_mem_data_(VIRT_INC, partial_idx_adpt, partial_idx_adpt->incr_data_, incr_data_))){
      }
    }

    if (OB_FAIL(ret)) {
    } else if (partial_idx_adpt->is_vbitmap_tablet_valid()) {
      if (OB_FAIL(set_tablet_id(VIRT_BITMAP, partial_idx_adpt->get_vbitmap_tablet_id()))) {
      } else if (OB_FAIL(set_table_id(VIRT_BITMAP, partial_idx_adpt->get_vbitmap_table_id()))) {
      } else if (OB_FAIL(set_tablet_id(VIRT_DATA, partial_idx_adpt->get_data_tablet_id()))) {
      } else if (partial_idx_adpt->get_data_table_id() != OB_INVALID_ID
                 && OB_FAIL(set_table_id(VIRT_DATA, partial_idx_adpt->get_data_table_id()))) {
      } else if (OB_FAIL(merge_mem_data_(VIRT_BITMAP, partial_idx_adpt, partial_idx_adpt->vbitmap_data_, vbitmap_data_))){
      }
    }

    if (OB_FAIL(ret)) {
    } else if (partial_idx_adpt->is_snap_tablet_valid()) {
      if (OB_FAIL(set_tablet_id(VIRT_SNAP, partial_idx_adpt->get_snap_tablet_id()))) {
      } else if (OB_FAIL(set_table_id(VIRT_SNAP, partial_idx_adpt->get_snapshot_table_id()))) {
      } else if (OB_FAIL(set_tablet_id(VIRT_DATA, partial_idx_adpt->get_data_tablet_id()))) {
      } else if (partial_idx_adpt->get_data_table_id() != OB_INVALID_ID
                 && OB_FAIL(set_table_id(VIRT_DATA, partial_idx_adpt->get_data_table_id()))) {
      } else if (OB_FAIL(merge_mem_data_(VIRT_SNAP, partial_idx_adpt, partial_idx_adpt->snap_data_, snap_data_))){
      }
      if (OB_SUCC(ret) && !partial_idx_adpt->get_snapshot_key_prefix().empty()) {
        if (OB_FAIL(set_snapshot_key_prefix(partial_idx_adpt->get_snapshot_key_prefix()))) {
        }
      }
    }

    if (OB_FAIL(ret)) {
    } else if (partial_idx_adpt->is_embedded_tablet_valid()) {
      if (OB_FAIL(set_tablet_id(VIRT_EMBEDDED, partial_idx_adpt->get_embedded_tablet_id()))) {
      } else if (OB_FAIL(set_table_id(VIRT_EMBEDDED, partial_idx_adpt->get_embedded_table_id()))) {
      } else if (OB_FAIL(set_tablet_id(VIRT_DATA, partial_idx_adpt->get_data_tablet_id()))) {
      } else if (partial_idx_adpt->get_data_table_id() != OB_INVALID_ID
                 && OB_FAIL(set_table_id(VIRT_DATA, partial_idx_adpt->get_data_table_id()))) {
      } else if (partial_idx_adpt->is_hybrid_index() && OB_FAIL(merge_mem_data_(VIRT_INC, partial_idx_adpt, partial_idx_adpt->incr_data_, incr_data_))){
      }
    }

    if (OB_SUCC(ret) && !partial_idx_adpt->get_index_identity().empty()) {
      if (OB_FAIL(set_index_identity(partial_idx_adpt->get_index_identity()))) {
      }
    }

    if (OB_SUCC(ret) && OB_NOT_NULL(partial_idx_adpt->all_vsag_use_mem_)) {
      all_vsag_use_mem_ = partial_idx_adpt->all_vsag_use_mem_;
    }

    if (OB_SUCC(ret)
        && OB_ISNULL(algo_data_)
        && OB_NOT_NULL(partial_idx_adpt->algo_data_)) {
      // just replace for simple, fix memory later
      ObVectorIndexParam *hnsw_param = nullptr;
      if (OB_ISNULL(get_allocator())) {
        ret = OB_INVALID_ARGUMENT;
      } else if (OB_ISNULL(hnsw_param = static_cast<ObVectorIndexParam *>
                                (get_allocator()->alloc(sizeof(ObVectorIndexParam))))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else {
        *hnsw_param = *(ObVectorIndexParam *)partial_idx_adpt->algo_data_;
        algo_data_ = hnsw_param;
        type_ = partial_idx_adpt->type_;
      }
    }
  }
  return ret;
}

void ObPluginVectorIndexAdaptor::inc_ref()
{
  ATOMIC_INC(&ref_cnt_);
}

bool ObPluginVectorIndexAdaptor::dec_ref_and_check_release()
{
  int64_t ref_count = ATOMIC_SAF(&ref_cnt_, 1);
  if (ref_count <= 0) {
    LOG_INFO("dec ref count", K(ref_count), KP(this), KPC(this), K(lbt()));
  }
  return (ref_count <= 0);
}

int ObPluginVectorIndexAdaptor::check_need_sync_to_follower_or_do_opt_task(bool &need_sync)
{
  int ret = OB_SUCCESS;
  need_sync = false;

  if (!is_complete()) {
    // do nothing
    ret = OB_INVALID_ARGUMENT;
  } else  {
    // no get_index_number interface currently
    int64_t current_incr_count = 0;
    if (OB_NOT_NULL(get_incr_index())) {
      TCRLockGuard lock_guard(incr_data_->mem_data_rwlock_);
      if (OB_FAIL(obvectorutil::get_index_number(get_incr_index(), current_incr_count))) {
        ret = OB_SUCCESS; // continue to check other parts
      }
    }

    int64_t current_bitmap_count = 0;

    if (OB_NOT_NULL(get_vbitmap_dbitmap())) {
      TCRLockGuard rd_bitmap_lock_guard(vbitmap_data_->bitmap_rwlock_);
      current_bitmap_count += roaring64_bitmap_get_cardinality(get_vbitmap_dbitmap());
    }
    if (OB_NOT_NULL(get_vbitmap_ibitmap())) {
      TCRLockGuard rd_bitmap_lock_guard(vbitmap_data_->bitmap_rwlock_);
      current_bitmap_count += roaring64_bitmap_get_cardinality(get_vbitmap_ibitmap());
    }

    int64_t current_snapshot_count = 0;
    if (OB_NOT_NULL(get_snap_index())) {
      TCRLockGuard lock_guard(snap_data_->mem_data_rwlock_);
      if (OB_FAIL(obvectorutil::get_index_number(get_snap_index(), current_snapshot_count))) {
        ret = OB_SUCCESS; // continue to check other parts
      }
    }

    if (current_incr_count > follower_sync_statistics_.incr_count_ + VEC_INDEX_INCR_DATA_SYNC_THRESHOLD
        || current_bitmap_count > follower_sync_statistics_.vbitmap_count_ + VEC_INDEX_INCR_DATA_SYNC_THRESHOLD
        || current_snapshot_count != follower_sync_statistics_.snap_count_) { // use scn_ in memdata for compare
      need_sync = true;
      LOG_INFO("need sync to follower",
        K(follower_sync_statistics_), K(current_incr_count), K(current_bitmap_count),
        K(current_snapshot_count), KPC(this));
    } else {
    }

    if (need_sync) { // if need sync, update statistics, otherwise use current statistics and check next loop
      follower_sync_statistics_.incr_count_ = current_incr_count;
      follower_sync_statistics_.vbitmap_count_ = current_bitmap_count;
      follower_sync_statistics_.snap_count_ = current_snapshot_count;
    }

    int tmp_ret = OB_SUCCESS;
    if (OB_TMP_FAIL(check_if_need_optimize())) {
    }
  }
  return ret;
}

// debug function
void ObPluginVectorIndexAdaptor::output_bitmap(roaring::api::roaring64_bitmap_t *bitmap)
{
  ObArenaAllocator tmp_allocator;
  INIT_SUCC(ret);
  uint64_t bitmap_cnt = roaring64_bitmap_get_cardinality(bitmap);
  if (bitmap_cnt > 0) {
    uint64_t *vids = static_cast<uint64_t *>(tmp_allocator.alloc(sizeof(uint64_t) * bitmap_cnt));
    if (OB_NOT_NULL(vids)) {
      roaring64_bitmap_to_uint64_array(bitmap, vids);
      LOG_INFO("BITMAP_INFO:", K(ret), K(bitmap_cnt), KP(vids), K(vids[0]), K(vids[bitmap_cnt - 1]));
    }
  }
  tmp_allocator.reset();
}


int ObPluginVectorIndexAdaptor::get_incr_vsag_mem_hold()
{
  int64_t size = 0;
  if (incr_data_->is_inited()) {
    size = incr_data_->mem_ctx_->hold();
  }
  return size;
}


int ObPluginVectorIndexAdaptor::get_snap_vsag_mem_hold()
{
  int64_t size = 0;
  if (snap_data_->is_inited()) {
    size = snap_data_->mem_ctx_->hold();
  }
  return size;
}

int ObPluginVectorIndexAdaptor::get_vid_bound(ObVidBound &bound)
{
  INIT_SUCC(ret);
  // get incr and snap data bound
  int64_t min_vid = INT64_MAX;
  int64_t max_vid = 0;
  if (incr_data_->is_inited()) {
    incr_data_->get_read_bound_vid(max_vid, min_vid);
  }
  if (snap_data_->is_inited()) {
    int64_t tmp_min_vid = INT64_MAX;
    int64_t tmp_max_vid = 0;
    snap_data_->get_read_bound_vid(tmp_max_vid, tmp_min_vid);
    if (tmp_max_vid == 0 && tmp_min_vid == INT64_MAX) {
      TCWLockGuard lock_guard(snap_data_->mem_data_rwlock_);
      if (OB_FAIL(obvectorutil::get_vid_bound(snap_data_->index_, tmp_min_vid, tmp_max_vid))) {
      } else {
        snap_data_->set_vid_bound(ObVidBound(tmp_min_vid, tmp_max_vid));
      }
    }
    max_vid = max_vid > tmp_max_vid ? max_vid : tmp_max_vid;
    min_vid = min_vid < tmp_min_vid ? min_vid : tmp_min_vid;
  }
  if (max_vid < min_vid) {
    // invalid range, just set to [0, INT64_MAX]
    min_vid = 0;
    max_vid = INT64_MAX;
  }
  bound.min_vid_ = min_vid;
  bound.max_vid_ = max_vid;
  return ret;
}

int ObPluginVectorIndexAdaptor::get_inc_index_row_cnt(int64_t &count)
{
  int ret = OB_SUCCESS;
  count = 0;
  if (OB_NOT_NULL(get_incr_index()) && OB_FAIL(obvectorutil::get_index_number(get_incr_index(), count))) {
  } else {
  }
  return ret;
}

int ObPluginVectorIndexAdaptor::get_snap_index_row_cnt(int64_t &count)
{
  int ret = OB_SUCCESS;
  count = 0;
  if (OB_NOT_NULL(get_snap_index()) && OB_FAIL(obvectorutil::get_index_number(get_snap_index(), count))) {
  } else {
  }
  return ret;
}

void ObHnswBitmapFilter::reset()
{
  // release memory
  if (OB_NOT_NULL(bitmap_)) {
    if (type_ == FilterType::ROARING_BITMAP) {
      lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapADPR"));
      roaring::api::roaring64_bitmap_free(roaring_bitmap_);
    } else {
      if (OB_NOT_NULL(allocator_)) {
        allocator_->free(bitmap_);
      }
    }
  }
  // reset members
  type_ = FilterType::BYTE_ARRAY;
  capacity_ = 0;
  base_ = 0;
  valid_cnt_ = 0;
  allocator_ = nullptr;
  bitmap_ = nullptr;
  rk_range_.reset();
  selectivity_ = 0;
  is_snap_ = false;
  tmp_alloc_.reset();
  extra_buffer_ = nullptr;
  tmp_objs_ = nullptr;
  extra_in_rowkey_idxs_ = nullptr;
}

bool ObHnswBitmapFilter::test(int64_t id)
{
  int ret = OB_SUCCESS;
  bool bret = false;
  if (type_ == FilterType::ROARING_BITMAP) {
    bret = roaring::api::roaring64_bitmap_contains(roaring_bitmap_, id);
  } else if (type_ == FilterType::BYTE_ARRAY) {
    if (id >= base_ && id - base_ < capacity_) {
      int64_t real_idx = id - base_;
      bret = ((bitmap_[real_idx >> 3] & (0x1 << (real_idx & 0x7))));
    }
  } else if (type_ == FilterType::SIMPLE_RANGE) {
    if (OB_NOT_NULL(adaptor_)) {
      ObPluginVectorIndexAdaptor *adaptor = static_cast<ObPluginVectorIndexAdaptor*>(adaptor_);
      int64_t extra_info_actual_size = valid_cnt_;
      int64_t extra_column_cnt = rk_range_.at(0)->get_start_key().get_obj_cnt();
      if (OB_FAIL(adaptor->get_extra_info_by_ids(&id, 1, extra_buffer_, is_snap_))) {
      } else {
        bret = test(reinterpret_cast<const char*>(extra_buffer_));
      }
    }
  }
  return bret;
}

bool ObHnswBitmapFilter::test(const char* data)
{
  bool bret = false;
  int ret = OB_SUCCESS;
  if (type_ == FilterType::SIMPLE_RANGE) {
    int64_t extra_info_actual_size = valid_cnt_;
    int64_t extra_column_cnt = rk_range_.at(0)->get_start_key().get_obj_cnt();
    if (OB_FAIL(ObVecExtraInfo::extra_buf_to_obj(data, extra_info_actual_size * extra_column_cnt, extra_column_cnt, tmp_objs_, extra_in_rowkey_idxs_))) {
    } else {
      ObRowkey tmp_rk(tmp_objs_, extra_column_cnt);
      ObNewRange tmp_range;
      if (OB_FAIL(tmp_range.build_range(rk_range_.at(0)->table_id_, tmp_rk))) {
      }
      // do compare
      for (int64_t i = 0; i < rk_range_.count() && !bret && OB_SUCC(ret); i++) {
        if (rk_range_.at(i)->compare_with_startkey2(tmp_range) <= 0 && rk_range_.at(i)->compare_with_endkey2(tmp_range) >= 0) {
          bret = true;
        }
      }
    }
  } else {
    ret = OB_ERR_UNEXPECTED;
  }
  return bret;
}
int ObHnswBitmapFilter::init(const int64_t &min, const int64_t &max)
{
  int ret = OB_SUCCESS;
  if (OB_NOT_NULL(bitmap_)) {
    ret = OB_INIT_TWICE;
  } else if (max < min || min < 0 || max < 0) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    capacity_ = max - min;
    capacity_ = (capacity_ + 7) / 8 * 8;
    base_ = min;
    if (capacity_ > NORMAL_BITMAP_MAX_SIZE || capacity_ == 0) {
      lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapADPR"));
      CROARING_TRY_CATCH(roaring_bitmap_ = roaring::api::roaring64_bitmap_create());
      if (OB_SUCC(ret)) {
        type_ = FilterType::ROARING_BITMAP;
      }
    } else {
      if (OB_ISNULL(allocator_)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_ISNULL(bitmap_ = static_cast<uint8_t*>(allocator_->alloc(sizeof(uint8_t) * capacity_ / 8)))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else {
        memset(bitmap_, 0, sizeof(uint8_t) * capacity_ / 8);
        type_ = FilterType::BYTE_ARRAY;
      }
    }
  }
  return ret;
}

int ObHnswBitmapFilter::init(void *adaptor, double selectivity, const ObIArray<const ObNewRange *> &range,
                             const sql::ExprFixedArray &rowkey_exprs, const ObIArray<int64_t> &extra_in_rowkey_idxs)
{
  int ret = OB_SUCCESS;
  if (rk_range_.count() != 0) {
    ret = OB_INIT_TWICE;
  } else if (range.count() == 0) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(rk_range_.assign(range))) {
  } else {
    type_ = FilterType::SIMPLE_RANGE;
    adaptor_ = adaptor;
    selectivity_ = selectivity;
    int64_t extra_info_actual_size = 0;
    int64_t extra_column_cnt = rk_range_.at(0)->get_start_key().get_obj_cnt();
    ObPluginVectorIndexAdaptor *adaptor = static_cast<ObPluginVectorIndexAdaptor*>(adaptor_);
    if (OB_FAIL(adaptor->get_extra_info_actual_size(extra_info_actual_size))) {
    } else if (extra_column_cnt == 0 || extra_info_actual_size == 0) {
      ret = OB_ERR_UNEXPECTED;
    } else if (rowkey_exprs.count() != extra_column_cnt) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_ISNULL(extra_buffer_ = static_cast<char*>(tmp_alloc_.alloc(extra_info_actual_size * extra_column_cnt)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_ISNULL(tmp_objs_ = static_cast<ObObj*>(tmp_alloc_.alloc(sizeof(ObObj) * extra_column_cnt)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_FALSE_IT(extra_in_rowkey_idxs_ = &extra_in_rowkey_idxs)) {
    } else {
      for (int64_t i = 0; i < extra_column_cnt; i++) {
        tmp_objs_[i].set_meta_type(rowkey_exprs.at(i)->obj_meta_); // set meta
      }
      valid_cnt_ = extra_info_actual_size;
    }
  }
  return ret;
}

int ObHnswBitmapFilter::upgrade_to_roaring_bitmap()
{
  int ret = OB_SUCCESS;
  roaring::api::roaring64_bitmap_t *new_bitmap = nullptr;
  lib::ObMallocHookAttrGuard malloc_guard(lib::ObMemAttr("VIBitmapADPR"));
  CROARING_TRY_CATCH(new_bitmap = roaring::api::roaring64_bitmap_create());
  if (OB_SUCC(ret) && OB_ISNULL(new_bitmap)) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (ret == OB_ALLOCATE_MEMORY_FAILED) {
    new_bitmap = nullptr;
  }
  for (uint64_t i = 0; i < capacity_ / 8 && OB_SUCC(ret); i++) {
    if (bitmap_[i]) {
      for (uint64_t j = 0; j < 8 && OB_SUCC(ret); j++) {
        if (bitmap_[i] & (1 << j)) {
          uint64_t val = i * 8 + j + base_;
          CROARING_TRY_CATCH(roaring::api::roaring64_bitmap_add(new_bitmap, val));
        }
      }
    }
  }
  // release bitmap when fail
  if (OB_FAIL(ret) && OB_NOT_NULL(new_bitmap)) {
    roaring::api::roaring64_bitmap_free(new_bitmap);
  }
  if (OB_SUCC(ret)) {
    type_ = FilterType::ROARING_BITMAP;
    if (OB_NOT_NULL(allocator_)) {
      allocator_->free(bitmap_);
    }
    roaring_bitmap_ = new_bitmap;
  }
  return ret;
}

int ObHnswBitmapFilter::add(int64_t id)
{
  int ret = OB_SUCCESS;
  if (type_ == FilterType::BYTE_ARRAY && (id < base_ || id - base_ >= capacity_)) {
    if (OB_ISNULL(bitmap_)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(upgrade_to_roaring_bitmap())) {
    }
  }
  if (OB_FAIL(ret)) {
  } else if (type_ == FilterType::ROARING_BITMAP) {
    CROARING_TRY_CATCH(roaring::api::roaring64_bitmap_add(roaring_bitmap_, id));
  } else if (type_ == FilterType::BYTE_ARRAY) {
    int64_t real_idx = id - base_;
    bitmap_[real_idx >> 3] |= uint8_t(0x1 << (real_idx & 0x7));
    valid_cnt_++; // expect there is no dup id add
  } else if (type_ == FilterType::SIMPLE_RANGE) {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

int ObHnswBitmapFilter::get_valid_cnt()
{
  int ret = 0;
  if (type_ == FilterType::ROARING_BITMAP) {
    ret = roaring64_bitmap_get_cardinality(roaring_bitmap_);
  } else if (type_ == FilterType::BYTE_ARRAY) {
    ret = valid_cnt_;
  } else if (type_ == FilterType::SIMPLE_RANGE) {
    ret = selectivity_ > 0 ? 1 : 0;
  }
  return ret;
}

float ObHnswBitmapFilter::get_valid_ratio(int64_t total_cnt)
{
  float ratio = 1.0f;
  if (type_ == FilterType::ROARING_BITMAP) {
    int valid_cnt = get_valid_cnt();
    if (total_cnt > 0) ratio = (float)valid_cnt / (float)total_cnt;
  } else if (type_ == FilterType::BYTE_ARRAY) {
    int valid_cnt = get_valid_cnt();
    if (total_cnt > 0) ratio = (float)valid_cnt / (float)total_cnt;
  } else if (type_ == FilterType::SIMPLE_RANGE) {
    //ratio = selectivity_;
    ratio = 0.18f; // in-filter fixed valid ratio
  }
  return ratio;
}

bool ObHnswBitmapFilter::is_subset(roaring::api::roaring64_bitmap_t *bitmap)
{
  bool bret = true;
  if (type_ == FilterType::ROARING_BITMAP) {
    bret = roaring64_bitmap_is_subset(roaring_bitmap_, bitmap);
  } else if (type_ == FilterType::BYTE_ARRAY) {
    for (uint64_t i = 0; i < capacity_ / 8 && bret; i++) {
      if (bitmap_[i]) {
        for (uint64_t j = 0; j < 8 && bret; j++) {
          if (bitmap_[i] & (1 << j)) {
            uint64_t id = i * 8 + j + base_;
            bret = roaring64_bitmap_contains(bitmap, id);
          }
        }
      }
    }
  } else if (type_ == FilterType::SIMPLE_RANGE) {
    bret = true; // TODO mock as true or false?
  }
  return bret;
}

void *ObVsagSearchAlloc::Allocate(vsag::AllocatorSize size)
{
  void *ret_ptr = nullptr;

  if (size != 0) {
    int64_t actual_size = MEM_PTR_HEAD_SIZE + size;

    void *ptr = alloc_.alloc(actual_size);
    if (OB_NOT_NULL(ptr)) {
      *(int64_t*)ptr = actual_size;
      ret_ptr = (char*)ptr + MEM_PTR_HEAD_SIZE;
    }
  }

  return ret_ptr;
}

void *ObVsagSearchAlloc::Reallocate(void* p, vsag::AllocatorSize size)
{
  void *new_ptr = nullptr;
  if (size == 0) {
    if (OB_NOT_NULL(p)) {
      Deallocate(p);
      p = nullptr;
    }
  } else if (OB_ISNULL(p)) {
    new_ptr = Allocate(size);
  } else {
    void *size_ptr = (char*)p - MEM_PTR_HEAD_SIZE;
    int64_t old_size = *(int64_t *)size_ptr - MEM_PTR_HEAD_SIZE;
    if (old_size >= size) {
      new_ptr = p;
    } else {
      new_ptr = Allocate(size);
      if (OB_ISNULL(new_ptr) || OB_ISNULL(p)) {
      } else {
        MEMCPY(new_ptr, p, old_size);
        Deallocate(p);
        p = nullptr;
      }
    }
  }
  return new_ptr;
}


};
};
