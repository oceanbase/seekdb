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

namespace oceanbase::storage_io
{
enum class MemstoreFreezeKind : uint8_t;
void run_memstore_freeze(MemstoreFreezeKind kind, int64_t proposed_scn) noexcept;
void run_local_freeze(uint64_t generation, bool log_stream) noexcept;
int32_t freeze_compaction_memstores() noexcept;
}
