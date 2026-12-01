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
#include "share/rc/ob_server_runtime.h"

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


int ObStorageObjectHandle::async_read(const ObStorageObjectReadInfo &read_info,
    std::unique_ptr<storage_io::CallbackAdapter> callback)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!read_info.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    // Keep the old block alive until the new request has acquired its hold.
    const auto previous_group = group_;
    reset();
    ObStorageObjectHandle next;
    ret = ObBlockManager::submit_handle_read(
        read_info.macro_block_id_, read_info.offset_, read_info.size_, read_info.io_desc_,
        read_info.io_timeout_ms_, std::move(callback), next);
    if (OB_SUCC(ret)) {
      *this = next;
    }
  }
  return ret;
}

int ObStorageObjectHandle::read(const ObStorageObjectReadInfo &read_info,
    std::unique_ptr<storage_io::CallbackAdapter> callback)
{
  const int ret = async_read(read_info, std::move(callback));
  return ret == OB_SUCCESS ? wait() : ret;
}

int ObStorageObjectHandle::async_write(const ObStorageObjectWriteInfo &write_info)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!write_info.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ObBlockManager::submit_handle_write(macro_id_, write_info, io_handle_))) {
    reset();
  } else {
    FLOG_INFO("Async write macro block", K(macro_id_));
  }
  return ret;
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

int ObStorageObjectHandle::adopt(const MacroBlockId &id, rust::Box<storage_io::BlockGroupHandle> group)
{
  try {
    group_ = std::make_shared<rust::Box<storage_io::BlockGroupHandle>>(std::move(group));
  } catch (const std::bad_alloc &) {
    return OB_ALLOCATE_MEMORY_FAILED;
  }
  macro_id_ = id;
  return OB_SUCCESS;
}

int ObStorageObjectHandle::set_macro_block_id(const MacroBlockId &macro_block_id)
{
  if (macro_id_.is_valid()) { return OB_ERR_SYS; }
  if (!macro_block_id.is_valid()) { return OB_INVALID_ARGUMENT; }
  const storage_io::BlockMember member{
      {static_cast<uint64_t>(macro_block_id.block_index()), macro_block_id.write_seq()},
      storage_io::BlockKind::Metadata};
  auto group = storage_io::new_block_group();
  const int ret = OB_SERVER_BLOCK_MGR.hold_blocks({&member, 1}, *group);
  return ret == OB_SUCCESS ? adopt(macro_block_id, std::move(group)) : ret;
}

ObStorageObjectsHandle::ObStorageObjectsHandle()
{
  macro_id_list_.set_attr(ObMemAttr("MacroIdList"));
}

ObStorageObjectsHandle::~ObStorageObjectsHandle()
{
  reset();
}

int ObStorageObjectsHandle::add(const MacroBlockId &macro_id)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(macro_id_list_.push_back(macro_id))) {
  } else if (OB_FAIL(OB_SERVER_BLOCK_MGR.inc_ref(macro_id))) {
    macro_id_list_.pop_back();
  }
  return ret;
}

void ObStorageObjectsHandle::reset()
{
  for (int64_t i = 0; i < macro_id_list_.count(); ++i) {
    const auto &macro_id = macro_id_list_.at(i);
    const int ret = OB_SERVER_BLOCK_MGR.dec_ref(macro_id);
    if (OB_SUCCESS != ret) {
      LOG_ERROR_RET(ret, "failed to dec macro block ref cnt", K(macro_id));
    }
  }
  macro_id_list_.reset();
}

} // namespace blocksstable
} // namespace oceanbase
