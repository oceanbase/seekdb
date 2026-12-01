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
#include "share/rc/ob_server_runtime.h"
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

ObBlockManager::ObBlockManager()
    : default_block_size_(0), maintain_block_file_task_(*this),
      inspect_bad_block_task_(*this), timer_(), bad_block_lock_(),
      data_file_(storage_io::new_block_owner()), data_path_{},
      initial_file_size_(0), disk_percentage_(0), is_inited_(false), is_started_(false) {}

ObBlockManager::~ObBlockManager() { destroy(); }

int ObBlockManager::prepare_file(const storage_io::ServiceHandle &service,
    const char *data_dir, const char *sstable_dir, int64_t block_size,
    int64_t initial_size, int64_t disk_percentage, size_t worker_threads, size_t max_depth)
{
  int ret = OB_SUCCESS;
  if (data_path_[0] != '\0') { return OB_INIT_TWICE; }
  if (data_dir == nullptr || sstable_dir == nullptr || data_dir[0] == '\0'
      || sstable_dir[0] == '\0' || STRLEN(sstable_dir) >= OB_MAX_FILE_NAME_LENGTH
      || block_size < DIO_READ_ALIGN_SIZE || block_size % DIO_READ_ALIGN_SIZE != 0
      || initial_size < 0 || disk_percentage < 0 || disk_percentage >= 100) {
    return OB_INVALID_ARGUMENT;
  }
  char path[OB_MAX_FILE_NAME_LENGTH];
  if (OB_FAIL(databuff_printf(path, sizeof(path), "%s/%s/%s",
      data_dir, BLOCK_SSTBALE_DIR_NAME, BLOCK_SSTBALE_FILE_NAME))) {
    return ret;
  }
  storage_io::ExecutionOptions execution{};
  execution.worker_threads = worker_threads;
  execution.max_depth = max_depth;
  if (OB_FAIL(convert_storage_error(data_file_->prepare_blocks(service,
      {reinterpret_cast<const uint8_t *>(sstable_dir), STRLEN(sstable_dir)}, execution)))) {
    return ret;
  }
  STRNCPY(data_path_, path, sizeof(data_path_));
  default_block_size_ = block_size;
  initial_file_size_ = initial_size;
  disk_percentage_ = disk_percentage;
  return ret;
}

int ObBlockManager::open_file(int64_t reserved_size)
{
  int ret = OB_SUCCESS;
  if (reserved_size < 0) { return OB_INVALID_ARGUMENT; }
  const rust::Slice<const uint8_t> path{
      reinterpret_cast<const uint8_t *>(data_path_), STRLEN(data_path_)};
  storage_io::BlockOptions options{};
  options.block_size = default_block_size_;
  options.initial_size = initial_file_size_;
  options.initial_percentage = disk_percentage_;
  options.reserved_bytes = reserved_size;
  options.punch_holes = config::_enable_block_file_punch_hole();
  auto opened = data_file_->open_blocks(path, options);
  ret = convert_block_status(opened.status);
  if (ret != OB_SUCCESS) {
    LOG_WARN("data file open failed", K(ret), K(data_path_),
        "native_error", opened.primary_error.native_code, "error", opened.primary_error.message.c_str());
  }
  auto &summary = opened.directory_summary;
  if (summary.count != 0) {
    LOG_WARN("directory durability unconfirmed; only first failure detail retained", K(ret),
        "failed_flush_count", summary.count, "count_is_lower_bound", summary.count == UINT64_MAX,
        "first_path", ObString(static_cast<int32_t>(summary.first_path.size()),
            reinterpret_cast<const char *>(summary.first_path.data())),
        "native_error", summary.first_error.native_code, "error", summary.first_error.message.c_str());
  }
  if (opened.sync.stage != file_io::SyncStage::Complete) {
    LOG_WARN("data file creation directory sync failed", K(ret), K(data_path_),
        "stage", static_cast<int>(opened.sync.stage), "native_error", opened.sync.primary.native_code,
        "error", opened.sync.primary.message.c_str(), "close_error", opened.sync.close.native_code);
  }
  if (opened.cleanup_close.domain != file_io::ErrorDomain::None
      || opened.cleanup_remove.domain != file_io::ErrorDomain::None
      || opened.cleanup_sync.stage != file_io::SyncStage::Complete) {
    LOG_WARN("data file creation cleanup failed", K(ret), K(data_path_),
        "close_error", opened.cleanup_close.native_code, "remove_error", opened.cleanup_remove.native_code,
        "sync_error", opened.cleanup_sync.primary.native_code, "sync_close_error", opened.cleanup_sync.close.native_code);
  }
  return ret;
}

