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

#include "query/vector/ob_vector_index_cache.h"
#include <inttypes.h>
#include "query/vector/ob_vector_query_result.h"

namespace oceanbase
{
using namespace sql;
using namespace common;
namespace share
{
namespace
{

int from_rust_status(const vector_engine::Status status)
{
  switch (status.code) {
    case vector_engine::Code::Ok: return OB_SUCCESS;
    case vector_engine::Code::InvalidConfiguration:
    case vector_engine::Code::DimensionMismatch:
    case vector_engine::Code::EmptySamples: return OB_INVALID_ARGUMENT;
    case vector_engine::Code::OutOfMemory: return OB_ALLOCATE_MEMORY_FAILED;
    case vector_engine::Code::Cancelled: return OB_CANCELED;
    case vector_engine::Code::NotBuilt: return OB_NOT_INIT;
    case vector_engine::Code::InvalidState:
    case vector_engine::Code::IndexOutOfBounds: return OB_ERR_UNEXPECTED;
  }
  return OB_ERR_UNEXPECTED;
}

} // namespace

ObIvfCacheMgrGuard::~ObIvfCacheMgrGuard()
{
  if (is_valid()) {
    if (cache_mgr_->dec_ref_and_check_release()) {
      ObIAllocator &allocator = cache_mgr_->get_self_allocator();
      LOG_INFO("ivf cache mgr released", KPC(cache_mgr_), K(lbt()));
      cache_mgr_->~ObIvfCacheMgr();
      allocator.free(cache_mgr_);
    }
    cache_mgr_ = nullptr;
  }
}

int ObIvfCacheMgrGuard::set_cache_mgr(ObIvfCacheMgr *cache_mgr)
{
  int ret = OB_SUCCESS;
  if (is_valid()) {
    ret = OB_ERR_UNEXPECTED;
    LOG_WARN("vector index cache_mgr guard can only set once", KPC(cache_mgr_), KPC(cache_mgr));
  } else {
    cache_mgr_ = cache_mgr;
    cache_mgr_->inc_ref();
  }
  return ret;
}

void ObIvfCacheMgr::reset()
{
  ref_cnt_ = 0;
  is_inited_ = false;
  cache_mgr_key_.reset();
  vec_param_.reset();
  FOREACH(iter, cache_objs_) { release_cache_obj(iter->second); }
}

ObIvfCacheMgr::~ObIvfCacheMgr()
{
  reset();
}

int ObIvfCacheMgr::init(lib::MemoryContext &parent_mem_ctx,
                        const ObVectorIndexParam &vec_index_param, const ObIvfCacheMgrKey &key,
                        int64_t dim, int64_t table_id, uint64_t* all_vsag_use_mem)
{
  int ret = OB_SUCCESS;
  ObMemAttr attr("IvfCacheCtx");
  UNUSED(parent_mem_ctx);
  if (!key.is_valid() || dim <= 0 || OB_ISNULL(all_vsag_use_mem)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(cache_objs_.create(DEFAULT_IVF_CACHE_HASH_SIZE, attr, attr))) {
    reset();
  } else {
    vec_param_ = vec_index_param;
    vec_param_.dim_ = dim;
    cache_mgr_key_ = key;
    table_id_ = table_id;
    all_vsag_use_mem_ = all_vsag_use_mem;
    is_inited_ = true;
  }
  return ret;
}

void ObIvfCacheMgr::inc_ref()
{
  ATOMIC_INC(&ref_cnt_);
}

bool ObIvfCacheMgr::dec_ref_and_check_release()
{
  return ATOMIC_SAF(&ref_cnt_, 1) == 0;
}

void ObIvfCacheMgr::release_cache_obj(ObIvfCentCache *&cache_obj)
{
  if (OB_NOT_NULL(cache_obj)) {
    cache_obj->~ObIvfCentCache();
    self_allocator_.free(cache_obj);
    cache_obj = nullptr;
  }
}

int ObIvfCacheMgr::create_cache_obj(const IvfCacheKey &key, ObIvfCentCache *&cache_obj)
{
  int ret = OB_SUCCESS;
  int64_t memory_limit = 0;
  if (!key.is_centroid_cache() && !key.is_pq_precompute_table()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_ISNULL(cache_obj = OB_NEWx(ObIvfCentCache, &self_allocator_, self_allocator_))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_FAIL(ObPluginVectorIndexHelper::get_vector_memory_limit_size(memory_limit))) {
  } else if (OB_FAIL(cache_obj->init(key, vec_param_, all_vsag_use_mem_, memory_limit))) {
  }
  if (OB_FAIL(ret) && OB_NOT_NULL(cache_obj)) {
    release_cache_obj(cache_obj);
  }
  return ret;
}

int ObIvfCacheMgr::fill_cache_info(ObVectorIndexInfo &info)
{
  int ret = OB_SUCCESS;
  int64_t pos = 0;
  info.rowkey_vid_tablet_id_ = cache_mgr_key_.id();
  info.rowkey_vid_table_id_ = table_id_;
  ObCStringHelper helper;
  if (OB_FAIL(databuff_printf(info.statistics_, sizeof(info.statistics_), pos,
                              "actual_memory_used=%" PRId64 ";", get_actual_memory_used()))) {
  } else if (OB_FAIL(databuff_printf(info.statistics_, sizeof(info.statistics_), pos,
                                     "ref_cnt=%" PRId64 ";", ref_cnt_))) {
  } else if (OB_FAIL(databuff_printf(info.statistics_, sizeof(info.statistics_), pos,
                                     "is_inited=%d;", is_inited_))) {
  } else if (OB_FAIL(databuff_printf(info.statistics_, sizeof(info.statistics_), pos,
                                     "index_param=%s;", helper.convert(vec_param_)))) {
  } else if (OB_FAIL(databuff_printf(info.statistics_, sizeof(info.statistics_), pos, "["))) {
  }
  FOREACH_X(iter, cache_objs_, OB_SUCC(ret))
  {
    const IvfCacheType cache_type = iter->first.type_;
    ObIvfCentCache *cache = iter->second;
    if (OB_FAIL(databuff_printf(info.statistics_, sizeof(info.statistics_), pos,
                                "{cache_type=%d;", cache_type))) {
    } else if (OB_FAIL(databuff_printf(info.statistics_, sizeof(info.statistics_), pos,
                                       "capacity=%" PRId64 ";", cache->get_capacity()))) {
    } else if (OB_FAIL(databuff_printf(info.statistics_, sizeof(info.statistics_), pos,
                                       "cent_vec_dim=%" PRId64 ";", cache->vector_dim()))) {
    } else if (OB_FAIL(databuff_printf(info.statistics_, sizeof(info.statistics_), pos,
                                       "count=%" PRId64 ";", cache->get_count()))) {
    } else if (OB_FAIL(databuff_printf(info.statistics_, sizeof(info.statistics_), pos,
                                       "nlist=%" PRId64 ";} ", cache->lists()))) {
    }
  }
  if (OB_SUCC(ret)) {
    ret = databuff_printf(info.statistics_, sizeof(info.statistics_), pos, "]");
  }
  return ret;
}

int64_t ObIvfCacheMgr::get_actual_memory_used()
{
  int64_t used = 0;
  FOREACH(iter, cache_objs_) { used += iter->second->get_actual_memory_used(); }
  return used;
}

int64_t ObIvfCacheMgr::get_memory_hold()
{
  int64_t hold = 0;
  FOREACH(iter, cache_objs_) { hold += iter->second->get_memory_hold(); }
  return hold;
}

int ObIvfCentCache::init(const IvfCacheKey &key, const ObVectorIndexParam &param,
                         uint64_t *resource_group, int64_t memory_limit)
{
  int ret = OB_SUCCESS;
  vector_engine::BridgeCacheKind kind = vector_engine::BridgeCacheKind::Centroid;
  if (cache_.has_value()) {
    ret = OB_INIT_TWICE;
  } else if (OB_ISNULL(resource_group) || param.dim_ <= 0 || param.nlist_ <= 0
             || (key.type_ != IvfCacheType::IVF_CENTROID_CACHE
                 && (param.m_ <= 0 || param.nbits_ < 0))) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    switch (key.type_) {
      case IvfCacheType::IVF_CENTROID_CACHE:
        kind = vector_engine::BridgeCacheKind::Centroid;
        break;
      case IvfCacheType::IVF_PQ_CENTROID_CACHE:
        kind = vector_engine::BridgeCacheKind::PqCentroid;
        break;
      case IvfCacheType::IVF_PQ_PRECOMPUTE_TABLE_CACHE:
        kind = vector_engine::BridgeCacheKind::PqPrecomputeTable;
        break;
      default:
        ret = OB_INVALID_ARGUMENT;
        break;
    }
  }
  if (OB_SUCC(ret)) {
    vector_engine::Status status{};
    const vector_engine::IvfCacheConfig config = {
      reinterpret_cast<uintptr_t>(resource_group),
      memory_limit > 0 ? static_cast<uint64_t>(memory_limit) : 0,
      sizeof(ObIvfCentCache),
      kind,
      static_cast<size_t>(param.nlist_),
      static_cast<size_t>(param.dim_),
      static_cast<size_t>(param.m_),
      static_cast<uint32_t>(param.nbits_)
    };
    auto cache = vector_engine::new_ivf_cache(config, status);
    if (OB_FAIL(from_rust_status(status))) {
      LOG_WARN("failed to create Rust IVF cache", K(ret), K(key), K(param));
    } else {
      cache_.emplace(std::move(cache));
    }
  }
  return ret;
}

IvfCacheStatus ObIvfCentCache::cache_status() const
{
  if (!cache_.has_value()) {
    return IvfCacheStatus::IVF_CACHE_IDLE;
  }
  switch ((**cache_).cache_status()) {
    case 1: return IvfCacheStatus::IVF_CACHE_WRITING;
    case 2: return IvfCacheStatus::IVF_CACHE_COMPLETED;
    default: return IvfCacheStatus::IVF_CACHE_IDLE;
  }
}

int64_t ObIvfCentCache::vector_dim() const
{
  return cache_.has_value() ? (**cache_).vector_dim() : 0;
}

int64_t ObIvfCentCache::lists() const
{
  return cache_.has_value() ? (**cache_).lists() : 0;
}

float *ObIvfCentCache::get_centroids()
{
  if (!cache_.has_value()) {
    return nullptr;
  }
  const auto values = (**cache_).values();
  return values.empty() ? nullptr : const_cast<float *>(values.data());
}

int64_t ObIvfCentCache::get_actual_memory_used()
{
  return cache_.has_value() ? (**cache_).memory_used() : 0;
}

void ObIvfCentCache::reuse()
{
  if (cache_.has_value()) {
    (**cache_).reuse();
  }
}

int ObIvfCentCache::write_centroid_with_real_idx(const int64_t real_idx, const float *centroid,
                                                 const int64_t length)
{
  int ret = OB_SUCCESS;
  if (!cache_.has_value()) {
    ret = OB_NOT_INIT;
  } else if (real_idx < 0 || OB_ISNULL(centroid) || length < 0 || length % sizeof(float) != 0) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const rust::Slice<const float> values(centroid, length / sizeof(float));
    ret = from_rust_status((**cache_).write(real_idx, values));
  }
  return ret;
}

