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

namespace oceanbase::sql::binding
{

struct NativeCatalogStamp {
  uint64_t tenant_id;
  int64_t version;
};

// Physical schema cache visibility and the non-Linux connection adapter.
int32_t native_catalog_stamp(NativeCatalogStamp &stamp) noexcept;
int32_t read_greeting_autocommit(bool &enabled) noexcept;

} // namespace oceanbase::sql::binding
