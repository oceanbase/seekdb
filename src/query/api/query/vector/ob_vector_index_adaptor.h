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


#ifndef OCEANBASE_QUERY_VECTOR_INDEX_ADAPTOR_H_
#define OCEANBASE_QUERY_VECTOR_INDEX_ADAPTOR_H_

#include <memory>
#include "share/scn.h"
#include "common/datum/ob_datum.h"
#include "roaring/roaring64.h"
#include "common/object/ob_obj_type.h"
#include "common/row/ob_row_iterator.h"
#include "query/vector/ob_vector_query_result.h"
#include "lib/oblog/ob_log_module.h"
#include "lib/lock/ob_tc_rwlock.h"
#include "query/vector/ob_vector_index_serialize.h"
#include "query/vector/ob_vector_index_util.h"
#include "query/engine/expr/ob_expr.h"
#include "rust/vector-engine/include/vector_adapter_owner.h"
#include "rust/vector_engine.h"


namespace oceanbase
{
namespace blocksstable
{
class ObDatumRow;
}
namespace storage
{
class ObTableScanParam;
}
namespace share
{
struct ObPluginVectorIndexTaskCtx;
class ObVsagMemContext;
class ObPluginVectorIndexMgr;

struct ObVectorIndexInfo
{
public:
  ObVectorIndexInfo();
  ~ObVectorIndexInfo() { reset(); }
  void reset();
  static const int64_t OB_VECTOR_INDEX_STATISTICS_SIZE = 2048;
  static const int64_t OB_VECTOR_INDEX_SYNC_INFO_SIZE = 1024;
  TO_STRING_KV(K_(rowkey_vid_table_id), K_(vid_rowkey_table_id), K_(inc_index_table_id),
               K_(vbitmap_table_id), K_(snapshot_index_table_id), K_(data_table_id), K_(embedded_table_id),
               K_(rowkey_vid_tablet_id), K_(vid_rowkey_tablet_id), K_(inc_index_tablet_id),
               K_(vbitmap_tablet_id), K_(snapshot_index_tablet_id), K_(data_tablet_id), K_(embedded_tablet_id),
               K_(statistics), K_(sync_info));
public:
  // table_id
  int64_t rowkey_vid_table_id_;
  int64_t vid_rowkey_table_id_;
  int64_t inc_index_table_id_;
  int64_t vbitmap_table_id_;
  int64_t snapshot_index_table_id_;
  int64_t data_table_id_;
  int64_t embedded_table_id_;
  // tablet_id
  int64_t rowkey_vid_tablet_id_;
  int64_t vid_rowkey_tablet_id_;
  int64_t inc_index_tablet_id_;
  int64_t vbitmap_tablet_id_;
  int64_t snapshot_index_tablet_id_;
  int64_t data_tablet_id_;
  int64_t embedded_tablet_id_;
  char statistics_[OB_VECTOR_INDEX_STATISTICS_SIZE];
  char sync_info_[OB_VECTOR_INDEX_SYNC_INFO_SIZE];
};

typedef common::ObArray<int64_t>  ObVecIdxVidArray;
typedef common::ObArray<float>  ObVecIdxVecArray;

enum ObVectorIndexRecordType
{
  VIRT_INC, // increment index
  VIRT_BITMAP,
  VIRT_SNAP, // snapshot index
  VIRT_DATA, // data tablet/table
  VIRT_EMBEDDED, // embedded table
  VIRT_MAX
};

enum ObAdapterCreateType
{
  CreateTypeInc = 0,
  CreateTypeBitMap,
  CreateTypeSnap,
  CreateTypeFullPartial,
  CreateTypeComplete,
  CreateTypeEmbedded,
  CreateTypeMax
};

struct ObVectorIndexRoaringBitMap
{
  TO_STRING_KV(KP_(insert_bitmap), KP_(delete_bitmap));
  roaring::api::roaring64_bitmap_t *insert_bitmap_;
  roaring::api::roaring64_bitmap_t *delete_bitmap_;
};

enum PluginVectorQueryResStatus
{
  PVQ_START,
  PVQ_WAIT,
  PVQ_LACK_SCN,
  PVQ_OK, // ok
  PVQ_COM_DATA,
  PVQ_INVALID_SCN,
  PVQ_REFRESH,
  PVQ_MAX
};

enum ObVectorQueryProcessFlag
{
  PVQP_FIRST,
  PVQP_SECOND,
  PVQP_MAX,
};

struct ObVectorParamData
{
  int64_t dim_;
  int64_t count_;
  int64_t curr_idx_;
  int64_t extra_column_count_;
  ObObj *vectors_; // need do init by yourself
  ObObj *vids_;
  ObVecExtraInfoObj* extra_info_objs_; // need do init by yourself
  static const int64_t VI_PARAM_DATA_BATCH_SIZE = 1000;
  TO_STRING_KV(K_(dim), K_(count), K_(curr_idx), KP_(vectors), KP_(vids), KP_(extra_info_objs));
};

class ObHnswBitmapFilter : public obvsag::FilterInterface
{
public:
  static const uint64_t NORMAL_BITMAP_MAX_SIZE = 10000000;
  enum FilterType {
    BYTE_ARRAY = 0,
    ROARING_BITMAP = 1,
    SIMPLE_RANGE = 2,
  };
public:
  ObHnswBitmapFilter(FilterType type = FilterType::BYTE_ARRAY,
               uint64_t capacity = 0,
               ObIAllocator *allocator = nullptr,
               uint8_t *bitmap = nullptr) :
               type_(type),
               capacity_(capacity),
               base_(0),
               valid_cnt_(0),
               allocator_(allocator),
               bitmap_(bitmap),
               rk_range_(),
               selectivity_(0),
               is_snap_(false),
               tmp_alloc_("extmpalloc", OB_MALLOC_NORMAL_BLOCK_SIZE),
               extra_buffer_(nullptr),
               tmp_objs_(nullptr),
               extra_in_rowkey_idxs_(nullptr) {}
  ~ObHnswBitmapFilter() {}
  void reset();
  int init(const int64_t &min, const int64_t &max);
  int init(void *adaptor,
           double selectivity,
           const ObIArray<const ObNewRange*> &range,
           const sql::ExprFixedArray& rowkey_exprs,
           const ObIArray<int64_t> &extra_in_rowkey_idxs);
  bool is_valid() { return OB_NOT_NULL(bitmap_); }
  bool is_range_filter() { return type_ == FilterType::SIMPLE_RANGE; }
  bool test(int64_t id) override;
  bool test(const char* data) override;
  int add(int64_t id);
  int get_valid_cnt();
  float get_valid_ratio(int64_t total_cnt);
  bool is_subset(roaring::api::roaring64_bitmap_t *bitmap);
  void operator=(ObHnswBitmapFilter &filter) {
    type_ = filter.type_;
    capacity_ = filter.capacity_;
    base_ = filter.base_;
    valid_cnt_ = filter.valid_cnt_;
    allocator_ = filter.allocator_;
    bitmap_ = filter.bitmap_;
    rk_range_.assign(filter.rk_range_);
    selectivity_ = filter.selectivity_;
    is_snap_ = filter.is_snap_;
    extra_buffer_ = filter.extra_buffer_;
    tmp_objs_ = filter.tmp_objs_;
    extra_in_rowkey_idxs_ = filter.extra_in_rowkey_idxs_;
  }
  void set_roaring_bitmap(roaring::api::roaring64_bitmap_t *bitmap) {
    type_ = FilterType::ROARING_BITMAP;
    roaring_bitmap_ = bitmap;
  }
  bool is_empty() {
    return type_ == FilterType::ROARING_BITMAP &&
           OB_NOT_NULL(roaring_bitmap_) &&
           (roaring64_bitmap_get_cardinality(roaring_bitmap_) == 0);
  }
  TO_STRING_KV(K_(type), K_(capacity), K_(base), K_(valid_cnt), KP_(allocator), KP_(bitmap));
private:
  int upgrade_to_roaring_bitmap();
  uint8_t mask(int64_t low, int64_t high) const { return ((0xFF >> (7 - high)) & (0xFF << low)); }
public:
  FilterType type_;
  uint64_t capacity_;
  uint64_t base_;
  uint64_t valid_cnt_;
  ObIAllocator *allocator_;
  union {
    uint8_t *bitmap_; // byte_array
    roaring::api::roaring64_bitmap_t *roaring_bitmap_;
    void *adaptor_; // ObPluginVectorIndexAdaptor
  };
  ObArray<const ObNewRange *> rk_range_;
  double selectivity_;
  bool is_snap_;
  ObArenaAllocator tmp_alloc_;
  char *extra_buffer_;
  ObObj *tmp_objs_;
  const ObIArray<int64_t> *extra_in_rowkey_idxs_;
};

class ObVsagSearchAlloc : public vsag::Allocator
{
public:
  ObVsagSearchAlloc():
    alloc_("VsagSearch", OB_MALLOC_NORMAL_BLOCK_SIZE)
  {}

