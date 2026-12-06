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

// The most recent installed physical schema generation.
int32_t physical_schema_version(int64_t &version) noexcept;
#if !defined(__linux__) || defined(__ANDROID__)
int32_t read_greeting_autocommit(bool &enabled) noexcept;
#endif

} // namespace oceanbase::sql::binding
