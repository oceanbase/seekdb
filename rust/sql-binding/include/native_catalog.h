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
enum class NativeCatalogAccess : uint8_t;
struct NativeTableFacts;

class NativeCatalog
{
public:
  ~NativeCatalog();
  NativeTableFacts resolve(uint64_t user_id, rust::Slice<const uint8_t> database,
                           rust::Slice<const uint8_t> table, NativeCatalogAccess access) noexcept;

private:
  struct State;
  explicit NativeCatalog(std::unique_ptr<State> state) noexcept;
  std::unique_ptr<State> state_;

  friend std::unique_ptr<NativeCatalog> open_native_catalog(int64_t &, int32_t &) noexcept;
};

std::unique_ptr<NativeCatalog> open_native_catalog(int64_t &version, int32_t &code) noexcept;
} // namespace oceanbase::sql::binding
