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

#ifndef OCEANBASE_STORAGE_BLOCKSSTABLE_OB_OBJECT_HANDLE_H_
#define OCEANBASE_STORAGE_BLOCKSSTABLE_OB_OBJECT_HANDLE_H_

#include "lib/container/ob_array.h"
#include "share/io_request.h"
#include "storage/blocksstable/ob_macro_block_id.h"
namespace oceanbase
{
namespace storage
{
class ObBloomFilterBuildTask;
class ObDDLMacroHandle;
}
namespace blocksstable
{
struct ObStorageObjectReadInfo;
struct ObStorageObjectWriteInfo;
class ObSharedMacroBlockMgr;

struct ObBadBlockInfo final
{
public:
  ObBadBlockInfo() { reset(); }
  ~ObBadBlockInfo() {}
  OB_INLINE void reset() { MEMSET(this, 0, sizeof(*this)); }
  TO_STRING_KV(
      K(disk_id_),
      K(macro_block_id_),
      K(error_type_),
      K(store_file_path_),
      K(error_msg_),
      K(check_time_));

public:
  int64_t disk_id_;
  MacroBlockId macro_block_id_;
  int64_t error_type_;
  char store_file_path_[MAX_PATH_SIZE];
  char error_msg_[common::OB_MAX_ERROR_MSG_LEN];
  int64_t check_time_;
};

int collect_bad_block_infos(storage_io::BlockOwner &blocks, common::ObIArray<ObBadBlockInfo> &out);
int check_block_space(storage_io::BlockOwner &blocks, int64_t required_size, bool alarm_if_space_full = true);

using BlockHold = std::shared_ptr<rust::Box<storage_io::BlockGroupHandle>>;
int retain_block(storage_io::BlockOwner &blocks, const MacroBlockId &id, BlockHold &hold);
int retain_block(const MacroBlockId &id, BlockHold &hold);

class ObStorageObjectHandle final
{
  // for call set_macro_block_id
  friend class ObBlockManager;
  friend class ObSharedMacroBlockMgr;
  friend class storage::ObBloomFilterBuildTask; // keeps the macro block alive while the task is queued
  friend class storage::ObDDLMacroHandle;
public:
  ObStorageObjectHandle() = default;
  ~ObStorageObjectHandle();
  ObStorageObjectHandle(const ObStorageObjectHandle &other);
  ObStorageObjectHandle &operator=(const ObStorageObjectHandle &other);
  void reset();
  void reuse();
  bool is_valid() const { return io_handle_.is_valid(); }
  bool is_empty() const { return io_handle_.is_empty(); }
  OB_INLINE bool is_finished() const { return io_handle_.is_empty() || io_handle_.is_finished(); }
  const char *get_buffer() { return io_handle_.get_buffer(); }
  const ObMicroBlockCacheValue *get_micro_block() const
  {
    const auto *callback = io_handle_.get_callback_output();
    return callback != nullptr ? callback->micro_block() : nullptr;
  }
  const ObMultiBlockIOResult *get_micro_blocks() const
  {
    const auto *callback = io_handle_.get_callback_output();
    return callback != nullptr ? callback->micro_blocks() : nullptr;
  }
  const BlockHold &block_hold() const { return group_; }
  const MacroBlockId& get_macro_id() const { return macro_id_; }
  int64_t get_data_size() const { return io_handle_.get_data_size(); }
  int allocate(storage_io::BlockOwner &blocks);
  int allocate_and_write(storage_io::BlockOwner &blocks, const ObStorageObjectWriteInfo &write_info);
  int async_read(storage_io::BlockOwner &blocks, const ObStorageObjectReadInfo &read_info,
      std::unique_ptr<storage_io::CallbackAdapter> callback = nullptr);
  int read(storage_io::BlockOwner &blocks, const ObStorageObjectReadInfo &read_info,
      std::unique_ptr<storage_io::CallbackAdapter> callback = nullptr);
  int async_write(storage_io::BlockOwner &blocks, const ObStorageObjectWriteInfo &write_info);
  int async_read(const ObStorageObjectReadInfo &read_info,
      std::unique_ptr<storage_io::CallbackAdapter> callback = nullptr);
  int read(const ObStorageObjectReadInfo &read_info,
      std::unique_ptr<storage_io::CallbackAdapter> callback = nullptr);
  int async_write(const ObStorageObjectWriteInfo &write_info);
  int wait();
  int get_io_time_us(int64_t &io_time_us) const;
  TO_STRING_KV(K_(macro_id), K_(io_handle));

private:
  int adopt(const MacroBlockId &id, rust::Box<storage_io::BlockGroupHandle> group);
  int set_macro_block_id(storage_io::BlockOwner &blocks, const MacroBlockId &macro_block_id);
  int set_macro_block_id(const MacroBlockId &macro_block_id);
  void report_bad_block(int error_type) const;

  BlockHold group_;
  MacroBlockId macro_id_;
  common::ObIOHandle io_handle_;
  storage_io::BlockOwner *blocks_ = nullptr;
};

class ObStorageObjectsHandle final
{
public:
  ObStorageObjectsHandle();
  ~ObStorageObjectsHandle();
  int add(const ObStorageObjectHandle &handle);
  int64_t count() const { return macro_id_list_.count(); }
  MacroBlockId at(const int64_t i) const { return macro_id_list_.at(i); }
  common::ObIArray<MacroBlockId> &get_macro_id_list() { return macro_id_list_; }
  void reset();
  TO_STRING_KV(K_(macro_id_list));

private:
  common::ObArray<MacroBlockId> macro_id_list_;
  common::ObArray<BlockHold> holds_;
  DISALLOW_COPY_AND_ASSIGN(ObStorageObjectsHandle);
};

} // namespace blocksstable
} // namespace oceanbase

#endif // OCEANBASE_STORAGE_BLOCKSSTABLE_OB_OBJECT_HANDLE_H_
