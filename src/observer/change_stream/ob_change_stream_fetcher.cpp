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
#include "share/ob_debug_sync.h"
#include "lib/allocator/ob_malloc.h"
#include "lib/thread/ob_thread_name.h"
#include "lib/utility/serialization.h"
#include "observer/change_stream/ob_change_stream_fetcher.h"
#include "observer/change_stream/ob_change_stream_mgr.h"
#include "share/ob_global_stat_proxy.h"
#include "storage/tx/ob_tx_log.h"
#include "storage/tx/ob_multi_data_source.h"
#include "storage/memtable/ob_memtable_mutator.h"
#include "share/inner_table/ob_inner_table_schema_constants.h"
#include "share/schema/ob_multi_version_schema_service.h"
#include "share/schema/ob_schema_service.h"
#include "share/schema/ob_schema_struct.h"
#include "share/schema/ob_schema_getter_guard.h"
#include "share/schema/ob_schema_publish_signal.h"
#include "observer/vector_index/ob_vector_index_util.h"
#include "share/log/ob_log_base_header.h"
#include "storage/ls/ob_ls.h"
#include "storage/tx_storage/ob_ls_service.h"
#include "logservice/ob_log_handler.h"
#include "logservice/wal_adapter/env.h"
#include "storage/tx/ob_ts_mgr.h"
#include <algorithm>