  std::string Name() override { return "ObVsagSearchAlloc"; }
  void* Allocate(vsag::AllocatorSize size) override;
  void Deallocate(void* p) override { alloc_.free(p); };
  void* Reallocate(void* p, vsag::AllocatorSize size) override;
  int64_t hold() { return alloc_.total(); }
  int64_t used() { return alloc_.used(); }
  void reset() { alloc_.reset(); }
  void reuse() { alloc_.reuse(); }

private:
  ObArenaAllocator alloc_;

  constexpr static int64_t MEM_PTR_HEAD_SIZE = sizeof(int64_t);
};

class ObVectorQueryAdaptorResultContext {
public:
  friend class ObPluginVectorIndexAdaptor;
  ObVectorQueryAdaptorResultContext(int64_t extra_column_count,
                                    ObIAllocator *allocator,
                                    ObIAllocator *tmp_allocator)
    : status_(PVQ_START),
      flag_(PVQP_MAX),
      extra_column_count_(extra_column_count),
      incr_iter_ctx_(nullptr),
      snap_iter_ctx_(nullptr),
      bitmaps_(nullptr),
      bitmap_view_ready_(false),
      pre_filter_(nullptr),
      vec_data_(),
      allocator_(allocator),
      tmp_allocator_(tmp_allocator),
      batch_allocator_("BATCHALLOC", OB_MALLOC_NORMAL_BLOCK_SIZE),
      search_allocator_{},
      ls_leader_(true),
      is_sparse_vector_(false) {};
  ~ObVectorQueryAdaptorResultContext();
  int init_bitmaps();
  int init_prefilter(const int64_t &min, const int64_t &max);
  int init_prefilter(void *adaptor, double selectivity, const ObIArray<const ObNewRange *> &range,
                     const sql::ExprFixedArray &rowkey_exprs, const ObIArray<int64_t> &extra_in_rowkey_idxs);
  bool is_prefilter_valid();
  bool is_range_prefilter();
  ObHnswBitmapFilter *get_pre_filter() { return pre_filter_; }
  ObObj *get_vids() { return vec_data_.vids_; }
  ObObj *get_vectors() { return vec_data_.vectors_; }
  int64_t get_curr_idx() { return vec_data_.curr_idx_; }
  int64_t get_vec_cnt() { return vec_data_.count_ - vec_data_.curr_idx_ > ObVectorParamData::VI_PARAM_DATA_BATCH_SIZE ?
                                ObVectorParamData::VI_PARAM_DATA_BATCH_SIZE :
                                vec_data_.count_ - vec_data_.curr_idx_; }
  int64_t get_dim() { return vec_data_.dim_; }
  int64_t get_extra_column_count() { return extra_column_count_; }
  int64_t get_count() { return vec_data_.count_; }
  bool if_next_batch() { return vec_data_.count_ > vec_data_.curr_idx_; }
  bool is_query_end() { return get_curr_idx() + get_vec_cnt() >= get_count();}
  PluginVectorQueryResStatus get_status() { return status_; }
  ObVectorQueryProcessFlag get_flag() { return flag_; }
  ObIAllocator *get_allocator() { return allocator_; }
  ObIAllocator *get_tmp_allocator() { return tmp_allocator_; }
  ObIAllocator *get_batch_allocator() { return &batch_allocator_; }
  int set_vector(int64_t index, const char *ptr, common::ObString::obstr_size_t size);
  int set_vector(int64_t index, ObObj &obj);
  void set_vectors(ObObj *vectors) { vec_data_.vectors_ = vectors; }
  int set_extra_info(int64_t index, const ObRowkey &rowkey, const ObIArray<int64_t> &extra_in_rowkey_idxs);
  void set_extra_infos(ObVecExtraInfoObj *extra_info_objs) { vec_data_.extra_info_objs_ = extra_info_objs; }
  void set_status(PluginVectorQueryResStatus status) { status_ = status; }
  void set_flag(ObVectorQueryProcessFlag flag) {flag_ = flag; }
  void set_ls_leader(const bool ls_leader) { ls_leader_ = ls_leader; }
  bool get_ls_leader() { return ls_leader_; }

