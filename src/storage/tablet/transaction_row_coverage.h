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

#include <cstdint>

#include "lib/utility/ob_print_utils.h"

namespace oceanbase::storage
{

// Coverage of committed Rust row versions in this Tablet's durable table store.
struct TransactionRowCoverage
{
  uint64_t from_version_ = 0;
  uint64_t through_version_ = 0;
  uint64_t replay_lsn_ = 0;

  bool is_empty() const { return from_version_ == 0 && through_version_ == 0 && replay_lsn_ == 0; }
  bool is_valid() const { return from_version_ < through_version_ && replay_lsn_ > 0; }

  TO_STRING_KV(K_(from_version), K_(through_version), K_(replay_lsn));
};

}