int ObIvfCentCache::write_pq_centroid(int64_t m_idx, const int64_t center_idx,
                                      const float *centroid, const int64_t length)
{
  int ret = OB_SUCCESS;
  const int64_t nlist = lists();
  if (m_idx <= 0 || center_idx <= 0 || nlist <= 0
      || m_idx - 1 > (INT64_MAX - (center_idx - 1)) / nlist) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ret = write_centroid_with_real_idx((m_idx - 1) * nlist + center_idx - 1, centroid, length);
  }
  return ret;
}

int ObIvfCentCache::write_centroid(const int64_t center_idx, const float *centroid,
                                   const int64_t length)
{
  return center_idx <= 0 ? OB_INVALID_ARGUMENT
                         : write_centroid_with_real_idx(center_idx - 1, centroid, length);
}

int ObIvfCentCache::inner_read_centroid(int64_t centroid_idx, float *&centroid_vec,
                                        bool deep_copy, ObIAllocator *allocator)
{
  int ret = OB_SUCCESS;
  if (!cache_.has_value()) {
    ret = OB_NOT_INIT;
  } else if (centroid_idx < 0) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const auto values = (**cache_).centroid(centroid_idx);
    if (values.empty()) {
      ret = is_completed() ? OB_INVALID_ARGUMENT : OB_ERR_UNEXPECTED;
    } else if (deep_copy) {
      const int64_t bytes = values.size() * sizeof(float);
      if (OB_ISNULL(allocator)) {
        ret = OB_ERR_NULL_VALUE;
      } else if (OB_ISNULL(centroid_vec = static_cast<float *>(allocator->alloc(bytes)))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else {
        MEMCPY(centroid_vec, values.data(), bytes);
      }
    } else {
      centroid_vec = const_cast<float *>(values.data());
    }
  }
  return ret;
}

