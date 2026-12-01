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

#ifndef OCEANBASE_BLOCKSSTABLE_OB_BLOCK_MANAGER_H_
#define OCEANBASE_BLOCKSSTABLE_OB_BLOCK_MANAGER_H_

#include "share/io_request.h"
#include "storage/blocksstable/ob_block_sstable_struct.h"
#include "storage/blocksstable/ob_storage_object_handle.h"
#include "storage/blocksstable/ob_storage_object_rw_info.h"

namespace oceanbase
{

namespace blocksstable
{

class ObBlockManager final
{
public:
  static ObBlockManager &get_instance();

  int init(storage_io::BlockOwner &data_file);
  int fsync_block();
  int check_space_full(int64_t required_size, bool alarm_if_space_full = true) const;
  int submit_read(const MacroBlockId &id, int64_t offset, int64_t size,
      const common::ObIOFlag &flag, int64_t timeout_us,
      std::unique_ptr<storage_io::CallbackAdapter> callback, common::ObIOHandle &handle);
  void destroy();
  int alloc_object(ObStorageObjectHandle &object_handle);
  int async_write_object(const ObStorageObjectWriteInfo &write_info, ObStorageObjectHandle &handle);

  int64_t get_free_macro_block_count() const;
  int64_t get_used_macro_block_count() const;
  int64_t get_max_macro_block_count(int64_t reserved_size) const;
  int64_t get_total_macro_block_count() const;

  int check_macro_block_free(const MacroBlockId &macro_id, bool &is_free) const;
  int get_bad_block_infos(common::ObIArray<ObBadBlockInfo> &out)
  { return data_file_ == nullptr ? OB_NOT_INIT : collect_bad_block_infos(*data_file_, out); }

  int resize_file(
      const int64_t new_data_file_size,
      const int64_t new_data_file_disk_percentage,
      const int64_t reserved_size);

  int hold_blocks(rust::Slice<const storage_io::BlockMember> members,
      storage_io::BlockGroupHandle &group) const;

  int get_marker_status(ObMacroBlockMarkerStatus &status);

private:
  friend class ObStorageObjectHandle;

  ObBlockManager() = default;

  int64_t get_total_block_size() const;

  int64_t get_max_block_size(int64_t reserved_size) const;

  storage_io::BlockOwner *data_file_ = nullptr;
  bool is_inited_ = false;
};


}
}

#define OB_SERVER_BLOCK_MGR (oceanbase::blocksstable::ObBlockManager::get_instance())

#endif /* OCEANBASE_BLOCKSSTABLE_OB_BLOCK_MANAGER_H_ */
