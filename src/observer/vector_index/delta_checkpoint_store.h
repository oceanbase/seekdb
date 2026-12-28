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

#include <cstdint>

namespace oceanbase
{
namespace common
{
class ObIAllocator;
class ObString;
}
namespace share
{
class ObPluginVectorIndexAdaptor;
class SCN;
}
namespace observer
{

struct DeltaCheckpointKey
{
  uint64_t index_id_ = 0;
  uint64_t tablet_id_ = 0;
  int64_t base_version_ = 0; // Zero identifies the initial empty base.
  uint64_t fingerprint_ = 0;
};

class DeltaCheckpointStore
{
public:
  static constexpr int64_t MAX_BLOB_SIZE = 64L << 20;

  static bool is_delta_key(const common::ObString &key);
  static bool has_candidate(share::ObPluginVectorIndexAdaptor &adapter, share::SCN read_scn,
                            const DeltaCheckpointKey &key);
  static int publish(share::ObPluginVectorIndexAdaptor &adapter, const DeltaCheckpointKey &key,
                     int64_t generation, const common::ObString &blob);

  // Pass INT64_MAX for the latest generation. A damaged candidate still returns its
  // generation so the caller can retry with that exclusive upper bound.
  static int load(share::ObPluginVectorIndexAdaptor &adapter, share::SCN read_scn,
                  const DeltaCheckpointKey &key, int64_t before_generation,
                  common::ObIAllocator &allocator, common::ObString &blob, int64_t &generation);
};

} // namespace observer
} // namespace oceanbase
