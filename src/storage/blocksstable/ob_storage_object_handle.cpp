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

#include "rust/config.h"
#include "ob_storage_object_handle.h"
#include "storage/blocksstable/ob_block_manager.h"
#include "storage/meta_store/storage_meta_service.h"
#include <algorithm>

namespace oceanbase
{
namespace blocksstable
{

using namespace oceanbase::storage;

ObStorageObjectHandle::~ObStorageObjectHandle() = default;

ObStorageObjectHandle::ObStorageObjectHandle(const ObStorageObjectHandle &other) = default;

ObStorageObjectHandle &ObStorageObjectHandle::operator=(const ObStorageObjectHandle &other) = default;

void ObStorageObjectHandle::reset()
{
  io_handle_.reset();
  group_.reset();
  macro_id_.reset();
  blocks_ = nullptr;
}

void ObStorageObjectHandle::reuse()
{
  reset();
}

namespace {
storage_io::BlockAddress block_address(const MacroBlockId &id)
{
  return {static_cast<uint64_t>(id.block_index()), id.write_seq()};
}

int64_t handle_io_timeout_us(const int64_t timeout_ms)
{
  return std::min(timeout_ms, config::_data_storage_io_timeout() / 1000L) * 1000L;
}
}

int check_block_space(storage_io::BlockOwner &blocks, int64_t required_size, bool alarm_if_space_full)
{
  if (required_size < 0) { return OB_INVALID_ARGUMENT; }
  int ret = OB_SUCCESS;
  int64_t reserved = 0;
  if (OB_FAIL(STORAGE_META_SERVICE.get_reserved_size(reserved))) { return ret; }
  ret = common::convert_block_status(blocks.check_block_space(required_size,
      config::datafile_maxsize(), reserved, config::data_disk_usage_limit_percentage()));
  if (ret == OB_SERVER_OUTOF_DISK_SPACE && alarm_if_space_full
      && REACH_TIME_INTERVAL(24 * 3600LL * 1000 * 1000)) {
    LOG_DBA_ERROR_V2(OB_SHARE_OUTOF_DISK_SPACE, ret,
        "disk is almost full. required size is ", required_size,
        ". [suggestion] Increase the datafile_size or datafile_disk_percentage parameter. ");
  }
  return ret;
}

int collect_bad_block_infos(storage_io::BlockOwner &blocks, common::ObIArray<ObBadBlockInfo> &out)
{
  int ret = OB_SUCCESS;
  out.reset();
  for (const auto &failure : blocks.block_failures()) {
    ObBadBlockInfo info;
    info.macro_block_id_ = MacroBlockId(failure.address.generation, failure.address.index, failure.third_id);
    info.disk_id_ = info.macro_block_id_.first_id();
    info.error_type_ = failure.error_type;
    info.check_time_ = failure.observed_us;
    if (!failure.file.empty()) {
      MEMCPY(info.store_file_path_, failure.file.data(),
          std::min(failure.file.size(), sizeof(info.store_file_path_) - 1));
    }
    if (!failure.message.empty()) {
      MEMCPY(info.error_msg_, failure.message.data(),
          std::min(failure.message.size(), sizeof(info.error_msg_) - 1));
    }
    if (OB_FAIL(out.push_back(info))) {
      break;
    }
  }
  return ret;
}

void ObStorageObjectHandle::report_bad_block(int error_type) const
{
  int io_errno = 0;
  if (blocks_ == nullptr || error_type == OB_TIMEOUT || !macro_id_.is_valid() ||
      io_handle_.get_fs_errno(io_errno) != OB_SUCCESS || io_errno == 0) {
    return;
  }
  LOG_ERROR("fail to io macro block", K(macro_id_), K(error_type), K(io_errno));
  char message[common::OB_MAX_ERROR_MSG_LEN];
  const int ret = databuff_printf(message, sizeof(message),
      "Sys IO error, ret=%d, errno=%d, errstr=%s", error_type, io_errno, strerror(io_errno));
  if (ret == OB_SUCCESS) {
    const auto path = config::data_dir();
    storage_io::BlockFailure failure{};
    failure.address = block_address(macro_id_);
    failure.third_id = macro_id_.third_id();
    failure.error_type = error_type;
    failure.observed_us = ObTimeUtility::current_time();
    const auto append = [](const char *text, rust::Vec<uint8_t> &bytes) {
      const size_t length = STRLEN(text);
      bytes.reserve(length);
      for (size_t i = 0; i < length; ++i) {
        bytes.push_back(static_cast<uint8_t>(text[i]));
      }
    };
    append(path.c_str(), failure.file);
    append(message, failure.message);
    const int report_ret = common::convert_block_status(blocks_->record_block_failure(std::move(failure)));
    if (report_ret != OB_SUCCESS) {
      LOG_WARN("failed to record macro block I/O error", K(report_ret), K(macro_id_));
    }
  }
}

int ObStorageObjectHandle::allocate(storage_io::BlockOwner &blocks)
{
  int ret = OB_SUCCESS;
  int64_t reserved = 0;
  if (macro_id_.is_valid()) {
    ret = OB_ERR_SYS;
  } else if (OB_FAIL(STORAGE_META_SERVICE.get_reserved_size(reserved))) {
  } else {
    storage_io::BlockGrowth policy{};
    policy.max_bytes = config::datafile_maxsize();
    policy.next_bytes = config::datafile_next();
    policy.reserved_bytes = reserved;
    auto allocated = blocks.allocate_held_block(policy);
    if (OB_FAIL(common::convert_block_status(allocated.status))) {
    } else if (OB_FAIL(adopt(MacroBlockId(allocated.address.generation, allocated.address.index, 0),
                             std::move(allocated.hold)))) {
    } else {
      blocks_ = &blocks;
    }
  }
  return ret;
}

int ObStorageObjectHandle::allocate_and_write(
    storage_io::BlockOwner &blocks, const ObStorageObjectWriteInfo &write_info)
{
  if (!write_info.is_valid()) { return OB_INVALID_ARGUMENT; }
  const int ret = allocate(blocks);
  return ret == OB_SUCCESS ? async_write(blocks, write_info) : ret;
}

int ObStorageObjectHandle::async_read(storage_io::BlockOwner &blocks,
    const ObStorageObjectReadInfo &read_info,
    std::unique_ptr<storage_io::CallbackAdapter> callback)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!read_info.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    // Keep the old block alive until the new request has acquired its hold.
    const auto previous_group = group_;
    reset();
    const auto options = common::make_request_options(
        read_info.io_desc_, storage_io::RequestMode::Read,
        read_info.offset_, read_info.size_, handle_io_timeout_us(read_info.io_timeout_ms_));
    auto read = blocks.submit_block_read(block_address(read_info.macro_block_id_),
        options, std::move(callback));
    if (OB_FAIL(common::accept_io_request(std::move(read.request), io_handle_))) {
    } else if (OB_FAIL(adopt(read_info.macro_block_id_, std::move(read.hold)))) {
      io_handle_.reset();
    } else {
      blocks_ = &blocks;
    }
  }
  return ret;
}

