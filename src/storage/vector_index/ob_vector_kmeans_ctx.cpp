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
#include "storage/vector_index/ob_vector_kmeans_ctx.h"
#include "query/vector/ob_vector_query_result.h"
#include "share/rc/ob_server_runtime.h"
#include "storage/ddl/ob_direct_load_struct.h"

namespace oceanbase {
using namespace common;
namespace share {
namespace {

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
    default: return OB_ERR_UNEXPECTED;
  }
}

vector_engine::BridgeDistance to_rust_distance(const ObVectorIndexDistAlgorithm algorithm)
{
  switch (algorithm) {
    case VIDA_IP: return vector_engine::BridgeDistance::InnerProduct;
    case VIDA_COS: return vector_engine::BridgeDistance::Cosine;
    case VIDA_L2:
    default: return vector_engine::BridgeDistance::L2;
  }
}

uint64_t training_seed()
{
  return static_cast<uint64_t>(ObRandom::rand(0, INT64_MAX));
}

int64_t max_thread_count()
{
  constexpr float THREAD_FACTOR = 0.6;
  return OB_MAX(static_cast<int64_t>(server_cpu_count() * THREAD_FACTOR), 1L);
}

} // namespace

void ObIvfBuildHelper::reset()
{
  if (OB_NOT_NULL(allocator_) && OB_NOT_NULL(ivf_build_mem_ctx_)) {
    ivf_build_mem_ctx_->~ObIvfMemContext();
    allocator_->free(ivf_build_mem_ctx_);
    ivf_build_mem_ctx_ = nullptr;
  }
}

int ObIvfBuildHelper::init(
    const schema::ObIndexType index_type,
    ObString &init_str,
    lib::MemoryContext &parent_mem_ctx,
    uint64_t *all_vsag_use_mem)
{
  int ret = OB_SUCCESS;
  ObVectorIndexParam param;
  int64_t memory_limit = 0;
  vector_engine::BuildHelperKind kind = vector_engine::BuildHelperKind::Flat;
  if (INDEX_TYPE_VEC_IVFFLAT_CENTROID_LOCAL == index_type) {
    kind = vector_engine::BuildHelperKind::Flat;
  } else if (INDEX_TYPE_VEC_IVFSQ8_META_LOCAL == index_type) {
    kind = vector_engine::BuildHelperKind::Sq8;
  } else if (INDEX_TYPE_VEC_IVFPQ_PQ_CENTROID_LOCAL == index_type) {
    kind = vector_engine::BuildHelperKind::Pq;
  } else {
    ret = OB_NOT_SUPPORTED;
  }
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(ObVectorIndexUtil::parser_params_from_string(
          init_str, ObVectorIndexType::VIT_IVF_INDEX, param))) {
  } else if (OB_FAIL(ObPluginVectorIndexHelper::get_vector_memory_limit_size(memory_limit))) {
  } else if (OB_ISNULL(ivf_build_mem_ctx_ =
          OB_NEWx(ObIvfMemContext, allocator_, all_vsag_use_mem))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_FAIL(ivf_build_mem_ctx_->init(
          parent_mem_ctx, all_vsag_use_mem, ObIvfMemContext::IVF_BUILD_LABEL))) {
    allocator_->free(ivf_build_mem_ctx_);
    ivf_build_mem_ctx_ = nullptr;
  } else {
    const int64_t threads = vector_engine::BuildHelperKind::Pq == kind ? max_thread_count() : 1;
    uint64_t parallel_memory_required = 0;
    const int64_t lists = vector_engine::BuildHelperKind::Pq == kind && param.nbits_ > 0
        ? 1LL << param.nbits_ : param.nlist_;
    if (vector_engine::BuildHelperKind::Pq == kind) {
      if (param.nbits_ <= 0 || param.nbits_ > 24 || param.m_ <= 0
          || param.sample_per_nlist_ <= 0 || lists > INT64_MAX / param.sample_per_nlist_) {
        ret = OB_INVALID_ARGUMENT;
      } else if (OB_FAIL(ObVectorIndexUtil::estimate_ivf_pq_kmeans_memory(
              static_cast<uint64_t>(lists * param.sample_per_nlist_),
              param, threads, parallel_memory_required))) {
      }
    }
    if (OB_SUCC(ret)) {
      const vector_engine::BuildHelperConfig config = {
          kind,
          reinterpret_cast<uintptr_t>(ivf_build_mem_ctx_->get_all_vsag_use_mem()),
          static_cast<size_t>(OB_MAX(lists, 0)),
          static_cast<size_t>(OB_MAX(param.sample_per_nlist_, 0)),
          to_rust_distance(param.dist_algorithm_),
          static_cast<size_t>(OB_MAX(param.m_, 1)),
          static_cast<uint32_t>(OB_MAX(param.nbits_, 0)),
          static_cast<size_t>(threads),
          static_cast<uint64_t>(memory_limit),
          parallel_memory_required,
          training_seed()};
      ret = from_rust_status(vector_engine::configure_build_helper(*state_, config));
    }
    const int64_t mem_used = ivf_build_mem_ctx_->get_all_vsag_use_mem_byte() >> 20;
    SHARE_LOG(INFO, "initialized IVF build helper", K(ret), K(mem_used));
  }
  return ret;
}

