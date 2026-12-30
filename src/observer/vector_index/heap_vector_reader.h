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

#pragma once
#include "query/vector/ob_vector_index_adaptor.h"

namespace oceanbase
{
namespace share
{
class IHeapVectorConsumer
{
public:
  virtual ~IHeapVectorConsumer() = default;
  virtual int check_status() const = 0;
  virtual int consume(uint64_t vid, const common::ObString &vector) = 0;
};

int read_heap_vectors(ObPluginVectorIndexAdaptor &adapter, common::ObIAllocator &allocator,
                      SCN target_scn, ObVectorQueryAdaptorResultContext &ctx,
                      IHeapVectorConsumer &consumer, int64_t *null_vector_count = nullptr);
} // namespace share
} // namespace oceanbase