int ObIvfCentCache::read_pq_centroid(int64_t m_idx, int64_t centroid_idx, float *&centroid_vec,
                                     bool deep_copy, ObIAllocator *allocator)
{
  int ret = OB_SUCCESS;
  const int64_t nlist = lists();
  if (m_idx <= 0 || centroid_idx <= 0 || nlist <= 0
      || m_idx - 1 > (INT64_MAX - (centroid_idx - 1)) / nlist) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ret = inner_read_centroid((m_idx - 1) * nlist + centroid_idx - 1,
                              centroid_vec, deep_copy, allocator);
  }
  return ret;
}

int ObIvfCentCache::read_centroid(int64_t centroid_idx, float *&centroid_vec,
                                  bool deep_copy, ObIAllocator *allocator)
{
  return centroid_idx <= 0 ? OB_INVALID_ARGUMENT
                           : inner_read_centroid(centroid_idx - 1, centroid_vec, deep_copy, allocator);
}

bool ObIvfAuxTableInfo::is_valid() const
{
  bool is_valid = false;
  if (type_ == VIAT_IVF_FLAT || type_ == VIAT_IVF_SQ8) {
    is_valid = centroid_table_id_ != OB_INVALID_ID && data_table_id_ != OB_INVALID_ID
               && !centroid_tablet_ids_.empty();
    for (int i = 0; is_valid && i < centroid_tablet_ids_.count(); ++i) {
      is_valid = centroid_tablet_ids_[i].is_valid();
    }
  } else if (type_ == VIAT_IVF_PQ) {
    is_valid = centroid_table_id_ != OB_INVALID_ID && pq_centroid_table_id_ != OB_INVALID_ID
               && data_table_id_ != OB_INVALID_ID
               && centroid_tablet_ids_.count() == pq_centroid_tablet_ids_.count()
               && !centroid_tablet_ids_.empty();
    for (int i = 0; is_valid && i < centroid_tablet_ids_.count(); ++i) {
      is_valid = centroid_tablet_ids_[i].is_valid() && pq_centroid_tablet_ids_[i].is_valid();
    }
  }
  return is_valid;
}

void ObIvfAuxTableInfo::reset()
{
  centroid_table_id_ = OB_INVALID_ID;
  pq_centroid_table_id_ = OB_INVALID_ID;
  data_table_id_ = OB_INVALID_ID;
  centroid_tablet_ids_.reset();
  pq_centroid_tablet_ids_.reset();
  type_ = ObVectorIndexAlgorithmType::VIAT_MAX;
}

int ObIvfAuxTableInfo::copy_ith_tablet(int64_t idx, ObIvfAuxTableInfo &dst) const
{
  int ret = OB_SUCCESS;
  if (idx < 0 || idx >= count()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    dst.centroid_table_id_ = this->centroid_table_id_;
    dst.centroid_tablet_ids_.push_back(this->centroid_tablet_ids_[idx]);
    dst.data_table_id_ = this->data_table_id_;
    dst.type_ = this->type_;
    if (dst.type_ == ObVectorIndexAlgorithmType::VIAT_IVF_PQ) {
      dst.pq_centroid_table_id_ = this->pq_centroid_table_id_;
      dst.pq_centroid_tablet_ids_.push_back(this->pq_centroid_tablet_ids_[idx]);
    }
  }
  return ret;
}

} // namespace share
} // namespace oceanbase
