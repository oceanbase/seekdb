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
#include "lib/time/ob_clock_generator.h"
#include "share/transaction/ob_tx_id.h"
#include "common/ob_range.h"
#include "common/storage/ob_sequence.h"
#include "common/ob_tablet_id.h"
#include "lib/core_local/ob_core_local_storage.h"
#include "lib/list/ob_list.h"
#include "lib/random/ob_random.h"
#include "lib/trace/ob_trace_event.h"
#include "share/log/types/lsn.h"
#include "share/log/ob_log_base_header.h"
#include "share/scn.h"
#include "share/allocator/ob_reserve_arena.h"
#include "query/ob_sql_define.h"
#include "share/statement/ob_stmt_type.h"
#include "data_plane/transaction/ob_transaction_isolation.h"
#include "data_plane/transaction/ob_transaction_version.h"
#include "storage/concurrency_control/ob_transaction_stat_state.h"
#include "data_plane/transaction/ob_tx_seq.h"

namespace oceanbase
{
namespace share
{
namespace schema
{
class ObSchemaGetterGuard;
}
namespace detector
{
class ObDetectorInnerReportInfo;
}
}
namespace common
{
class ObAddr;
template<int64_t N> class ObFixedLengthString;
class ObString;
class ObStoreRowkey;
class ObTabletID;
}

namespace storage
{
}

namespace sql
{
class ObBasicSessionInfo;
struct ObAuditRecordData;
}

namespace clog
{
class ObAggreBuffer;
}

namespace transaction
{
class TransModulePageAllocator : public common::ModulePageAllocator
{
public:
  TransModulePageAllocator(const lib::ObLabel &label = "TransModulePage",
                           int64_t ctx_id = 0)
    : ModulePageAllocator(label, ctx_id) {}
  explicit TransModulePageAllocator(common::ObIAllocator &allocator)
    : ModulePageAllocator(allocator) {}
  virtual ~TransModulePageAllocator() {}
  void *alloc(const int64_t sz)
  {
    return ModulePageAllocator::alloc(sz, attr_);
  }
  void *alloc(const int64_t sz, const ObMemAttr &attr)
  {
    return ModulePageAllocator::alloc(sz, attr);
  }
  void free(void *ptr)
  {
    if (NULL != ptr) {
      ModulePageAllocator::free(ptr);
    }
  }
};



inline bool is_effective_trans_version(const share::SCN trans_version)
{
  return trans_version.is_valid()
    && !trans_version.is_min()
    && !trans_version.is_max();
}

inline bool is_effective_trans_version(const int64_t trans_version)
{
  return -1 != trans_version
    && 0 != trans_version
    && INT64_MAX != trans_version;
}

} // transaction
} // oceanbase
