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
#define USING_LOG_PREFIX STORAGE

#include "storage/ddl/ob_ddl_vector_utils.h"
#include "share/ob_tablet_autoincrement_param.h"
#include "storage/access/ob_table_param.h"
#include "storage/ddl/uniform_ddl_vector.ipp"
#include "storage/blocksstable/ob_storage_datum.h"
#include "storage/ddl/ob_ddl_batch_rows.h"

namespace oceanbase
{
namespace storage
{
using namespace blocksstable;
using namespace common;
using namespace share;
using namespace share::schema;
using namespace sql;

int ObDDLVectorUtils::new_vector_uniform_const(
    VecValueTypeClass value_tc, ObIAllocator &allocator, ObIVector *&vector)
{
  return allocate_uniform_vector<VEC_UNIFORM_CONST>(value_tc, allocator, vector);
}

} // namespace storage
} // namespace oceanbase
