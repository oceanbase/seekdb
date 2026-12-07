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

namespace oceanbase::storage
{
class ObIServerRuntime;
}

namespace oceanbase::logservice
{
class ObServerLogBlockMgr;
}

namespace oceanbase::storage_io
{

struct ServiceHandle;
struct PrimaryFilePreparation;
struct PrimaryRedoStartup;

int32_t prepare_primary_block_file(const ServiceHandle &service,
                                   const PrimaryFilePreparation &options) noexcept;

int32_t reserved_metadata_bytes(int64_t &bytes) noexcept;
int32_t start_primary_object_store(int64_t reserved_bytes) noexcept;
PrimaryRedoStartup recovered_redo_capacity(storage::ObIServerRuntime &runtime) noexcept;
int32_t start_primary_redo_pool(logservice::ObServerLogBlockMgr &pool, int64_t bytes) noexcept;

} // namespace oceanbase::storage_io
