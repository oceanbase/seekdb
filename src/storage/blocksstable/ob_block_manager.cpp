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

#define USING_LOG_PREFIX STORAGE_BLKMGR

#include "rust/file_io.h"
#include "rust/config.h"
#include "ob_block_manager.h"
#include <algorithm>
#include "storage/meta_store/storage_meta_service.h"

using namespace oceanbase::common;
using namespace oceanbase::blocksstable;
using namespace oceanbase::storage;
using namespace oceanbase::share;


namespace oceanbase {
namespace blocksstable {
namespace {
storage_io::BlockAddress block_address(const MacroBlockId &id)
{
  return {static_cast<uint64_t>(id.block_index()), id.write_seq()};
}
}

int ObBlockManager::fsync_block()
{
  if (data_file_ == nullptr) { return OB_NOT_INIT; }
  return convert_block_status(data_file_->sync_blocks());
}

int ObBlockManager::submit_read(const MacroBlockId &id, int64_t offset, int64_t size,
    const ObIOFlag &flag, int64_t timeout_us,
    std::unique_ptr<storage_io::CallbackAdapter> callback, ObIOHandle &handle)
{
  handle.reset();
  if (data_file_ == nullptr) { return OB_NOT_INIT; }
  if (!id.is_valid() || offset < 0 || size <= 0 || !flag.is_valid()) { return OB_INVALID_ARGUMENT; }
  const auto options = make_request_options(flag, storage_io::RequestMode::Read, offset, size, timeout_us);
  return accept_io_request(data_file_->submit_block(block_address(id), options, {}, std::move(callback)), handle);
}

int64_t ObBlockManager::get_max_block_size(int64_t reserved_size) const
{
  uint64_t maximum = 0;
  const int64_t configured = std::max(int64_t{0}, config::datafile_maxsize());
  if (reserved_size < 0 || OB_SUCCESS != convert_block_status(
      data_file_->maximum_block_capacity(configured, reserved_size, maximum))) {
    return get_total_block_size();
  }
  return static_cast<int64_t>(maximum);
}

int ObBlockManager::check_space_full(int64_t required_size, bool alarm_if_space_full) const
{
  return data_file_ == nullptr ? OB_NOT_INIT : check_block_space(*data_file_, required_size, alarm_if_space_full);
}

int ObBlockManager::init(storage_io::BlockOwner &data_file)
{
  if (is_inited_) {
    return OB_INIT_TWICE;
  }
  data_file_ = &data_file;
  is_inited_ = true;
  return OB_SUCCESS;
}

void ObBlockManager::destroy()
{
  is_inited_ = false;
}

int ObBlockManager::alloc_object(ObStorageObjectHandle &handle)
{
  return IS_NOT_INIT ? OB_NOT_INIT : handle.allocate(*data_file_);
}

int ObBlockManager::async_write_object(
    const ObStorageObjectWriteInfo &write_info, ObStorageObjectHandle &handle)
{
  return IS_NOT_INIT ? OB_NOT_INIT : handle.allocate_and_write(*data_file_, write_info);
}

int64_t ObBlockManager::get_max_macro_block_count(int64_t reserved_size) const {
  return IS_NOT_INIT ? 0 : get_max_block_size(reserved_size) / OB_DEFAULT_MACRO_BLOCK_SIZE;
}

int64_t ObBlockManager::get_free_macro_block_count() const {
  if (data_file_ == nullptr) { return 0; }
  storage_io::BlockStats stats{};
  return convert_block_status(data_file_->block_stats(stats)) == OB_SUCCESS ? stats.free_blocks : 0;
}

int64_t ObBlockManager::get_used_macro_block_count() const {
  if (data_file_ == nullptr) { return 0; }
  storage_io::BlockStats stats{};
  if (convert_block_status(data_file_->block_stats(stats)) != OB_SUCCESS || !stats.ready) {
    return 0;
  }
  return stats.total_blocks - 1 - stats.free_blocks - stats.pending_release_blocks;
}

int64_t ObBlockManager::get_total_block_size() const {
  if (data_file_ == nullptr) { return 0; }
  storage_io::BlockStats stats{};
  return convert_block_status(data_file_->block_stats(stats)) == OB_SUCCESS ? stats.capacity : 0;
}

int64_t ObBlockManager::get_total_macro_block_count() const
{
  if (data_file_ == nullptr) { return 0; }
  storage_io::BlockStats stats{};
  return convert_block_status(data_file_->block_stats(stats)) == OB_SUCCESS ? stats.total_blocks : 0;
}

int ObBlockManager::check_macro_block_free(const MacroBlockId &macro_id, bool &is_free) const
{
  if (IS_NOT_INIT) { return OB_NOT_INIT; }
  if (!macro_id.is_valid()) { return OB_INVALID_ARGUMENT; }
  is_free = !data_file_->block_live(block_address(macro_id));
  return OB_SUCCESS;
}

int ObBlockManager::resize_file(const int64_t new_data_file_size,
                                const int64_t new_data_file_disk_percentage,
                                const int64_t reserved_size) {
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(reserved_size < 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (new_data_file_size < 0 || new_data_file_disk_percentage < 0
      || new_data_file_disk_percentage >= 100) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ret = convert_block_status(data_file_->resize_blocks(
        new_data_file_size, new_data_file_disk_percentage, reserved_size));
  }
  return ret;
}

int ObBlockManager::hold_blocks(rust::Slice<const storage_io::BlockMember> members,
    storage_io::BlockGroupHandle &group) const
{
  if (data_file_ == nullptr) { return OB_NOT_INIT; }
  return convert_block_status(data_file_->hold_blocks(members, group));
}

int ObBlockManager::get_marker_status(ObMacroBlockMarkerStatus &status)
{
  if (IS_NOT_INIT) { return OB_NOT_INIT; }
  storage_io::BlockStats stats{};
  const int ret = convert_block_status(data_file_->block_stats(stats));
  if (ret == OB_SUCCESS) {
    status.reset();
    status.total_block_count_ = stats.total_blocks;
    status.reserved_block_count_ = 1;
    status.free_count_ = stats.free_blocks;
    status.pending_free_count_ = stats.pending_release_blocks;
    status.data_block_count_ = stats.published_data_blocks;
    status.index_block_count_ = stats.published_metadata_blocks;
    status.mark_finished_ = stats.ready;
    if (stats.ready) {
      status.hold_count_ = stats.total_blocks - 1 - stats.free_blocks - stats.pending_release_blocks
          - stats.published_data_blocks - stats.published_metadata_blocks;
    }
  }
  return ret;
}

ObBlockManager &ObBlockManager::get_instance() {
  static ObBlockManager instance_;
  return instance_;
}

} // namespace blocksstable
} // namespace oceanbase
