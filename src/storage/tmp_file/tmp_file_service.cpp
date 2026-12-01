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

#include <algorithm>
#include <utility>
#include <limits>
#include "storage/tmp_file/tmp_file_service.h"
#include "data_plane/tmp_file/ob_tmp_file.h"
#include "lib/alloc/alloc_func.h"
#include "lib/container/ob_iarray.h"
#include "share/ob_errno.h"
#include "lib/oblog/ob_log.h"
#include "rust/config.h"
#include "rust/tmp_file.h"
#include "share/rc/ob_server_runtime.h"

namespace oceanbase
{
namespace
{
using namespace common;
using tmp_file::rust_io::Code;
using tmp_file::rust_io::Status;
using tmp_file::rust_io::Service;

int convert_tmp_file_status(const Status status)
{
  switch (status.code) {
    case Code::Ok: return OB_SUCCESS;
    case Code::Invalid: return OB_INVALID_ARGUMENT;
    case Code::Closed: return OB_ENTRY_NOT_EXIST;
    case Code::Sealed: return OB_ERR_TMP_FILE_ALREADY_SEALED;
    case Code::Busy: return OB_EAGAIN;
    case Code::End: return OB_ITER_END;
    case Code::Timeout: return OB_TIMEOUT;
    case Code::Canceled: return OB_CANCELED;
    case Code::DiskQuota: return OB_TMP_FILE_EXCEED_DISK_QUOTA;
    case Code::DiskFull: return OB_SERVER_OUTOF_DISK_SPACE;
    case Code::BufferQuota: return OB_ALLOCATE_MEMORY_FAILED;
    default: return OB_IO_ERROR;
  }
}

int log_tmp_file_status(const Status status, const char *operation, const int64_t fd)
{
  const int ret = convert_tmp_file_status(status);
  if (OB_SUCCESS != ret && OB_ITER_END != ret && OB_ENTRY_NOT_EXIST != ret) {
    LOG_WARN("temporary file operation failed", KR(ret), K(operation), K(fd), K(status.os_error));
  }
  return ret;
}

uint64_t io_buffer_limit()
{
  // Keep the existing runtime-memory scale while allowing a full-size request.
  return std::max<int64_t>(32 * 1024 * 1024,
      lib::get_memory_budget() / 50 * config::_temporary_file_io_area_size());
}

const Service *tmp_file_service()
{
  auto *manager = share::server_service<tmp_file::ObTmpFileManager>();
  return OB_ISNULL(manager) ? nullptr : manager->service();
}
} // namespace

namespace tmp_file
{
using namespace common;

int ObTmpFileManager::server_module_init(ObTmpFileManager *&manager)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(manager)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_NOT_NULL(manager->service_)) {
    ret = OB_INIT_TWICE;
  } else {
    auto data_dir = config::data_dir();
    Status status{};
    auto service = rust_io::new_service(data_dir, config::temporary_file_max_disk_size(),
        io_buffer_limit(), status);
    if (OB_FAIL(log_tmp_file_status(status, "initialize", -1))) {
      LOG_WARN("unable to open instance temporary storage", KR(ret), "data_dir", data_dir.c_str());
    } else {
      manager->service_ = service.into_raw();
    }
  }
  return ret;
}

void ObTmpFileManager::reload_config()
{
  if (OB_NOT_NULL(service_)) {
    service_->configure(config::temporary_file_max_disk_size(), io_buffer_limit());
  }
}

void ObTmpFileManager::shutdown()
{
  if (OB_NOT_NULL(service_)) {
    (void)log_tmp_file_status(service_->shutdown(), "shutdown", -1);
  }
}

void ObTmpFileManager::destroy()
{
  if (OB_NOT_NULL(service_)) {
    shutdown();
    auto service = rust::Box<Service>::from_raw(std::exchange(service_, nullptr));
  }
}

int ObTmpFileManager::get_tmp_file_disk_usage(int64_t &data_bytes, int64_t &occupied_bytes) const
{
  if (OB_ISNULL(service_)) {
    return OB_NOT_INIT;
  }
  const auto usage = service_->usage();
  data_bytes = usage.disk_bytes;
  occupied_bytes = usage.disk_bytes;
  return OB_SUCCESS;
}