int ObBlockManager::close_file()
{
  const int ret = convert_storage_error(data_file_->close_blocks());
  if (ret == OB_SUCCESS) {
    data_path_[0] = '\0';
  }
  return ret;
}

int ObBlockManager::validate_io_threads(size_t worker_threads) const
{
  return convert_storage_error(data_file_->validate_block_workers(worker_threads));
}

int ObBlockManager::fsync_block()
{
  return convert_block_status(data_file_->sync_blocks());
}

int ObBlockManager::submit_read(const MacroBlockId &id, int64_t offset, int64_t size,
    const ObIOFlag &flag, int64_t timeout_us,
    std::unique_ptr<storage_io::CallbackAdapter> callback, ObIOHandle &handle)
{
  handle.reset();
  if (!id.is_valid() || offset < 0 || size <= 0 || !flag.is_valid()) { return OB_INVALID_ARGUMENT; }
  const auto options = make_request_options(flag, storage_io::RequestMode::Read, offset, size, timeout_us);
  return accept_io_request(data_file_->submit_block(block_address(id), options, {}, std::move(callback)), handle);
}

static int64_t handle_io_timeout_us(const int64_t timeout_ms)
{
  return std::min(timeout_ms, config::_data_storage_io_timeout() / 1000L) * 1000L;
}

int ObBlockManager::submit_handle_read(
    const MacroBlockId &macro_id, const int64_t offset, const int64_t size,
    const common::ObIOFlag &flag, const int64_t timeout_ms,
    std::unique_ptr<storage_io::CallbackAdapter> callback, ObStorageObjectHandle &handle)
{
  int ret = OB_SUCCESS;
  const auto options = make_request_options(flag, storage_io::RequestMode::Read,
      offset, size, handle_io_timeout_us(timeout_ms));
  auto read = OB_SERVER_BLOCK_MGR.data_file_->submit_block_read(
      block_address(macro_id), options, std::move(callback));
  if (OB_FAIL(accept_io_request(std::move(read.request), handle.io_handle_))) {
  } else if (OB_FAIL(handle.adopt(macro_id, std::move(read.hold)))) {
    handle.io_handle_.reset();
  }
  return ret;
}

int ObBlockManager::submit_handle_write(
    const MacroBlockId &macro_id, const ObStorageObjectWriteInfo &write_info,
    common::ObIOHandle &io_handle)
{
  if (!write_info.is_valid()) { return OB_INVALID_ARGUMENT; }
  return OB_SERVER_BLOCK_MGR.submit_write(
      macro_id, write_info.offset_, write_info.buffer_, write_info.size_, write_info.io_desc_,
      handle_io_timeout_us(write_info.io_timeout_ms_), io_handle);
}

int ObBlockManager::submit_write(const MacroBlockId &id, int64_t offset, const char *buffer, int64_t size,
    const ObIOFlag &flag, int64_t timeout_us, ObIOHandle &handle)
{
  handle.reset();
  if (!id.is_valid() || offset < 0 || buffer == nullptr || size <= 0 || !flag.is_valid()) {
    return OB_INVALID_ARGUMENT;
  }
  const auto options = make_request_options(flag, storage_io::RequestMode::Write, offset, size, timeout_us);
  return accept_io_request(data_file_->submit_block(block_address(id), options,
      {reinterpret_cast<const uint8_t *>(buffer), static_cast<size_t>(size)}, nullptr), handle);
}

