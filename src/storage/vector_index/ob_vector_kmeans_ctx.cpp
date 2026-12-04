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

} // namespace

int ObKmeansExecutor::init(
    const int64_t lists,
    const int64_t samples_per_nlist,
    const int64_t dim,
    ObVectorIndexDistAlgorithm dist_algo,
    const int64_t pq_m_size,
    const uint64_t resource_group,
    const int64_t memory_limit,
    const int64_t max_threads)
{
  int ret = OB_SUCCESS;
  vector_engine::Status status{};
  if (is_inited_ || trainer_.has_value()) {
    ret = OB_INIT_TWICE;
  } else if (lists <= 0 || samples_per_nlist <= 0 || dim <= 0 || pq_m_size <= 0
             || dim % pq_m_size != 0 || dist_algo < VIDA_L2 || dist_algo >= VIDA_MAX
             || memory_limit < 0 || max_threads <= 0
             || lists > INT64_MAX / samples_per_nlist) {
    ret = OB_INVALID_ARGUMENT;
    SHARE_LOG(WARN, "invalid Rust trainer configuration", K(ret), K(lists),
              K(samples_per_nlist), K(dim), K(pq_m_size), K(memory_limit), K(max_threads));
  } else if (pq_m_size > 1
             && (lists > (1LL << 24) || (lists & (lists - 1)) != 0)) {
    ret = OB_INVALID_ARGUMENT;
    SHARE_LOG(WARN, "PQ center count must be a power of two up to 2^24", K(ret), K(lists));
  } else {
    auto trainer = [&]() {
      if (pq_m_size > 1) {
        uint32_t nbits = 0;
        while ((1LL << nbits) < lists) {
          ++nbits;
        }
        const vector_engine::PqTrainerConfig config = {
            resource_group, static_cast<size_t>(dim), static_cast<size_t>(pq_m_size), nbits,
            static_cast<size_t>(samples_per_nlist), static_cast<size_t>(max_threads),
            static_cast<uint64_t>(memory_limit), training_seed()};
        return vector_engine::new_pq_trainer(config, status);
      }
      const vector_engine::CenterTrainerConfig config = {
          resource_group, static_cast<size_t>(dim), static_cast<size_t>(lists),
          static_cast<size_t>(samples_per_nlist), to_rust_distance(dist_algo),
          static_cast<uint64_t>(memory_limit), training_seed()};
      return vector_engine::new_center_trainer(config, status);
    }();
    if (OB_FAIL(from_rust_status(status))) {
      SHARE_LOG(WARN, "failed to create Rust trainer", K(ret), K(dim), K(lists));
      return ret;
    }
    max_sample_count_ = lists * samples_per_nlist;
    sample_dim_ = dim;
    pq_m_size_ = pq_m_size;
    is_pq_ = pq_m_size > 1;
    trainer_.emplace(std::move(trainer));
    is_inited_ = true;
  }
  return ret;
}

int ObKmeansExecutor::append_sample_vector(float *vector)
{
  int ret = OB_SUCCESS;
  if (!is_inited_ || !trainer_.has_value()) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(vector)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ret = from_rust_status((**trainer_).append(
        rust::Slice<const float>(vector, static_cast<size_t>(sample_dim_))));
  }
  return ret;
}

int ObKmeansExecutor::build()
{
  return build_with_threads(1, nullptr);
}

int ObKmeansExecutor::build(storage::ObInsertMonitor *insert_monitor)
{
  return build_with_threads(1, insert_monitor);
}

int ObKmeansExecutor::build_with_threads(
    const int64_t thread_limit,
    storage::ObInsertMonitor *insert_monitor)
{
  int ret = OB_SUCCESS;
  if (!is_inited_ || !trainer_.has_value()) {
    ret = OB_NOT_INIT;
  } else if (thread_limit <= 0) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    if (OB_NOT_NULL(insert_monitor)) {
      if (OB_NOT_NULL(insert_monitor->vec_index_task_total_cnt_)) {
        (void)ATOMIC_AAF(insert_monitor->vec_index_task_total_cnt_, pq_m_size_);
      }
      if (OB_NOT_NULL(insert_monitor->vec_index_task_thread_pool_cnt_)) {
        (void)ATOMIC_SET(insert_monitor->vec_index_task_thread_pool_cnt_, thread_limit);
      }
    }
    ret = from_rust_status((**trainer_).build(static_cast<size_t>(thread_limit)));
    if (OB_SUCC(ret) && OB_NOT_NULL(insert_monitor)
        && OB_NOT_NULL(insert_monitor->vec_index_task_finish_cnt_)) {
      (void)ATOMIC_AAF(insert_monitor->vec_index_task_finish_cnt_, pq_m_size_);
    }
  }
  return ret;
}

