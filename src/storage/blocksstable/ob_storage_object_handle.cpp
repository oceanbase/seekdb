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
#include "share/config/ob_server_config.h"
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
}

void ObStorageObjectHandle::reuse()
{
  reset();
}

int ObStorageObjectHandle::report_bad_block() const
{
  int ret = OB_SUCCESS;
  int io_errno = 0;
  if (OB_FAIL(io_handle_.get_fs_errno(io_errno))) {
  } else if (0 != io_errno) {
    LOG_ERROR("fail to io macro block", K(macro_id_), K(ret), K(io_errno));
    char error_msg[common::OB_MAX_ERROR_MSG_LEN];
    MEMSET(error_msg, 0, sizeof(error_msg));
    if (OB_FAIL(databuff_printf(error_msg,
                                sizeof(error_msg),
                                "Sys IO error, ret=%d, errno=%d, errstr=%s",
                                ret,
                                io_errno,
                                strerror(io_errno)))){
    } else if (OB_FAIL(OB_SERVER_BLOCK_MGR.report_bad_block(macro_id_,
                                                            ret,
                                                            error_msg,
                                                            config::data_dir().c_str()))) {
    }
  }
  return ret;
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
    int tmp_ret = OB_SUCCESS;
    if (OB_SUCCESS != (tmp_ret = report_bad_block())) {
    }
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

int retain_block(const MacroBlockId &id, BlockHold &hold)
{
  if (!id.is_valid()) { return OB_INVALID_ARGUMENT; }
  const storage_io::BlockMember member{
      {static_cast<uint64_t>(id.block_index()), id.write_seq()},
      storage_io::BlockKind::Metadata};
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