  inline void set_sparse_vector(const bool is_sparse) { is_sparse_vector_ = is_sparse; }

  inline bool is_sparse_vector() { return is_sparse_vector_; }

  void do_next_batch()
  {
    int64_t curr_cnt = get_vec_cnt();
    vec_data_.curr_idx_ += curr_cnt;
  }
private:
  PluginVectorQueryResStatus status_;
  ObVectorQueryProcessFlag flag_;
  
  int64_t extra_column_count_;
  void *incr_iter_ctx_;
  void *snap_iter_ctx_;
  ObVectorIndexRoaringBitMap *bitmaps_;
  bool bitmap_view_ready_; // Query-local index-id view; do not merge newer shared state.
  ObHnswBitmapFilter *pre_filter_;  // pre filter only
  ObVectorParamData vec_data_;
  ObIAllocator *allocator_;       // allocator for vec_lookup_op, used to allocate memory for final query result
  ObIAllocator *tmp_allocator_;   // used to temporarily allocate memory during the query process and does not affect the final query results
  ObArenaAllocator batch_allocator_; // Used to complete_delta_buffer_data in batches, reuse after each batch of data is completed
  ObVsagSearchAlloc search_allocator_;
  bool ls_leader_;
  bool is_sparse_vector_;
};

class ObVectorQueryConditions {
public:
  ObVectorQueryConditions()
    : query_limit_(0),
      query_order_(true),
      only_complete_data_(false),
      is_post_with_filter_(false),
      ef_search_(0),
      query_vector_(),
      query_scn_(),
      row_iter_(nullptr),
      is_last_search_(false),
      scan_param_(nullptr),
      lob_read_options_(nullptr),
      rel_count_(0),
      rel_map_ptr_(nullptr),
      ob_sparse_drop_ratio_search_(0),
      n_candidate_(0),
      distance_threshold_(FLT_MAX) {}
  ~ObVectorQueryConditions() { query_vector_.reset(); }
  bool is_inited()
  {
    return query_vector_.length() > 0
           && ef_search_ > 0
           && nullptr != lob_read_options_;
  }
  void reset() {
    query_vector_.reset();
    ef_search_ = 0;
    is_last_search_ = false;
    lob_read_options_ = nullptr;
    is_post_with_filter_ = false;
    ob_sparse_drop_ratio_search_ = 0;
    n_candidate_ = 0;
    only_complete_data_ = false;
  }
  TO_STRING_KV(K_(query_limit), K_(query_order), K_(ef_search), K_(query_vector), K_(query_scn), K_(ob_sparse_drop_ratio_search), K_(n_candidate));

  uint32_t query_limit_;
  bool query_order_; // true: asc, false: desc
  bool only_complete_data_; // true when search brute force
  bool is_post_with_filter_;
  int64_t ef_search_;
  ObString query_vector_;
  SCN query_scn_;
  common::ObNewRowIterator *row_iter_; // index_snapshot_data_table iter
  int64_t extra_column_count_;
  bool is_last_search_;
  storage::ObTableScanParam *scan_param_;  // scan param of row_iter_
  const common::ObLobReadOptions *lob_read_options_;
  int64_t rel_count_;
  common::hash::ObHashMap<int64_t, double*> *rel_map_ptr_;
  float ob_sparse_drop_ratio_search_;
  int64_t n_candidate_;
  float distance_threshold_;
};

struct ObVidBound {
  int64_t min_vid_;
  int64_t max_vid_;
  ObVidBound() : min_vid_(INT64_MAX), max_vid_(0) {}
  ObVidBound(int64_t min_vid, int64_t max_vid) : min_vid_(min_vid), max_vid_(max_vid) {}

  void set_vid(int64_t vid) {
    min_vid_ = min_vid_ < vid ? min_vid_ : vid;
    max_vid_ = max_vid_ > vid ? max_vid_ : vid;
  }
};

enum ObCanSkip3rdAnd4thVecIndex
{
  NOT_INITED,
  SKIP,
  NOT_SKIP,
  SKIPMAX
};

struct ObVectorIndexMemDataBackend
{
  TCRWLock mem_data_rwlock_;
  TCRWLock bitmap_rwlock_;
  void *index_ = nullptr;
  ObVectorIndexRoaringBitMap *bitmap_ = nullptr;
  ObVsagMemContext *mem_ctx_ = nullptr;
};

struct ObVectorIndexMemData
{
private:
  rust::Box<vector_engine::VectorMemData> state_;

public:
  explicit ObVectorIndexMemData(rust::Box<vector_engine::VectorMemData> state)
      : state_(std::move(state)),
        mem_data_rwlock_(backend()->mem_data_rwlock_),
        bitmap_rwlock_(backend()->bitmap_rwlock_),
        index_(backend()->index_),
        bitmap_(backend()->bitmap_),
        mem_ctx_(backend()->mem_ctx_) {}

  TO_STRING_KV(KP(this));