int ObStorageObjectHandle::read(storage_io::BlockOwner &blocks,
    const ObStorageObjectReadInfo &read_info,
    std::unique_ptr<storage_io::CallbackAdapter> callback)
{
  const int ret = async_read(blocks, read_info, std::move(callback));
  return ret == OB_SUCCESS ? wait() : ret;
}

int ObStorageObjectHandle::async_write(storage_io::BlockOwner &blocks,
    const ObStorageObjectWriteInfo &write_info)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!write_info.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (!macro_id_.is_valid()) {
    reset();
    ret = OB_INVALID_ARGUMENT;
  } else {
    io_handle_.reset();
    const auto options = common::make_request_options(
        write_info.io_desc_, storage_io::RequestMode::Write,
        write_info.offset_, write_info.size_, handle_io_timeout_us(write_info.io_timeout_ms_));
    const rust::Slice<const uint8_t> bytes{
        reinterpret_cast<const uint8_t *>(write_info.buffer_), static_cast<size_t>(write_info.size_)};
    if (OB_FAIL(common::accept_io_request(
        blocks.submit_block(block_address(macro_id_), options, bytes, nullptr), io_handle_))) {
      reset();
    } else {
      blocks_ = &blocks;
      FLOG_INFO("Async write macro block", K(macro_id_));
    }
  }
  return ret;
}

int ObStorageObjectHandle::async_read(const ObStorageObjectReadInfo &read_info,
    std::unique_ptr<storage_io::CallbackAdapter> callback)
{
  auto *blocks = OB_SERVER_BLOCK_MGR.data_file_;
  return blocks == nullptr ? OB_NOT_INIT : async_read(*blocks, read_info, std::move(callback));
}

