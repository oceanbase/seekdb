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

#ifndef OCEANBASE_LIB_GEO_OB_S2ADAPTER_
#define OCEANBASE_LIB_GEO_OB_S2ADAPTER_


// Core-only builds retain the MBR storage container without including S2 in
// storage/SQL translation units. Byte encoding stays here in the host; MBR
// predicates and covering dispatch to leased GIS plugin services. Storage and
// query admission gates remain closed until the complete index path is ready.
#include <cmath>
#include <cstdio>
#include <memory>
#include "lib/container/ob_vector.h"
#include "lib/ob_errno.h"
#include "share/geo/ob_spatial_mbr.h"

namespace oceanbase {
namespace common {

struct ObSrsBoundsItem;
typedef common::ObVector<uint64_t> ObS2Cellids;
struct SpatialIndexState;

class ObS2Adapter final
{
public:
  ObS2Adapter(ObIAllocator *, bool, bool = false);
  ObS2Adapter(ObIAllocator *, bool, double);
  ~ObS2Adapter();
  static int64_t get_child_of_cellid(uint64_t, uint64_t &start, uint64_t &end);
  int64_t get_ancestors(uint64_t, ObS2Cellids &);
  int64_t init(const ObString &, const ObSrsBoundsItem * = NULL);
  int64_t get_cellids(ObS2Cellids &, bool);
  int64_t get_cellids_and_unrepeated_ancestors(ObS2Cellids &, ObS2Cellids &);
  int64_t get_inner_cover_cellids(ObS2Cellids &);
  int64_t get_mbr(ObSpatialMBR &);
private:
  ObIAllocator *allocator_;
  bool is_geog_;
  bool query_window_;
  bool need_buffer_;
  double distance_;
  std::unique_ptr<SpatialIndexState> state_;
  DISALLOW_COPY_AND_ASSIGN(ObS2Adapter);
};

} // namespace common
} // namespace oceanbase


#endif // OCEANBASE_LIB_OB_S2ADAPTER_