  ObVectorIndexMemDataBackend *backend() const
  {
    return reinterpret_cast<ObVectorIndexMemDataBackend *>(state_->backend());
  }
  bool same_owner(const ObVectorIndexMemData *other) const
  {
    return OB_NOT_NULL(other) && state_->same_owner(*other->state_);
  }
  bool is_last_lease() const { return state_->is_last_lease(); }
  rust::Box<vector_engine::VectorMemData> clone_lease() const { return state_->clone_mem_data(); }
  bool is_inited() const { return state_->is_initialized(); }
  void set_inited() { state_->mark_initialized(); }
  void reset_index() { state_->reset_index(); }
  bool read_base() const { return state_->read_base(); }
  void set_read_base(bool value) { state_->set_read_base(value); }
  bool has_build_sq() const { return state_->quantized_built(); }
  void mark_build_sq() { state_->mark_quantized_built(); }
  SCN scn() const { return scn_from_raw(state_->snapshot_scn()); }
  void set_scn(const SCN &scn) { state_->set_snapshot_scn(scn.get_val_for_inner_table_field()); }
  SCN last_dml_scn() const { return scn_from_raw(state_->last_dml_scn()); }
  SCN last_read_scn() const { return scn_from_raw(state_->last_read_scn()); }
  void observe_dml(const SCN &scn) { state_->observe_dml(scn.get_val_for_inner_table_field()); }
  void observe_read(const SCN &scn) { state_->observe_read(scn.get_val_for_inner_table_field()); }
  bool has_unread_dml() const { return state_->has_unread_dml(); }
  void inherit_watermarks(const ObVectorIndexMemData *source)
  {
    state_->inherit_watermarks(*source->state_);
  }
  void set_vid_bound(ObVidBound other)
  {
    state_->update_vid_bound(other.min_vid_, other.max_vid_);
  }
  void get_read_bound_vid(int64_t &max_vid, int64_t &min_vid) const
  {
    state_->extend_read_bound(min_vid, max_vid);
  }
  ObCanSkip3rdAnd4thVecIndex get_can_skip() const
  {
    return static_cast<ObCanSkip3rdAnd4thVecIndex>(state_->read_path());
  }
  void set_can_skip(ObCanSkip3rdAnd4thVecIndex value)
  {
    state_->set_read_path(static_cast<uint8_t>(value));
  }
  void init_hnsw_sq() { state_->initialize_hnsw_sq(); }
  bool hnsw_sq_inited() const { return state_->hnsw_sq_initialized(); }
  int64_t hnsw_sq_count() const { return static_cast<int64_t>(state_->hnsw_sq_len()); }
  void clear_hnsw_sq() { state_->clear_hnsw_sq(); }
  auto hnsw_sq_vids() const { return state_->hnsw_sq_vids(); }
  auto hnsw_sq_vectors() const { return state_->hnsw_sq_vectors(); }
  auto hnsw_sq_extra_info() const { return state_->hnsw_sq_extra_info(); }
  int append_hnsw_sq(const int64_t *vids,
                     int64_t count,
                     const float *vectors,
                     int64_t dim,
                     const char *extra_info,
                     int64_t extra_info_size)
  {
    if (OB_ISNULL(vids) || OB_ISNULL(vectors) || count < 0 || dim <= 0 || extra_info_size < 0) {
      return OB_INVALID_ARGUMENT;
    }
    auto vid_slice = count == 0 ? rust::Slice<const int64_t>()
                                : rust::Slice<const int64_t>(vids, count);
    auto vector_slice = count == 0 ? rust::Slice<const float>()
                                   : rust::Slice<const float>(vectors, count * dim);
    auto extra_slice = extra_info == nullptr
                           ? rust::Slice<const uint8_t>()
                           : rust::Slice<const uint8_t>(
                                 reinterpret_cast<const uint8_t *>(extra_info), count * extra_info_size);
    auto status = state_->append_hnsw_sq(
        vid_slice, vector_slice, dim, extra_slice, extra_info_size);
    return status.code == vector_engine::Code::Ok ? OB_SUCCESS : OB_ALLOCATE_MEMORY_FAILED;
  }

  TCRWLock &mem_data_rwlock_;
  TCRWLock &bitmap_rwlock_;
  void *&index_;
  ObVectorIndexRoaringBitMap *&bitmap_;
  ObVsagMemContext *&mem_ctx_;

private:
  static SCN scn_from_raw(uint64_t value)
  {
    SCN scn;
    int ret = scn.convert_for_inner_table_field(value);
    if (OB_UNLIKELY(OB_SUCCESS != ret)) {
      OB_LOG_RET(WARN, ret, "invalid vector memdata SCN", K(value));
    }
    return scn;
  }

};

struct ObVectorIndexFollowerSyncStatic
{
public:
  ObVectorIndexFollowerSyncStatic()
    : incr_count_(0),
      vbitmap_count_(0),
      snap_count_(0),
      sync_count_(0),
      sync_fail_(0),
      idle_count_(0)
  {}
  void reset() {
    incr_count_ = 0;
    vbitmap_count_ = 0;
    snap_count_ = 0;
    sync_count_ = 0;
    sync_fail_ = 0;
    idle_count_ = 0;
  }
  TO_STRING_KV(K_(incr_count), K_(vbitmap_count), K_(snap_count),
               K_(sync_count), K_(sync_fail), K_(idle_count));
  int64_t incr_count_;
  int64_t vbitmap_count_;
  int64_t snap_count_;

  int64_t sync_count_;
  int64_t sync_fail_;
  int64_t idle_count_; // loops not receive sync
};

struct ObVectorIndexSharedTableInfo
{
  ObVectorIndexSharedTableInfo()
    : rowkey_vid_table_id_(OB_INVALID_ID),
      vid_rowkey_table_id_(OB_INVALID_ID),
      data_table_id_(OB_INVALID_ID),
      rowkey_vid_tablet_id_(),
      vid_rowkey_tablet_id_()
  {}
  bool is_valid()
  {
    return rowkey_vid_table_id_ != OB_INVALID_ID
           && vid_rowkey_table_id_ != OB_INVALID_ID
           && data_table_id_ != OB_INVALID_ID
           && rowkey_vid_tablet_id_.is_valid()
           && vid_rowkey_tablet_id_.is_valid();
  }

  TO_STRING_KV(K_(rowkey_vid_table_id),
               K_(vid_rowkey_table_id),
               K_(rowkey_vid_tablet_id),
               K_(vid_rowkey_tablet_id),
               K_(data_table_id));

