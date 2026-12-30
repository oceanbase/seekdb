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

#include "query/vector/ob_vector_index_adaptor.h"

namespace oceanbase
{
namespace share
{
class DeltaCheckpoint
{
public:
  static int catch_up(ObPluginVectorIndexAdaptor &previous,
                      ObPluginVectorIndexAdaptor &replacement, SCN base_scn);
  static void run(ObPluginVectorIndexMgr &manager);
  static bool supports(ObPluginVectorIndexAdaptor &adapter);
  static bool supports_flat_tail(ObPluginVectorIndexAdaptor &adapter);
  static bool needs_replay(ObPluginVectorIndexAdaptor &adapter);
  // Serialize the first change-stream write with cold reads and partial merges.
  static int init_async_delta(ObPluginVectorIndexAdaptor &adapter);
  // Called only on a newly assembled adapter, before publishing it in the map.
  static void restore_on_merge(ObPluginVectorIndexMgr &manager, ObPluginVectorIndexAdaptor &merged,
                               ObPluginVectorIndexAdaptor &partial);
  static int acquire_for_read(ObPluginVectorIndexMgr &manager, ObPluginVectorIndexAdaptor &adapter,
                              ObPluginVectorIndexAdapterGuard &guard);
  // True when this read can skip ordinary Delta construction, either
  // because it was restored or because the Base refresh will replace it.
  static bool try_restore(ObPluginVectorIndexAdaptor &adapter,
                          ObVectorQueryAdaptorResultContext &view, SCN read_scn);
private:
  enum class RestoreTarget { PRIVATE_ADAPTER, LIVE_DELTA };
  static bool restore(ObPluginVectorIndexAdaptor &adapter,
                      ObVectorQueryAdaptorResultContext *query, SCN read_scn, RestoreTarget target);
  static int capture(ObPluginVectorIndexMgr &manager, ObPluginVectorIndexAdaptor &adapter,
                     bool rebuild_only = false);
};

} // namespace share
} // namespace oceanbase
