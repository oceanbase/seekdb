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

#include <cstdint>

namespace oceanbase::transaction
{

enum class ObTxState : uint8_t
{
  UNKNOWN = 0,
  INIT = 10,
  REDO_COMPLETE = 20,
  PREPARE = 30,
  PRE_COMMIT = 40,
  COMMIT = 50,
  ABORT = 60,
  CLEAR = 70,
  MAX = 100
};

} // namespace oceanbase::transaction
