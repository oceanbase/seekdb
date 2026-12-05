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
struct DdlTaskRecord;

class DdlTaskSink
{
public:
  explicit DdlTaskSink(std::function<int32_t(const DdlTaskRecord &)> consume)
      : consume_(std::move(consume)) {}
  int32_t consume(const DdlTaskRecord &record) const noexcept { return consume_(record); }

private:
  std::function<int32_t(const DdlTaskRecord &)> consume_;
};

class DdlTaskAction
{
public:
  explicit DdlTaskAction(std::function<int32_t()> recover) : recover_(std::move(recover)) {}
  int32_t recover() const noexcept { return recover_(); }

private:
  std::function<int32_t()> recover_;
};
} // namespace oceanbase::table_access
