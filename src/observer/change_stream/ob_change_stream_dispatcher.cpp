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

#define USING_LOG_PREFIX SHARE
#include "lib/oblog/ob_log_module.h"
#include "share/rc/ob_server_runtime.h"
#include "lib/thread/ob_thread_name.h"
#include "lib/allocator/ob_malloc.h"
#include "lib/utility/serialization.h"
#include "rust/config.h"
#include "storage/memtable/ob_memtable_mutator.h"
#include "observer/change_stream/ob_change_stream_dispatcher.h"
#include "observer/change_stream/ob_change_stream_plugin.h"
#include "observer/change_stream/ob_change_stream_worker.h"
#include "observer/change_stream/ob_change_stream_mgr.h"
#include "share/schema/ob_schema_runtime_service.h"
#include "share/ob_server_struct.h"
#include "share/ob_debug_sync.h"
#include "share/ob_global_stat_proxy.h"
#include "share/inner_table/ob_inner_table_schema_constants.h"
#include "common/ob_tablet_id.h"

namespace oceanbase
{
namespace share
{

// Each queued batch owns its evaluation thread until the dispatcher reaps it.
class BatchPreparation final : public ObThreadPool
{
public:
  explicit BatchPreparation(ObCSExecCtx *ctx) : ctx_(ctx) {}
  ObCSExecCtx *ctx_;
  int status_ = OB_SUCCESS;
  bool ready_ = false;
private:
  void run1() override
  {
    lib::set_thread_name("CSPrepare");
    for (int64_t i = 0; status_ == OB_SUCCESS && i < ctx_->plugin_cnt_; ++i) {
      if (ctx_->plugins_[i] != nullptr) {
        status_ = ctx_->plugins_[i]->prepare(*ctx_);
      }
    }
    ATOMIC_STORE(&ready_, true);
  }
};

void ObCSDispatcher::discard_preparations_()
{
  for (int64_t i = 0; i < preparations_.count(); ++i) {
    BatchPreparation *job = preparations_.at(i);
    job->wait();
    OB_DELETE(ObCSExecCtx, "CSExecCtx", job->ctx_);
    OB_DELETE(BatchPreparation, "CSPrepare", job);
  }
  preparations_.reset();
}

ObCSDispatcher::ObCSDispatcher()
  : share::ObThreadPool(1),
    is_inited_(false),
    applied_scn_(0),
    next_sn_(0),
    dispatch_sn_(0),
    next_commit_sn_(0),
    epoch_(0),
    dispatcher_epoch_(0),
    active_batch_count_(0),
    recovery_in_progress_(1)
{
}

ObCSDispatcher::~ObCSDispatcher()
{
  destroy();
}

int ObCSDispatcher::init()
{
  int ret = common::OB_SUCCESS;
  if (is_inited_) {
    ret = common::OB_INIT_TWICE;
  } else if (OB_FAIL(tx_ring_.init(0, 256))) {
  } else if (OB_FAIL(dispatch_cond_.init(ObWaitEventIds::THREAD_IDLING_COND_WAIT))) {
  } else if (FALSE_IT(ObThreadPool::set_run_wrapper(share::server_runtime()))) {
  } else if (OB_FAIL(ObThreadPool::init())) {
  } else {
    next_sn_ = 0;
    dispatch_sn_ = 0;
    next_commit_sn_ = 0;
    recovery_in_progress_ = 1;
    is_inited_ = true;
  }
  return ret;
}

int ObCSDispatcher::start()
{
  int ret = common::OB_SUCCESS;
  if (!is_inited_) {
    ret = common::OB_NOT_INIT;
  } else {
    if (OB_FAIL(ObThreadPool::start())) {
    } else {
      LOG_INFO("CSDispatcher: thread pool started successfully");
    }
  }
  return ret;
}

int ObCSDispatcher::init_applied_scn_()
{
  int ret = common::OB_SUCCESS;
  int64_t schema_version = 0;
  if (!is_inited_) {
    ret = common::OB_NOT_INIT;
  } else if (OB_ISNULL(GCTX.sql_proxy_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (GCTX.in_bootstrap_ || GCTX.start_service_time_ <= 0) {
    ret = common::OB_NOT_INIT;
    LOG_WARN("ObCSDispatcher: wait bootstrap", K(ret));
  } else if (OB_FAIL(GCTX.schema_service_->get_runtime_refreshed_schema_version(schema_version))) {
  } else if (schema_version <= 0 || !ObSchemaService::is_formal_version(schema_version)) {
    ret = OB_SCHEMA_EAGAIN;
  } else {
    SCN current_applied_scn;
    if (OB_FAIL(ObGlobalStatProxy::get_change_stream_applied_scn(
            *GCTX.sql_proxy_, false /* for_update */, current_applied_scn))) {
    } else {
      const int64_t loaded_applied_scn = static_cast<int64_t>(current_applied_scn.get_val_for_gts());
      // Recovery baseline must follow persisted global_stat exactly.
      // Unlike update_applied_scn(), reload is allowed to move backward.
      {
        common::ObSpinLockGuard guard(refresh_epoch_lock_);
        ATOMIC_STORE(&applied_scn_, loaded_applied_scn);
        ObChangeStreamMgr *mgr = share::server_service<ObChangeStreamMgr>();
        if (OB_NOT_NULL(mgr)) {
          mgr->reset_refresh_scn(loaded_applied_scn);
        }
      }
      LOG_INFO("CSDispatcher: initialized applied_scn successfully", K(applied_scn_));
    }
  }
  return ret;
}

void ObCSDispatcher::stop()
{
  ObThreadPool::stop();
  // Signal dispatch_cond_ so that run1() unblocks from wait immediately
  // instead of waiting for the full timeout.
  ObThreadCondGuard guard(dispatch_cond_);
  dispatch_cond_.signal();
}

void ObCSDispatcher::wait()
{
  ObThreadPool::wait();
}

void ObCSDispatcher::destroy()
{
  if (is_inited_) {
    stop();
    wait();
    tx_ring_.destroy();
    dispatch_cond_.destroy();
    applied_scn_ = 0;
    next_sn_ = 0;
    dispatch_sn_ = 0;
    next_commit_sn_ = 0;
    epoch_ = 0;
    dispatcher_epoch_ = 0;
    active_batch_count_ = 0;
    recovery_in_progress_ = 1;
    is_inited_ = false;
  }
}

int ObCSDispatcher::update_applied_scn(const int64_t applied_scn)
{
  int ret = OB_SUCCESS;
  if (applied_scn < 0) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    int64_t old_applied_scn = ATOMIC_LOAD(&applied_scn_);
    while (old_applied_scn < applied_scn
           && !ATOMIC_BCAS(&applied_scn_, old_applied_scn, applied_scn)) {
      old_applied_scn = ATOMIC_LOAD(&applied_scn_);
    }
  }
  return ret;
}

void ObCSDispatcher::inc_epoch()
{
  common::ObSpinLockGuard guard(refresh_epoch_lock_);
  ATOMIC_STORE(&recovery_in_progress_, 1);
  ATOMIC_INC(&epoch_);
}

int ObCSDispatcher::try_publish_refresh_scn(
    const int64_t refresh_scn,
    const int64_t expected_epoch,
    bool &published)
{
  int ret = OB_SUCCESS;
  published = false;
  common::ObSpinLockGuard guard(refresh_epoch_lock_);
  if (ATOMIC_LOAD(&epoch_) == expected_epoch
      && 0 == ATOMIC_LOAD(&recovery_in_progress_)) {
    ObChangeStreamMgr *mgr = share::server_service<ObChangeStreamMgr>();
    if (OB_ISNULL(mgr)) {
      ret = OB_NOT_INIT;
    } else if (OB_FAIL(mgr->update_refresh_scn(refresh_scn))) {
      LOG_WARN("CSDispatcher: fail to publish explicit refresh_scn", KR(ret), K(refresh_scn));
    } else {
      published = true;
    }
  }
  return ret;
}

int ObCSDispatcher::push(ObCSTxInfo *tx)
{
  int ret = common::OB_SUCCESS;
  if (!is_inited_ || OB_ISNULL(tx)) {
    ret = common::OB_INVALID_ARGUMENT;
  } else {
    // Back-pressure: if in-flight entries (not yet committed) exceed the
    // threshold, spin-wait so Fetcher does not grow the ring buffer
    // unboundedly while Workers are slow.
    static const int64_t CS_RING_INFLIGHT_LIMIT = 100000;
    while (ATOMIC_LOAD(&next_sn_) - tx_ring_.begin_sn() >= CS_RING_INFLIGHT_LIMIT) {
      if (has_set_stop()) {
        ret = common::OB_IN_STOP_STATE;
        return ret;
      }
      usleep(1000);  // 1ms
    }
    // Assign sn AFTER set() succeeds to avoid leaving gaps in the ring buffer.
    const int64_t sn = ATOMIC_LOAD(&next_sn_);
    if (OB_FAIL(tx_ring_.set(sn, tx))) {
    } else {
      ATOMIC_STORE(&next_sn_, sn + 1);
      tx->in_dispatch_time_ = ObTimeUtil::current_time();
      ObThreadCondGuard cond_guard(dispatch_cond_);
      dispatch_cond_.signal();
    }
  }
  return ret;
}

// ---------------------------------------------------------------------------
// Parse one redo record buffer (may contain multiple rows).
//
// For each MUTATOR_ROW / MUTATOR_ROW_EXT_INFO entry:
//   1) deserialize ObMutatorRowHeader → tablet_id, mutator_type
//   2) deserialize ObMemtableMutatorRow → table_id, rowkey, seq_no
//      (ObRowData::deserialize is zero-copy, so this is already lightweight)
//   3) check visibility (seq_no vs rollback_list)
//   4) slice by heap_pk range, keeping adjacent rows in the same subtask
//
// Non-data entries (table locks, etc.) are skipped by reading their entry length
// and advancing pos.
// ---------------------------------------------------------------------------
static int parse_redo_record(ObCSRedoRecord &redo,
                             ObCSTxInfo &tx_info,
                             ObCSExecCtx &exec_ctx,
                             int64_t &row_count)
{
  int ret = common::OB_SUCCESS;
  const char *buf = redo.redo_buf_;
  const int64_t buf_len = redo.redo_len_;
  int64_t pos = 0;
  int64_t slice_count = exec_ctx.sub_tasks_.count();
  if (OB_UNLIKELY(slice_count <= 0)) {
    ret = common::OB_ERR_UNEXPECTED;
    LOG_WARN("parse_redo_record: slice_count is zero", K(ret), K(slice_count));
    return ret;
  }

  // Skip ObMemtableMutatorMeta header (magic, crc, data_size, etc.)
  memtable::ObMemtableMutatorMeta meta;
  if (OB_FAIL(meta.deserialize(buf, buf_len, pos))) {
    LOG_WARN("parse_redo_record: deserialize mutator meta failed", K(ret), K(buf_len));
    return ret;
  }

  while (OB_SUCC(ret) && pos < buf_len) {
    // 1. Deserialize ObMutatorRowHeader → mutator_type, tablet_id.
    memtable::ObMutatorRowHeader row_header;
    if (OB_FAIL(row_header.deserialize(buf, buf_len, pos))) {
      LOG_WARN("parse_redo_record: deserialize row_header failed", K(ret), K(pos), K(buf_len));
      break;
    }

    // Record payload start (entry length is the first field of all entry types).
    const int64_t row_payload_start = pos;

    // 2a. Inner-table filter: skip rows with tablet_id < OB_MAX_INNER_TABLE_ID.
    //     Read row_size (int32) and advance pos without deserializing full row.
    const bool ai_history = row_header.tablet_id_.id() == OB_ALL_AI_COLUMN_HISTORY_TID;
    const bool ai_progress = !tx_info.is_ddl_ && row_header.tablet_id_.id() == OB_ALL_AI_COLUMN_TID;
    if (!ai_history && !ai_progress && (tx_info.is_ddl_ || row_header.tablet_id_.id() < OB_MAX_INNER_TABLE_ID)) {
      int32_t row_size = 0;
      if (OB_FAIL(common::serialization::decode_i32(buf, buf_len, pos, &row_size))) {
        LOG_WARN("parse_redo_record: decode row_size for inner-table skip", K(ret), K(pos));
        break;
      }
      pos = row_payload_start + static_cast<int64_t>(row_size);
      if (OB_UNLIKELY(row_size <= 0 || pos > buf_len)) {
        ret = common::OB_ERR_UNEXPECTED;
        LOG_WARN("parse_redo_record: inner-table skip overflow", K(ret), K(pos), K(buf_len), K(row_size));
        break;
      }
      continue;
    }

    // 2b. For non-data entries, skip by reading the entry length.
    if (row_header.mutator_type_ != memtable::MutatorType::MUTATOR_ROW &&
        row_header.mutator_type_ != memtable::MutatorType::MUTATOR_ROW_EXT_INFO) {
      int32_t entry_len = 0;
      if (OB_FAIL(common::serialization::decode_i32(buf, buf_len, pos, &entry_len))) {
        LOG_WARN("parse_redo_record: decode entry_len for skip", K(ret), K(pos));
        break;
      }
      pos = row_payload_start + static_cast<int64_t>(entry_len);
      if (OB_UNLIKELY(pos < 0 || pos > buf_len)) {
        ret = common::OB_ERR_UNEXPECTED;
        LOG_WARN("parse_redo_record: skip overflow", K(ret), K(pos), K(buf_len), K(entry_len));
      }
      continue;
    }

    // 3. Deserialize ObMemtableMutatorRow (ObRowData is zero-copy: pointer + size).
    memtable::ObMemtableMutatorRow mut_row;
    if (OB_FAIL(mut_row.deserialize(buf, buf_len, pos))) {
      LOG_WARN("parse_redo_record: deserialize mut_row failed", K(ret));
      break;
    }
    if (row_header.tablet_id_.id() > ObTabletID::MAX_USER_TABLET_ID) {
      continue;
    }
    // 4. Visibility check: skip rows rolled back within this transaction.
    if (mut_row.seq_no_.is_valid() && !is_row_visible(mut_row.seq_no_, tx_info.rollback_list_)) {
      continue;
    }

    // 6. Build ObCSRow from parsed fields and add to the subtask.
    // Row images reference the redo buffer; the decoded key array belongs to mut_row.
    ObCSRow cs_row;
    if (ai_history && mut_row.dml_flag_ != blocksstable::DF_INSERT) {
      continue; // Physical history cleanup does not change a column definition.
    }
    cs_row.is_ai_definition_change_ = ai_history;
    cs_row.is_ai_scan_progress_ = ai_progress;
    cs_row.tablet_id_      = row_header.tablet_id_;
    cs_row.commit_version_ = tx_info.commit_version_;
    cs_row.dml_flag_       = mut_row.dml_flag_;
    if (OB_FAIL(mut_row.rowkey_.deep_copy(cs_row.rowkey_, exec_ctx.rowkey_allocator_))) {
      LOG_WARN("failed to retain change stream row key", K(ret), K(cs_row.tablet_id_));
      break;
    }
    if (cs_row.rowkey_.get_obj_cnt() > 0 && cs_row.rowkey_.get_obj_ptr()[0].is_integer_type()) {
      cs_row.heap_pk_ = cs_row.rowkey_.get_obj_ptr()[0].get_int();
    }
    cs_row.new_row_        = mut_row.new_row_;
    cs_row.old_row_        = mut_row.old_row_;
    cs_row.seq_no_         = mut_row.seq_no_;
    cs_row.column_cnt_     = mut_row.get_column_cnt();
    const int64_t slice_id = cs_row.rowkey_.hash() % slice_count;
    if (OB_FAIL(exec_ctx.sub_tasks_.at(slice_id).add_row(cs_row))) {
      LOG_WARN("parse_redo_record: add_row failed", K(ret));
      break;
    }
    ++row_count;
  }
  return ret;
}

// ---------------------------------------------------------------------------
// Add one tx's redo records into existing subtasks.
// Iterates redo_list_, parses each redo record, dispatches rows by heap_pk range.
// Passes tx reference so parse_redo_record can check rollback visibility.
// ---------------------------------------------------------------------------
static int add_tx_redo_to_subtasks(ObCSTxInfo &tx,
                                   ObCSExecCtx &exec_ctx,
                                   int64_t &row_count)
{
  int ret = common::OB_SUCCESS;
  row_count = 0;
  for (int64_t i = 0; OB_SUCC(ret) && i < tx.redo_list_.count(); ++i) {
    ObCSRedoRecord &redo = tx.redo_list_.at(i);
    int64_t added = 0;
    if (OB_FAIL(parse_redo_record(redo, tx, exec_ctx, added))) {
    } else {
      row_count += added;
    }
  }
  return ret;
}

// ---------------------------------------------------------------------------
// run1: Dispatcher main loop.
//
// Key design: entries are read from ring buffer via get() (NOT pop).
// dispatch_sn_ tracks the read cursor; begin_sn() tracks the committed
// watermark (advanced by Worker calling release_batch after commit).
// On aggregation error, dispatch_sn_ is rolled back so entries can be
// retried in the next iteration.
// ---------------------------------------------------------------------------
void ObCSDispatcher::run1()
{
  lib::set_thread_name("CSDispatcher");

  dispatcher_epoch_ = ATOMIC_LOAD(&epoch_);
  bool init_applied_scn = false;
  while (!has_set_stop()) {
    int ret = OB_SUCCESS;
    if (!init_applied_scn) {
      if (OB_SUCCESS == init_applied_scn_()) {
        {
          // Startup uses the same gate as recovery: explicit refresh cannot
          // capture until the persisted applied_scn baseline is installed.
          common::ObSpinLockGuard guard(refresh_epoch_lock_);
          ATOMIC_STORE(&recovery_in_progress_, 0);
        }
        init_applied_scn = true;
      } else {
        usleep(500 * 1000);
        continue;
      }
    }
    // ① Epoch change detected → abort recovery.
    if (dispatcher_epoch_ != ATOMIC_LOAD(&epoch_)) {
      FLOG_INFO("ObCSDispatcher: batch failure detected, entering recovery",
               K(dispatcher_epoch_), K(ATOMIC_LOAD(&epoch_)));
      discard_preparations_();
      // Wait for all in-flight batches to finish their abort/cleanup.
      while (ATOMIC_LOAD(&active_batch_count_) > 0) {
        if (has_set_stop()) { break; }
        usleep(1000);
        if (REACH_TIME_INTERVAL(1 * 1000 * 1000)) {
          FLOG_INFO("ObCSDispatcher: recovery waiting for active batches",
                   K(ATOMIC_LOAD(&active_batch_count_)));
        }
      }
      if (has_set_stop()) {
        continue;  // Outer loop condition will exit.
      }
      const int reload_ret = init_applied_scn_();
      if (OB_SUCCESS != reload_ret) {
        LOG_WARN("ObCSDispatcher: failed to reload applied_scn during recovery",
                 KR(reload_ret));
        usleep(500 * 1000);
        continue;
      }
      share::server_service<ObChangeStreamMgr>()
          ->get_fetcher().reset_async_schema_state();
      // All batches cleaned up.  next_commit_sn_ was never advanced by the
      // failing batch, so it still points to the failure position.  Ring buffer
      // entries are intact (not popped).  Reset dispatch cursor to retry.
      dispatch_sn_ = get_next_commit_sn();
      {
        // A refresh that observed this epoch while recovery was in progress
        // must recapture after the persisted baseline and Fetcher state reset
        // are both complete.
        common::ObSpinLockGuard guard(refresh_epoch_lock_);
        dispatcher_epoch_ = ATOMIC_LOAD(&epoch_);
        ATOMIC_STORE(&recovery_in_progress_, 0);
      }
      LOG_INFO("ObCSDispatcher: recovery complete, retry from",
               K(dispatch_sn_), K(dispatcher_epoch_));
      continue;
    }

    // Workers consume batches in ring order. Evaluation may finish out of order.
    if (!preparations_.empty() && ATOMIC_LOAD(&preparations_.at(0)->ready_)) {
      BatchPreparation *job = preparations_.at(0);
      job->wait();
      ObCSExecCtx *ctx = job->ctx_;
      ret = job->status_;
      preparations_.remove(0);
      OB_DELETE(BatchPreparation, "CSPrepare", job);
      if (OB_FAIL(ret)) {
        LOG_WARN("change stream preparation failed", KR(ret), K(ctx->batch_sn_));
        OB_DELETE(ObCSExecCtx, "CSExecCtx", ctx);
        inc_epoch();
      } else if (OB_FAIL(dispatch_prepared_(ctx))) {
        inc_epoch();
      }
      continue;
    }
    if (!preparations_.empty()
        && (dispatch_sn_ >= tx_ring_.end_sn()
            || preparations_.count() >= config::ai_column_worker_thread_count())) {
      ob_usleep(1000);
      continue;
    }

    // ② Normal dispatch.
    if (dispatch_sn_ >= tx_ring_.end_sn()) {
      // Idle: wait for Fetcher to push new data (or 10s timeout as fallback).
      ObThreadCondGuard cond_guard(dispatch_cond_);
      if (dispatch_sn_ >= tx_ring_.end_sn()) {   // Re-check under lock to avoid missed signal.
        (void)dispatch_cond_.wait(10000);    // 10s timeout.
      }
      if (REACH_TIME_INTERVAL(5 * 1000 * 1000)) {
        LOG_INFO("CSDispatcher: idle waiting for new transactions",
                 K(dispatch_sn_), K(tx_ring_.begin_sn()), K(tx_ring_.end_sn()),
                 K(get_next_commit_sn()), K(ATOMIC_LOAD(&active_batch_count_)));
      }
    } else if (OB_FAIL(do_dispatch_())) {
      usleep(100 * 1000);  // Deliberate backoff on error.
    }
  }
  discard_preparations_();
}

int ObCSDispatcher::do_dispatch_()
{
  int ret = common::OB_SUCCESS;

  // Fast-path: if epoch already changed (prior batch failed while we were
  // returning from the last do_dispatch_), skip creating a new batch and let
  // run1()'s recovery logic kick in on the next iteration.
  if (dispatcher_epoch_ != ATOMIC_LOAD(&epoch_)) {
    LOG_INFO("CSDispatcher: do_dispatch_ skipped (epoch mismatch)",
             K(dispatcher_epoch_), K(ATOMIC_LOAD(&epoch_)));
    return OB_SUCCESS;
  }

  ObChangeStreamMgr *mgr = ::oceanbase::share::server_service<::oceanbase::share::ObChangeStreamMgr>();
  int64_t executor_count = mgr->get_worker().get_executor_count();
  ObCSExecCtx *exec_ctx = nullptr;

  // ── Phase 1: create context, aggregate txs, init plugins ──
  if (executor_count <= 0) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(exec_ctx = OB_NEW(ObCSExecCtx, common::ObMemAttr("CSExecCtx")))) {
    ret = common::OB_ALLOCATE_MEMORY_FAILED;
  } else {
    exec_ctx->create_time_ = ObTimeUtil::current_time();
    exec_ctx->batch_sn_ = dispatch_sn_;
    exec_ctx->switchover_epoch_ = server_switchover_epoch();
    exec_ctx->epoch_ = dispatcher_epoch_;  // Use dispatcher's local epoch, not the global atomic.
    // Rationale: if a worker just inc_epoch() due to a prior batch failure,
    // ATOMIC_LOAD(&epoch_) would give the new epoch, making workers unable
    // to detect that this batch should be aborted.  dispatcher_epoch_ is
    // only updated after recovery completes, which is the correct semantics.
    if (OB_FAIL(exec_ctx->sub_tasks_.prepare_allocate(executor_count))) {
    } else {
      for (int64_t i = 0; i < executor_count; ++i) {
        exec_ctx->sub_tasks_.at(i).set_exec_ctx(exec_ctx);
      }
    }
  }
  while (OB_SUCC(ret) && exec_ctx->row_count_ < CS_AGGREGATE_ROW_THRESHOLD) {
    ObCSTxInfo *tx = nullptr;
    int64_t added = 0;
    if (OB_FAIL(tx_ring_.get(dispatch_sn_, tx))) {
      if (ret != OB_ERR_OUT_OF_UPPER_BOUND) {
      } else {
        ret = OB_SUCCESS;
        if (ObTimeUtil::current_time() - exec_ctx->create_time_ < 2 * 1000 * 1000
            && active_batch_count_ > 0) {
          ob_usleep(5 * 1000);
        } else {
          break;
        }
      }
    } else if (tx->commit_version_ <= get_applied_scn()) {
      LOG_WARN("CSDispatcher: skip tx (commit_version <= applied_scn)",
               K(exec_ctx->batch_sn_), K(dispatch_sn_), K(tx->tx_id_),
               K(tx->commit_version_), "applied_scn", get_applied_scn());
      if (ATOMIC_BCAS(&next_commit_sn_, dispatch_sn_, dispatch_sn_ + 1)) {
        bool popped = false;
        ObCSTxInfo *pop_tx = nullptr;
        struct AlwaysTrue { bool operator()(int64_t, ObCSTxInfo *) const { return true; } } cond;
        (void)tx_ring_.pop(cond, pop_tx, popped, false);
        if (popped && OB_NOT_NULL(pop_tx)) {
          ::oceanbase::share::server_service<::oceanbase::share::ObChangeStreamMgr>()->get_fetcher().release_committed_tx(pop_tx->tx_id_);
        }
        dispatch_sn_++;
        if (exec_ctx->tx_list_.count() == 0) {
          exec_ctx->batch_sn_ = dispatch_sn_;
        }
      } else {
        break;
      }
    } else if (exec_ctx->schema_version_ <= 0 && FALSE_IT(exec_ctx->schema_version_ = tx->schema_version_)) {
    } else if (tx->schema_version_ != exec_ctx->schema_version_) {
      LOG_WARN("CSDispatcher: schema_version mismatch",
               K(dispatch_sn_), K(tx->schema_version_), K(exec_ctx->schema_version_));
      break;
    } else if (tx->commit_version_ > exec_ctx->max_commit_scn_
               && FALSE_IT(exec_ctx->max_commit_scn_ = tx->commit_version_)) {
    } else if (OB_FAIL(add_tx_redo_to_subtasks(*tx, *exec_ctx, added))) {
    } else if (OB_FAIL(exec_ctx->tx_list_.push_back(tx))) {
    } else {
      exec_ctx->row_count_ += added;
      dispatch_sn_++;
      LOG_INFO("add tx", K(tx->tx_id_), K(added), K(exec_ctx->batch_sn_), K(dispatch_sn_),
          K(tx->commit_version_), K(tx->in_dispatch_time_), "delay", tx->in_dispatch_time_ - tx->commit_version_/1000);
    }
  }

  // Guard: if no transactions were aggregated, skip the rest.
  if (OB_SUCC(ret) && exec_ctx->tx_list_.count() == 0) {
    OB_DELETE(ObCSExecCtx, "CSExecCtx", exec_ctx);
    exec_ctx = nullptr;
    return OB_SUCCESS;
  }

  BatchPreparation *job = nullptr;
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(exec_ctx->init_plugins())) {
  } else if (OB_ISNULL(job = OB_NEW(BatchPreparation, ObMemAttr("CSPrepare"), exec_ctx))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    job->set_run_wrapper(server_runtime());
    if (OB_FAIL(job->init())) {
    } else if (OB_FAIL(preparations_.push_back(job))) {
    } else if (OB_FAIL(job->start())) {
      preparations_.pop_back();
    }
  }
  if (OB_FAIL(ret)) {
    if (job != nullptr) {
      OB_DELETE(BatchPreparation, "CSPrepare", job);
    }
    if (exec_ctx != nullptr) {
      dispatch_sn_ = exec_ctx->batch_sn_;
      OB_DELETE(ObCSExecCtx, "CSExecCtx", exec_ctx);
    }
  }
  return ret;
}

int ObCSDispatcher::dispatch_prepared_(ObCSExecCtx *exec_ctx)
{
  int ret = OB_SUCCESS;
  bool batch_in_flight = false;
  ObChangeStreamMgr *mgr = server_service<ObChangeStreamMgr>();
  bool trans_started = false;
  // Bump worker timeout to 5 minutes so that ObInnerSQLConnection propagates
  // the same value to session's ob_query_timeout / ob_trx_timeout when the
  // batch's inner-SQL statements are executed.
  static const int64_t CS_DISPATCH_TRANS_TIMEOUT_US = 5L * 60L * 1000L * 1000L;
  const int64_t saved_worker_timeout_ts = THIS_WORKER.get_timeout_ts();
  THIS_WORKER.set_timeout_ts(ObTimeUtil::current_time() + CS_DISPATCH_TRANS_TIMEOUT_US);
  if (!server_is_write_enabled() || exec_ctx->switchover_epoch_ != server_switchover_epoch()) {
    ret = OB_NOT_MASTER;
  } else if (OB_FAIL(exec_ctx->trans_.start(GCTX.sql_proxy_))) {
  } else {
    trans_started = true;
  }
  THIS_WORKER.set_timeout_ts(saved_worker_timeout_ts);

  // ── Phase 2: push subtasks to workers ──
  // task_count_ is set once and NEVER modified afterwards; this avoids a
  // race where workers compare task_finish_ against a stale task_count_.
  // active_batch_count_ MUST be incremented before any push, so that even
  // if the last-worker fires immediately, the count is already > 0.
  if (OB_SUCC(ret)) {
    int64_t debug_start = ObTimeUtil::current_time();
    DEBUG_SYNC(CS_ASYNC_VECTOR_INDEX_BEFORE_APPLY);
    int64_t debug_end = ObTimeUtil::current_time();
    if (debug_end - debug_start > 10 * 1000) {
      FLOG_INFO("DEBUG_SYNC wait", K(debug_end - debug_start));
    }
    const int64_t total_subtask_cnt = exec_ctx->sub_tasks_.count();
    exec_ctx->task_count_ = total_subtask_cnt;
    ATOMIC_INC(&active_batch_count_);

    int64_t pushed = 0;
    for (int64_t i = 0; i < total_subtask_cnt; ++i) {
      if (OB_FAIL(mgr->get_worker().push_subtask(i, &exec_ctx->sub_tasks_.at(i)))) {
        break;
      }
      pushed++;
    }

    if (pushed > 0) {
      batch_in_flight = true;
    }

    LOG_INFO("CSDispatcher: subtasks pushed to workers", K(pushed), K(total_subtask_cnt));

    const int64_t unpushed = total_subtask_cnt - pushed;
    if (unpushed > 0) {
      // Push failure (partial or total).  Instead of adjusting task_count_
      // (which races with workers' last-worker check), we bump task_finish_
      // for the unpushed tasks and let ATOMIC_AAF determine the last finisher.
      ATOMIC_AAF(&exec_ctx->task_fail_, 1);
      const int64_t finished = ATOMIC_AAF(&exec_ctx->task_finish_, unpushed);
      if (finished == exec_ctx->task_count_) {
        // All pushed workers already finished — dispatcher is last finisher.
        if (trans_started) {
          (void)exec_ctx->trans_.end(false);
        }
        inc_epoch();  // Signal subsequent batches to abort.
        dec_active_batch_count();
        OB_DELETE(ObCSExecCtx, "CSExecCtx", exec_ctx);
        exec_ctx = nullptr;
        batch_in_flight = false;
      }
      ret = OB_SUCCESS;  // Workers / dispatcher already handling cleanup.
    }
  }

  // ── Error cleanup (Phase 1 errors, or Phase 2 with zero pushed) ──
  if (OB_FAIL(ret) && !batch_in_flight && OB_NOT_NULL(exec_ctx)) {
    if (trans_started) {
      (void)exec_ctx->trans_.end(false);
    }
    // destroy_plugins() is called by ~ObCSExecCtx() -> reset().
    OB_DELETE(ObCSExecCtx, "CSExecCtx", exec_ctx);
    exec_ctx = nullptr;
  }
  return ret;
}

void ObCSExecCtx::reset()
{
  task_count_ = 0;
  task_finish_ = 0;
  task_fail_ = 0;
  row_count_ = 0;
  max_commit_scn_ = 0;
  schema_version_ = 0;
  switchover_epoch_ = 0;
  epoch_ = 0;
  batch_sn_ = 0;
  tx_list_.reset();
  sub_tasks_.reset();
  destroy_plugins();
  rowkey_allocator_.reset();
  MEMSET(plugins_, 0, sizeof(plugins_));
  plugin_cnt_ = 0;
  process_cnt_ =0;
  create_time_ = 0;
  process_time_ = 0;
}

int ObCSExecCtx::init_plugins()
{
  int ret = common::OB_SUCCESS;
  static_assert(CS_PLUGIN_MAX_TYPE <= CS_MAX_PLUGIN_COUNT,
                "plugins_ array in ObCSExecCtx is too small for CS_PLUGIN_MAX_TYPE");
  ObCSPluginRegistry &registry = ObCSPluginRegistry::get_instance();
  plugin_cnt_ = CS_MAX_PLUGIN_COUNT;
  for (int64_t i = 0; OB_SUCC(ret) && i < CS_MAX_PLUGIN_COUNT; ++i) {
    ObCSPluginFactoryFunc factory = registry.get_factory(static_cast<CS_PLUGIN_TYPE>(i));
    if (factory != nullptr) {
      plugins_[i] = factory();
      if (OB_ISNULL(plugins_[i])) {
        ret = common::OB_ALLOCATE_MEMORY_FAILED;
      } else if (OB_FAIL(plugins_[i]->init())) {
      }
    }
  }
  if (OB_FAIL(ret)) {
    destroy_plugins();
  }
  return ret;
}

void ObCSExecCtx::destroy_plugins()
{
  for (int64_t i = 0; i < plugin_cnt_; ++i) {
    if (plugins_[i] != nullptr) {
      plugins_[i]->destroy();
      OB_DELETE(ObCSPlugin, "CSPlugin", plugins_[i]);
      plugins_[i] = nullptr;
    }
  }
}

int ObCSExecSubTask::add_row(const ObCSRow &row)
{
  return rows_.push_back(row);
}

// ---------------------------------------------------------------------------
// release_batch: called by the last Worker of a batch after commit/rollback,
// while this batch still holds the serial-commit "lock" (next_commit_sn_ ==
// batch_sn_).  Pops num_tx entries from the ring buffer (advancing begin_sn_)
// and calls Fetcher::release_committed_tx() to remove from tx_info_ map,
// free redo buffers, and free the ObCSTxInfo object.
// ---------------------------------------------------------------------------
void ObCSDispatcher::release_batch(ObCSExecCtx *ctx)
{
  int ret = common::OB_SUCCESS;
  if (OB_ISNULL(ctx)) {
    ret = OB_ERR_UNEXPECTED;
    LOG_ERROR("ObCSDispatcher: release_batch ctx is null", KR(ret), KP(ctx));
    return;
  }
  ObCSFetcher &fetcher = ::oceanbase::share::server_service<::oceanbase::share::ObChangeStreamMgr>()->get_fetcher();

  struct AlwaysTrue {
    bool operator()(int64_t /*sn*/, ObCSTxInfo *) const { return true; }
  } cond;

  const int64_t num_tx = ctx->tx_list_.count();
  for (int64_t i = 0; i < num_tx; ++i) {
    bool popped = false;
    ObCSTxInfo *tx = nullptr;
    if (OB_FAIL(tx_ring_.pop(cond, tx, popped, false)) || !popped) {
      // Ring buffer pop should never fail here: these entries were successfully
      // set() by Fetcher and are in [begin_sn, end_sn).  A failure indicates
      // ring buffer corruption or a programming error.  Continuing would leave
      // next_commit_sn_ inconsistent with begin_sn, causing cascading failures.
      LOG_ERROR("FATAL: release_batch pop failed — aborting to prevent data corruption",
                K(ret), K(popped), K(i), K(num_tx),
                K(ctx->batch_sn_), K(tx_ring_.begin_sn()), K(tx_ring_.end_sn()));
      ob_abort();
    }
    if (OB_NOT_NULL(tx)) {
      (void)fetcher.release_committed_tx(tx->tx_id_);
    }
  }

  // Advance serial commit cursor so next batch can proceed.
  set_next_commit_sn(ctx->batch_sn_ + num_tx);

}



}  // namespace share
}  // namespace oceanbase
