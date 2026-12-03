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

#include "sql/engine/basic/ob_chunk_store_util.h"

#include "data_plane/tmp_file/ob_tmp_file.h"
#include "lib/worker.h"
#include "rust/config.h"

namespace oceanbase
{
namespace sql
{
using namespace common;

int ObChunkStoreUtil::get_timeout(int64_t &timeout_ms)
{
  int ret = OB_SUCCESS;
  const int64_t timeout_us = THIS_WORKER.get_timeout_remain();
  if (timeout_us / 1000 <= 0) {
    ret = OB_TIMEOUT;
  } else {
    timeout_ms = timeout_us / 1000;
  }
  return ret;
}

bool ObChunkStoreUtil::need_dump(const int64_t mem_limit, const int64_t mem_used,
                                const int64_t extra_size, const bool enable_dump)
{
  bool dump = false;
  if (!config::enable_sql_operator_dump() || !enable_dump) {
    // no dump
  } else if (mem_limit > 0) {
    if (mem_used + extra_size > mem_limit) {
      dump = true;
    }
  }
  return dump;
}

int ObChunkStoreUtil::ensure_dir_id(int64_t &dir_id)
{
  int ret = OB_SUCCESS;
  if (-1 == dir_id && OB_FAIL(ObChunkStoreUtil::alloc_dir_id(dir_id))) {
  }
  return ret;
}

int ObChunkStoreUtil::alloc_dir_id(int64_t &dir_id)
{
  int ret = OB_SUCCESS;
  dir_id = 0;
  if (OB_FAIL(data_plane::tmp_file_alloc_dir(dir_id))) {
  }
  return ret;
}

} // namespace sql
} // namespace oceanbase
