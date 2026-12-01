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
#include "lib/atomic/ob_atomic.h"
#include "storage/blocksstable/ob_block_sstable_struct.h"
#include "storage/blocksstable/ob_macro_block_checker.h"
#include "storage/blocksstable/ob_storage_object_handle.h"
#include "storage/blocksstable/ob_storage_object_rw_info.h"

namespace oceanbase
{

namespace blocksstable
{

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

class ObBlockManager
{
public:
  ObBlockManager();
  virtual ~ObBlockManager();

  int prepare_file(const storage_io::ServiceHandle &service,
      const char *data_dir, const char *sstable_dir, int64_t block_size,
      int64_t initial_size, int64_t disk_percentage, size_t worker_threads, size_t max_depth);
  int init(const int64_t block_size);
  int close_file();
  int validate_io_threads(size_t worker_threads) const;
  int fsync_block();
  int check_space_full(int64_t required_size, bool alarm_if_space_full = true) const;
  int submit_read(const MacroBlockId &id, int64_t offset, int64_t size,
      const common::ObIOFlag &flag, int64_t timeout_us,
      std::unique_ptr<storage_io::CallbackAdapter> callback, common::ObIOHandle &handle);
  static int submit_handle_read(
      const MacroBlockId &macro_id, const int64_t offset, const int64_t size,
      const common::ObIOFlag &flag, const int64_t timeout_ms,
      std::unique_ptr<storage_io::CallbackAdapter> callback, ObStorageObjectHandle &handle);
  static int submit_handle_write(
      const MacroBlockId &macro_id, const ObStorageObjectWriteInfo &write_info,
      common::ObIOHandle &io_handle);
  int submit_write(const MacroBlockId &id, int64_t offset, const char *buffer, int64_t size,
      const common::ObIOFlag &flag, int64_t timeout_us, common::ObIOHandle &handle);
  int start(const int64_t reserved_size);
  void stop();
  void wait();
  void destroy();
  int alloc_object(ObStorageObjectHandle &object_handle);
  int async_write_object(const ObStorageObjectWriteInfo &write_info, ObStorageObjectHandle &handle);

  int64_t get_macro_block_size() const { return default_block_size_; }
  int64_t get_free_macro_block_count() const;
  int64_t get_used_macro_block_count() const;
  int64_t get_max_macro_block_count(int64_t reserved_size) const;
  int64_t get_total_block_size() const;
  int64_t get_total_macro_block_count() const;

  int check_macro_block_free(const MacroBlockId &macro_id, bool &is_free) const;
  int get_bad_block_infos(common::ObIArray<ObBadBlockInfo> &bad_block_infos);
  int report_bad_block(
      const MacroBlockId &macro_block_id,
      const int64_t error_type,
      const char *error_msg,
      const char *file_path);

  int resize_file(
      const int64_t new_data_file_size,
      const int64_t new_data_file_disk_percentage,
      const int64_t reserved_size);

  int hold_blocks(rust::Slice<const storage_io::BlockMember> members,
      storage_io::BlockGroupHandle &group) const;
  int inc_ref(const MacroBlockId &macro_id);
  int dec_ref(const MacroBlockId &macro_id);

  int get_marker_status(ObMacroBlockMarkerStatus &status);
  int first_mark_device();

  bool is_started() { return is_started_; }

private:
  static const int64_t RECYCLE_DELAY_US = 30 * 1000 * 1000;
  static const int64_t INSPECT_DELAY_US = 1 * 1000 * 1000;

  bool is_bad_block(const MacroBlockId &macro_block_id);
  int extend_file_size_if_need();
  int open_file(int64_t reserved_size);
  int make_growth_policy(storage_io::BlockGrowth &policy) const;
  int64_t get_max_block_size(int64_t reserved_size) const;

private:
  class MaintainBlockFileTask : public common::ObTimerTask
  {
  public:
    MaintainBlockFileTask(ObBlockManager &blk_mgr)
        : blk_mgr_(blk_mgr)
    {
      disable_timeout_check();
    }
    virtual ~MaintainBlockFileTask() = default;
    virtual void runTimerTask() override;

  private:
    ObBlockManager &blk_mgr_;
  };

  class InspectBadBlockTask : public common::ObTimerTask
  {
  public:
    InspectBadBlockTask(ObBlockManager &blk_mgr);
    virtual ~InspectBadBlockTask();
    virtual void runTimerTask();
    void reset();

  private:
    int check_block(const MacroBlockId &macro_id);
    void inspect_bad_block();

  private:
    static const int64_t ACCESS_TIME_INTERVAL;
    static const int64_t MIN_OPEN_BLOCKS_PER_ROUND;
    static const int64_t MAX_SEARCH_COUNT_PER_ROUND;

    ObBlockManager &blk_mgr_;
    int64_t last_macro_idx_;
    int64_t last_check_time_;
  private:
    DISALLOW_COPY_AND_ASSIGN(InspectBadBlockTask);
  };

private:
  friend class InspectBadBlockTask;

  int64_t default_block_size_;

  MaintainBlockFileTask maintain_block_file_task_;
  InspectBadBlockTask inspect_bad_block_task_;
  common::ObTimer timer_;

  lib::ObMutex bad_block_lock_;
  common::ObArray<ObBadBlockInfo> bad_block_infos_;

  rust::Box<storage_io::BlockOwner> data_file_;
  char data_path_[common::OB_MAX_FILE_NAME_LENGTH];
  int64_t initial_file_size_;
  int64_t disk_percentage_;

  bool is_inited_;
  bool is_started_;
};

class ObServerBlockManager : public ObBlockManager
{
public:
  static ObServerBlockManager &get_instance();

private:
  ObServerBlockManager() = default;
  virtual ~ObServerBlockManager() = default;
};

}
}

#define OB_SERVER_BLOCK_MGR (oceanbase::blocksstable::ObServerBlockManager::get_instance())

#endif /* OCEANBASE_BLOCKSSTABLE_OB_BLOCK_MANAGER_H_ */