void ObKmeansExecutor::cancel()
{
  if (trainer_.has_value()) {
    (**trainer_).cancel();
  }
}

bool ObKmeansExecutor::is_empty() const
{
  return !trainer_.has_value() || (**trainer_).is_empty();
}

int64_t ObKmeansExecutor::get_centers_count() const
{
  return trainer_.has_value() ? static_cast<int64_t>((**trainer_).center_count(0)) : 0;
}

int64_t ObKmeansExecutor::get_total_centers_count() const
{
  if (!trainer_.has_value()) {
    return 0;
  }
  const int64_t sets = static_cast<int64_t>((**trainer_).center_set_count());
  return sets * get_centers_count_per_kmeans();
}

int64_t ObKmeansExecutor::get_centers_count_per_kmeans() const
{
  return get_centers_count();
}

int64_t ObKmeansExecutor::get_centers_dim() const
{
  return trainer_.has_value() ? static_cast<int64_t>((**trainer_).center_dim(0)) : 0;
}

int ObKmeansExecutor::get_center(const int64_t pos, float *&center_vector) const
{
  int ret = OB_SUCCESS;
  const int64_t per_set = get_centers_count_per_kmeans();
  if (!is_inited_ || !trainer_.has_value()) {
    ret = OB_NOT_INIT;
  } else if (pos < 0 || pos >= get_total_centers_count() || per_set <= 0) {
    ret = OB_INDEX_OUT_OF_RANGE;
  } else {
    const size_t set_index = is_pq_ ? static_cast<size_t>(pos / per_set) : 0;
    const size_t center_index = static_cast<size_t>(is_pq_ ? pos % per_set : pos);
    const auto center = (**trainer_).center(set_index, center_index);
    if (center.empty()) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      center_vector = const_cast<float *>(center.data());
    }
  }
  return ret;
}

void ObIvfBuildHelper::reset()
{
  ObIAllocator *allocator = get_allocator();
  if (OB_NOT_NULL(allocator) && OB_NOT_NULL(ivf_build_mem_ctx_)) {
    ivf_build_mem_ctx_->~ObIvfMemContext();
    allocator->free(ivf_build_mem_ctx_);
    ivf_build_mem_ctx_ = nullptr;
  }
}

int ObIvfBuildHelper::init(
    ObString &init_str,
    lib::MemoryContext &parent_mem_ctx,
    uint64_t *all_vsag_use_mem)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(ObVectorIndexUtil::parser_params_from_string(
          init_str, ObVectorIndexType::VIT_IVF_INDEX, param_))) {
  } else if (OB_ISNULL(ivf_build_mem_ctx_ =
          OB_NEWx(ObIvfMemContext, get_allocator(), all_vsag_use_mem))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_FAIL(ivf_build_mem_ctx_->init(
          parent_mem_ctx, all_vsag_use_mem, ObIvfMemContext::IVF_BUILD_LABEL))) {
    get_allocator()->free(ivf_build_mem_ctx_);
    ivf_build_mem_ctx_ = nullptr;
  } else {
    const int64_t mem_used = ivf_build_mem_ctx_->get_all_vsag_use_mem_byte() >> 20;
    SHARE_LOG(INFO, "initialized IVF build helper", K(mem_used));
  }
  return ret;
}

int ObIvfBuildHelper::init_ctx(int64_t dim)
{
  int ret = OB_SUCCESS;
  lib::ObMutexGuard guard(lock_);
  if (is_inited_) {
    SHARE_LOG(INFO, "init ctx already inited", K(ret), K(dim), K(param_));
  } else if (first_ret_code_ != OB_SUCCESS) {
    ret = first_ret_code_;
    SHARE_LOG(WARN, "init failed before", K(ret), K(dim), K(param_));
  } else if (OB_FAIL(init_kmeans_ctx(dim))) {
  } else {
    is_inited_ = true;
  }
  first_ret_code_ = ret;
  return ret;
}

