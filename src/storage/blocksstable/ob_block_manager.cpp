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

int ObBlockManager::make_growth_policy(storage_io::BlockGrowth &policy) const
{
  int ret = OB_SUCCESS;
  int64_t reserved = 0;
  if (OB_FAIL(STORAGE_META_SERVICE.get_reserved_size(reserved))) {
  } else {
    policy.max_bytes = config::datafile_maxsize();
    policy.next_bytes = config::datafile_next();
    policy.reserved_bytes = reserved;
  }
  return ret;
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
  if (data_file_ == nullptr) { return OB_NOT_INIT; }
  if (required_size < 0) { return OB_INVALID_ARGUMENT; }
  int ret = OB_SUCCESS;
  int64_t reserved = 0;
  if (OB_FAIL(STORAGE_META_SERVICE.get_reserved_size(reserved))) { return ret; }
  ret = convert_block_status(data_file_->check_block_space(required_size,
      config::datafile_maxsize(), reserved, config::data_disk_usage_limit_percentage()));
  if (ret == OB_SERVER_OUTOF_DISK_SPACE && alarm_if_space_full
      && REACH_TIME_INTERVAL(24 * 3600LL * 1000 * 1000)) {
    LOG_DBA_ERROR_V2(OB_SHARE_OUTOF_DISK_SPACE, ret,
        "disk is almost full. required size is ", required_size,
        ". [suggestion] Increase the datafile_size or datafile_disk_percentage parameter. ");
  }
  return ret;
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
  lib::ObMutexGuard guard(bad_block_lock_);
  bad_block_infos_.destroy();
  is_inited_ = false;
}

int ObBlockManager::alloc_object(ObStorageObjectHandle &handle)
{
  if (IS_NOT_INIT) { return OB_NOT_INIT; }
  if (handle.macro_id_.is_valid()) { return OB_ERR_SYS; }
  storage_io::BlockGrowth policy{};
  int ret = make_growth_policy(policy);
  if (OB_SUCC(ret)) {
    auto allocated = data_file_->allocate_held_block(policy);
    if (OB_FAIL(convert_block_status(allocated.status))) {
    } else {
      ret = handle.adopt(
          MacroBlockId(allocated.address.generation, allocated.address.index, 0),
          std::move(allocated.hold));
    }
  }
  return ret;
}

int ObBlockManager::async_write_object(
    const ObStorageObjectWriteInfo &write_info, ObStorageObjectHandle &handle)
{
  if (!write_info.is_valid()) { return OB_INVALID_ARGUMENT; }
  const int ret = alloc_object(handle);
  return ret == OB_SUCCESS ? handle.async_write(write_info) : ret;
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

int ObBlockManager::get_bad_block_infos(
    common::ObIArray<ObBadBlockInfo> &bad_block_infos) {
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else {
    lib::ObMutexGuard bad_block_guard(bad_block_lock_);
    if (OB_FAIL(bad_block_infos.assign(bad_block_infos_))) {
    }
  }
  return ret;
}

int ObBlockManager::report_bad_block(const MacroBlockId &macro_block_id,
                                     const int64_t error_type,
                                     const char *error_msg,
                                     const char *file_path) {
  int ret = OB_SUCCESS;
  const int64_t MAX_BAD_BLOCK_NUMBER =
      std::max(static_cast<int64_t>(10), OB_SERVER_BLOCK_MGR.get_total_macro_block_count() / 100);
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!macro_block_id.is_valid() ||
                         OB_TIMEOUT == error_type || NULL == error_msg)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (is_bad_block(macro_block_id)) {
    ret = OB_SUCCESS; // No need to print warn log
    LOG_INFO("already found this bad block, ", K(macro_block_id), K(error_type),
             K(error_msg));
  } else {
    ObBadBlockInfo bad_block_info;
    lib::ObMutexGuard bad_block_guard(bad_block_lock_);
    if (bad_block_infos_.count() >= MAX_BAD_BLOCK_NUMBER) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(databuff_printf(bad_block_info.error_msg_,
                                       sizeof(bad_block_info.error_msg_), "%s",
                                       error_msg))) {
    } else {
      STRNCPY(bad_block_info.store_file_path_, file_path,
              sizeof(bad_block_info.store_file_path_) - 1);
      bad_block_info.disk_id_ = macro_block_id.first_id();
      bad_block_info.macro_block_id_ = macro_block_id;
      bad_block_info.error_type_ = error_type;
      bad_block_info.check_time_ = ObTimeUtility::current_time();
      if (OB_FAIL(bad_block_infos_.push_back(bad_block_info))) {
      } else {
        LOG_ERROR("add bad block info", K(bad_block_info));
      }
    }
  }
  return ret;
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

bool ObBlockManager::is_bad_block(const MacroBlockId &macro_block_id) {
  bool is_exist = false;
  lib::ObMutexGuard bad_block_guard(bad_block_lock_);
  for (int64_t i = 0; i < bad_block_infos_.count(); ++i) {
    if (bad_block_infos_[i].macro_block_id_ == macro_block_id) {
      is_exist = true;
      break;
    }
  }
  return is_exist;
}

ObBlockManager &ObBlockManager::get_instance() {
  static ObBlockManager instance_;
  return instance_;
}

} // namespace blocksstable
} // namespace oceanbase
