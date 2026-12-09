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

#ifndef OB_PX_SQC_HANDLER_H_
#define OB_PX_SQC_HANDLER_H_

#include <memory>

#include "sql/engine/px/ob_dfo.h"
#include "sql/engine/px/ob_px_sub_coord.h"
#include "lib/allocator/ob_safe_arena.h"
#include "lib/trace/ob_trace.h"

namespace oceanbase
{

namespace data_plane { class ILocalParallelLaunch; }

namespace sql
{

#define OB_SQC_HANDLER_TRAN_STARTED (1ULL)
#define OB_SQC_HANDLER_QC_SQC_LINKED (1ULL << 1)

class ObPxWorkNotifier
{
public:
  ObPxWorkNotifier() : start_worker_count_(0), finish_worker_count_(0),
  expect_worker_count_(0), cond_() {}
  ~ObPxWorkNotifier() = default;

  int wait_all_worker_start();

  void worker_start(int64_t tid);
  inline void worker_end(bool &all_worker_finish);

  int set_expect_worker_count(int64_t worker_count);

  const common::ObIArray<int64_t> &worker_thread_info() { return tid_array_; }

  TO_STRING_KV(K_(start_worker_count), K_(finish_worker_count),
      K_(expect_worker_count), K_(tid_array))

private:
  volatile int64_t start_worker_count_;
  volatile int64_t finish_worker_count_;
  int64_t expect_worker_count_;
  common::SimpleCond cond_;
  // Worker thread ids started by this SQC.
  common::ObArray<int64_t> tid_array_;
};

class ObPxSqcHandler
{
public:
  typedef uint64_t ObPxSQCHandlerId;
public:
  ObPxSqcHandler() :
    mem_context_(NULL), reserved_px_thread_count_(0), process_flags_(0),
    end_ret_(OB_SUCCESS), reference_count_(1), notifier_(nullptr), exec_ctx_(nullptr),
    des_phy_plan_(nullptr), sqc_init_args_(nullptr), sub_coord_(nullptr), request_level_(INT32_MAX),
    has_interrupted_(false),
    part_ranges_spin_lock_(common::ObLatchIds::PX_TARGET_LOCK),
    is_session_query_locked_(false) {
  }
  ~ObPxSqcHandler() = default;
  static constexpr const char *OP_LABEL = ObModIds::ObModIds::OB_SQL_SQC_HANDLER;
  static ObPxSqcHandler *get_sqc_handler();
  static void release_handler(ObPxSqcHandler *sqc_handler, int &report_ret);
  inline void check_rf_leak();
  void reset() ;
  void release(bool &all_released) {
    int64_t reference_count = ATOMIC_AAF(&reference_count_, -1);
    all_released = reference_count == 0;
  }
  void inc_ref_count() { ATOMIC_AAF(&reference_count_, 1); }
  void dec_ref_count() { ATOMIC_AAF(&reference_count_, -1); }

  int init(const ObExecContext::RuntimeServices &runtime_services);
  bool valid() { return  ((nullptr != notifier_)      &&
                         (nullptr != exec_ctx_)       &&
                         (nullptr != des_phy_plan_)   &&
                         (nullptr != sqc_init_args_)  &&
                         (nullptr != sub_coord_)      &&
                         (nullptr != mem_context_));}

  int32_t get_type() { return 0; }

  
  
  sql::ObDesExecContext &get_exec_ctx() { return *exec_ctx_; }
  ObPhysicalPlan &get_phy_plan() { return *des_phy_plan_; }
  ObPxInitSqcArgs &get_sqc_init_arg() { return *sqc_init_args_; }
  common::ObIAllocator *get_des_allocator() { return &mem_context_->get_safe_arena_allocator(); }
  int64_t get_reserved_px_thread_count() const { return reserved_px_thread_count_; }
  ObPxSubCoord &get_sub_coord() { return *sub_coord_; }
  ObPxSQCProxy &get_sqc_proxy() { return sub_coord_->get_sqc_proxy(); }
  ObSqcCtx &get_sqc_ctx() { return sub_coord_->get_sqc_ctx(); }
  const data_plane::ObDirectLoadControl &get_ddl_control()
  {
    return sub_coord_->get_ddl_control();
  }
  ObPxWorkNotifier &get_notifier() { return *notifier_; }
  int worker_end_hook();
  int copy_sqc_init_arg(int64_t &pos, const char *data_buf, int64_t data_len);
  int pre_acquire_px_worker(int64_t &reserved_thread_count);
  int init_env();
  int link_qc_sqc_channel();
  void check_interrupt();
  void reset_reference_count() {
    reference_count_ = 1;
  }
  common::ObIAllocator &get_safe_allocator()
  { return mem_context_->get_safe_arena_allocator(); }
  int64_t get_reference_count() const {
    return reference_count_;
  }
  bool has_flag(uint64_t flag) { return !!(process_flags_ & flag); };
  void set_end_ret(int ret) { end_ret_ = ret; }
  int get_end_ret() { return end_ret_; }
  void set_local_launch(const std::shared_ptr<data_plane::ILocalParallelLaunch> &launch)
  {
    local_launch_ = launch;
  }
  data_plane::ILocalParallelLaunch *get_local_launch() const { return local_launch_.get(); }
  void add_flag(uint64_t flag) { process_flags_ |= flag; };
  int64_t get_request_level() { return request_level_; }
  void set_request_level(int64_t level) { request_level_ = level; }
  int thread_count_auto_scaling(int64_t &reserved_px_thread_count);
  bool has_interrupted() const { return has_interrupted_; }
  const Ob2DArray<ObPxTabletRange> &get_partition_ranges() const { return part_ranges_; }
  int set_partition_ranges(const Ob2DArray<ObPxTabletRange> &part_ranges,
                           char *buf = NULL, int64_t max_size = 0);
  TO_STRING_KV(K_(reserved_px_thread_count), KP_(notifier),
      K_(exec_ctx), K_(des_phy_plan), K_(sqc_init_args), KP_(sub_coord), K_(request_level));

private:
  int destroy_sqc(int &report_ret);
private:
  lib::MemoryContext mem_context_;
  int64_t reserved_px_thread_count_;
  uint64_t process_flags_;
  int end_ret_;
  // sqc handler memory user count, default is 1, because it must be retrieved from the factory by some thread.
  volatile int64_t reference_count_;
  ObPxWorkNotifier *notifier_;
  sql::ObDesExecContext *exec_ctx_;
  ObPhysicalPlan *des_phy_plan_;
  ObPxInitSqcArgs *sqc_init_args_;
  ObPxSubCoord *sub_coord_;
  int64_t request_level_;
  /* At first， sqc must wait for all workers start, and then check whether it is interrupted. 
   * If so, sqc will broadcast interruption to all workers in case that some workers have not registered interruption when qc send interruption.
   * Then we find that sqc may hang at waiting for all workers start, so sqc check whether interrupted while waiting now.
   * This change makes that if worker starts after sqc broadcast interruption, it will miss the interruption.
   * So we add has_interrupted_ in sqc_handler.
   * 1. sqc set has_interrupted_ = true before broadcast interruption.
   * 2. worker register interruption first, then check has_interrupted_, skip execution if has_interrupted_ = true.
   */
  bool has_interrupted_;
  Ob2DArray<ObPxTabletRange> part_ranges_;
  SpinRWLock part_ranges_spin_lock_;
  bool is_session_query_locked_;
  ObExecContext::RuntimeServices runtime_services_;
  std::shared_ptr<data_plane::ILocalParallelLaunch> local_launch_;
};

}
}

#endif