  uint64_t rowkey_vid_table_id_;
  uint64_t vid_rowkey_table_id_;
  uint64_t data_table_id_;
  ObTabletID rowkey_vid_tablet_id_;
  ObTabletID vid_rowkey_tablet_id_;
};

struct ObVectorIndexAcquireCtx
{
  ObTabletID inc_tablet_id_;
  ObTabletID vbitmap_tablet_id_;
  ObTabletID snapshot_tablet_id_;
  ObTabletID data_tablet_id_;
  ObTabletID embedded_tablet_id_;

  TO_STRING_KV(K_(inc_tablet_id), K_(vbitmap_tablet_id), K_(snapshot_tablet_id), K_(data_tablet_id), K_(embedded_tablet_id));
};

class ObPluginVectorIndexAdaptor
{
public:
  friend class ObVsagMemContext;
  ObPluginVectorIndexAdaptor(common::ObIAllocator *allocator, lib::MemoryContext &entity);
  ~ObPluginVectorIndexAdaptor();

  int init(ObString init_str, int64_t dim, lib::MemoryContext &parent_mem_ctx, uint64_t *all_vsag_use_mem);
  // only used for background maintance handle aux table no.4 / 5 before get index aux table no.3
  int init(lib::MemoryContext &parent_mem_ctx, uint64_t *all_vsag_use_mem);
  int set_param(ObString init_str, int64_t dim);
  int get_index_type() { return type_; };
  
  // -- start for debugging
  void init_incr_tablet() {inc_tablet_id_ = ObTabletID(common::ObTabletID::MIN_VALID_TABLET_ID); }
  // -- end for debugging use

  bool is_snap_tablet_valid() { return snapshot_tablet_id_.is_valid(); }
  bool is_inc_tablet_valid() { return inc_tablet_id_.is_valid(); }
  bool is_vbitmap_tablet_valid() { return vbitmap_tablet_id_.is_valid(); }
  bool is_data_tablet_valid() { return data_tablet_id_.is_valid(); }
  bool is_embedded_tablet_valid() { return embedded_tablet_id_.is_valid(); }
  bool is_vid_rowkey_info_valid() { return rowkey_vid_table_id_ != OB_INVALID_ID && rowkey_vid_tablet_id_.is_valid(); }
  bool is_need_async_optimal() { return need_be_optimized_; }

  ObTabletID& get_inc_tablet_id() { return inc_tablet_id_; }
  ObTabletID& get_vbitmap_tablet_id() { return vbitmap_tablet_id_; }
  ObTabletID& get_snap_tablet_id() { return snapshot_tablet_id_; }
  ObTabletID& get_data_tablet_id() { return data_tablet_id_; }
  ObTabletID& get_embedded_tablet_id() { return embedded_tablet_id_; }
  ObTabletID& get_rowkey_vid_tablet_id() { return rowkey_vid_tablet_id_; }
  ObTabletID& get_vid_rowkey_tablet_id() { return vid_rowkey_tablet_id_; }

  ObVectorIndexMemData *get_incr_data() { return incr_data_; }
  ObVectorIndexMemData *get_snap_data_() { return snap_data_; }
  ObVectorIndexMemData *get_vbitmap_data() { return vbitmap_data_; }

  uint64_t get_inc_table_id() { return inc_table_id_; }
  uint64_t get_vbitmap_table_id() { return vbitmap_table_id_; }
  uint64_t get_snapshot_table_id() { return snapshot_table_id_; }
  uint64_t get_data_table_id() { return data_table_id_; }
  uint64_t get_embedded_table_id() { return embedded_table_id_; }
  uint64_t get_rowkey_vid_table_id() { return rowkey_vid_table_id_; }
  uint64_t get_vid_rowkey_table_id() { return vid_rowkey_table_id_; }
  void close_snap_data_rb_flag() {
    if (is_mem_data_init_atomic(VIRT_SNAP)) {
      snap_data_->set_read_base(false);
    }
  }

  int renew_single_snap_index(bool mem_saving_mode);
  int renew_snapdata_in_lock();
  int set_adaptor_ctx_flag(ObVectorQueryAdaptorResultContext *ctx);

  ObString &get_index_identity() { return index_identity_; };
  int set_index_identity(ObString &index_identity);

  bool is_valid() { return (is_inc_tablet_valid() || is_vbitmap_tablet_valid() || is_snap_tablet_valid()) && is_data_tablet_valid(); }
  bool is_complete();

  void inc_ref();
  bool dec_ref_and_check_release();
  void inc_idle() { idle_cnt_++; }
  void reset_idle() { idle_cnt_ = 0; }
  bool is_deprecated() { return idle_cnt_ > VEC_INDEX_ADAPTER_MAX_IDLE_COUNT; }
  int set_tablet_id(ObVectorIndexRecordType type, ObTabletID tablet_id);

  int set_table_id(ObVectorIndexRecordType type, uint64_t table_id);
  void set_vid_rowkey_info(ObVectorIndexSharedTableInfo &info);
  void set_data_table_id(ObVectorIndexSharedTableInfo &info);

  int merge_parital_index_adapter(ObPluginVectorIndexAdaptor *partial_index);

  int check_tablet_valid(ObVectorIndexRecordType type);

  int get_dim(int64_t &dim);
  int get_hnsw_param(ObVectorIndexParam *&param);
  int vsag_query_vids(float *vector,
                      const int64_t *vids,
                      int64_t count,
                      const float *&distance,
                      bool is_snap,
                      uint32_t sparse_byte_len = 0);
  void deallocate_query_distances(const float *distances, bool is_snap);
  int get_extra_info_by_ids(const int64_t *vids, int64_t count, char *extra_info_buf_ptr, bool is_snap);

  // for virtual table
  int fill_vector_index_info(ObVectorIndexInfo &info);

  const roaring::api::roaring64_bitmap_t *get_vbitmap_ibitmap();
  const roaring::api::roaring64_bitmap_t *get_vbitmap_dbitmap();

  void update_index_id_dml_scn(share::SCN &current_scn);
  void update_index_id_read_scn();
  int init_vbitmap_scn_after_snapshot_build(const share::SCN &snapshot_scn);
  bool is_pruned_read_index_id();
  void update_can_skip(ObCanSkip3rdAnd4thVecIndex can_skip);
  ObCanSkip3rdAnd4thVecIndex get_can_skip();

