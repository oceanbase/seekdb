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
namespace share
{
class ObPluginVectorIndexAdaptor;

// Copy into a fresh private adapter. The live adapter may still be waiting
// for the schema maintenance task to populate its table IDs.
int resolve_checkpoint_identity(ObPluginVectorIndexAdaptor &source,
                                ObPluginVectorIndexAdaptor &candidate);
} // namespace share
} // namespace oceanbase
