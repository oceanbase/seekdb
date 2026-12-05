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

#include <memory>
#include "rust/cxx.h"

namespace oceanbase::table_access
{
class EngineStatement;
}

namespace oceanbase::sql::binding
{
struct NativePointLayout;

class NativeScanRow
{
public:
  ~NativeScanRow();
  int64_t key() const noexcept;
  bool payload_is_null() const noexcept;
  rust::Slice<const uint8_t> payload() const noexcept;

private:
  friend class PointAccess;
  struct State;
  explicit NativeScanRow(std::unique_ptr<State> state) noexcept;
  std::unique_ptr<State> state_;
};

int32_t insert_native_point(table_access::EngineStatement &statement, uint64_t table_id, int64_t catalog_version,
    int64_t table_version, uint64_t tablet_id, const NativePointLayout &layout,
    int64_t key, bool has_payload, rust::Slice<const uint8_t> payload) noexcept;
int32_t update_native_point(table_access::EngineStatement &statement, uint64_t table_id, int64_t catalog_version,
    int64_t table_version, uint64_t tablet_id, const NativePointLayout &layout,
    int64_t key, bool has_payload, rust::Slice<const uint8_t> payload, int64_t &matched, bool &changed) noexcept;
std::unique_ptr<NativeScanRow> get_native_point(table_access::EngineStatement &statement, uint64_t table_id,
    int64_t catalog_version, int64_t table_version, uint64_t tablet_id, const NativePointLayout &layout,
    int64_t key, int32_t &code) noexcept;
} // namespace oceanbase::sql::binding