  // VSAG ADD
  int insert_rows(blocksstable::ObDatumRow *rows,
                  const int64_t vid_idx,
                  const int64_t type_idx,
                  const int64_t vector_idx,
                  const ObIArray<ObExtraIdxType>& extra_info_ids,
                  const int64_t row_count);
  // handle del type
  int handle_insert_incr_table_rows(blocksstable::ObDatumRow *rows,
                                    const int64_t vid_idx,
                                    const int64_t type_idx,
                                    int64_t row_count);
  // handle insert type and VSAG ADD
  int handle_insert_embedded_table_rows(blocksstable::ObDatumRow *rows,
                                        const int64_t vid_idx,
                                        const int64_t vector_idx,
                                        const ObIArray<ObExtraIdxType>& extra_info_id_types,
                                        int64_t row_count);
  int add_extra_valid_vid(ObVectorQueryAdaptorResultContext *ctx, int64_t vid);
  int add_extra_valid_vid_without_malloc_guard(ObVectorQueryAdaptorResultContext *ctx, int64_t vid);
  int add_snap_index(float *vectors, int64_t *vids, ObVecExtraInfoObj *extra_objs, int64_t extra_column_count, int num, uint32_t *lens = nullptr);
  // Query Processor first
  int check_delta_buffer_table_readnext_status(ObVectorQueryAdaptorResultContext *ctx,
                                               common::ObNewRowIterator *row_iter,
                                               SCN query_scn);
  int complete_delta_buffer_table_data(ObVectorQueryAdaptorResultContext *ctx);
  // Query Processor second
  int check_index_id_table_readnext_status(ObVectorQueryAdaptorResultContext *ctx,
                                           common::ObNewRowIterator *row_iter,
                                           SCN query_scn,
                                           bool is_async_mode = false);
  // Async mode only: no read_scn parsing, uses complete_index_mem_data_incremental / build_temp_bitmap
  int check_index_id_table_readnext_status_async(ObVectorQueryAdaptorResultContext *ctx,
                                                 common::ObNewRowIterator *row_iter,
                                                 SCN query_scn);
  int build_temp_bitmap_from_index_id_table(ObVectorQueryAdaptorResultContext *ctx,
                                            common::ObNewRowIterator *row_iter,
                                            SCN query_scn,
                                            blocksstable::ObDatumRow *first_row);
  // Query Processor third
  int check_snapshot_table_wait_status(ObVectorQueryAdaptorResultContext *ctx);

  int query_result(ObVectorQueryAdaptorResultContext *ctx,
                   ObVectorQueryConditions *query_cond,
                   ObVectorQueryVidIterator *&vids_iter);
  int deserialize_snap_data(ObVectorQueryConditions *query_cond, blocksstable::ObDatumRow *row);
  int query_next_result(ObVectorQueryAdaptorResultContext *ctx,
                        ObVectorQueryConditions *query_cond,
                        ObVectorQueryVidIterator *&vids_iter);

  uint64_t get_all_vsag_mem_used();
  int get_incr_vsag_mem_hold();
  int get_snap_vsag_mem_hold();
  ObIAllocator *get_allocator() { return allocator_; }

  void *get_algo_data() { return algo_data_; }

  bool check_if_complete_data(ObVectorQueryAdaptorResultContext *ctx);
  int complete_index_mem_data(SCN read_scn,
                              common::ObNewRowIterator *row_iter,
                              blocksstable::ObDatumRow *last_row,
                              ObArray<uint64_t> &i_vids,
                              ObVectorQueryAdaptorResultContext *ctx);
  int complete_index_mem_data_incremental(ObVectorQueryAdaptorResultContext *ctx,
                                         SCN query_scn,
                                         ObArray<uint64_t> &i_vids);
  // Background bitmap refresh uses the same table-scan code path as query-time refresh.
  int refresh_bitmap_background();
  int update_incr_bitmap(const int64_t *vids, int64_t count);
  int prepare_delta_mem_data(roaring::api::roaring64_bitmap_t *gene_bitmap,
                             ObArray<uint64_t> &i_vids,
                             ObVectorQueryAdaptorResultContext *ctx);
  int serialize(ObIAllocator *allocator, ObOStreamBuf::CbParam &cb_param, ObOStreamBuf::Callback &cb);
  int complete_delta_mem_data(roaring::api::roaring64_bitmap_t *gene_bitmap,
                              roaring::api::roaring64_bitmap_t *delta_bitmap,
                              ObIAllocator *allocator);

  int check_need_sync_to_follower_or_do_opt_task(bool &need_sync);

  void sync_finish() { follower_sync_statistics_.sync_count_++; }
  void sync_fail() { follower_sync_statistics_.sync_fail_++; }

  void inc_sync_idle_count() { follower_sync_statistics_.idle_count_++; }
  void reset_sync_idle_count() { follower_sync_statistics_.idle_count_ = 0;}
  int64_t get_sync_idle_count() { return follower_sync_statistics_.idle_count_; }

  int init_mem(ObVectorIndexMemData *&table_info);
  int init_mem_data(ObVectorIndexRecordType type, ObVectorIndexAlgorithmType enforce_type = VIAT_MAX);
  int init_snap_data_without_lock(ObVectorIndexAlgorithmType enforce_type = VIAT_MAX);
  int init_hnswsq_mem_data();
  int check_snap_hnswsq_index();
  int build_hnswsq_index(ObVectorIndexParam *param);
  bool is_mem_data_init_atomic(ObVectorIndexRecordType type);
  int try_init_mem_data(ObVectorIndexRecordType type, ObVectorIndexAlgorithmType enforce_type = VIAT_MAX) {
    int ret = OB_SUCCESS;
    if (!is_mem_data_init_atomic(type)) {
      ret = init_mem_data(type, enforce_type);
    }
    return ret;
  }
  int try_init_snap_data(ObVectorIndexAlgorithmType actual_type);