int ObBlockManager::make_growth_policy(storage_io::BlockGrowth &policy) const
{
  int ret = OB_SUCCESS;
  int64_t reserved = 0;
  if (OB_FAIL(STORAGE_META_SERVICE.get_reserved_size(reserved))) {
  } else {
    policy.max_bytes = config::datafile_maxsize();
    policy.next_bytes = config::datafile_next();
    policy.usage_upper_percent = config::_datafile_usage_upper_bound_percentage();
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

int ObBlockManager::init(const int64_t block_size) {
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(is_inited_)) {
    ret = OB_INIT_TWICE;
  } else if (data_path_[0] == '\0' || block_size != default_block_size_
      || OB_UNLIKELY(block_size < DIO_READ_ALIGN_SIZE)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(timer_.set_run_wrapper_with_ret(share::server_runtime()))) {
  } else if (OB_FAIL(timer_.init("BlkMgr"))) {
  } else {
    default_block_size_ = block_size;
    is_inited_ = true;
  }

  if (IS_NOT_INIT) {
    destroy();
  }
  return ret;
}

int ObBlockManager::start(const int64_t reserved_size) {
  int ret = OB_SUCCESS;
  LOG_DBA_INFO_V2(OB_SERVER_BLOCK_MANAGER_START_BEGIN,
                  DBA_STEP_INC_INFO(server_start),
                  "block manager start begin.");

  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(open_file(reserved_size))) {
  } else {
    if (!timer_.task_exist(inspect_bad_block_task_)) {
      if (OB_FAIL(timer_.schedule(inspect_bad_block_task_, INSPECT_DELAY_US,
                                  true))) {
      }
    }
    if (OB_SUCC(ret) && !timer_.task_exist(maintain_block_file_task_)) {
      if (OB_FAIL(timer_.schedule(maintain_block_file_task_, RECYCLE_DELAY_US, true))) {
      }
    }
    if (OB_SUCC(ret) && OB_FAIL(timer_.start())) {
    }
  }
  if (OB_FAIL(ret)) {
    LOG_DBA_ERROR_V2(OB_SERVER_BLOCK_MANAGER_START_FAIL, ret,
                     DBA_STEP_INC_INFO(server_start),
                     "block manager start fail. ",
                     "you may find solutions in previous error logs or seek "
                     "help from official technicians.");
  } else {
    is_started_ = true;
    LOG_INFO("start block manager");
    LOG_DBA_INFO_V2(OB_SERVER_BLOCK_MANAGER_START_SUCCESS,
                    DBA_STEP_INC_INFO(server_start),
                    "block manager start success.");
  }

  return ret;
}

void ObBlockManager::stop() { timer_.stop(); }

void ObBlockManager::wait() {
  timer_.wait();
  LOG_INFO("the block manager finish wait");
}

void ObBlockManager::destroy() {
  timer_.destroy();
  inspect_bad_block_task_.reset();
  {
    lib::ObMutexGuard bad_block_guard(bad_block_lock_);
    bad_block_infos_.destroy();
  }
  const int close_ret = close_file();
  if (close_ret != OB_SUCCESS) { LOG_ERROR_RET(close_ret, "data file close failed", K(close_ret)); }
  default_block_size_ = 0;
  is_inited_ = false;
}

