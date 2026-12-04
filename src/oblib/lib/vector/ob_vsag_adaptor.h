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

#ifndef OB_VSAG_ADAPTOR_H
#define OB_VSAG_ADAPTOR_H

#include <stdint.h>

namespace oceanbase {
namespace common {
namespace obvsag {

typedef void* VectorIndexPtr;

enum IndexType {
  INVALID_INDEX_TYPE = -1,
  HNSW_TYPE = 0,
  HNSW_SQ_TYPE = 1,
  HNSW_BQ_TYPE = 5,
  HGRAPH_TYPE = 6,
  IPIVF_TYPE = 8,
  MAX_INDEX_TYPE
};

enum QuantizationType {
  FP32 = 0,
  SQ8 = 1,
  MAX_TYPE
};

struct CreateIndexParam
{
  IndexType index_type_ = INVALID_INDEX_TYPE;
  const char *dtype_ = nullptr;
  const char *metric_ = nullptr;
  int dim_ = 0;
  int max_degree_ = 0;
  int ef_construction_ = 0;
  int ef_search_ = 0;
  int extra_info_size_ = 0;
  int16_t refine_type_ = 0;
  int16_t bq_bits_query_ = 32;
  bool bq_use_fht_ = false;
  bool use_reorder_ = false;
  float doc_prune_ratio_ = 0.0f;
  int window_size_ = 0;
  void *allocator_ = nullptr;
  bool is_sparse_ = false;
};

class FilterInterface {
public:
  virtual ~FilterInterface() = default;
  virtual bool test(int64_t id) = 0;
  virtual bool test(const char* data) = 0;
};

} // namespace obvsag
} // namespace common
} // namespace oceanbase
#endif