  ObAdapterCreateType &get_create_type() { return create_type_; };
  void set_create_type(ObAdapterCreateType type) { create_type_ = type; };
  ObVectorIndexAlgorithmType get_snap_index_type();
  OB_INLINE int64_t get_extra_column_count()
  {
    return extra_info_column_count_;
  }
  OB_INLINE void set_extra_column_count(int64_t extra_info_column_count)
  {
    extra_info_column_count_ = extra_info_column_count;
  }
  int get_extra_info_actual_size(int64_t &extra_info_actual_size);
  bool has_doing_vector_index_task()
  {
    common::ObSpinLockGuard ctx_guard(opt_task_lock_);
    bool bret = is_in_opt_task_;
    if (!bret) {
      is_in_opt_task_ = true;
    }
    return bret;
  }

  int check_if_need_optimize(ObVectorQueryAdaptorResultContext *ctx = nullptr);

  void vector_index_task_finish()
  {
    common::ObSpinLockGuard ctx_guard(opt_task_lock_);
    is_in_opt_task_ = false;  // multiple thread modify is_in_opt_task_
    need_be_optimized_ = false;   // single thread modify need_be_optimized_
  }

  void vector_embedding_task_finish()
  {
    common::ObSpinLockGuard ctx_guard(opt_task_lock_);
    is_in_opt_task_ = false;  // multiple thread modify is_in_opt_task_
  }

  ObString &get_snapshot_key_prefix() { return snapshot_key_prefix_; }
  int set_snapshot_key_prefix(const ObString &key_prefix);
  int set_snapshot_key_prefix(uint64_t tablet_id, uint64_t scn, uint64_t max_length);
  int copy_meta_info(ObPluginVectorIndexAdaptor &other);
  int inherit_index_id_watermarks_from(ObPluginVectorIndexAdaptor &other);

  void set_reload_finish(const bool value) { reload_finish_ = value; };
  bool get_reload_finish() { return reload_finish_; };
  int get_inc_index_row_cnt(int64_t &count);
  int get_snap_index_row_cnt(int64_t &count);
  common::RWLock& get_query_lock() { return query_lock_; }
  common::ObSpinLock& get_reload_lock() { return reload_lock_; }
  bool is_hybrid_index();
  ObString get_endpoint()
  {
    ObString result;
    ObVectorIndexParam *param = static_cast<ObVectorIndexParam*>(algo_data_);
    if (OB_NOT_NULL(param)) {
      result =  ObString(strlen(param->endpoint_), param->endpoint_);
    }
    return result;
  }
  bool check_need_embedding();
  int get_vid_bound(ObVidBound &bound);
  inline bool is_sparse_vector_index_type()
  {
    bool is_sparse;
    if (algo_data_ == nullptr) {
      is_sparse = false;
    } else {
      ObVectorIndexParam *param = static_cast<ObVectorIndexParam *>(algo_data_);
      is_sparse = param->type_ == VIAT_IPIVF ? true : false;
    }
    return is_sparse;
  }
  int parse_sparse_vector(char *data, int num, uint32_t *sparse_byte_lens, ObArenaAllocator *allocator, uint32_t **lens,
    uint32_t **dims, float **vals);

  bool validate_tablet_ids(const ObVectorIndexAcquireCtx& ctx) {
    bool is_valid = (inc_tablet_id_ == ctx.inc_tablet_id_
                    && vbitmap_tablet_id_ == ctx.vbitmap_tablet_id_
                    && snapshot_tablet_id_ == ctx.snapshot_tablet_id_
                    && data_tablet_id_ == ctx.data_tablet_id_);
    return is_hybrid_index() ? is_valid && (embedded_tablet_id_ == ctx.embedded_tablet_id_) : is_valid;
  }
  OB_INLINE bool get_is_need_vid()
  {
    return is_need_vid_;
  }
  OB_INLINE void set_is_need_vid(bool is_need_vid)
  {
    is_need_vid_ = is_need_vid;
  }
  TO_STRING_KV(K_(create_type), K_(type), KP_(algo_data),
              KP_(incr_data), KP_(snap_data), KP_(vbitmap_data),
              K_(data_tablet_id),K_(rowkey_vid_tablet_id), K_(vid_rowkey_tablet_id),
              K_(inc_tablet_id), K_(vbitmap_tablet_id), K_(snapshot_tablet_id), K_(embedded_tablet_id),
              K_(data_table_id), K_(rowkey_vid_table_id), K_(vid_rowkey_table_id),
              K_(inc_table_id),  K_(vbitmap_table_id), K_(snapshot_table_id), K_(embedded_table_id),
              K_(ref_cnt), K_(idle_cnt), KP_(allocator),
              K_(index_identity), K_(follower_sync_statistics),
              K_(mem_check_cnt), K_(is_mem_limited), K_(is_need_vid));

private:
  void *get_incr_index();
  void *get_snap_index();
  int add_datum_row_into_array(blocksstable::ObDatumRow *datum_row,
                               ObArray<uint64_t> &i_vids,
                               ObArray<uint64_t> &d_vids);
  bool check_if_complete_index(SCN read_scn);
  bool check_if_complete_delta(roaring::api::roaring64_bitmap_t *gene_bitmap, int64_t count);
  int write_into_delta_mem(ObVectorQueryAdaptorResultContext *ctx,
                           int count,
                           float *vectors,
                           uint64_t *vids,
                           ObVecExtraInfoObj *extra_objs,
                           int64_t extra_column_count,
                           ObVidBound vid_bound,
                           uint32_t *sparse_byte_lens = nullptr);
  int write_into_index_mem(int64_t dim, SCN read_scn, ObArray<uint64_t> &i_vids, ObArray<uint64_t> &d_vids);

  void output_bitmap(roaring::api::roaring64_bitmap_t *bitmap);
  int print_bitmap(roaring::api::roaring64_bitmap_t *bitmap);
  void print_sparse_vectors(uint32_t *lens, uint32_t *dims, float *vals, int64_t count);

  int merge_mem_data_(ObVectorIndexRecordType type,
                      ObPluginVectorIndexAdaptor *partial_idx_adpt,
                      ObVectorIndexMemData *&src_mem_data,
                      ObVectorIndexMemData *&dst_mem_data);
  int merge_and_generate_bitmap(ObVectorQueryAdaptorResultContext *ctx,
                                ObHnswBitmapFilter &iFilter,
                                ObHnswBitmapFilter &dFilter);

