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

#define USING_LOG_PREFIX SQL_MONITOR
#include "ob_phy_operator_stats.h"
#include "sql/engine/ob_physical_plan.h"
using namespace oceanbase::common;
namespace oceanbase
{
namespace sql
{
int ObPhyOperatorStats::init(ObIAllocator *alloc, int64_t op_count)
{
  int ret = OB_SUCCESS;
  void *ptr = NULL;
  if (OB_ISNULL(alloc) || OB_UNLIKELY(op_count < 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    array_size_ = op_count * StatId::MAX_STAT * COPY_COUNT;
    //2 is to save plan_id and operation_id
    // There is no need to store operation id, it can be calculated through the index
    if (OB_ISNULL(ptr = alloc->alloc(sizeof(int64_t) * array_size_))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
      LOG_ERROR("fail to alloc memory for aray", K(ret), K_(array_size));
    } else {
      op_stats_array_ = static_cast<int64_t *>(ptr);
      memset(op_stats_array_, 0, sizeof(int64_t) * array_size_);
      op_count_ = op_count;
    }
  }
  return ret;
}

/*
 *
 * |-                     COPY1                -||-               COPY2               -|
 * |-       op1       -||-          op2        -||-  op1
 * |---------------------------------------------------------+---------------------------|
 * | E0 | I0 | O0 | R0 || E'1 | I'1 | O'1 | R'1 || ...
 * |-------------------------------------------------------------------------------------|
 *
 * E: EXEC_COUNT
 * I: INPUT_ROWS
 * O: OUTPUT_ROWS
 * R: RESCAN_TIMES
 * COPY = 10
 */

} //namespace sql
} //namespace oceanbase
