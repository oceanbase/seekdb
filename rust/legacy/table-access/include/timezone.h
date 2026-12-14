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
#include <functional>
#include <utility>

namespace oceanbase::table_access
{
struct TimeZoneTransition;

class TimeZoneSink
{
public:
  explicit TimeZoneSink(std::function<int32_t(const TimeZoneTransition &)> consume)
      : consume_(std::move(consume)) {}
  int32_t consume(const TimeZoneTransition &record) const noexcept { return consume_(record); }

private:
  std::function<int32_t(const TimeZoneTransition &)> consume_;
};
} // namespace oceanbase::table_access