int ObBlockManager::alloc_object(ObStorageObjectHandle &handle)
{
  if (IS_NOT_INIT || !is_started()) { return OB_NOT_INIT; }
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

int ObBlockManager::first_mark_device()
{
  if (IS_NOT_INIT) { return OB_NOT_INIT; }
  const int ret = convert_block_status(data_file_->finish_marking());
  storage_io::BlockStats stats{};
  if (ret == OB_SUCCESS &&
      convert_block_status(data_file_->block_stats(stats)) == OB_SUCCESS &&
      stats.reclamation_failures > 0) {
    LOG_WARN("block reclamation failed during recovery", "failures", stats.reclamation_failures);
  }
  return ret;
}

int64_t ObBlockManager::get_max_macro_block_count(int64_t reserved_size) const {
  return default_block_size_ > 0 ? get_max_block_size(reserved_size) / default_block_size_ : 0;
}

int64_t ObBlockManager::get_free_macro_block_count() const {
  storage_io::BlockStats stats{};
  return convert_block_status(data_file_->block_stats(stats)) == OB_SUCCESS ? stats.free_blocks : 0;
}

int64_t ObBlockManager::get_used_macro_block_count() const {
  storage_io::BlockStats stats{};
  if (convert_block_status(data_file_->block_stats(stats)) != OB_SUCCESS || !stats.ready) {
    return 0;
  }
  return stats.total_blocks - 1 - stats.free_blocks - stats.pending_release_blocks;
}

int64_t ObBlockManager::get_total_block_size() const {
  storage_io::BlockStats stats{};
  return convert_block_status(data_file_->block_stats(stats)) == OB_SUCCESS ? stats.capacity : 0;
}

int64_t ObBlockManager::get_total_macro_block_count() const
{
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
  return convert_block_status(data_file_->hold_blocks(members, group));
}

int ObBlockManager::inc_ref(const MacroBlockId &macro_id)
{
  if (!macro_id.is_valid()) { return OB_INVALID_ARGUMENT; }
  return convert_block_status(data_file_->retain_legacy(block_address(macro_id)));
}

int ObBlockManager::dec_ref(const MacroBlockId &macro_id)
{
  if (!macro_id.is_valid()) { return OB_INVALID_ARGUMENT; }
  return convert_block_status(data_file_->release_legacy(block_address(macro_id)));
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

void ObBlockManager::MaintainBlockFileTask::runTimerTask()
{
  blk_mgr_.extend_file_size_if_need();
}

const int64_t ObBlockManager::InspectBadBlockTask::ACCESS_TIME_INTERVAL =
    2 * 86400 * 1000000ull;
// block count inspected per round
const int64_t ObBlockManager::InspectBadBlockTask::MIN_OPEN_BLOCKS_PER_ROUND =
    1;
// max search number per round
const int64_t ObBlockManager::InspectBadBlockTask::MAX_SEARCH_COUNT_PER_ROUND =
    1000;

ObBlockManager::InspectBadBlockTask::InspectBadBlockTask(
    ObBlockManager &blk_mgr)
    : blk_mgr_(blk_mgr), last_macro_idx_(-1), last_check_time_(0) {}

ObBlockManager::InspectBadBlockTask::~InspectBadBlockTask() { reset(); }

void ObBlockManager::InspectBadBlockTask::reset() {
  last_macro_idx_ = -1;
  last_check_time_ = 0;
}

void ObBlockManager::InspectBadBlockTask::runTimerTask() {
  const int64_t next_check_time = last_check_time_ + ACCESS_TIME_INTERVAL;
  if (next_check_time <=
      ObTimeUtility::fast_current_time()) { /* exceed 2 days */
    inspect_bad_block();
    if (last_macro_idx_ == -1) { // finished
      last_check_time_ = ObTimeUtility::fast_current_time();
    }
  } else {
    LOG_INFO("skip inspect bad block", K_(last_check_time), K_(last_macro_idx));
  }
}

int ObBlockManager::InspectBadBlockTask::check_block(
    const MacroBlockId &macro_id)
{
  int ret = OB_SUCCESS;
  ObStorageObjectHandle macro_block_handle;
  ObStorageObjectReadInfo read_info;
  read_info.io_timeout_ms_ = std::max(config::_data_storage_io_timeout() / 1000,
                                      DEFAULT_IO_WAIT_TIME_MS);
  read_info.macro_block_id_ = macro_id;
  read_info.offset_ = 0;
  read_info.size_ = OB_SERVER_BLOCK_MGR.get_macro_block_size();
  read_info.io_desc_.set_sys_module_id(ObIOModule::INSPECT_BAD_BLOCK_IO);

  if (OB_FAIL(macro_block_handle.async_read(read_info))) {
  } else if (OB_FAIL(macro_block_handle.wait())) {
  } else if (macro_block_handle.get_data_size() != read_info.size_) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(ObSSTableMacroBlockChecker::check(
                 macro_block_handle.get_buffer(), read_info.size_,
                 ObMacroBlockCheckLevel::CHECK_LEVEL_PHYSICAL))) {
    LOG_ERROR("fail to check sstable macro block", K(ret), K(macro_id),
              KP(macro_block_handle.get_buffer()), K(read_info.size_));
    char error_msg[common::OB_MAX_ERROR_MSG_LEN];
    char macro_id_str[128];
    MEMSET(error_msg, 0, sizeof(error_msg));
    MEMSET(macro_id_str, 0, sizeof(macro_id_str));
    int tmp_ret = OB_SUCCESS;
    macro_id.to_string(macro_id_str, sizeof(macro_id_str));
    if (OB_SUCCESS != (tmp_ret = databuff_printf(
                           error_msg, sizeof(error_msg),
                           "Bad data block: macro id=%s", macro_id_str))) {
    } else if (OB_SUCCESS !=
               (tmp_ret = blk_mgr_.report_bad_block(macro_id, ret, error_msg,
                                                    config::data_dir().c_str()))) {
    } else {
      ret = OB_SUCCESS; // after report bad block, overwrite ret code and
                        // continue to check.
    }
  }
  return ret;
}

int ObBlockManager::extend_file_size_if_need() {
  if (IS_NOT_INIT) { return OB_NOT_INIT; }
  storage_io::BlockGrowth policy{};
  const int ret = make_growth_policy(policy);
  return ret == OB_SUCCESS
      ? convert_block_status(data_file_->extend_blocks(policy)) : ret;
}

static inline int64_t get_disk_allowed_iops(const int64_t macro_block_size) {
  const int64_t max_bkgd_band_width = 64 * 1024 * 1024;
  const int64_t max_check_iops = max_bkgd_band_width / macro_block_size;
  return max_check_iops;
}

void ObBlockManager::InspectBadBlockTask::inspect_bad_block() {
  int ret = OB_SUCCESS;
  const int64_t macro_block_size = OB_SERVER_BLOCK_MGR.get_macro_block_size();
  const int64_t verify_cycle = config::builtin_db_data_verify_cycle();
  const int64_t sec_per_day = 24 * 3600;
  const int64_t check_times_per_day =
      sec_per_day * 1000 * 1000 / ObBlockManager::INSPECT_DELAY_US;
  storage_io::BlockStats stats{};
  if (verify_cycle <= 0 || !blk_mgr_.is_inited_) {
  } else if (OB_FAIL(convert_block_status(blk_mgr_.data_file_->block_stats(stats)))) {
  } else if (stats.ready && stats.total_blocks > 1) {
    const int64_t total_used_macro_block_count = stats.total_blocks - stats.free_blocks - 1;
    const int64_t check_blk_cnt_per_day = std::max(
        MIN_OPEN_BLOCKS_PER_ROUND, total_used_macro_block_count / verify_cycle);
    const int64_t blk_cnt_per_round =
        check_blk_cnt_per_day / check_times_per_day;
    const int64_t search_num_per_round =
        0 == blk_cnt_per_round ? MIN_OPEN_BLOCKS_PER_ROUND : blk_cnt_per_round;
    const int64_t disk_allowed_iops = get_disk_allowed_iops(macro_block_size);
    const int64_t max_check_count_per_round =
        std::min(search_num_per_round,
                 std::max(MIN_OPEN_BLOCKS_PER_ROUND, disk_allowed_iops));
    const int64_t inspect_timeout_us =
        std::max(config::_data_storage_io_timeout() * 1,
                 max_check_count_per_round * DEFAULT_IO_WAIT_TIME_MS * 1000);
    const int64_t begin_time = ObTimeUtility::current_time();
    int64_t check_count = 0;

    int64_t remaining = MAX_SEARCH_COUNT_PER_ROUND;
    while (remaining > 0 && check_count < max_check_count_per_round
        && ObTimeUtility::current_time() - begin_time < inspect_timeout_us) {
      const uint64_t start = last_macro_idx_ + 1;
      if (start >= stats.total_blocks) {
        last_macro_idx_ = -1;
        break;
      }
      storage_io::BlockAddress candidates[128]{};
      const size_t span = std::min<int64_t>(remaining, sizeof(candidates) / sizeof(candidates[0]));
      size_t count = 0;
      if (OB_FAIL(convert_block_status(blk_mgr_.data_file_->inspect_blocks(
          start, begin_time - ACCESS_TIME_INTERVAL, {candidates, span}, count)))) {
        break;
      }
      last_macro_idx_ = start + span - 1;
      remaining -= span;
      for (size_t i = 0; i < count; ++i) {
        const auto &block = candidates[i];
        const MacroBlockId macro_id(block.generation, block.index, 0);
        ++check_count;
        const int check_ret = check_block(macro_id);
        if (check_ret != OB_SUCCESS && check_ret != OB_ENTRY_NOT_EXIST && check_ret != OB_STATE_NOT_MATCH) {
          LOG_WARN("failed to inspect data block", K(check_ret), K(macro_id));
        }
        if (check_count >= max_check_count_per_round) {
          last_macro_idx_ = block.index;
          break;
        }
      }
    }
    if (REACH_COUNT_INTERVAL(60)) { // print log per 60 times.
      const int64_t cost_time = ObTimeUtility::current_time() - begin_time;
      LOG_INFO("inspect bad block cost time", K(cost_time), K(check_count),
               K(total_used_macro_block_count), K(max_check_count_per_round));
    }
  }
}

ObServerBlockManager &ObServerBlockManager::get_instance() {
  static ObServerBlockManager instance_;
  return instance_;
}

} // namespace blocksstable
} // namespace oceanbase