int ObStorageObjectHandle::read(const ObStorageObjectReadInfo &read_info,
    std::unique_ptr<storage_io::CallbackAdapter> callback)
{
  auto *blocks = OB_SERVER_BLOCK_MGR.data_file_;
  return blocks == nullptr ? OB_NOT_INIT : read(*blocks, read_info, std::move(callback));
}

int ObStorageObjectHandle::async_write(const ObStorageObjectWriteInfo &write_info)
{
  auto *blocks = OB_SERVER_BLOCK_MGR.data_file_;
  return blocks == nullptr ? OB_NOT_INIT : async_write(*blocks, write_info);
}

int ObStorageObjectHandle::wait()
{
  int ret = OB_SUCCESS;
  if (io_handle_.is_empty()) {
    // do nothing
  } else if (OB_FAIL(io_handle_.wait())) {
    report_bad_block(ret);
    io_handle_.reset();
  }
  return ret;
}

int ObStorageObjectHandle::get_io_time_us(int64_t &io_time_us) const
{
  return io_handle_.get_io_time_us(io_time_us);
}

namespace {
int share_group(rust::Box<storage_io::BlockGroupHandle> group, BlockHold &hold)
{
  try {
    hold = std::make_shared<rust::Box<storage_io::BlockGroupHandle>>(std::move(group));
  } catch (const std::bad_alloc &) {
    return OB_ALLOCATE_MEMORY_FAILED;
  }
  return OB_SUCCESS;
}
}

int retain_block(storage_io::BlockOwner &blocks, const MacroBlockId &id, BlockHold &hold)
{
  if (!id.is_valid()) { return OB_INVALID_ARGUMENT; }
  const storage_io::BlockMember member{
      {static_cast<uint64_t>(id.block_index()), id.write_seq()},
      storage_io::BlockKind::Metadata};
  auto group = storage_io::new_block_group();
  const int ret = common::convert_block_status(blocks.hold_blocks({&member, 1}, *group));
  return ret == OB_SUCCESS ? share_group(std::move(group), hold) : ret;
}

int retain_block(const MacroBlockId &id, BlockHold &hold)
{
  if (!id.is_valid()) { return OB_INVALID_ARGUMENT; }
  const storage_io::BlockMember member{block_address(id), storage_io::BlockKind::Metadata};
  auto group = storage_io::new_block_group();
  const int ret = OB_SERVER_BLOCK_MGR.hold_blocks({&member, 1}, *group);
  return ret == OB_SUCCESS ? share_group(std::move(group), hold) : ret;
}

int ObStorageObjectHandle::adopt(const MacroBlockId &id, rust::Box<storage_io::BlockGroupHandle> group)
{
  const int ret = share_group(std::move(group), group_);
  if (ret == OB_SUCCESS) { macro_id_ = id; }
  return ret;
}

int ObStorageObjectHandle::set_macro_block_id(storage_io::BlockOwner &blocks, const MacroBlockId &id)
{
  if (macro_id_.is_valid()) { return OB_ERR_SYS; }
  const int ret = retain_block(blocks, id, group_);
  if (ret == OB_SUCCESS) {
    macro_id_ = id;
    blocks_ = &blocks;
  }
  return ret;
}

int ObStorageObjectHandle::set_macro_block_id(const MacroBlockId &id)
{
  if (macro_id_.is_valid()) { return OB_ERR_SYS; }
  const int ret = retain_block(id, group_);
  if (ret == OB_SUCCESS) { macro_id_ = id; }
  return ret;
}

ObStorageObjectsHandle::ObStorageObjectsHandle()
{
  macro_id_list_.set_attr(ObMemAttr("MacroIdList"));
  holds_.set_attr(ObMemAttr("MacroHolds"));
}

ObStorageObjectsHandle::~ObStorageObjectsHandle() = default;

int ObStorageObjectsHandle::add(const ObStorageObjectHandle &handle)
{
  int ret = OB_SUCCESS;
  if (!handle.block_hold()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(macro_id_list_.push_back(handle.get_macro_id()))) {
  } else if (OB_FAIL(holds_.push_back(handle.block_hold()))) {
    macro_id_list_.pop_back();
  }
  return ret;
}

void ObStorageObjectsHandle::reset()
{
  holds_.reset();
  macro_id_list_.reset();
}

} // namespace blocksstable
} // namespace oceanbase
