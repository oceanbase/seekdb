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

namespace oceanbase::rootserver { class ObBootstrap; }
namespace oceanbase::share { struct DdlJournalVersions; }

namespace oceanbase::table_access
{

struct RuntimeVariableInputs;
struct BootstrapVariableRow;

// Borrows the legacy system-catalog backend for one startup. Destruction joins
// any tablet creator before freeing its inputs, including on an error.
class CatalogBootstrap
{
public:
  CatalogBootstrap(rootserver::ObBootstrap &bootstrap, share::DdlJournalVersions &journal) noexcept;
  ~CatalogBootstrap();
  bool valid() const noexcept;

  int32_t read_catalog_version(int64_t &version) noexcept;
  int32_t create_core_tablets() noexcept;
  int32_t enter_catalog_bootstrap() noexcept;
  int32_t seed_global_catalog() noexcept;
  int32_t prepare_system_definitions() noexcept;
  int32_t publish_system_definitions() noexcept;
  int32_t start_system_tablets() noexcept;
  int32_t load_system_definitions() noexcept;
  int32_t join_system_tablets() noexcept;
  RuntimeVariableInputs runtime_variable_inputs() const noexcept;
  int32_t seed_runtime_catalog(rust::Slice<const BootstrapVariableRow> variables) noexcept;
  int32_t refresh_system_catalog() noexcept;

private:
  struct State;
  std::unique_ptr<State> state_;
};

} // namespace oceanbase::table_access