void ObIvfBuildHelper::inc_ref()
{
  ATOMIC_INC(&ref_cnt_);
  OB_LOG(DEBUG, "inc ref count", K(ref_cnt_), KP(this), KPC(this), K(lbt()));
}

bool ObIvfBuildHelper::dec_ref_and_check_release()
{
  const int64_t ref_count = ATOMIC_SAF(&ref_cnt_, 1);
  OB_LOG(DEBUG, "dec ref count", K(ref_count), KP(this), KPC(this), K(lbt()));
  return ref_count == 0;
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

ObIvfFlatBuildHelper::~ObIvfFlatBuildHelper()
{
  if (OB_NOT_NULL(executor_) && OB_NOT_NULL(ivf_build_mem_ctx_)) {
    executor_->~ObSingleKmeansExecutor();
    ivf_build_mem_ctx_->Deallocate(executor_);
    executor_ = nullptr;
  }
}

int ObIvfFlatBuildHelper::init_kmeans_ctx(const int64_t dim)
{
  int ret = OB_SUCCESS;
  void *tmp_buf = nullptr;
  int64_t memory_limit = 0;
  if (OB_NOT_NULL(executor_)) {
  } else if (param_.nlist_ <= 0 || param_.sample_per_nlist_ <= 0 || dim <= 0
             || param_.dist_algorithm_ < VIDA_L2 || param_.dist_algorithm_ >= VIDA_MAX) {
    ret = OB_INVALID_ARGUMENT;
    SHARE_LOG(WARN, "invalid argument", K(ret), K(dim), K(param_));
  } else if (OB_ISNULL(ivf_build_mem_ctx_)) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(tmp_buf = ivf_build_mem_ctx_->Allocate(sizeof(ObSingleKmeansExecutor)))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_FALSE_IT(executor_ = new (tmp_buf) ObSingleKmeansExecutor())) {
  } else if (OB_FAIL(ObPluginVectorIndexHelper::get_vector_memory_limit_size(memory_limit))) {
  } else if (OB_FAIL(executor_->init(param_.nlist_, param_.sample_per_nlist_, dim,
          param_.dist_algorithm_, 1,
          reinterpret_cast<uintptr_t>(ivf_build_mem_ctx_->get_all_vsag_use_mem()),
          memory_limit, 1))) {
  } else {
    is_inited_ = true;
  }
  first_ret_code_ = ret;
  return ret;
}

int ObIvfSq8BuildHelper::update(const float *vector, int64_t dim)
{
  int ret = OB_SUCCESS;
  if (!is_inited_ || !trainer_.has_value()) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(vector) || dim != dim_) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ret = from_rust_status((**trainer_).append(
        rust::Slice<const float>(vector, static_cast<size_t>(dim))));
  }
  return ret;
}

int ObIvfSq8BuildHelper::build()
{
  int ret = OB_SUCCESS;
  if (!is_inited_ || !trainer_.has_value()) {
    ret = OB_NOT_INIT;
  } else {
    ret = from_rust_status((**trainer_).build(1));
  }
  return ret;
}

int ObIvfSq8BuildHelper::get_result(int row_pos, float *&vector) const
{
  int ret = OB_SUCCESS;
  if (!is_inited_ || !trainer_.has_value()) {
    ret = OB_NOT_INIT;
  } else if (row_pos < 0 || row_pos >= ObIvfConstant::SQ8_META_ROW_COUNT) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const auto values = (**trainer_).sq8_metadata(static_cast<size_t>(row_pos));
    if (values.size() != static_cast<size_t>(dim_)) {
      ret = OB_STATE_NOT_MATCH;
    } else {
      vector = const_cast<float *>(values.data());
    }
  }
  return ret;
}

