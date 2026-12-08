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

namespace oceanbase
{
namespace common
{
template <class T> class ObIArray;
}
namespace tmp_file
{
namespace rust_io { struct Service; }

struct FileInfo
{
  int64_t fd_;
  int64_t dir_id_;
  int64_t size_;
  int64_t prefix_;
  int64_t writes_;
  int64_t reads_;
  int64_t read_bytes_;
};

class ObTmpFileManager
{
public:
  ObTmpFileManager() = default;
  ~ObTmpFileManager() { destroy(); }
  static int server_module_init(ObTmpFileManager *&manager);
  void reload_config();
  void shutdown();
  void destroy();

  const rust_io::Service *service() const { return service_; }
  int get_tmp_file_disk_usage(int64_t &data_bytes, int64_t &occupied_bytes) const;
  int get_tmp_file_fds(common::ObIArray<int64_t> &ids) const;
  int get_tmp_file_info(int64_t fd, FileInfo &info) const;

private:
  ObTmpFileManager(const ObTmpFileManager &) = delete;
  ObTmpFileManager &operator=(const ObTmpFileManager &) = delete;
  rust_io::Service *service_ = nullptr;
};

} // namespace tmp_file
} // namespace oceanbase
