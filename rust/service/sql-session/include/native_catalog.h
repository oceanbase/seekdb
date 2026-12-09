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

#include <cstdint>
#include <memory>

#include "rust/cxx.h"

namespace oceanbase::sql::binding
{

// The most recent installed physical schema generation.
int32_t physical_schema_version(int64_t &version) noexcept;

class TimeZoneSnapshot
{
public:
  ~TimeZoneSnapshot();
  int32_t offset_at(int64_t seconds, bool from_utc, int32_t &offset) const noexcept;

private:
  struct State;
  explicit TimeZoneSnapshot(std::unique_ptr<State> state) noexcept;
  friend std::unique_ptr<TimeZoneSnapshot> snapshot_time_zone(
      rust::Slice<const uint8_t>, bool, int32_t &) noexcept;
  std::unique_ptr<State> state_;
};

std::unique_ptr<TimeZoneSnapshot> snapshot_time_zone(
    rust::Slice<const uint8_t> name, bool refresh, int32_t &code) noexcept;

} // namespace oceanbase::sql::binding