int ObIvfSq8BuildHelper::init_kmeans_ctx(const int64_t vec_dim)
{
  int ret = OB_SUCCESS;
  vector_engine::Status status{};
  int64_t memory_limit = 0;
  if (vec_dim <= 0) {
    ret = OB_INVALID_ARGUMENT;
  } else if (trainer_.has_value()) {
    ret = OB_INIT_TWICE;
  } else if (OB_ISNULL(ivf_build_mem_ctx_)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(ObPluginVectorIndexHelper::get_vector_memory_limit_size(memory_limit))) {
  } else {
    auto trainer = vector_engine::new_sq8_trainer(
        reinterpret_cast<uintptr_t>(ivf_build_mem_ctx_->get_all_vsag_use_mem()),
        static_cast<size_t>(vec_dim), static_cast<uint64_t>(memory_limit), status);
    if (OB_FAIL(from_rust_status(status))) {
      SHARE_LOG(WARN, "failed to create Rust SQ8 trainer", K(ret), K(vec_dim));
    } else {
      dim_ = vec_dim;
      trainer_.emplace(std::move(trainer));
      is_inited_ = true;
    }
  }
  first_ret_code_ = ret;
  return ret;
}

ObIvfPqBuildHelper::~ObIvfPqBuildHelper()
{
  if (OB_NOT_NULL(executor_) && OB_NOT_NULL(ivf_build_mem_ctx_)) {
    executor_->~ObMultiKmeansExecutor();
    ivf_build_mem_ctx_->Deallocate(executor_);
    executor_ = nullptr;
  }
}

int64_t ObIvfPqBuildHelper::max_thread_count() const
{
  constexpr float THREAD_FACTOR = 0.6;
  return OB_MAX(static_cast<int64_t>(server_cpu_count() * THREAD_FACTOR), 1L);
}

int ObIvfPqBuildHelper::init_kmeans_ctx(const int64_t dim)
{
  int ret = OB_SUCCESS;
  void *tmp_buf = nullptr;
  int64_t pqnlist = 0;
  int64_t memory_limit = 0;
  if (OB_NOT_NULL(executor_)) {
  } else if (param_.nbits_ <= 0 || param_.nbits_ > 24 || param_.sample_per_nlist_ <= 0
             || dim <= 0 || param_.dist_algorithm_ < VIDA_L2
             || param_.dist_algorithm_ >= VIDA_MAX || param_.m_ <= 0 || dim % param_.m_ != 0) {
    ret = OB_INVALID_ARGUMENT;
    SHARE_LOG(WARN, "invalid argument", K(ret), K(dim), K(param_));
  } else if (OB_FALSE_IT(pqnlist = 1LL << param_.nbits_)) {
  } else if (OB_ISNULL(ivf_build_mem_ctx_)) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(tmp_buf = ivf_build_mem_ctx_->Allocate(sizeof(ObMultiKmeansExecutor)))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_FALSE_IT(executor_ = new (tmp_buf) ObMultiKmeansExecutor())) {
  } else if (OB_FAIL(ObPluginVectorIndexHelper::get_vector_memory_limit_size(memory_limit))) {
  } else if (OB_FAIL(executor_->init(pqnlist, param_.sample_per_nlist_, dim,
          param_.dist_algorithm_, param_.m_,
          reinterpret_cast<uintptr_t>(ivf_build_mem_ctx_->get_all_vsag_use_mem()),
          memory_limit, max_thread_count()))) {
  } else {
    is_inited_ = true;
  }
  first_ret_code_ = ret;
  return ret;
}

int ObIvfPqBuildHelper::build(
    const common::ObTableID &table_id,
    const common::ObTabletID &tablet_id,
    storage::ObInsertMonitor *insert_monitor)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(executor_)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    LOG_INFO("start Rust PQ training", K(table_id), K(tablet_id));
    const int64_t threads = can_use_parallel() ? max_thread_count() : 1;
    ret = executor_->build_with_threads(threads, insert_monitor);
  }
  return ret;
}

bool ObIvfPqBuildHelper::can_use_parallel()
{
  int ret = OB_SUCCESS;
  bool res = false;
  const int64_t max_threads = max_thread_count();
  uint64_t parallel_need_max_mem = 0;
  int64_t vector_free_mem = 0;
  if (OB_ISNULL(executor_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(ObVectorIndexUtil::estimate_ivf_pq_kmeans_memory(
          executor_->get_max_sample_count(), param_, max_threads, parallel_need_max_mem))) {
  } else {
    vector_free_mem = get_free_vector_mem_size();
    res = vector_free_mem > 0
        && static_cast<uint64_t>(vector_free_mem) > parallel_need_max_mem;
  }
  LOG_INFO("can use parallel", K(ret), K(res), K(max_threads),
           K(parallel_need_max_mem), K(vector_free_mem));
  return res;
}

} // namespace share
} // namespace oceanbase
