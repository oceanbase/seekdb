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

namespace oceanbase::rootserver { class ObDDLScheduler; }
namespace oceanbase::share::schema { class ObMultiVersionSchemaService; }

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

// The synchronous bridge to the published schema cache and existing task executor.
class DdlRecoveryTarget
{
public:
  DdlRecoveryTarget(rootserver::ObDDLScheduler &scheduler,
                    share::schema::ObMultiVersionSchemaService &schema_service)
      : scheduler_(scheduler), schema_service_(schema_service) {}

  bool write_enabled() const noexcept;
  int32_t published_version(int64_t &version) const noexcept;
  int32_t validate(const DdlTaskRecord &record) const noexcept;
  int32_t dispatch(const DdlTaskRecord &record) const noexcept;

private:
  rootserver::ObDDLScheduler &scheduler_;
  share::schema::ObMultiVersionSchemaService &schema_service_;
};
} // namespace oceanbase::table_access
