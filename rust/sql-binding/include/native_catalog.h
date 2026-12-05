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

namespace oceanbase::sql::binding
{
struct NativeCatalogStamp;
struct NativeDatabaseDefinition;
struct NativeTableDefinition;
struct NativeColumnDefinition;
struct NativePrincipal;

class NativeCatalog
{
public:
  ~NativeCatalog();
  int32_t databases(rust::Vec<NativeDatabaseDefinition> &out) noexcept;
  int32_t tables(uint64_t database_id, rust::Vec<NativeTableDefinition> &out) noexcept;
  int32_t columns(uint64_t table_id, int64_t &materialized_version,
                  rust::Vec<NativeColumnDefinition> &out) noexcept;
  int32_t principal(uint64_t id, NativePrincipal &out) noexcept;

private:
  struct State;
  explicit NativeCatalog(std::unique_ptr<State> state) noexcept;
  std::unique_ptr<State> state_;

  friend std::unique_ptr<NativeCatalog> open_native_catalog(NativeCatalogStamp &, int32_t &) noexcept;
};

int32_t native_catalog_stamp(NativeCatalogStamp &stamp) noexcept;
std::unique_ptr<NativeCatalog> open_native_catalog(NativeCatalogStamp &stamp, int32_t &code) noexcept;
} // namespace oceanbase::sql::binding
