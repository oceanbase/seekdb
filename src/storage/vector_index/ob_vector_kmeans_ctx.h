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

#ifndef SRC_SHARE_VECTOR_INDEX_OB_VECTOR_KMEANS_CTX_H
#define SRC_SHARE_VECTOR_INDEX_OB_VECTOR_KMEANS_CTX_H

#include <optional>

#include "lib/allocator/page_arena.h"
#include "query/vector/ob_vector_index_util.h"
#include "rust/vector_engine.h"
#include "storage/allocator/ob_vector_allocator.h"

namespace oceanbase {
namespace storage
{
struct ObInsertMonitor;
}
namespace share {

// Transitional host adapter. Sampling, training, scheduling and result storage
// belong to the Rust engine; this class only translates OceanBase status codes.
class ObKmeansExecutor
{
public:
  ObKmeansExecutor()
    : is_inited_(false), is_pq_(false), max_sample_count_(0), sample_dim_(0), pq_m_size_(1), trainer_()
  {}

  int init(const int64_t lists,
           const int64_t samples_per_nlist,
           const int64_t dim,
           ObVectorIndexDistAlgorithm dist_algo,
           const int64_t pq_m_size,
           const uint64_t resource_group,
           const int64_t memory_limit,
           const int64_t max_threads);
  int append_sample_vector(float *vector);
  int build();
  int build(storage::ObInsertMonitor *insert_monitor);
  int build_with_threads(const int64_t thread_limit, storage::ObInsertMonitor *insert_monitor);
  void cancel();

  int64_t get_max_sample_count() const { return max_sample_count_; }
  bool is_empty() const;
  int64_t get_centers_count() const;
  int64_t get_total_centers_count() const;
  int64_t get_centers_count_per_kmeans() const;
  int64_t get_centers_dim() const;
  int get_center(const int64_t pos, float *&center_vector) const;

  VIRTUAL_TO_STRING_KV(K_(is_inited), K_(is_pq), K_(max_sample_count), K_(sample_dim), K_(pq_m_size));

private:
  bool is_inited_;
  bool is_pq_;
  int64_t max_sample_count_;
  int64_t sample_dim_;
  int64_t pq_m_size_;
  std::optional<rust::Box<vector_engine::TrainerHandle>> trainer_;

private:
  DISALLOW_COPY_AND_ASSIGN(ObKmeansExecutor);
};

using ObSingleKmeansExecutor = ObKmeansExecutor;
using ObMultiKmeansExecutor = ObKmeansExecutor;

class ObIvfBuildHelper
{
public:
  explicit ObIvfBuildHelper(common::ObIAllocator *allocator)
  : is_inited_(false),
    ref_cnt_(0),
    allocator_(allocator),
    param_(),
    first_ret_code_(OB_SUCCESS),
    ivf_build_mem_ctx_(nullptr)
  {}
  virtual ~ObIvfBuildHelper() { reset(); }
  void reset();
  virtual int init(ObString &init_str, lib::MemoryContext &parent_mem_ctx, uint64_t* all_vsag_use_mem);
  int init_ctx(int64_t dim);
  virtual int init_kmeans_ctx(int64_t dim) = 0;
  ObIAllocator *get_allocator() { return allocator_; }

  void inc_ref();
  bool dec_ref_and_check_release();
  int64_t get_free_vector_mem_size();
  OB_INLINE const ObVectorIndexParam &get_param() const { return param_; }
  VIRTUAL_TO_STRING_KV(K_(ref_cnt), KP_(allocator), K_(param), K_(first_ret_code));

protected:
  bool is_inited_;
  int64_t ref_cnt_;
  common::ObIAllocator *allocator_;
  lib::ObMutex lock_;
  ObVectorIndexParam param_;
  int first_ret_code_;
  ObIvfMemContext *ivf_build_mem_ctx_;
};

class ObIvfFlatBuildHelper : public ObIvfBuildHelper
{
public:
  explicit ObIvfFlatBuildHelper(common::ObIAllocator *allocator)
  : ObIvfBuildHelper(allocator), executor_(nullptr)
  {}
  virtual ~ObIvfFlatBuildHelper();
  virtual int init_kmeans_ctx(const int64_t dim) override;
  ObSingleKmeansExecutor *get_kmeans_ctx() { return executor_; }

  TO_STRING_KV(K_(ref_cnt), KP_(allocator), KP_(executor), K_(param), KPC_(executor));
private:
  ObSingleKmeansExecutor *executor_;
};

class ObIvfSq8BuildHelper : public ObIvfBuildHelper
{
public:
  explicit ObIvfSq8BuildHelper(common::ObIAllocator *allocator)
  : ObIvfBuildHelper(allocator), dim_(0), trainer_()
  {}
  virtual ~ObIvfSq8BuildHelper() = default;
  virtual int init_kmeans_ctx(const int64_t dim) override;
  int update(const float *vector, int64_t dim);
  int build();
  int get_result(int row_pos, float *&vector) const;

  TO_STRING_KV(K_(dim));
private:
  int64_t dim_;
  std::optional<rust::Box<vector_engine::TrainerHandle>> trainer_;
};

class ObIvfPqBuildHelper : public ObIvfBuildHelper
{
public:
  explicit ObIvfPqBuildHelper(common::ObIAllocator *allocator)
  : ObIvfBuildHelper(allocator), executor_(nullptr)
  {}
  virtual ~ObIvfPqBuildHelper();
  virtual int init_kmeans_ctx(const int64_t dim) override;
  bool can_use_parallel();
  ObMultiKmeansExecutor *get_kmeans_ctx() { return executor_; }
  int build(const common::ObTableID &table_id,
            const common::ObTabletID &tablet_id,
            storage::ObInsertMonitor *insert_monitor);

  TO_STRING_KV(K_(ref_cnt), KP_(allocator), KP_(executor), K_(param));
private:
  int64_t max_thread_count() const;

private:
  ObMultiKmeansExecutor *executor_;
};

class ObIvfBuildHelperGuard
{
public:
  ObIvfBuildHelperGuard(ObIvfBuildHelper *helper = nullptr)
    : helper_(helper)
  {}
  ~ObIvfBuildHelperGuard()
  {
    if (is_valid()) {
      if (helper_->dec_ref_and_check_release()) {
        ObIAllocator *allocator = helper_->get_allocator();
        if (OB_ISNULL(allocator)) {
          const int ret = OB_ERR_UNEXPECTED;
          OB_LOG(WARN, "null allocator", KPC(helper_));
        } else {
          OB_LOG(INFO, "build helper released", KPC(helper_), K(lbt()));
          helper_->~ObIvfBuildHelper();
          allocator->free(helper_);
        }
      }
      helper_ = nullptr;
    }
  }

  bool is_valid() { return helper_ != nullptr; }
  ObIvfBuildHelper* get_helper() { return helper_; }
  int set_helper(ObIvfBuildHelper *helper)
  {
    int ret = OB_SUCCESS;
    if (is_valid()) {
      ret = OB_ERR_UNEXPECTED;
      OB_LOG(WARN, "vector index build helper guard can only set once", KPC(helper_), KPC(helper));
    } else {
      helper_ = helper;
      (void)helper_->inc_ref();
    }
    return ret;
  }
  TO_STRING_KV(KP_(helper), KPC_(helper));

private:
  ObIvfBuildHelper *helper_;
};

}  // namespace share
}  // namespace oceanbase

#endif
