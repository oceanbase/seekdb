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

class ObIvfBuildHelper
{
public:
  explicit ObIvfBuildHelper(common::ObIAllocator *allocator)
  : allocator_(allocator),
    ivf_build_mem_ctx_(nullptr),
    state_(vector_engine::new_vector_build_helper())
  {}
  ~ObIvfBuildHelper() { reset(); }
  void reset();
  int init(const schema::ObIndexType index_type,
           ObString &init_str,
           lib::MemoryContext &parent_mem_ctx,
           uint64_t *all_vsag_use_mem);
  int init_ctx(int64_t dim);
  ObIAllocator *get_allocator() { return allocator_; }
  int append_sample_vector(const float *vector, int64_t dim);
  int build();
  int build(const common::ObTableID &table_id,
            const common::ObTabletID &tablet_id,
            storage::ObInsertMonitor *insert_monitor);
  void cancel();
  bool is_empty() const;
  int64_t get_centers_count() const;
  int64_t get_total_centers_count() const;
  int64_t get_centers_count_per_kmeans() const;
  int64_t get_centers_dim() const;
  int get_center(int64_t pos, float *&center_vector) const;
  int get_result(int row_pos, float *&vector) const;
  TO_STRING_KV(KP_(allocator), KP_(ivf_build_mem_ctx));

private:
  int64_t get_free_vector_mem_size();

  common::ObIAllocator *allocator_;
  ObIvfMemContext *ivf_build_mem_ctx_;
  rust::Box<vector_engine::VectorBuildHelper> state_;
};

class ObIvfBuildHelperGuard
{
public:
  ObIvfBuildHelperGuard() = default;
  ObIvfBuildHelperGuard(ObIvfBuildHelperGuard &&) = default;
  ObIvfBuildHelperGuard &operator=(ObIvfBuildHelperGuard &&) = default;
  ObIvfBuildHelperGuard(const ObIvfBuildHelperGuard &) = delete;
  ObIvfBuildHelperGuard &operator=(const ObIvfBuildHelperGuard &) = delete;
  ~ObIvfBuildHelperGuard()
  {
    helper_lease_.reset();
    helper_ = nullptr;
  }

  bool is_valid() { return helper_ != nullptr; }
  ObIvfBuildHelper* get_helper() { return helper_; }
  int set_lease(rust::Box<vector_engine::VectorBuildHelperLease> lease)
  {
    int ret = OB_SUCCESS;
    ObIvfBuildHelper *helper = reinterpret_cast<ObIvfBuildHelper *>(lease->helper());
    if (is_valid() || OB_ISNULL(helper)) {
      ret = OB_ERR_UNEXPECTED;
      OB_LOG(WARN, "invalid vector index build helper lease", KPC(helper_), KPC(helper));
    } else {
      helper_lease_.emplace(std::move(lease));
      helper_ = helper;
    }
    return ret;
  }
  TO_STRING_KV(KP_(helper), KPC_(helper));

private:
  std::optional<rust::Box<vector_engine::VectorBuildHelperLease>> helper_lease_;
  ObIvfBuildHelper *helper_ = nullptr;
};

}  // namespace share
}  // namespace oceanbase

#endif
