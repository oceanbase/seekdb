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

#include "lib/ob_define.h"
#include "lib/ob_errno.h"
#include "lib/thread_local/ob_tsi_factory.h"

namespace oceanbase::share::schema
{
// The DDL owner records the version before attempting the journal write.
struct TSILastOper
{
  uint64_t last_operation_schema_version_ = common::OB_INVALID_VERSION;

  static int record(int64_t version)
  {
    auto *last = GET_TSI(TSILastOper);
    if (last == nullptr) {
      return common::OB_ERR_UNEXPECTED;
    }
    last->last_operation_schema_version_ = version;
    return common::OB_SUCCESS;
  }
};
} // namespace oceanbase::share::schema
