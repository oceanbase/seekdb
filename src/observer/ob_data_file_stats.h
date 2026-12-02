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

#include <algorithm>
#include "rust/config.h"
#include "share/io_request.h"

namespace oceanbase::observer
{

inline storage_io::BlockStats read_data_file_stats(const storage_io::BlockOwner &block_file)
{
  storage_io::BlockStats stats{};
  return common::OB_SUCCESS == common::convert_block_status(block_file.block_stats(stats))
      ? stats : storage_io::BlockStats{};
}

inline int64_t maximum_data_file_bytes(const storage_io::BlockOwner &block_file,
                                      const storage_io::BlockStats &stats,
                                      const int64_t reserved_bytes)
{
  uint64_t maximum = 0;
  const int64_t configured = std::max(int64_t{0}, config::datafile_maxsize());
  if (reserved_bytes < 0 || common::OB_SUCCESS != common::convert_block_status(
      block_file.maximum_block_capacity(configured, reserved_bytes, maximum))) {
    maximum = stats.capacity;
  }
  return static_cast<int64_t>(maximum);
}

inline int64_t used_data_file_bytes(const storage_io::BlockStats &stats)
{
  return stats.ready
      ? (stats.total_blocks - 1 - stats.free_blocks - stats.pending_release_blocks) * stats.block_size : 0;
}

}
