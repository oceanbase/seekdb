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
#include <memory>
#include <utility>
#include "rust/cxx.h"

namespace oceanbase::rootserver { class ObBootstrap; }
namespace oceanbase::share { struct DdlJournalVersions; }

namespace oceanbase::table_access
{

struct BootstrapVariableRow;
struct BuiltinDefinition;
struct BootstrapRowGroup;
struct BuiltinHistoryField;
struct BuiltinColumnDefaultFacts;
struct BuiltinColumnDefaults;
struct WriteField;

int32_t check_bootstrap_catalog_batch() noexcept;

// Synchronous operations borrowed from the runtime catalog transaction owner.
class RuntimeCatalogStorage
{
public:
  RuntimeCatalogStorage(std::function<int(int64_t &)> next_revision,
      std::function<int()> seed_freeze, std::function<int()> seed_merge)
    : next_revision_(std::move(next_revision)), seed_freeze_(std::move(seed_freeze)),
      seed_merge_(std::move(seed_merge)) {}

  int32_t next_revision(int64_t &version) const noexcept { return next_revision_(version); }
  int32_t seed_freeze() const noexcept { return seed_freeze_(); }
  int32_t seed_merge() const noexcept { return seed_merge_(); }

private:
  std::function<int(int64_t &)> next_revision_;
  std::function<int()> seed_freeze_;
  std::function<int()> seed_merge_;
};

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
  int32_t build_system_definitions(rust::Vec<BuiltinDefinition> &definitions) noexcept;
  int32_t apply_system_definition_versions(rust::Slice<const BuiltinDefinition> definitions) noexcept;
  int32_t publish_system_definitions() noexcept;
  int32_t start_system_tablets() noexcept;
  int32_t load_system_definitions() noexcept;
  int32_t system_column_default_facts(rust::Vec<BuiltinColumnDefaultFacts> &defaults) const noexcept;
  int32_t system_catalog_rows(rust::Slice<const BuiltinColumnDefaults> defaults,
                              rust::Vec<BootstrapRowGroup> &groups) noexcept;
  int32_t system_definition_fields(uint64_t table, int64_t position,
                                rust::Vec<BuiltinHistoryField> &fields) const noexcept;
  int32_t write_system_catalog_rows(uint64_t source, uint64_t destination, rust::Slice<const int64_t> selection,
                                    rust::Slice<const WriteField> supplemental,
                                    int64_t rows_per_statement) const noexcept;
  int32_t join_system_tablets() noexcept;
  int32_t seed_runtime_catalog(rust::Slice<const BootstrapVariableRow> variables) noexcept;
  int32_t refresh_system_catalog() noexcept;
  bool system_catalog_refresh_active() const noexcept;
  int32_t refresh_system_catalog_once() noexcept;
  int32_t publish_system_catalog_refresh() noexcept;

private:
  struct State;
  std::unique_ptr<State> state_;
};

} // namespace oceanbase::table_access