int ObIvfBuildHelper::init_ctx(const int64_t dim)
{
  int ret = OB_SUCCESS;
  if (dim <= 0) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ret = from_rust_status(vector_engine::initialize_build_helper(
        *state_, static_cast<size_t>(dim)));
  }
  return ret;
}

int64_t ObIvfBuildHelper::get_free_vector_mem_size()
{
  int ret = OB_SUCCESS;
  int64_t free_vector_mem_size = 0;
  int64_t memory_limit_size = 0;
  int64_t curr_used = 0;
  if (OB_ISNULL(ivf_build_mem_ctx_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FALSE_IT(curr_used = ivf_build_mem_ctx_->get_all_vsag_use_mem_byte())) {
  } else if (OB_FAIL(ObPluginVectorIndexHelper::get_vector_memory_limit_size(memory_limit_size))) {
  } else if (memory_limit_size > curr_used) {
    free_vector_mem_size = memory_limit_size - curr_used;
  }
  LOG_INFO("free vector mem limit size.", K(ret), K(free_vector_mem_size),
           K(memory_limit_size), K(curr_used));
  return free_vector_mem_size;
}

int ObIvfBuildHelper::append_sample_vector(const float *vector, const int64_t dim)
{
  int ret = OB_SUCCESS;
  if (!state_->initialized()) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(vector) || dim <= 0) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ret = from_rust_status(vector_engine::append_build_helper(
        *state_, rust::Slice<const float>(vector, static_cast<size_t>(dim))));
  }
  return ret;
}

int ObIvfBuildHelper::build()
{
  const ObTableID table_id = 0;
  const ObTabletID tablet_id;
  return build(table_id, tablet_id, nullptr);
}

int ObIvfBuildHelper::build(
    const ObTableID &table_id,
    const ObTabletID &tablet_id,
    storage::ObInsertMonitor *insert_monitor)
{
  int ret = OB_SUCCESS;
  if (!state_->initialized()) {
    ret = OB_NOT_INIT;
  } else {
    const size_t threads = state_->select_thread_limit(
        static_cast<uint64_t>(OB_MAX(get_free_vector_mem_size(), 0)));
    if (OB_NOT_NULL(insert_monitor)) {
      if (OB_NOT_NULL(insert_monitor->vec_index_task_total_cnt_)) {
        (void)ATOMIC_AAF(insert_monitor->vec_index_task_total_cnt_, state_->task_count());
      }
      if (OB_NOT_NULL(insert_monitor->vec_index_task_thread_pool_cnt_)) {
        (void)ATOMIC_SET(insert_monitor->vec_index_task_thread_pool_cnt_, threads);
      }
    }
    LOG_INFO("start Rust IVF training", K(table_id), K(tablet_id), K(threads));
    ret = from_rust_status(vector_engine::build_build_helper(*state_, threads));
    if (OB_SUCC(ret) && OB_NOT_NULL(insert_monitor)
        && OB_NOT_NULL(insert_monitor->vec_index_task_finish_cnt_)) {
      (void)ATOMIC_AAF(insert_monitor->vec_index_task_finish_cnt_, state_->task_count());
    }
  }
  return ret;
}

void ObIvfBuildHelper::cancel()
{
  state_->cancel();
}

bool ObIvfBuildHelper::is_empty() const
{
  return state_->is_empty();
}

int64_t ObIvfBuildHelper::get_centers_count() const
{
  return static_cast<int64_t>(state_->center_count());
}

int64_t ObIvfBuildHelper::get_total_centers_count() const
{
  return static_cast<int64_t>(state_->total_center_count());
}

int64_t ObIvfBuildHelper::get_centers_count_per_kmeans() const
{
  return get_centers_count();
}

int64_t ObIvfBuildHelper::get_centers_dim() const
{
  return static_cast<int64_t>(state_->center_dim());
}

int ObIvfBuildHelper::get_center(const int64_t pos, float *&center_vector) const
{
  int ret = OB_SUCCESS;
  if (!state_->initialized()) {
    ret = OB_NOT_INIT;
  } else if (pos < 0 || pos >= get_total_centers_count()) {
    ret = OB_INDEX_OUT_OF_RANGE;
  } else {
    const auto center = vector_engine::build_helper_center(*state_, static_cast<size_t>(pos));
    if (center.empty()) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      center_vector = const_cast<float *>(center.data());
    }
  }
  return ret;
}

int ObIvfBuildHelper::get_result(const int row_pos, float *&vector) const
{
  int ret = OB_SUCCESS;
  if (!state_->initialized()) {
    ret = OB_NOT_INIT;
  } else if (row_pos < 0 || row_pos >= ObIvfConstant::SQ8_META_ROW_COUNT) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const auto values = vector_engine::build_helper_sq8_metadata(
        *state_, static_cast<size_t>(row_pos));
    if (values.size() != state_->dim()) {
      ret = OB_STATE_NOT_MATCH;
    } else {
      vector = const_cast<float *>(values.data());
    }
  }
  return ret;
}

} // namespace share
} // namespace oceanbase