  int vsag_query_vids(ObVectorQueryAdaptorResultContext *ctx,
                      ObVectorQueryConditions *query_cond,
                      int64_t dim, float *query_vector,
                      ObVectorQueryVidIterator *&vids_iter);
  int get_current_scn(share::SCN &current_scn);

  int init_sparse_vector_type();
  void free_sparse_vector_type_mem();

  bool is_sync_index();

private:
  const double_t VEC_INDEX_OPTIMIZE_RATIO = 0.2;
  ObAdapterCreateType create_type_;
  ObVectorIndexAlgorithmType type_;
  void *algo_data_;
  ObVectorIndexMemData *incr_data_;
  ObVectorIndexMemData *snap_data_;
  ObVectorIndexMemData *vbitmap_data_;

  

  ObTabletID snapshot_tablet_id_;
  ObTabletID inc_tablet_id_;
  ObTabletID vbitmap_tablet_id_;
  ObTabletID data_tablet_id_;
  ObTabletID rowkey_vid_tablet_id_;
  ObTabletID vid_rowkey_tablet_id_;
  ObTabletID embedded_tablet_id_;

  uint64_t inc_table_id_;
  uint64_t vbitmap_table_id_;
  uint64_t snapshot_table_id_;
  uint64_t data_table_id_;
  uint64_t embedded_table_id_;
  uint64_t rowkey_vid_table_id_;
  uint64_t vid_rowkey_table_id_;

  int64_t ref_cnt_;
  int64_t idle_cnt_; // not merged cnt
  int64_t mem_check_cnt_;
  bool is_mem_limited_;
  uint64_t *all_vsag_use_mem_;
  ObIAllocator *allocator_; // allocator for alloc adapter self
  lib::MemoryContext &parent_mem_ctx_;
  ObString index_identity_; // identify multi indexes on one table & column, generate unique uint64 to save memory?

  // statistics for judging whether need sync follower
  ObVectorIndexFollowerSyncStatic follower_sync_statistics_;
  bool is_in_opt_task_;
  bool need_be_optimized_;
  int64_t extra_info_column_count_;
  ObString snapshot_key_prefix_; // name rule: TabletID_SCN
  common::ObSpinLock opt_task_lock_;
  common::ObSpinLock reload_lock_;  // lock for reload from table
  RWLock query_lock_;// lock for async task and query
  bool reload_finish_;
  ObCollectionMapType *sparse_vector_type_;

  // for vid opt
  bool is_need_vid_;
  int64_t last_embedding_time_;

  constexpr static uint32_t VEC_INDEX_INCR_DATA_SYNC_THRESHOLD = 100;
  constexpr static uint32_t VEC_INDEX_VBITMAP_SYNC_THRESHOLD = 100;
  constexpr static uint32_t VEC_INDEX_SNAP_DATA_SYNC_THRESHOLD = 1;
  constexpr static uint32_t VEC_INDEX_ADAPTER_MAX_IDLE_COUNT = 3;
  constexpr static uint32_t VEC_INDEX_HNSWSQ_BUILD_COUNT_THRESHOLD = 10000;
  constexpr static int64_t  VSAG_MAX_EF_SEARCH = 160000;
};

class ObPluginVectorIndexAdapterGuard
{
public:
  ObPluginVectorIndexAdapterGuard(ObPluginVectorIndexAdaptor *adapter = nullptr)
    : adapter_(adapter)
  {}
  ~ObPluginVectorIndexAdapterGuard()
  {
    if (adapter_owner_) {
      adapter_owner_.reset();
      adapter_ = nullptr;
    } else if (is_valid()) {
      if (adapter_->dec_ref_and_check_release()) {
        ObIAllocator *allocator = adapter_->get_allocator();
        if (OB_ISNULL(allocator)) {
          const int ret = OB_ERR_UNEXPECTED;
          OB_LOG(WARN, "null allocator", KPC(adapter_));
        } else {
          OB_LOG(INFO, "adatper released", KPC(adapter_), K(lbt()));
          adapter_->~ObPluginVectorIndexAdaptor();
          allocator->free(adapter_);
        }
      }
      adapter_ = nullptr;
    }
  }

  bool is_valid() { return adapter_ != nullptr; }
  ObPluginVectorIndexAdaptor* get_adatper() { return adapter_; }
  int set_adapter(ObPluginVectorIndexAdaptor *adapter)
  {
    int ret = OB_SUCCESS;
    if (is_valid()) {
      ret = OB_ERR_UNEXPECTED;
      OB_LOG(WARN, "vector index adapter guard can only set once", KPC(adapter_), KPC(adapter));
    } else {
      adapter_ = adapter;
      (void)adapter_->inc_ref();
    }
    return ret;
  }
  int set_owner(std::shared_ptr<vector_engine::VectorAdapterOwner> owner,
                ObPluginVectorIndexAdaptor *adapter)
  {
    int ret = OB_SUCCESS;
    if (is_valid() || !owner || OB_ISNULL(adapter)) {
      ret = OB_ERR_UNEXPECTED;
      OB_LOG(WARN, "invalid vector index adapter owner", KPC(adapter), KPC(adapter_));
    } else {
      adapter_owner_ = std::move(owner);
      adapter_ = adapter;
    }
    return ret;
  }
  TO_STRING_KV(KPC_(adapter));

private:
  std::shared_ptr<vector_engine::VectorAdapterOwner> adapter_owner_ = nullptr;
  ObPluginVectorIndexAdaptor *adapter_ = nullptr;
};

void free_hnswsq_array_data(ObVectorIndexMemData *&memdata, ObIAllocator *allocator);
void free_memdata_resource(ObVectorIndexRecordType type,
                           ObVectorIndexMemData *&memdata,
                           ObIAllocator *allocator);
int try_free_memdata_resource(ObVectorIndexRecordType type,
                              ObVectorIndexMemData *&memdata,
                              ObIAllocator *allocator);
};
};
#endif // OCEANBASE_QUERY_VECTOR_INDEX_ADAPTOR_H_
