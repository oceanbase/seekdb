// Copyright (c) 2026 OceanBase.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

#pragma once

#include "query/vector/ob_vector_index_adaptor.h"
#include "rust/vector_engine.h"

namespace oceanbase {
namespace share {

class ObVectorIndexAdapterSnapshot {
public:
  explicit ObVectorIndexAdapterSnapshot(
      rust::Box<vector_engine::VectorAdapterSnapshot> snapshot)
      : snapshot_(std::move(snapshot))
  {}
  ObVectorIndexAdapterSnapshot(ObVectorIndexAdapterSnapshot &&) = default;
  ObVectorIndexAdapterSnapshot(const ObVectorIndexAdapterSnapshot &) = delete;
  ObVectorIndexAdapterSnapshot &operator=(const ObVectorIndexAdapterSnapshot &) = delete;

  int64_t size() const { return static_cast<int64_t>(snapshot_->len()); }
  bool empty() const { return size() == 0; }
  ObTabletID tablet_id(int64_t index) const
  {
    return ObTabletID(snapshot_->tablet_id(index));
  }

  int get(int64_t index,
          ObTabletID &tablet_id,
          ObPluginVectorIndexAdapterGuard &guard) const
  {
    int ret = OB_SUCCESS;
    std::shared_ptr<vector_engine::VectorAdapterOwner> owner = snapshot_->get(index);
    if (!owner || OB_ISNULL(owner->get())) {
      ret = OB_ERR_UNEXPECTED;
      OB_LOG(WARN, "invalid vector index adapter snapshot entry", K(index));
    } else {
      ObPluginVectorIndexAdaptor *adapter = owner->get();
      tablet_id = ObTabletID(snapshot_->tablet_id(index));
      ret = guard.set_owner(std::move(owner), adapter);
    }
    return ret;
  }

private:
  rust::Box<vector_engine::VectorAdapterSnapshot> snapshot_;
};

}
}