int ObTmpFileManager::get_tmp_file_fds(ObIArray<int64_t> &ids) const
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(service_)) {
    ret = OB_NOT_INIT;
  } else {
    for (const int64_t fd : service_->files()) {
      if (OB_FAIL(ids.push_back(fd))) {
        break;
      }
    }
  }
  return ret;
}

int ObTmpFileManager::get_tmp_file_info(const int64_t fd, FileInfo &info) const
{
  int ret = OB_SUCCESS;
  rust_io::Snapshot snapshot{};
  if (OB_ISNULL(service_)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(convert_tmp_file_status(service_->snapshot(fd, snapshot)))) {
  } else {
    info = {fd, snapshot.group, static_cast<int64_t>(snapshot.len),
        static_cast<int64_t>(snapshot.prefix), static_cast<int64_t>(snapshot.writes),
        static_cast<int64_t>(snapshot.reads), static_cast<int64_t>(snapshot.read_bytes)};
  }
  return ret;
}
} // namespace tmp_file

namespace data_plane
{
using namespace common;
using tmp_file::rust_io::IoRequest;

class ObTmpFileAccess
{
public:
  enum class Operation { APPEND, READ, PREAD };

  static int submit(const ObTmpFileIOInfo &io, const int64_t offset,
      const Operation operation, ObTmpFileIOHandle &handle)
  {
    int ret = OB_SUCCESS;
    const Service *service = tmp_file_service();
    if (!io.is_valid()) {
      ret = OB_INVALID_ARGUMENT;
    } else if (OB_ISNULL(service)) {
      ret = OB_NOT_INIT;
    } else if (handle.is_valid() && !handle.is_finished()) {
      ret = OB_STATE_NOT_MATCH;
    } else {
      handle.reset();
      Status status{};
      const bool append = Operation::APPEND == operation;
      auto request = [&]() {
        if (append) {
          return service->append(io.fd_, rust::Slice<const uint8_t>(
              reinterpret_cast<const uint8_t *>(io.buf_), io.size_), io.io_timeout_ms_, status);
        } else if (Operation::PREAD == operation) {
          return service->read_at(io.fd_, offset, rust::Slice<uint8_t>(
              reinterpret_cast<uint8_t *>(io.buf_), io.size_), io.io_timeout_ms_, status);
        } else {
          return service->read(io.fd_, offset, io.size_, io.io_timeout_ms_, status);
        }
      }();
      if (OB_SUCC(ret = log_tmp_file_status(status, append ? "append" : "read", io.fd_))) {
        handle.impl_ = request.into_raw();
        handle.buf_ = append ? nullptr : io.buf_;
        handle.size_ = io.size_;
        handle.fd_ = io.fd_;
      }
    }
    return ret;
  }
};

ObTmpFileIOInfo::ObTmpFileIOInfo()
{
  reset();
}

void ObTmpFileIOInfo::reset()
{
  fd_ = -1;
  dir_id_ = 0;
  buf_ = nullptr;
  size_ = 0;
  io_timeout_ms_ = DEFAULT_IO_WAIT_TIME_MS;
}

bool ObTmpFileIOInfo::is_valid() const
{
  return fd_ >= 0 && size_ > 0 && static_cast<uint64_t>(size_) <= std::numeric_limits<size_t>::max()
      && OB_NOT_NULL(buf_) && io_timeout_ms_ >= 0;
}

ObTmpFileIOHandle::ObTmpFileIOHandle()
  : impl_(nullptr), buf_(nullptr), size_(0), fd_(-1)
{
}

ObTmpFileIOHandle::~ObTmpFileIOHandle()
{
  reset();
}

void ObTmpFileIOHandle::reset()
{
  if (is_valid()) {
    auto request = rust::Box<IoRequest>::from_raw(
        static_cast<IoRequest *>(std::exchange(impl_, nullptr)));
  }
  buf_ = nullptr;
  size_ = 0;
  fd_ = -1;
}

int ObTmpFileIOHandle::wait()
{
  int ret = OB_SUCCESS;
  auto *request = static_cast<IoRequest *>(impl_);
  if (OB_ISNULL(request)) {
    ret = OB_NOT_INIT;
  } else {
    const bool pending_read = OB_NOT_NULL(buf_) && !request->is_finished();
    if (OB_FAIL(log_tmp_file_status(request->wait(), "wait", fd_))) {
    } else if (pending_read) {
      ret = convert_tmp_file_status(request->copy_read(
          rust::Slice<uint8_t>(reinterpret_cast<uint8_t *>(buf_), size_)));
    }
  }
  return ret;
}

bool ObTmpFileIOHandle::is_valid() const
{
  return OB_NOT_NULL(impl_);
}

char *ObTmpFileIOHandle::get_buffer()
{
  return buf_;
}

int64_t ObTmpFileIOHandle::get_done_size() const
{
  const auto *request = static_cast<const IoRequest *>(impl_);
  return OB_ISNULL(request) ? -1 : static_cast<int64_t>(request->done());
}

bool ObTmpFileIOHandle::is_finished() const
{
  const auto *request = static_cast<const IoRequest *>(impl_);
  return OB_NOT_NULL(request) && request->is_finished();
}

int tmp_file_alloc_dir(int64_t &dir_id)
{
  const auto *service = tmp_file_service();
  return OB_ISNULL(service) ? OB_NOT_INIT : convert_tmp_file_status(service->new_group(dir_id));
}

int tmp_file_open(int64_t &fd, const int64_t dir_id)
{
  const auto *service = tmp_file_service();
  return OB_ISNULL(service) ? OB_NOT_INIT : convert_tmp_file_status(service->open(dir_id, fd));
}

int tmp_file_remove(const int64_t fd)
{
  const auto *service = tmp_file_service();
  return OB_ISNULL(service) ? OB_NOT_INIT : convert_tmp_file_status(service->close(fd));
}

int tmp_file_aio_read(const ObTmpFileIOInfo &io, ObTmpFileIOHandle &handle)
{
  return ObTmpFileAccess::submit(io, -1, ObTmpFileAccess::Operation::READ, handle);
}

int tmp_file_aio_pread(const ObTmpFileIOInfo &io, const int64_t offset, ObTmpFileIOHandle &handle)
{
  return offset < 0 ? OB_INVALID_ARGUMENT : ObTmpFileAccess::submit(io, offset, ObTmpFileAccess::Operation::READ, handle);
}

int tmp_file_pread(const ObTmpFileIOInfo &io, const int64_t offset, ObTmpFileIOHandle &handle)
{
  return offset < 0 ? OB_INVALID_ARGUMENT : ObTmpFileAccess::submit(io, offset, ObTmpFileAccess::Operation::PREAD, handle);
}

int tmp_file_aio_write(const ObTmpFileIOInfo &io, ObTmpFileIOHandle &handle)
{
  return ObTmpFileAccess::submit(io, -1, ObTmpFileAccess::Operation::APPEND, handle);
}

int tmp_file_write(const ObTmpFileIOInfo &io)
{
  ObTmpFileIOHandle handle;
  const int ret = tmp_file_aio_write(io, handle);
  return OB_SUCCESS == ret ? handle.wait() : ret;
}

int tmp_file_truncate(const int64_t fd, const int64_t offset)
{
  const auto *service = tmp_file_service();
  return OB_ISNULL(service) ? OB_NOT_INIT : convert_tmp_file_status(service->reclaim(fd, offset));
}

int tmp_file_seal(const int64_t fd)
{
  const auto *service = tmp_file_service();
  return OB_ISNULL(service) ? OB_NOT_INIT : convert_tmp_file_status(service->seal(fd, DEFAULT_IO_WAIT_TIME_MS));
}

int tmp_file_get_size(const int64_t fd, int64_t &size)
{
  int ret = OB_SUCCESS;
  const auto *service = tmp_file_service();
  tmp_file::rust_io::Snapshot snapshot{};
  if (OB_ISNULL(service)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(convert_tmp_file_status(service->snapshot(fd, snapshot)))) {
  } else {
    size = snapshot.len;
  }
  return ret;
}

} // namespace data_plane
} // namespace oceanbase
