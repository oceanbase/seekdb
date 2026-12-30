/*
 * Copyright (c) 2025 OceanBase.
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

namespace oceanbase
{
namespace blocksstable
{
class ObDatumRow;
}
namespace share
{
class ObPluginVectorIndexAdaptor;
class ObVectorQueryConditions;

// The first foreground reader and the periodic sync task can encounter the
// same empty graph through different adapters. Only one should decode it.
bool can_load_initial_base(ObPluginVectorIndexAdaptor &adapter);
int sync_initial_base(ObPluginVectorIndexAdaptor &adapter, ObVectorQueryConditions &query,
                      blocksstable::ObDatumRow &first_row);

// The caller owns the snapshot write lock and the scan positioned on first_row.
int deserialize_base_snapshot(ObPluginVectorIndexAdaptor &adapter, void *&index,
                              ObVectorQueryConditions &query, const blocksstable::ObDatumRow &first_row,
                              const bool *cancelled);
} // namespace share
} // namespace oceanbase