namespace oceanbase
{
namespace share
{

ObCSFetcher::ObCSFetcher()
  : share::ObThreadPool(1),
    is_inited_(false),
    dispatcher_(nullptr),
    wal_env_(nullptr),
    read_handle_(),
    iter_(),
    log_ready_(),
    wake_armed_(0),
    current_lsn_(),
    min_dep_lsn_(),
    processed_end_lsn_(0),
    current_scn_(),
    current_schema_version_(0),
    total_tx_committed_(0),
    running_mode_(IDLE),
    pending_ready_schema_version_(0),
    async_schema_state_(),
    current_processing_tx_id_(),
    schema_publish_signal_(nullptr),
    observed_schema_publish_epoch_(0)
{
}

ObCSFetcher::~ObCSFetcher()
{
  destroy();
}

int ObCSFetcher::init(
    ObCSDispatcher *dispatcher,
    wal::Env &wal_env,
    schema::ObSchemaPublishSignal &schema_publish_signal,
    lib::IRunWrapper *run_wrapper)
{
  int ret = common::OB_SUCCESS;
  if (is_inited_) {
    ret = common::OB_INIT_TWICE;
  } else if (OB_ISNULL(dispatcher)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(tx_info_.create(CS_FETCHER_TX_INFO_BUCKET_CNT, "CSFetcherTx"))) {
    LOG_WARN("CSFetcher: fail to create tx_info map", KR(ret));
  } else if (FALSE_IT(ObThreadPool::set_run_wrapper(run_wrapper))) {
  } else if (OB_FAIL(ObThreadPool::init())) {
    LOG_WARN("CSFetcher: fail to init thread pool", KR(ret));
  } else if (OB_FAIL(schema_state_cond_.init(ObWaitEventIds::THREAD_IDLING_COND_WAIT))) {
    LOG_WARN("CSFetcher: fail to init schema_state_cond", KR(ret));
  } else {
    dispatcher_ = dispatcher;
    wal_env_ = &wal_env;
    schema_publish_signal_ = &schema_publish_signal;
    observed_schema_publish_epoch_ = schema_publish_signal.current_epoch();
    current_scn_.set_min();
    total_tx_committed_ = 0;
    is_inited_ = true;
  }
  return ret;
}

int ObCSFetcher::init_consumption_position_()
{
  int ret = common::OB_SUCCESS;
  int64_t persisted_min_dep_lsn = 0;
  wal::LSN start_lsn;
  wal::LSN base_lsn;
  wal::LSN end_lsn;
  wal::LSN cached_min_dep_lsn;
  storage::ObLS *ls = nullptr;
  logservice::ObLogHandler *log_handler = nullptr;
  if (OB_ISNULL(GCTX.sql_proxy_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(ObGlobalStatProxy::get_change_stream_min_dep_lsn(
                 *GCTX.sql_proxy_, false, persisted_min_dep_lsn))) {
    LOG_WARN("CSFetcher: fail to load change_stream_min_dep_lsn", KR(ret));
  } else if (OB_FAIL(share::server_service<storage::ObLSService>()->get_ls(ls))) {
    LOG_WARN("CSFetcher: fail to get log stream for consumption position", KR(ret));
  } else if (OB_ISNULL(log_handler = ls->get_log_handler())) {
    ret = OB_ERR_UNEXPECTED;
    LOG_WARN("CSFetcher: log handler is null", KR(ret));
  } else if (OB_FAIL(log_handler->get_base_lsn(base_lsn))) {
    LOG_WARN("CSFetcher: fail to get WAL base_lsn", KR(ret));
  } else if (OB_FAIL(log_handler->get_end_lsn(end_lsn))) {
    LOG_WARN("CSFetcher: fail to get WAL end_lsn", KR(ret));
  } else if (!base_lsn.is_valid() || !end_lsn.is_valid() || base_lsn > end_lsn) {
    ret = OB_ERR_UNEXPECTED;
    LOG_WARN("CSFetcher: invalid WAL restart boundaries",
             KR(ret), K(base_lsn), K(end_lsn));
  } else {
    start_lsn = base_lsn;

    if (persisted_min_dep_lsn >= 0) {
      const wal::LSN persisted_lsn(persisted_min_dep_lsn);
      if (persisted_lsn.is_valid() && persisted_lsn <= end_lsn) {
        if (start_lsn < persisted_lsn) {
          start_lsn = persisted_lsn;
        }
      } else {
        LOG_WARN("CSFetcher: ignore out-of-range persisted min_dep_lsn",
                 K(persisted_min_dep_lsn), K(base_lsn), K(end_lsn));
      }
    } else {
      LOG_WARN("CSFetcher: ignore negative persisted min_dep_lsn", K(persisted_min_dep_lsn));
    }

    const int cached_ret = get_min_dep_lsn(cached_min_dep_lsn);
    if (OB_SUCCESS == cached_ret) {
      if (cached_min_dep_lsn > end_lsn) {
        ret = OB_ERR_UNEXPECTED;
        LOG_WARN("CSFetcher: cached min_dep_lsn is beyond WAL end",
                 KR(ret), K(cached_min_dep_lsn), K(end_lsn));
      } else if (start_lsn < cached_min_dep_lsn) {
        start_lsn = cached_min_dep_lsn;
      }
    } else if (OB_EAGAIN != cached_ret) {
      ret = cached_ret;
      LOG_WARN("CSFetcher: fail to get cached min_dep_lsn", KR(ret));
    }

    if (OB_SUCC(ret) && current_lsn_.is_valid()) {
      if (current_lsn_ > end_lsn) {
        ret = OB_ERR_UNEXPECTED;
        LOG_WARN("CSFetcher: current_lsn is beyond WAL end",
                 KR(ret), K(current_lsn_), K(end_lsn));
      } else if (start_lsn < current_lsn_) {
        start_lsn = current_lsn_;
      }
    }

    if (OB_SUCC(ret)) {
      if (OB_FAIL(read_handle_.seek(start_lsn, iter_))) {
        LOG_WARN("CSFetcher: fail to seek log iterator by restart boundary", KR(ret), K(start_lsn));
      } else {
        current_lsn_ = start_lsn;
        ATOMIC_STORE(&processed_end_lsn_, static_cast<int64_t>(start_lsn.val_));
        FLOG_INFO("CSFetcher: initialized consumption position",
                  K(start_lsn), K(base_lsn), K(end_lsn),
                  K(persisted_min_dep_lsn), K(cached_min_dep_lsn));
      }
    }
  }
  if (OB_SUCC(ret)) {
    if (OB_ISNULL(GCTX.schema_service_)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (current_schema_version_ > 0) {
      // ACTIVE is entered only after an exact runtime schema version is ready.
      // Keep that version even when CREATE DDL logs were already reclaimed.
      LOG_INFO("CSFetcher: keep ready runtime schema version for iterator init",
               K(current_schema_version_));
    } else if (0 == start_lsn.val_) {
      current_scn_.set_min();
      LOG_INFO("CSFetcher: min_dep_lsn is 0, schema_version stays 0");
    } else {
      int64_t timestamp_us = 0;
      const char *peek_buf = nullptr;
      int64_t peek_buf_len = 0;
      wal::LSN peek_lsn;
      if (OB_FAIL(iter_.next())) {
        if (OB_ITER_END == ret) {
          ret = OB_SUCCESS;
          current_scn_.set_min();
          LOG_INFO("CSFetcher: no logs at min_dep_lsn, schema_version stays 0");
        } else {
        }
      } else if (OB_FAIL(iter_.get_entry(peek_buf, peek_buf_len, current_scn_, peek_lsn))) {
        LOG_WARN("CSFetcher: fail to get_entry for schema init", KR(ret));
      } else {
        timestamp_us = current_scn_.convert_to_ts(true /* ignore_invalid */);
        if (timestamp_us <= 0) {
          LOG_WARN("CSFetcher: scn convert_to_ts invalid, schema_version stays 0");
        } else {
          schema::ObRefreshSchemaStatus schema_status;
          
          
          if (OB_FAIL(GCTX.schema_service_->get_schema_version_by_timestamp(
                          schema_status, timestamp_us, current_schema_version_))) {
            LOG_WARN("CSFetcher: get_schema_version_by_timestamp failed", KR(ret), K(timestamp_us));
          } else if (current_schema_version_ <= 0 || !ObSchemaService::is_formal_version(current_schema_version_)) {
            ret = OB_SCHEMA_EAGAIN;
          } else {
            LOG_INFO("CSFetcher: schema version initialized by SCN", K(current_schema_version_));
          }
        }
        if (OB_SUCC(ret) && OB_FAIL(read_handle_.seek(start_lsn, iter_))) {
        }
      }
    }
  }
  return ret;
}

int ObCSFetcher::bind_log_()
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(wal_env_)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(wal_env_->open(read_handle_))) {
  } else if (OB_FAIL(read_handle_.register_file_size_cb(this))) {
    LOG_WARN("CSFetcher: fail to register log notification", KR(ret));
  }
  return ret;
}

void ObCSFetcher::unbind_log_()
{
  ATOMIC_STORE(&wake_armed_, 0);
  iter_.destroy();
  if (read_handle_.is_valid()) {
    // close unregisters and drains callbacks before the condition can be destroyed.
    wal_env_->close(read_handle_);
  }
}

int ObCSFetcher::next_log_()
{
  const uint32_t key_before_arm = log_ready_.get_key();
  ATOMIC_STORE(&wake_armed_, 1);
  int ret = OB_SUCCESS;
  if (has_set_stop()) {
    ret = OB_CANCELED;
  } else if (OB_ITER_END == (ret = iter_.next()) && !has_set_stop()) {
    (void)log_ready_.wait(key_before_arm, CS_FETCHER_ITER_END_SLEEP_US);
  }
  ATOMIC_STORE(&wake_armed_, 0);
  return ret;
}

int ObCSFetcher::update_end_lsn(const wal::LSN &end_lsn, const SCN &end_scn)
{
  UNUSED(end_lsn);
  UNUSED(end_scn);
  if (ATOMIC_BCAS(&wake_armed_, 1, 0)) {
    log_ready_.signal();
  }
  return OB_SUCCESS;
}

int ObCSFetcher::start()
{
  int ret = common::OB_SUCCESS;
  if (!is_inited_) {
    ret = common::OB_NOT_INIT;
  } else if (OB_FAIL(ObThreadPool::start())) {
    LOG_WARN("CSFetcher: fail to start thread pool", KR(ret));
  }
  return ret;
}

void ObCSFetcher::stop()
{
  ObThreadPool::stop();
  log_ready_.signal();
  if (OB_NOT_NULL(schema_publish_signal_)) {
    schema_publish_signal_->wake_waiters();
  }
  {
    ObThreadCondGuard guard(schema_state_cond_);
    schema_state_cond_.broadcast();
  }
}

void ObCSFetcher::wait()
{
  ObThreadPool::wait();
}

void ObCSFetcher::destroy()
{
  if (is_inited_) {
    stop();
    wait();
    unbind_log_();
    // Clean up any remaining in-flight transactions.
    for (common::hash::ObHashMap<int64_t, ObCSTxInfo *>::iterator it = tx_info_.begin();
         it != tx_info_.end(); ++it) {
      if (OB_NOT_NULL(it->second)) {
        it->second->destroy();
        OB_DELETE(ObCSTxInfo, "CSTxInfo", it->second);
      }
    }
    tx_info_.destroy();
    schema_state_cond_.destroy();
    dispatcher_ = nullptr;
    wal_env_ = nullptr;
    schema_publish_signal_ = nullptr;
    observed_schema_publish_epoch_ = 0;
    current_lsn_.reset();
    ATOMIC_STORE(&min_dep_lsn_.val_, wal::LOG_INVALID_LSN_VAL);
    ATOMIC_STORE(&processed_end_lsn_, 0);
    current_scn_.reset();
    pending_ready_schema_version_ = 0;
    async_schema_state_.reset();
    is_inited_ = false;
  }
}

void ObCSTxInfo::destroy()
{
  for (int64_t i = 0; i < redo_list_.count(); ++i) {
    if (redo_list_.at(i).redo_buf_ != nullptr) {
      common::ob_free(redo_list_.at(i).redo_buf_);
      redo_list_.at(i).redo_buf_ = nullptr;
    }
  }
  redo_list_.reset();
  reset();
}

// ---------------------------------------------------------------------------
// calc_min_dep_lsn_: capture end_lsn first, then use a version-matched ready proof.
//   With async-index tables: min(tx_info_.start_lsn) if non-empty, else current_lsn_.
//   Without async-index tables: end_lsn — allow WAL to reclaim up to the log tail.
//   A schema mismatch/error is fail-closed: caller must not advance.
// ---------------------------------------------------------------------------

int ObCSFetcher::get_min_dep_lsn(wal::LSN &min_lsn) const
{
  int ret = OB_SUCCESS;
  min_lsn.val_ = ATOMIC_LOAD(&min_dep_lsn_.val_);
  if (!min_lsn.is_valid()) {
    ret = OB_EAGAIN;
  }
  return ret;
}

int ObCSFetcher::calc_min_dep_lsn_(wal::LSN &min_lsn)
{
  int ret = OB_SUCCESS;
  min_lsn.reset();

  wal::LSN end_lsn;
  storage::ObLS *ls = nullptr;
  logservice::ObLogHandler *log_handler = nullptr;
  if (OB_FAIL(share::server_service<storage::ObLSService>()->get_ls(ls))) {
    return ret;
  } else if (OB_ISNULL(log_handler = ls->get_log_handler())) {
    ret = OB_ERR_UNEXPECTED;
    return ret;
  } else if (OB_FAIL(log_handler->get_end_lsn(end_lsn))) {
    return ret;
  }
  DEBUG_SYNC(CS_FETCHER_AFTER_MIN_DEP_END_LSN);

  int64_t runtime_schema_version = 0;
  ObCSAsyncSchemaState state;
  if (OB_FAIL(get_runtime_schema_version_(runtime_schema_version))) {
    LOG_WARN("CSFetcher: fail to get runtime schema version for min_dep_lsn", KR(ret));
    return ret;
  } else if (OB_FAIL(get_async_schema_state(state))) {
    LOG_WARN("CSFetcher: fail to get async schema state for min_dep_lsn", KR(ret));
    return ret;
  } else if (state.error_code_ != OB_SUCCESS) {
    ret = state.error_code_;
    LOG_WARN("CSFetcher: async schema state has error, do not advance min_dep_lsn",
             KR(ret), K(runtime_schema_version), K(state));
    return ret;
  } else if (state.ready_schema_version_ != runtime_schema_version) {
    ret = OB_EAGAIN;
    LOG_INFO("CSFetcher: schema state is not ready, do not advance min_dep_lsn",
             KR(ret), K(runtime_schema_version), K(state));
    return ret;
  }

  if (!state.has_async_index_) {
    min_lsn = end_lsn;
    return OB_SUCCESS;
  }

  // Has async-index tables: retain logs up to the earliest in-flight transaction.
  if (!tx_info_.empty()) {
    wal::LSN tx_min;
    tx_min.reset();
    for (common::hash::ObHashMap<int64_t, ObCSTxInfo *>::const_iterator it = tx_info_.begin();
         it != tx_info_.end(); ++it) {
      if (OB_NOT_NULL(it->second) && it->second->start_lsn_.is_valid()) {
        if (!tx_min.is_valid() || it->second->start_lsn_ < tx_min) {
          tx_min = it->second->start_lsn_;
        }
      }
    }
    min_lsn = tx_min.is_valid() ? tx_min : current_lsn_;
  } else {
    min_lsn = current_lsn_;
  }
  if (!min_lsn.is_valid()) {
    ret = OB_EAGAIN;
    LOG_INFO("CSFetcher: current_lsn is not ready, do not advance min_dep_lsn", KR(ret), K(state));
  }
  return ret;
}

void ObCSFetcher::publish_min_dep_lsn_(const wal::LSN &min_lsn)
{
  if (!min_lsn.is_valid()) {
    LOG_WARN_RET(OB_INVALID_ARGUMENT, "CSFetcher: cannot publish invalid min_dep_lsn", K(min_lsn));
  } else {
    wal::LSN old_min_lsn;
    old_min_lsn.val_ = ATOMIC_LOAD(&min_dep_lsn_.val_);
    if (!old_min_lsn.is_valid() || old_min_lsn < min_lsn) {
      ATOMIC_STORE(&min_dep_lsn_.val_, min_lsn.val_);
    }
  }
}

int ObCSFetcher::get_runtime_schema_version_(int64_t &schema_version) const
{
  int ret = OB_SUCCESS;
  schema_version = 0;
  if (OB_ISNULL(GCTX.schema_service_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(GCTX.schema_service_->get_runtime_refreshed_schema_version(schema_version))) {
    LOG_WARN("CSFetcher: get_runtime_refreshed_schema_version failed", KR(ret));
  } else if (schema_version <= 0 || !ObSchemaService::is_formal_version(schema_version)) {
    ret = OB_SCHEMA_EAGAIN;
    LOG_WARN("CSFetcher: runtime schema version is not formal", KR(ret), K(schema_version));
  }
  return ret;
}

int ObCSFetcher::get_async_schema_state(ObCSAsyncSchemaState &state)
{
  int ret = OB_SUCCESS;
  if (!is_inited_) {
    ret = OB_NOT_INIT;
  } else {
    ObThreadCondGuard guard(schema_state_cond_);
    state = async_schema_state_;
  }
  return ret;
}

int ObCSFetcher::wait_async_schema_ready(
    const int64_t schema_version,
    const int64_t abs_timeout_us,
    ObCSAsyncSchemaState &state)
{
  int ret = OB_SUCCESS;
  bool ready = false;
  while (OB_SUCC(ret) && !ready) {
    int64_t runtime_schema_version = 0;
    const int64_t now = ObTimeUtility::current_time();
    if (now >= abs_timeout_us) {
      ret = OB_TIMEOUT;
    } else if (OB_FAIL(get_runtime_schema_version_(runtime_schema_version))) {
      LOG_WARN("CSFetcher: fail to read runtime schema while waiting ready", KR(ret));
    } else if (runtime_schema_version != schema_version) {
      ret = OB_EAGAIN;
    } else {
      ObThreadCondGuard guard(schema_state_cond_);
      state = async_schema_state_;
      if (state.ready_schema_version_ == schema_version
          && state.error_code_ == OB_SUCCESS) {
        ready = true;
      } else if (state.error_code_ != OB_SUCCESS) {
        ret = state.error_code_;
      } else {
        const int64_t wait_us = std::min<int64_t>(
            100 * 1000, abs_timeout_us - ObTimeUtility::current_time());
        if (wait_us > 0) {
          const int wait_ret = schema_state_cond_.wait_us(wait_us);
          if (wait_ret != OB_SUCCESS && wait_ret != OB_TIMEOUT) {
            ret = wait_ret;
          }
        }
      }
    }
  }
  return ret;
}

void ObCSFetcher::reset_async_schema_state()
{
  {
    ObThreadCondGuard guard(schema_state_cond_);
    async_schema_state_.reset();
    schema_state_cond_.broadcast();
  }
  if (OB_NOT_NULL(schema_publish_signal_)) {
    schema_publish_signal_->wake_waiters();
  }
}

void ObCSFetcher::publish_schema_state_(
    const int64_t schema_version,
    const bool has_async_index,
    const bool advance_drained_version)
{
  ObThreadCondGuard guard(schema_state_cond_);
  async_schema_state_.ready_schema_version_ = schema_version;
  async_schema_state_.has_async_index_ = has_async_index;
  async_schema_state_.error_code_ = OB_SUCCESS;
  if (advance_drained_version
      && schema_version > async_schema_state_.last_no_async_index_drained_schema_version_) {
    async_schema_state_.last_no_async_index_drained_schema_version_ = schema_version;
  }
  schema_state_cond_.broadcast();
}

void ObCSFetcher::publish_schema_error_(const int error_code)
{
  ObThreadCondGuard guard(schema_state_cond_);
  async_schema_state_.error_code_ = error_code;
  schema_state_cond_.broadcast();
}

// Check exactly schema_version.  A guard for another version is never accepted
// as proof for refresh/min_dep decisions.
int ObCSFetcher::check_has_change_stream_tables_(
    const int64_t schema_version,
    bool &has_async)
{
  int ret = OB_SUCCESS;
  has_async = false;
  if (OB_ISNULL(GCTX.schema_service_) || schema_version <= 0) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    schema::ObSchemaGetterGuard guard;
    int64_t guard_schema_version = 0;
    if (OB_FAIL(GCTX.schema_service_->get_runtime_schema_guard(guard, schema_version))) {
      LOG_WARN("CSFetcher: fail to get exact runtime schema guard", KR(ret), K(schema_version));
    } else if (OB_FAIL(guard.get_schema_version(guard_schema_version))) {
      LOG_WARN("CSFetcher: fail to get guard schema version", KR(ret), K(schema_version));
    } else if (guard_schema_version != schema_version) {
      ret = OB_SCHEMA_EAGAIN;
      LOG_WARN("CSFetcher: runtime schema guard version mismatch",
               KR(ret), K(schema_version), K(guard_schema_version));
    } else {
      bool has_ivf_index = false;
      common::ObArray<uint64_t> table_ids;
      if (OB_FAIL(guard.get_vector_info_index_ids_in_runtime( has_ivf_index, table_ids))) {
        LOG_WARN("CSFetcher: fail to get_vector_info_index_ids_in_runtime", KR(ret));
      } else {
        for (int64_t i = 0; !has_async && i < table_ids.count(); ++i) {
          const schema::ObTableSchema *table_schema = nullptr;
          if (OB_FAIL(guard.get_table_schema( table_ids.at(i), table_schema))) {
            LOG_WARN("CSFetcher: fail to get_table_schema for vector index", KR(ret), K(table_ids.at(i)));
          } else if (OB_ISNULL(table_schema) || !table_schema->is_vec_index()) {
            continue;
          } else {
            const common::ObString &index_params = table_schema->get_index_params();
            if (index_params.empty()) {
              continue;
            }
            share::ObVectorIndexType index_type = share::ObVectorIndexType::VIT_MAX;
            if (table_schema->is_vec_ivf_index()) {
              index_type = share::ObVectorIndexType::VIT_IVF_INDEX;
            } else if (table_schema->is_vec_hnsw_index()) {
              index_type = share::ObVectorIndexType::VIT_HNSW_INDEX;
            } else if (table_schema->is_vec_spiv_index()) {
              index_type = share::ObVectorIndexType::VIT_SPIV_INDEX;
            }
            if (index_type != share::ObVectorIndexType::VIT_MAX) {
              share::ObVectorIndexParam param;
              if (OB_FAIL(share::ObVectorIndexUtil::parser_params_from_string(
                              index_params, index_type, param, false))) {
                LOG_WARN("CSFetcher: fail to parser_params_from_string", KR(ret), K(table_ids.at(i)));
              } else if (param.sync_mode_async_) {
                has_async = true;
              }
            }
          }
        }
      }
      if (OB_SUCC(ret) && !has_async) {
        common::ObArray<const schema::ObTableSchema *> tables;
        if (OB_FAIL(guard.get_table_schemas_in_runtime(tables))) {
          LOG_WARN("CSFetcher: failed to check AI column schemas", KR(ret), K(schema_version));
        }
        for (int64_t i = 0; OB_SUCC(ret) && !has_async && i < tables.count(); ++i) {
          const schema::ObTableSchema *table = tables.at(i);
          if (OB_ISNULL(table)) {
            ret = OB_ERR_UNEXPECTED;
          } else {
            has_async = table->get_ai_column_schema_count() > 0;
          }
        }
      }
    }
  }
  return ret;
}

int ObCSFetcher::drain_to_idle_(const int64_t schema_version)
{
  int ret = OB_SUCCESS;
  running_mode_ = IDLE; // Stop producing new tasks before taking the barrier.
  // Stop WAL callbacks and release the active iterator before publishing the
  // IDLE proof.  A later ACTIVE generation will bind a fresh handle and seek
  // from the last proven consumption position.
  unbind_log_();
  pending_ready_schema_version_ = 0;

  // Entries not yet handed to Dispatcher cannot complete once Fetcher is IDLE.
  common::ObSEArray<int64_t, 16> stale_tx_ids;
  for (common::hash::ObHashMap<int64_t, ObCSTxInfo *>::iterator it = tx_info_.begin();
       OB_SUCC(ret) && it != tx_info_.end(); ++it) {
    if (OB_NOT_NULL(it->second) && it->second->in_dispatch_time_ == 0) {
      if (OB_FAIL(stale_tx_ids.push_back(it->first))) {
        LOG_WARN("CSFetcher: fail to collect undispatched tx while draining", KR(ret));
      }
    }
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < stale_tx_ids.count(); ++i) {
    ObCSTxInfo *tx = nullptr;
    const int erase_ret = tx_info_.erase_refactored(stale_tx_ids.at(i), &tx);
    if (erase_ret != OB_SUCCESS && erase_ret != OB_HASH_NOT_EXIST) {
      ret = erase_ret;
      LOG_WARN("CSFetcher: fail to erase undispatched tx while draining",
               KR(ret), "tx_id", stale_tx_ids.at(i));
    } else if (OB_NOT_NULL(tx)) {
      tx->destroy();
      OB_DELETE(ObCSTxInfo, "CSTxInfo", tx);
    }
  }

  if (OB_SUCC(ret)) {
    DEBUG_SYNC(CS_FETCHER_BEFORE_NO_ASYNC_DRAIN);
    const int64_t drain_sn = dispatcher_->get_next_sn();
    while (!has_set_stop() && dispatcher_->get_next_commit_sn() < drain_sn) {
      usleep(1000);
      if (REACH_TIME_INTERVAL(1 * 1000 * 1000)) {
        LOG_INFO("CSFetcher: waiting for no-async drain",
                 K(schema_version), K(drain_sn),
                 "next_commit_sn", dispatcher_->get_next_commit_sn());
      }
    }
    if (has_set_stop()) {
      ret = OB_IN_STOP_STATE;
    } else {
      DEBUG_SYNC(CS_FETCHER_AFTER_NO_ASYNC_DRAIN);
      publish_schema_state_(schema_version, false, true);
      LOG_INFO("CSFetcher: no-async schema is ready and drained",
               K(schema_version), K(drain_sn));
    }
  }
  if (OB_FAIL(ret)) {
    publish_schema_error_(ret);
  }
  return ret;
}

int ObCSFetcher::refresh_async_schema_state_(bool &iter_ready)
{
  int ret = OB_SUCCESS;
  int64_t runtime_schema_version = 0;
  ObCSAsyncSchemaState state;
  if (OB_FAIL(get_runtime_schema_version_(runtime_schema_version))) {
    publish_schema_error_(ret);
  } else if (OB_FAIL(get_async_schema_state(state))) {
    LOG_WARN("CSFetcher: fail to get current async schema state", KR(ret));
  } else if (state.ready_schema_version_ == runtime_schema_version
             && state.error_code_ == OB_SUCCESS) {
    // Already prepared exactly this runtime schema version.
  } else {
    bool has_async = false;
    if (OB_FAIL(check_has_change_stream_tables_(runtime_schema_version, has_async))) {
      LOG_WARN("CSFetcher: fail to check change stream tables for exact schema",
               KR(ret), K(runtime_schema_version));
      publish_schema_error_(ret);
    } else if (!has_async) {
      iter_ready = false;
      ret = drain_to_idle_(runtime_schema_version);
    } else if (IDLE == running_mode_) {
      // A new async-index generation starts from the already-ready runtime
      // schema, not from a CREATE DDL log that min_dep_lsn may have reclaimed.
      running_mode_ = ACTIVE;
      current_schema_version_ = runtime_schema_version;
      pending_ready_schema_version_ = runtime_schema_version;
      iter_ready = false;
      LOG_INFO("CSFetcher: activating change stream consumption",
               K(runtime_schema_version), K(current_schema_version_));
    } else if (iter_ready) {
      // Schema changed while remaining ACTIVE (for example partial deletion).
      publish_schema_state_(runtime_schema_version, true, false);
      LOG_INFO("CSFetcher: active async schema is ready", K(runtime_schema_version));
    }
  }
  return ret;
}

transaction::ObTransID ObCSFetcher::get_current_processing_tx_id() const
{
  return current_processing_tx_id_;
}

int64_t ObCSFetcher::get_current_processing_tx_count() const
{
  return tx_info_.size();
}

wal::LSN ObCSFetcher::get_current_lsn() const
{
  return current_lsn_;
}

SCN ObCSFetcher::get_current_scn() const
{
  return current_scn_;
}

void ObCSFetcher::try_update_min_dep_lsn_()
{
  if (!REACH_TIME_INTERVAL(CS_FETCHER_MIN_DEP_LSN_UPDATE_INTERVAL_US)) {
    return;
  }
  int ret = OB_SUCCESS;
  wal::LSN candidate_min_lsn;
  if (OB_FAIL(calc_min_dep_lsn_(candidate_min_lsn))) {
    LOG_WARN("CSFetcher: calc_min_dep_lsn failed, keep previous cached value", KR(ret));
    return;
  }

  publish_min_dep_lsn_(candidate_min_lsn);
  wal::LSN published_min_lsn;
  if (OB_FAIL(get_min_dep_lsn(published_min_lsn))) {
    LOG_WARN("CSFetcher: published min_dep_lsn is not available", KR(ret), K(candidate_min_lsn));
  } else if (ACTIVE == running_mode_) {
    if (OB_ISNULL(GCTX.sql_proxy_)) {
      LOG_WARN_RET(OB_ERR_UNEXPECTED,
                   "CSFetcher: sql_proxy is null, skip persisting active min_dep_lsn",
                   K(published_min_lsn));
    } else {
      int64_t affected = 0;
      if (OB_FAIL(ObGlobalStatProxy::advance_change_stream_min_dep_lsn(
                      *GCTX.sql_proxy_, static_cast<int64_t>(published_min_lsn.val_), affected))) {
        LOG_WARN("CSFetcher: fail to persist active min_dep_lsn",
                 KR(ret), K(published_min_lsn));
      } else {
        LOG_INFO("CSFetcher: active min_dep_lsn refreshed",
                 K(candidate_min_lsn), K(published_min_lsn), K(affected),
                 K(current_lsn_), "inflight_tx_count", tx_info_.size());
      }
    }
  } else {
    LOG_INFO("CSFetcher: idle min_dep_lsn refreshed in memory",
             K(candidate_min_lsn), K(published_min_lsn));
  }
}

int ObCSFetcher::release_committed_tx(int64_t tx_id)
{
  int ret = common::OB_SUCCESS;
  ObCSTxInfo *tx = nullptr;
  if (OB_FAIL(tx_info_.erase_refactored(tx_id, &tx))) {
    LOG_WARN("CSFetcher: fail to release_committed_tx erase", KR(ret), K(tx_id));
  } else if (OB_NOT_NULL(tx)) {
    tx->destroy();
    OB_DELETE(ObCSTxInfo, "CSTxInfo", tx);
  }
  return ret;
}

// ---------------------------------------------------------------------------
// extract_ddl_schema_version_// ---------------------------------------------------------------------------
// extract_ddl_schema_version_: scan DDL tx redo for __all_ddl_operation rows,
// extract schema_version from the rowkey (single int64 column).
// ---------------------------------------------------------------------------
int ObCSFetcher::extract_ddl_schema_version_(ObCSTxInfo *tx, int64_t &schema_version,
                                           bool &has_ai_definition_change)
{
  int ret = common::OB_SUCCESS;
  schema_version = 0;
  has_ai_definition_change = false;
  if (OB_ISNULL(tx)) {
    ret = OB_INVALID_ARGUMENT;
    return ret;
  }
  for (int64_t r = 0; OB_SUCC(ret) && r < tx->redo_list_.count(); ++r) {
    const char *buf = tx->redo_list_.at(r).redo_buf_;
    const int64_t buf_len = tx->redo_list_.at(r).redo_len_;
    int64_t pos = 0;
    memtable::ObMemtableMutatorMeta meta;
    if (OB_FAIL(meta.deserialize(buf, buf_len, pos))) {
      break;
    }
    while (OB_SUCC(ret) && pos < buf_len) {
      memtable::ObMutatorRowHeader row_header;
      if (OB_FAIL(row_header.deserialize(buf, buf_len, pos))) {
        break;
      }
      const int64_t row_payload_start = pos;
      if (row_header.tablet_id_.id() == OB_ALL_AI_COLUMN_HISTORY_TID) {
        has_ai_definition_change = true;
      }
      if (row_header.tablet_id_.id() == OB_ALL_DDL_OPERATION_TID) {
        memtable::ObMemtableMutatorRow mut_row;
        if (OB_FAIL(mut_row.deserialize(buf, buf_len, pos))) {
          break;
        }
        if (mut_row.rowkey_.get_obj_cnt() >= 1) {
          int64_t sv = 0;
          if (OB_FAIL(mut_row.rowkey_.get_obj_ptr()[0].get_int(sv))) {
            LOG_WARN("CSFetcher: fail to get_int from rowkey", KR(ret));
          } else if (sv > schema_version) {
            schema_version = sv;
          }
        }
      } else {
        int32_t entry_len = 0;
        if (OB_FAIL(common::serialization::decode_i32(buf, buf_len, pos, &entry_len))) {
          break;
        }
        pos = row_payload_start + static_cast<int64_t>(entry_len);
        if (OB_UNLIKELY(entry_len <= 0 || pos > buf_len)) {
          ret = common::OB_ERR_UNEXPECTED;
        }
      }
    }
  }
  if (OB_SUCC(ret) && schema_version <= 0) {
    ret = OB_ENTRY_NOT_EXIST;
    LOG_DEBUG("CSFetcher: no __all_ddl_operation row found in DDL redo", KR(ret), K(tx->tx_id_));
  }
  return ret;
}

// ---------------------------------------------------------------------------
// get_or_create_tx_info_: shared by handle_redo_log_ and MDS DDL branch.
// ---------------------------------------------------------------------------
int ObCSFetcher::get_or_create_tx_info_(int64_t tid, const wal::LSN &lsn, ObCSTxInfo *&tx)
{
  int ret = OB_SUCCESS;
  tx = nullptr;
  if (OB_FAIL(tx_info_.get_refactored(tid, tx))) {
    if (OB_HASH_NOT_EXIST == ret) {
      ret = OB_SUCCESS;
      tx = OB_NEW(ObCSTxInfo, "CSTxInfo");
      if (OB_ISNULL(tx)) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else {
        tx->tx_id_ = tid;
        tx->start_lsn_ = lsn;
        if (OB_FAIL(tx_info_.set_refactored(tid, tx))) {
          tx->destroy();
          OB_DELETE(ObCSTxInfo, "CSTxInfo", tx);
          tx = nullptr;
        }
      }
    } else {
    }
  }
  return ret;
}

// ---------------------------------------------------------------------------
// Transaction log handlers
// ---------------------------------------------------------------------------

int ObCSFetcher::handle_redo_log_(
    const transaction::ObTransID &tx_id,
    const char *mutator_buf,
    int64_t mutator_size,
    const wal::LSN &lsn)
{
  int ret = common::OB_SUCCESS;
  ObCSTxInfo *tx = nullptr;
  int64_t tid = tx_id.get_id();

  if (mutator_size <= 0 || mutator_size > CS_FETCHER_MAX_REDO_MUTATOR_SIZE) {
    ret = OB_INVALID_ARGUMENT;
    return ret;
  }

  if (OB_FAIL(get_or_create_tx_info_(tid, lsn, tx))) {
    // error already logged
  } else if (OB_NOT_NULL(tx)) {
    char *buf = static_cast<char *>(common::ob_malloc(mutator_size, "CSRedoBuf"));
    if (OB_ISNULL(buf)) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
      LOG_WARN("CSFetcher: fail to alloc redo buf", KR(ret), K(mutator_size));
    } else {
      MEMCPY(buf, mutator_buf, mutator_size);
      ObCSRedoRecord rec;
      rec.redo_buf_ = buf;
      rec.redo_len_ = mutator_size;
      if (OB_FAIL(tx->redo_list_.push_back(rec))) {
        LOG_WARN("CSFetcher: fail to push redo record", KR(ret), K(tid));
        common::ob_free(buf);
      }
    }
  }
  return ret;
}

int ObCSFetcher::handle_commit_log_(
    const transaction::ObTransID &tx_id,
    const SCN &commit_version)
{
  int ret = common::OB_SUCCESS;
  ObCSTxInfo *tx = nullptr;
  int64_t tid = tx_id.get_id();

  if (OB_FAIL(tx_info_.get_refactored(tid, tx))) {
    if (OB_HASH_NOT_EXIST == ret) {
      ret = OB_SUCCESS;
    } else {
      LOG_WARN("CSFetcher: fail to get tx_info on commit", KR(ret), K(tid));
    }
  } else if (OB_NOT_NULL(tx)) {
    tx->commit_version_ = commit_version.get_val_for_gts();
    bool dispatch = !tx->is_ddl_;
    if (tx->is_ddl_) {
      int64_t ddl_schema_version = 0;
      int ddl_ret = extract_ddl_schema_version_(tx, ddl_schema_version, dispatch);
      if (OB_SUCCESS == ddl_ret && ddl_schema_version > 0) {
        current_schema_version_ = ddl_schema_version;
        LOG_INFO("CSFetcher: DDL commit, schema_version advanced",
                 K(tid), K(ddl_schema_version), K(current_schema_version_));
      } else if (ddl_ret != OB_ENTRY_NOT_EXIST) {
        ret = ddl_ret;
        LOG_WARN("CSFetcher: failed to read DDL redo", KR(ret), K(tid));
      } else {
        LOG_DEBUG("CSFetcher: DDL commit, extract schema_version failed, unchanged",
                  KR(ddl_ret), K(tid), K(current_schema_version_));
      }
    }
    if (OB_FAIL(ret)) {
      // Keep the transaction for the commit retry.
    } else if (!dispatch) {
      tx_info_.erase_refactored(tid);
      tx->destroy();
      OB_DELETE(ObCSTxInfo, "CSTxInfo", tx);
      total_tx_committed_++;
    } else {
      // Dispatch DML and AI definition changes with their committed schema version.
      // tx_info_ erase is deferred to release_committed_tx() called by Dispatcher
      // after Worker finishes processing the batch.
      tx->schema_version_ = current_schema_version_;
      if (OB_ISNULL(dispatcher_)) {
        ret = OB_ERR_UNEXPECTED;
        LOG_ERROR("CSFetcher: dispatcher_ is null", KR(ret));
      } else if (OB_FAIL(dispatcher_->push(tx))) {
        // Keep tx_info_ intact.  The iterator is rewound to current_lsn_ and
        // retries this commit; deleting here would turn that retry into a
        // successful no-op and lose the transaction.
        LOG_WARN("CSFetcher: fail to push tx to dispatcher, keep tx for retry", KR(ret), K(tid));
      } else {
        total_tx_committed_++;
      }
    }
  }
  return ret;
}

int ObCSFetcher::handle_abort_log_(const transaction::ObTransID &tx_id)
{
  int ret = common::OB_SUCCESS;
  ObCSTxInfo *tx = nullptr;
  int64_t tid = tx_id.get_id();

  if (OB_FAIL(tx_info_.erase_refactored(tid, &tx))) {
    if (OB_HASH_NOT_EXIST == ret) {
      ret = OB_SUCCESS; // Skip silently.
    } else {
      LOG_WARN("CSFetcher: fail to erase tx on abort", KR(ret), K(tid));
    }
  } else if (OB_NOT_NULL(tx)) {
    tx->destroy();
    OB_DELETE(ObCSTxInfo, "CSTxInfo", tx);
  }
  return ret;
}

int ObCSFetcher::handle_rollback_to_log_(
    const transaction::ObTransID &tx_id,
    const transaction::ObTxSEQ &from,
    const transaction::ObTxSEQ &to)
{
  int ret = common::OB_SUCCESS;
  ObCSTxInfo *tx = nullptr;
  int64_t tid = tx_id.get_id();

  if (OB_FAIL(tx_info_.get_refactored(tid, tx))) {
    if (OB_HASH_NOT_EXIST == ret) {
      ret = OB_SUCCESS; // Skip silently.
    } else {
      LOG_WARN("CSFetcher: fail to get tx_info on rollback_to", KR(ret), K(tid));
    }
  } else if (OB_NOT_NULL(tx)) {
    ObCSRollbackRange range(to, from);
    if (OB_FAIL(tx->rollback_list_.push_back(range))) {
      LOG_WARN("CSFetcher: fail to push rollback range", KR(ret), K(tid), K(from), K(to));
    }
  }
  return ret;
}

// ---------------------------------------------------------------------------
// Main Fetcher loop
// ---------------------------------------------------------------------------

void ObCSFetcher::run1()
{
  lib::set_thread_name("CSFetcher");

  int ret = OB_SUCCESS;

  // Failed LS creation and recovery can remove WAL before this readiness gate.
  // After it, runtime teardown keeps WAL alive until the fetcher has joined.
  while (!has_set_stop()) {
    if (OB_ISNULL(GCTX.sql_proxy_) || GCTX.in_bootstrap_ || GCTX.start_service_time_ <= 0
        || OB_ISNULL(GCTX.schema_service_)) {
      usleep(CS_FETCHER_INIT_RETRY_SLEEP_US);
    } else {
      break;
    }
  }

  bool iter_ready = false;
  bool schema_state_initialized = false;
  bool recover_ai_scans = true;

  // Main state-machine loop.
  while (!has_set_stop()) {
    ret = OB_SUCCESS;

    if (!server_is_write_enabled() || !is_primary_role(server_role())) {
      if (iter_ready) {
        unbind_log_();
        iter_ready = false;
      }
      recover_ai_scans = true;
      ob_usleep(CS_FETCHER_INIT_RETRY_SLEEP_US);
      continue;
    }

    // Schema publish only wakes this loop.  Fetcher itself scans and publishes
    // the versioned ready/drained proof.
    if ((!schema_state_initialized
         || REACH_TIME_INTERVAL(CS_FETCHER_SCHEMA_CHECK_INTERVAL_US))
        && OB_NOT_NULL(GCTX.schema_service_)) {
      const int schema_ret = refresh_async_schema_state_(iter_ready);
      if (schema_ret == OB_SUCCESS) {
        schema_state_initialized = true;
      } else if (schema_ret != OB_IN_STOP_STATE) {
        LOG_WARN("CSFetcher: refresh async schema state failed", KR(schema_ret));
      }
    }

    // Refresh the cached min_dep_lsn regardless of mode.  ACTIVE also persists
    // it as a restart hint; IDLE never writes the internal table.
    try_update_min_dep_lsn_();

    // IDLE branch: wait for a schema publication, with a bounded timeout so
    // the in-memory min_dep_lsn still refreshes at least every five seconds.
    if (IDLE == running_mode_) {
      recover_ai_scans = true;
      if (IDLE == running_mode_ && !has_set_stop()) {
        ObCSAsyncSchemaState state;
        int64_t runtime_schema_version = 0;
        (void)get_async_schema_state(state);
        if (OB_SUCCESS == get_runtime_schema_version_(runtime_schema_version)
            && runtime_schema_version == state.ready_schema_version_
            && OB_NOT_NULL(schema_publish_signal_)) {
          const uint64_t wait_ms = state.error_code_ == OB_SUCCESS
                                 ? CS_FETCHER_IDLE_COND_WAIT_MS : 100;
          (void)schema_publish_signal_->wait_after(
              observed_schema_publish_epoch_, wait_ms);
        }
      }
      continue;
    }

    // ACTIVE entry: register the callback and initialize the iterator together.
    if (!iter_ready) {
      // Every retry owns a fresh callback registration.  This also makes the
      // retry path robust if a future error path only invalidates iter_ready.
      unbind_log_();
      if (OB_FAIL(bind_log_())) {
      } else if (OB_FAIL(init_consumption_position_())) {
      } else {
        iter_ready = true;
        if (pending_ready_schema_version_ > 0) {
          publish_schema_state_(pending_ready_schema_version_, true, false);
          pending_ready_schema_version_ = 0;
        }
        FLOG_INFO("CSFetcher: iterator initialized, starting consumption",
                  K(current_lsn_), K(current_scn_));
      }
      if (OB_FAIL(ret)) {
        unbind_log_();
        usleep(CS_FETCHER_INIT_FAIL_SLEEP_US);
        continue;
      }
    }

    if (recover_ai_scans) {
      // The iterator is positioned before this transaction. Its redo wakes any
      // incomplete baseline even when the original ADD was reclaimed while idle.
      ObSqlString wake;
      int64_t affected = 0;
      if (OB_FAIL(wake.assign_fmt("UPDATE oceanbase.%s SET scan_fence=current_scn()"
                                  " WHERE backfilled_spec<spec_version", OB_ALL_AI_COLUMN_TNAME))) {
      } else if (OB_FAIL(GCTX.sql_proxy_->write(wake.ptr(), affected))) {
        LOG_WARN("failed to recover unfinished AI baselines", KR(ret));
      }
      if (OB_FAIL(ret)) {
        ob_usleep(CS_FETCHER_INIT_RETRY_SLEEP_US);
        continue;
      }
      recover_ai_scans = false;
    }

    if (OB_FAIL(next_log_())) {
      if (OB_ITER_END == ret || has_set_stop()) {
        continue;
      }
      unbind_log_();
      iter_ready = false;
      usleep(CS_FETCHER_ITER_ERR_SLEEP_US);
      continue;
    }

    const char *buf = nullptr;
    int64_t buf_len = 0;
    SCN scn;
    wal::LSN lsn;
    if (OB_FAIL(iter_.get_entry(buf, buf_len, scn, lsn))) {
      unbind_log_();
      iter_ready = false;
      continue;
    }

    const wal::LSN entry_end_lsn = iter_.get_entry_end_lsn();

    // Pre-check: only process transaction logs.
    logservice::ObLogBaseHeader base_header;
    int64_t header_pos = 0;
    if (OB_FAIL(base_header.deserialize(buf, buf_len, header_pos))) {
      unbind_log_();
      iter_ready = false;
      continue;
    }
    if (base_header.get_log_type() != logservice::ObLogBaseType::TRANS_SERVICE_LOG_BASE_TYPE) {
      // Not a transaction log — skip.
      current_lsn_ = entry_end_lsn;
      current_scn_ = scn;
      ATOMIC_STORE(&processed_end_lsn_, static_cast<int64_t>(entry_end_lsn.val_));
      continue;
    }

    // Deserialize the transaction log block.
    transaction::ObTxLogBlock tx_log_block;
    if (OB_FAIL(tx_log_block.init_for_replay(buf, buf_len))) {
      LOG_WARN("CSFetcher: fail to init_for_replay", KR(ret), K(lsn));
      unbind_log_();
      iter_ready = false;
      continue;
    }

    const transaction::ObTxLogBlockHeader &block_header = tx_log_block.get_header();
    // Log filter: only consume logs with has_async_index (tables with async vector index or DDL).
    if (!block_header.has_async_index()) {
      LOG_DEBUG("CSFetcher: skip log without has_async_index", K(lsn));
      current_lsn_ = entry_end_lsn;
      current_scn_ = scn;
      ATOMIC_STORE(&processed_end_lsn_, static_cast<int64_t>(entry_end_lsn.val_));
      continue;
    }

    const transaction::ObTransID tx_id = block_header.get_tx_id();
    current_processing_tx_id_ = tx_id;

    // Iterate transaction log entries within this block.
    transaction::ObTxLogHeader tx_header;
    while (OB_SUCC(ret)) {
      if (OB_FAIL(tx_log_block.get_next_log(tx_header))) {
        if (OB_ITER_END == ret) {
          ret = OB_SUCCESS;
          break;
        }
        break;
      }

      const transaction::ObTxLogType log_type = tx_header.get_tx_log_type();
      switch (log_type) {
        case transaction::ObTxLogType::TX_REDO_LOG: {
          transaction::ObTxRedoLog redo_log;
          if (OB_FAIL(tx_log_block.deserialize_log_body(redo_log))) {
            LOG_WARN("CSFetcher: fail to deserialize redo", KR(ret), K(lsn));
          } else {
            const char *mutator_buf = redo_log.get_replay_mutator_buf();
            const int64_t mutator_size = redo_log.get_mutator_size();
            if (OB_NOT_NULL(mutator_buf) && mutator_size > 0) {
              if (OB_FAIL(handle_redo_log_(tx_id, mutator_buf, mutator_size, lsn))) {
                LOG_WARN("CSFetcher: fail to handle_redo_log", KR(ret), K(tx_id), K(lsn));
              } else {
                // Fires after a DML redo log is processed; tx_info_ entry (in_dispatch_time_==0)
                // exists and commit log not yet consumed.  Used in regression tests for the
                // ACTIVE->IDLE cleanup of orphaned DML tx_info_.
                DEBUG_SYNC(CS_FETCHER_AFTER_DML_REDO_LOG);
              }
            }
          }
          break;
        }
        case transaction::ObTxLogType::TX_MULTI_DATA_SOURCE_LOG: {
          transaction::ObTxMultiDataSourceLog mds_log;
          if (OB_FAIL(tx_log_block.deserialize_log_body(mds_log))) {
            LOG_WARN("CSFetcher: fail to deserialize MDS log", KR(ret), K(lsn));
          } else {
            const transaction::ObTxBufferNodeArray &mds_data = mds_log.get_data();
            for (int64_t i = 0; i < mds_data.count(); ++i) {
              if (mds_data.at(i).get_data_source_type()
                  == transaction::ObTxDataSourceType::DDL_TRANS) {
                ObCSTxInfo *tx = nullptr;
                int64_t tid = tx_id.get_id();
                if (OB_FAIL(get_or_create_tx_info_(tid, lsn, tx))) {
                  LOG_WARN("CSFetcher: fail to get tx_info on MDS DDL", KR(ret), K(tid));
                } else if (OB_NOT_NULL(tx)) {
                  tx->is_ddl_ = true;
                  // Fires after DDL_TRANS MDS log is processed; tx_info_ entry (is_ddl_=true,
                  // in_dispatch_time_==0) exists and commit log not yet consumed.  Used in
                  // regression tests for the ACTIVE->IDLE cleanup of orphaned DDL tx_info_.
                  DEBUG_SYNC(CS_FETCHER_AFTER_DDL_MDS_LOG);
                }
                break;
              }
            }
          }
          break;
        }
        case transaction::ObTxLogType::TX_COMMIT_LOG: {
          transaction::ObTxCommitLogTempRef tmp_ref;
          transaction::ObTxCommitLog commit_log(tmp_ref);
          if (OB_FAIL(tx_log_block.deserialize_log_body(commit_log))) {
            LOG_WARN("CSFetcher: fail to deserialize commit", KR(ret), K(lsn));
          } else {
            const int64_t cv_in_log = commit_log.get_commit_version().get_val_for_logservice();
            SCN commit_version;
            if (transaction::ObTransVersion::INVALID_TRANS_VERSION == cv_in_log) {
              commit_version = scn;
            } else {
              commit_version = commit_log.get_commit_version();
            }
            if (OB_FAIL(handle_commit_log_(tx_id, commit_version))) {
              LOG_WARN("CSFetcher: fail to handle_commit_log", KR(ret), K(tx_id), K(lsn));
            }
          }
          break;
        }
        case transaction::ObTxLogType::TX_ABORT_LOG: {
          transaction::ObTxAbortLogTempRef tmp_ref;
          transaction::ObTxAbortLog abort_log(tmp_ref);
          if (OB_FAIL(tx_log_block.deserialize_log_body(abort_log))) {
            LOG_WARN("CSFetcher: fail to deserialize abort", KR(ret), K(lsn));
          } else if (OB_FAIL(handle_abort_log_(tx_id))) {
            LOG_WARN("CSFetcher: fail to handle_abort_log", KR(ret), K(tx_id), K(lsn));
          }
          break;
        }
        case transaction::ObTxLogType::TX_ROLLBACK_TO_LOG: {
          transaction::ObTxRollbackToLog rollback_log;
          if (OB_FAIL(tx_log_block.deserialize_log_body(rollback_log))) {
            LOG_WARN("CSFetcher: fail to deserialize rollback_to", KR(ret), K(lsn));
          } else {
            if (OB_FAIL(handle_rollback_to_log_(tx_id,
                                                 rollback_log.get_from(),
                                                 rollback_log.get_to()))) {
              LOG_WARN("CSFetcher: fail to handle_rollback_to", KR(ret), K(tx_id), K(lsn));
            }
          }
          break;
        }
        default:
          break;
      }
    }

    // Publish progress only after every operation in this log entry succeeds.
    // On failure re-seek from the last successfully published end LSN.
    if (OB_FAIL(ret)) {
      unbind_log_();
      iter_ready = false;
      LOG_WARN("CSFetcher: log entry processing failed, retry from last processed LSN",
               KR(ret), K(lsn), K(current_lsn_));
      usleep(CS_FETCHER_ITER_ERR_SLEEP_US);
      continue;
    } else {
      current_lsn_ = entry_end_lsn;
      current_scn_ = scn;
      ATOMIC_STORE(&processed_end_lsn_, static_cast<int64_t>(entry_end_lsn.val_));
    }

    if (REACH_TIME_INTERVAL(CS_FETCHER_PROGRESS_LOG_INTERVAL_US)) {
      LOG_INFO("CSFetcher: progress",
               "mode", running_mode_ == ACTIVE ? "ACTIVE" : "IDLE",
               K(current_lsn_), K(current_scn_), K(total_tx_committed_),
               K(current_schema_version_), "inflight_tx_count", tx_info_.size());
    }
  }

  unbind_log_();
  FLOG_INFO("CSFetcher: stopped",
            "mode", running_mode_ == ACTIVE ? "ACTIVE" : "IDLE",
            K(current_lsn_), K(current_scn_), K(total_tx_committed_));
}

}  // namespace share
}  // namespace oceanbase
