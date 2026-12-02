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

#include "share/ob_server_struct.h"
#include "observer/virtual_table/ob_all_virtual_tmp_file.h"
#include "storage/tmp_file/tmp_file_service.h"
#include "share/rc/ob_server_runtime.h"

using namespace oceanbase::common;

namespace oceanbase
{
namespace observer
{

ObAllVirtualTmpFileInfo::ObAllVirtualTmpFileInfo()
    : ObVirtualTableScannerIterator(),
      fd_arr_(),
      is_ready_(false),
      fd_idx_(-1)
{
}

ObAllVirtualTmpFileInfo::~ObAllVirtualTmpFileInfo()
{
  reset();
}

void ObAllVirtualTmpFileInfo::reset()
{
  fd_arr_.reset();
  is_ready_ = false;
  fd_idx_ = -1;
  ObVirtualTableScannerIterator::reset();
}

int ObAllVirtualTmpFileInfo::get_next_tmp_file_info_(tmp_file::FileInfo &info)
{
  auto *manager = share::server_service<tmp_file::ObTmpFileManager>();
  while (OB_NOT_NULL(manager) && fd_idx_ < fd_arr_.count()) {
    const int ret = manager->get_tmp_file_info(fd_arr_.at(fd_idx_++), info);
    if (OB_ENTRY_NOT_EXIST != ret) {
      return ret;
    }
  }
  return OB_ITER_END;
}

int ObAllVirtualTmpFileInfo::fill_columns_(const tmp_file::FileInfo &info)
{
  for (int64_t i = 0; i < output_column_ids_.count(); ++i) {
    auto &cell = cur_row_.cells_[i];
    switch (output_column_ids_.at(i)) {
      case FILE_ID: cell.set_int(info.fd_); break;
      case DIR_ID: cell.set_int(info.dir_id_); break;
      case DATA_BYTES: cell.set_int(info.size_); break;
      case START_OFFSET: cell.set_int(info.prefix_); break;
      case TOTAL_WRITES: cell.set_int(info.writes_); break;
      case TOTAL_READS: cell.set_int(info.reads_); break;
      case TOTAL_READ_BYTES: cell.set_int(info.read_bytes_); break;
      case IS_DELETING: cell.set_bool(false); break;
      default: cell.set_null(); break;
    }
  }
  return OB_SUCCESS;
}

int ObAllVirtualTmpFileInfo::inner_get_next_row(common::ObNewRow *&row)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(allocator_)) {
    ret = OB_NOT_INIT;
  } else {
    start_to_read_ = true;
    if (!is_ready_) {
      auto *manager = share::server_service<tmp_file::ObTmpFileManager>();
      if (OB_ISNULL(manager)) {
        ret = OB_ITER_END;
      } else if (OB_FAIL(manager->get_tmp_file_fds(fd_arr_))) {
      } else {
        is_ready_ = true;
        fd_idx_ = 0;
      }
    }
  }
  if (OB_SUCC(ret)) {
    tmp_file::FileInfo info{};
    if (OB_FAIL(get_next_tmp_file_info_(info))) {
    } else if (OB_FAIL(fill_columns_(info))) {
    } else {
      row = &cur_row_;
    }
  }
  return ret;
}

} // namespace observer
} // namespace oceanbase
