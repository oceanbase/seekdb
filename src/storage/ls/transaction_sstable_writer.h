/*
 * Copyright (c) 2026 OceanBase.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

#pragma once

namespace oceanbase::common
{
class ObArenaAllocator;
}

namespace oceanbase::share
{
class SCN;
}

namespace oceanbase::share::schema
{
class ObSchemaGetterGuard;
class ObTableSchema;
}

namespace oceanbase::transaction
{
class ObTxReadSnapshot;
}

namespace oceanbase::transaction::transaction_rs
{
struct FrozenTabletHandle;
}

namespace oceanbase::data_plane
{
int open_frozen_local_snapshot(const transaction::transaction_rs::FrozenTabletHandle &frozen,
                               uint64_t version, transaction::ObTxReadSnapshot &snapshot);
}

namespace oceanbase::storage
{
class ObLS;
class ObStorageSchema;
class ObTablet;
class ObTabletHandle;
class ObTableHandleV2;

int prepare_transaction_effect_schema(const ObTablet &tablet,
                                      share::schema::ObSchemaGetterGuard &guard,
                                      const share::schema::ObTableSchema *&table,
                                      int64_t &physical_schema_version);

// Consumes frozen rows to construct a detached mini SSTable. The caller owns
// allocator and must keep it alive until the returned handle is reset. When the
// catalog has extended the old layout, publish the SSTable with updated_schema.
int build_transaction_sstable(ObLS &ls,
                              const ObTabletHandle &pinned,
                              const int64_t deadline_us,
                              const ObStorageSchema &tablet_schema,
                              ObStorageSchema &updated_schema,
                              const share::SCN &start_scn,
                              const share::SCN &end_scn,
                              transaction::transaction_rs::FrozenTabletHandle &frozen,
                              common::ObArenaAllocator &allocator,
                              ObTableHandleV2 &sstable,
                              const share::schema::ObTableSchema *effect_schema = nullptr,
                              int64_t effect_storage_schema_version = 0);
}
