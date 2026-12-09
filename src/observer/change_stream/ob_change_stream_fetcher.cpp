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
#include "observer/change_stream/ob_change_stream_fetcher.h"
#include "observer/change_stream/ob_change_stream_mgr.h"
#include "rust/table_access.h"
#include "observer/change_stream/ob_cs_plugin_async_index.h"
#include "share/inner_table/ob_inner_table_schema_constants.h"
#include "share/schema/ob_multi_version_schema_service.h"
#include "share/schema/ob_schema_service.h"
#include "share/schema/ob_schema_struct.h"
#include "share/schema/ob_schema_getter_guard.h"
#include "share/schema/ob_schema_publish_signal.h"
#include "observer/vector_index/ob_vector_index_util.h"
#include "storage/ls/ob_ls.h"
#include "storage/ls/rust_transaction_runtime.h"
#include "storage/tx_storage/ob_ls_service.h"
#include "logservice/ob_log_handler.h"
#include "logservice/wal_adapter/env.h"

namespace oceanbase::table_access
{
int32_t ChangeStreamCatalog::runtime_version(int64_t &version) const noexcept
{
  return fetcher_.get_runtime_schema_version_(version);
}

int32_t ChangeStreamCatalog::current_state(ChangeStreamCatalogState &state) const noexcept
{
  share::ObCSAsyncSchemaState cached;
  int ret = common::OB_SUCCESS;
  if (OB_FAIL(fetcher_.get_async_schema_state(cached))) {
    LOG_WARN("CSFetcher: fail to get current async schema state", KR(ret));
  } else {
    state = {cached.ready_schema_version_, cached.error_code_, fetcher_.running_mode_ == share::ObCSFetcher::IDLE};
  }
  return ret;
}

void ChangeStreamCatalog::publish_error(int32_t status) noexcept
{
  fetcher_.publish_schema_error_(status);
}

int32_t ChangeStreamCatalog::drain_idle(int64_t version) noexcept
{
  return fetcher_.drain_to_idle_(version);
}

int32_t ChangeStreamCatalog::prepare_active(int64_t version) noexcept
{
  bool has_async = false;
  common::ObArray<uint64_t> tablets;
  int ret = fetcher_.check_has_async_index_tables_(version, has_async, tablets);
  if (OB_SUCC(ret)) {
    std::sort(tablets.begin(), tablets.end());
    common::ObThreadCondGuard guard(fetcher_.schema_state_cond_);
    ret = fetcher_.native_base_tablets_.assign(tablets);
    fetcher_.native_base_tablets_schema_version_ = ret == common::OB_SUCCESS ? version : 0;
  }
  return ret;
}

void ChangeStreamCatalog::activate(int64_t version) noexcept
{
  fetcher_.running_mode_ = share::ObCSFetcher::ACTIVE;
  fetcher_.current_schema_version_ = version;
  fetcher_.pending_ready_schema_version_ = version;
  LOG_INFO("CSFetcher: activating async-index consumption", K(version));
}

void ChangeStreamCatalog::publish_active(int64_t version) noexcept
{
  fetcher_.publish_schema_state_(version, true, false);
  LOG_INFO("CSFetcher: active async schema is ready", K(version));
}

int32_t decode_vector_storage_mode(VectorIndexFamily family, rust::Slice<const uint8_t> parameters,
    bool &asynchronous) noexcept
{
  using share::ObVectorIndexType;
  ObVectorIndexType type;
  switch (family) {
    case VectorIndexFamily::Hnsw: type = ObVectorIndexType::VIT_HNSW_INDEX; break;
    case VectorIndexFamily::Ivf: type = ObVectorIndexType::VIT_IVF_INDEX; break;
    case VectorIndexFamily::Spiv: type = ObVectorIndexType::VIT_SPIV_INDEX; break;
    default: return common::OB_INVALID_ARGUMENT;
  }
  const common::ObString bytes(static_cast<int32_t>(parameters.size()), reinterpret_cast<const char *>(parameters.data()));
  share::ObVectorIndexParam parsed;
  const int ret = share::ObVectorIndexUtil::parser_params_from_string(bytes, type, parsed, false);
  if (ret == common::OB_SUCCESS) {
    asynchronous = parsed.sync_mode_async_;
  }
  return ret;
}
}  // namespace oceanbase::table_access
#include "storage/ls/ob_ts_mgr.h"
#include "rust/transaction.h"
#include <algorithm>
#include <limits>
#include <new>

namespace oceanbase
{
namespace share
{

static void copy_readiness_snapshot(const table_access::StreamReadinessSnapshot &snapshot,
                                    ObCSAsyncSchemaState &state)
{
  state.ready_schema_version_ = snapshot.ready_version;
  state.last_no_async_index_drained_schema_version_ = snapshot.drained_version;
  state.has_async_index_ = snapshot.has_async;
  state.error_code_ = snapshot.error;
}

namespace native_tx = transaction::transaction_rs;

namespace
{
constexpr int64_t NATIVE_SCAN_CHECKPOINT_INTERVAL_US = 1000 * 1000;

int native_source_error(const native_tx::Code code)
{
  switch (code) {
    case native_tx::Code::Ok: return OB_SUCCESS;
    case native_tx::Code::AdmissionClosed:
    case native_tx::Code::ReplayIncomplete: return OB_EAGAIN;
    case native_tx::Code::Fenced:
    case native_tx::Code::LocalAppendDisabled: return OB_NOT_MASTER;
    case native_tx::Code::InvalidCheckpoint:
    case native_tx::Code::InvalidLog: return OB_INVALID_DATA;
    case native_tx::Code::Conflict:
    case native_tx::Code::StaleWrite: return OB_EAGAIN;
    default: return OB_IO_ERROR;
  }
}
}

struct NativeChangeSource
{
  NativeChangeSource(::rust::Box<native_tx::RowChangeCursorHandle> cursor,
                     const uint64_t replay_lsn, const uint64_t applied_scn)
    : cursor_(std::move(cursor)), replay_lsn_(replay_lsn), applied_scn_(applied_scn)
  {}

  ::rust::Box<native_tx::RowChangeCursorHandle> cursor_;
  uint64_t replay_lsn_;
  uint64_t applied_scn_;
  int64_t completion_sn_ = 0;
  uint64_t commit_scn_ = 0;
  uint64_t commit_lsn_ = 0;
  uint64_t commit_end_lsn_ = 0;
  bool outstanding_ = false;
};

ObCSFetcher::ObCSFetcher()
  : share::ObThreadPool(1),
    is_inited_(false),
    dispatcher_(nullptr),
    wal_env_(nullptr),
    read_handle_(),
    log_ready_(),
    wake_armed_(0),
    current_lsn_(),
    min_dep_lsn_(),
    completed_end_lsn_(0),
    current_scn_(),
    current_schema_version_(0),
    total_tx_committed_(0),
    running_mode_(IDLE),
    pending_ready_schema_version_(0),
    stream_readiness_(table_access::new_stream_readiness()),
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
    schema::CatalogPublicationSignal &schema_publish_signal,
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
  } else if (OB_FAIL(schema_state_cond_.init(common::ObWaitEventIds::THREAD_IDLING_COND_WAIT))) {
    LOG_WARN("CSFetcher: fail to initialize native cursor readiness", KR(ret));
  } else if (OB_FAIL(stream_readiness_->open())) {
    schema_state_cond_.destroy();
    LOG_WARN("CSFetcher: fail to initialize stream readiness", KR(ret));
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
  if (current_schema_version_ <= 0) {
    return OB_SCHEMA_EAGAIN;
  } else if (OB_FAIL(share::server_service<storage::ObLSService>()->get_ls(ls))) {
    return ret;
  }
  const int open_ret = open_native_source_();
  if (open_ret != OB_ENTRY_NOT_EXIST) {
    return open_ret;
  }
  // A passive replica follows catalog changes through the replay frontier.
  if (OB_FAIL(table_access::load_change_stream_min_lsn(persisted_min_dep_lsn))) {
    LOG_WARN("CSFetcher: fail to load change_stream_min_dep_lsn", KR(ret));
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
      std::optional<::rust::Box<wal::wal_rs::Stream>> stream;
      if (OB_FAIL(read_handle_.clone_stream(stream))) {
      } else {
        native_cursor_.emplace(native_tx::open_catalog_cursor(**stream, start_lsn.val_));
        if ((*native_cursor_)->status() != native_tx::Code::Ok) {
          ret = OB_IO_ERROR;
        }
      }
      if (OB_SUCC(ret)) {
        current_lsn_ = start_lsn;
        ATOMIC_STORE(&completed_end_lsn_, start_lsn.val_);
        reset_fetch_position_();
        FLOG_INFO("CSFetcher: initialized consumption position",
                  K(start_lsn), K(base_lsn), K(end_lsn),
                  K(persisted_min_dep_lsn), K(cached_min_dep_lsn), K(current_schema_version_));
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
  dispatcher_->begin_refresh_source_change();
  ATOMIC_STORE(&wake_armed_, 0);
  native_cursor_.reset();
  native_source_.reset();
  reset_fetch_position_();
  ATOMIC_STORE(&native_pending_transactions_, 0);
  publish_native_replay_lsn_();
  native_applied_scn_.set_min();
  if (read_handle_.is_valid()) {
    // close unregisters and drains callbacks before the condition can be destroyed.
    wal_env_->close(read_handle_);
  }
}

int ObCSFetcher::next_log_(native_tx::CatalogPoll &entry)
{
  const uint32_t key_before_arm = log_ready_.get_key();
  ATOMIC_STORE(&wake_armed_, 1);
  int ret = OB_SUCCESS;
  if (has_set_stop()) {
    ret = OB_CANCELED;
  } else {
    if (native_source_) {
      ret = consume_native_source_();
    } else {
      ret = next_applied_log_(entry);
    }
    if (ret == OB_ITER_END && !has_set_stop()) {
      (void)log_ready_.wait(key_before_arm, CS_FETCHER_ITER_END_SLEEP_US);
    }
  }
  ATOMIC_STORE(&wake_armed_, 0);
  return ret;
}

int ObCSFetcher::publish_native_progress_(const uint64_t end_lsn, const uint64_t version)
{
  int ret = OB_SUCCESS;
  if (end_lsn > current_lsn_.val_) {
    SCN scn;
    if (OB_FAIL(scn.convert_for_logservice(version))) {
    } else {
      current_scn_ = scn;
      current_lsn_ = wal::LSN(end_lsn);
      ATOMIC_STORE(&completed_end_lsn_, end_lsn);
      common::ObSpinLockGuard guard(fetch_position_lock_);
      // The transaction remains identified until scanning reaches a different record.
      if (fetch_position_.lsn_ != current_lsn_) {
        fetch_position_ = {0, current_lsn_, current_scn_};
      }
    }
  }
  return ret;
}

int ObCSFetcher::open_native_source_()
{
  int ret = OB_SUCCESS;
  auto *service = share::server_service<storage::ObLSService>();
  storage::TransactionEngineLease lease;
  if (OB_ISNULL(service)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(service->lease_transaction_engine(
      lease, ObTimeUtility::current_time() + CS_FETCHER_INIT_RETRY_SLEEP_US))) {
    if (ret == OB_EAGAIN) {
      ret = OB_ENTRY_NOT_EXIST;
    }
  } else {
    int64_t replay_lsn = 0;
    int64_t scanned_lsn = 0;
    int64_t catalog_version = 0;
    uint64_t applied = 0;
    if (OB_FAIL(table_access::load_change_stream_replay_position(replay_lsn, scanned_lsn, catalog_version, applied))) {
    } else if (replay_lsn < 0 || scanned_lsn < replay_lsn || (replay_lsn != 0
        && (catalog_version <= 0 || !ObSchemaService::is_formal_version(catalog_version)))) {
      ret = OB_INVALID_DATA;
    } else {
      auto cursor = lease.get()->open_row_change_cursor(replay_lsn, scanned_lsn, catalog_version);
      if (OB_FAIL(native_source_error(cursor->status()))) {
        LOG_WARN("CSFetcher: could not open durable row source", KR(ret), K(replay_lsn));
      } else {
        const auto seed = cursor->seed();
        if (replay_lsn == 0) {
          if (seed.replay_lsn > static_cast<uint64_t>(INT64_MAX)
              || seed.delivered_through_lsn > static_cast<uint64_t>(INT64_MAX)
              || seed.catalog_version == 0 || seed.catalog_version > static_cast<uint64_t>(INT64_MAX)
              || seed.applied_scn > static_cast<uint64_t>(INT64_MAX)) {
            ret = OB_INVALID_DATA;
          } else if (OB_FAIL(table_access::store_change_stream_replay_position(
                         seed.replay_lsn, seed.delivered_through_lsn, seed.catalog_version, seed.applied_scn))) {
          } else {
            applied = std::max(applied, seed.applied_scn);
          }
        }
        SCN applied_scn;
        if (OB_FAIL(ret)) {
        } else if (OB_FAIL(applied_scn.convert_for_logservice(applied))) {
        } else {
          auto source = std::unique_ptr<NativeChangeSource>(new (std::nothrow)
              NativeChangeSource(std::move(cursor), seed.replay_lsn, applied));
          if (!source) {
            ret = OB_ALLOCATE_MEMORY_FAILED;
          } else {
            dispatcher_->begin_refresh_source_change();
            native_source_ = std::move(source);
            native_cursor_.reset();
            publish_native_replay_lsn_();
            native_applied_scn_.set_min();
            current_lsn_ = wal::LSN(seed.delivered_through_lsn);
            current_scn_ = applied_scn;
            ATOMIC_STORE(&completed_end_lsn_, current_lsn_.val_);
            reset_fetch_position_();
            FLOG_INFO("CSFetcher: opened native row source", K(current_lsn_),
                      "replay_lsn", seed.replay_lsn, K(applied));
          }
        }
      }
    }
  }
  return ret;
}

int ObCSFetcher::retire_native_position_()
{
  int ret = OB_SUCCESS;
  int64_t replay_lsn = 0;
  auto *service = share::server_service<storage::ObLSService>();
  if (service == nullptr) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(table_access::load_change_stream_min_lsn(replay_lsn))) {
  } else if (replay_lsn != 0) {
    storage::TransactionEngineLease lease;
    if (OB_FAIL(service->lease_transaction_engine(
            lease, ObTimeUtility::current_time() + CS_FETCHER_INIT_RETRY_SLEEP_US))) {
    } else if (OB_FAIL(table_access::store_change_stream_replay_position(0, 0, 0, -1))) {
    }
  }
  return ret;
}

int ObCSFetcher::finish_native_delivery_()
{
  auto &source = *native_source_;
  if (dispatcher_->get_next_commit_sn() < source.completion_sn_) {
    ob_usleep(1000);
    return OB_EAGAIN;
  }
  int ret = native_source_error(source.cursor_->skip(source.commit_lsn_));
  if (OB_SUCC(ret)) {
    source.outstanding_ = false;
    source.applied_scn_ = source.commit_scn_;
    ++total_tx_committed_;
    ret = publish_native_progress_(source.commit_end_lsn_, source.commit_scn_);
  }
  return ret;
}

void ObCSFetcher::publish_native_replay_lsn_()
{
  ObThreadCondGuard guard(schema_state_cond_);
  const bool was_ready = native_replay_lsn_.is_valid();
  native_replay_lsn_ = native_source_
      ? wal::LSN(native_source_->replay_lsn_) : wal::LSN();
  if (was_ready != native_replay_lsn_.is_valid()) {
    schema_state_cond_.broadcast();
  }
}

int ObCSFetcher::checkpoint_native_scan_()
{
  int ret = OB_SUCCESS;
  if (REACH_TIME_INTERVAL(NATIVE_SCAN_CHECKPOINT_INTERVAL_US)) {
    auto &source = *native_source_;
    const auto floor = source.cursor_->scan_replay_floor(source.replay_lsn_);
    if (OB_FAIL(native_source_error(floor.code))) {
    } else if (!wal::LSN(floor.replay_lsn).is_valid() || floor.replay_lsn > static_cast<uint64_t>(INT64_MAX)) {
      ret = OB_INVALID_DATA;
    } else if (floor.replay_lsn > source.replay_lsn_) {
      if (floor.scanned_lsn > static_cast<uint64_t>(INT64_MAX)
          || floor.catalog_version == 0 || floor.catalog_version > static_cast<uint64_t>(INT64_MAX)) {
        ret = OB_INVALID_DATA;
      } else if (OB_FAIL(table_access::store_change_stream_replay_position(
                     floor.replay_lsn, floor.scanned_lsn, floor.catalog_version, -1))) {
      } else if (OB_FAIL(native_source_error(source.cursor_->confirm_scan_floor(floor.replay_lsn)))) {
      } else {
        source.replay_lsn_ = floor.replay_lsn;
        publish_native_replay_lsn_();
      }
    }
  }
  return ret;
}

bool ObCSFetcher::is_native_base_tablet_(const uint64_t tablet) const
{
  return std::binary_search(native_base_tablets_.begin(), native_base_tablets_.end(), tablet);
}

int ObCSFetcher::consume_native_source_()
{
  int ret = OB_SUCCESS;
  auto &source = *native_source_;
  auto entry = source.cursor_->poll(native_applied_scn_.get_val_for_logservice());
  if (entry.code == native_tx::Code::Ok && entry.kind == native_tx::RowPollKind::CaughtUp) {
    storage::ObLS *ls = nullptr;
    SCN frontier;
    if (OB_FAIL(share::server_service<storage::ObLSService>()->get_ls(ls))) {
    } else if (OB_FAIL(ls->get_log_handler()->get_max_decided_scn(frontier))) {
    } else if (frontier > native_applied_scn_) {
      native_applied_scn_ = frontier;
      entry = source.cursor_->poll(frontier.get_val_for_logservice());
    }
  }
  if (OB_FAIL(ret) || OB_FAIL(native_source_error(entry.code))) {
    return ret;
  }
  const auto *tablets = native_base_tablets_.empty() ? nullptr : &native_base_tablets_.at(0);
  ATOMIC_STORE(&native_pending_transactions_, static_cast<int64_t>(
      source.cursor_->pending_row_transactions({tablets, static_cast<size_t>(native_base_tablets_.count())})));
  if (entry.kind == native_tx::RowPollKind::CaughtUp || entry.kind == native_tx::RowPollKind::Yielded) {
    if (OB_FAIL(checkpoint_native_scan_())) {
    } else if (OB_FAIL(publish_native_progress_(entry.end_lsn, entry.scn))) {
    } else if (entry.kind == native_tx::RowPollKind::CaughtUp) {
      ret = OB_ITER_END;
    }
    return ret;
  }
  if (entry.kind != native_tx::RowPollKind::Commit
      || entry.catalog_version > static_cast<uint64_t>(std::numeric_limits<int64_t>::max())) {
    return OB_INVALID_DATA;
  }
  const int64_t catalog_version = static_cast<int64_t>(entry.catalog_version);
  bool relevant = false;
  for (const uint64_t tablet : entry.tablets) {
    if (is_native_base_tablet_(tablet)) {
      relevant = true;
      break;
    }
  }
  if (!relevant || entry.scn <= source.applied_scn_) {
    if (OB_FAIL(native_source_error(source.cursor_->skip(entry.lsn)))) {
    } else if (OB_FAIL(checkpoint_native_scan_())) {
    } else {
      ret = publish_native_progress_(entry.end_lsn, entry.scn);
    }
    return ret;
  }

  if (OB_SUCC(ret) && (catalog_version <= 0 || !ObSchemaService::is_formal_version(catalog_version))) {
    ret = OB_INVALID_DATA;
    LOG_WARN("CSFetcher: indexed row has no catalog version", K(ret), K(entry.lsn), K(entry.scn));
  }
  if (OB_SUCC(ret)) {
    current_schema_version_ = std::max(current_schema_version_, catalog_version);
    auto reader = source.cursor_->dispatch(entry.lsn);
    SCN commit_scn;
    if (OB_FAIL(native_source_error(reader->status()))) {
    } else if (OB_FAIL(commit_scn.convert_for_logservice(entry.scn))) {
    } else {
      const auto commit = reader->commit_info();
      const ObCSFetchPosition position = {
          static_cast<int64_t>(commit.tx_id), wal::LSN(entry.end_lsn), commit_scn};
      if (OB_FAIL(enqueue_native_commit_(commit, catalog_version, position, reader, source.completion_sn_))) {
      } else {
        source.outstanding_ = true;
        source.commit_scn_ = entry.scn;
        source.commit_lsn_ = entry.lsn;
        source.commit_end_lsn_ = entry.end_lsn;
        ATOMIC_STORE(&completed_end_lsn_, entry.lsn);
      }
    }
  }
  return ret;
}

int ObCSFetcher::next_applied_log_(native_tx::CatalogPoll &entry)
{
  int ret = OB_SUCCESS;
  auto &cursor = **native_cursor_;
  entry = cursor.poll(native_applied_scn_.get_val_for_logservice());
  if (entry.code == native_tx::Code::Ok && entry.kind == native_tx::CatalogPollKind::CaughtUp) {
    storage::ObLS *ls = nullptr;
    SCN applied_scn;
    if (OB_FAIL(share::server_service<storage::ObLSService>()->get_ls(ls))) {
    } else if (OB_FAIL(ls->get_log_handler()->get_max_decided_scn(applied_scn))) {
    } else if (applied_scn > native_applied_scn_) {
      native_applied_scn_ = applied_scn;
      entry = cursor.poll(native_applied_scn_.get_val_for_logservice());
    }
  }
  if (OB_FAIL(ret)) {
  } else if (entry.code != native_tx::Code::Ok) {
    ret = OB_IO_ERROR;
    LOG_WARN("CSFetcher: native WAL poll failed", KR(ret), K(entry.code), K(current_lsn_));
  } else if (entry.kind == native_tx::CatalogPollKind::CaughtUp) {
    if (OB_FAIL(publish_native_progress_(entry.end_lsn, entry.scn))) {
    } else {
      ret = OB_ITER_END;
    }
  }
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
  stream_readiness_->wake();
  ObThreadCondGuard guard(schema_state_cond_);
  schema_state_cond_.broadcast();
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
    // run1() unbinds the cursor and closes its refresh gate before it exits.
    // Clean up any remaining in-flight transactions.
    for (common::hash::ObHashMap<int64_t, ObCSTxInfo *>::iterator it = tx_info_.begin();
         it != tx_info_.end(); ++it) {
      if (OB_NOT_NULL(it->second)) {
        OB_DELETE(ObCSTxInfo, "CSTxInfo", it->second);
      }
    }
    tx_info_.destroy();
    stream_readiness_->close();
    schema_state_cond_.destroy();
    dispatcher_ = nullptr;
    wal_env_ = nullptr;
    schema_publish_signal_ = nullptr;
    observed_schema_publish_epoch_ = 0;
    current_lsn_.reset();
    ATOMIC_STORE(&min_dep_lsn_.val_, wal::LOG_INVALID_LSN_VAL);
    ATOMIC_STORE(&completed_end_lsn_, 0);
    current_scn_.reset();
    reset_fetch_position_();
    pending_ready_schema_version_ = 0;
    is_inited_ = false;
  }
}

ObCSTxInfo::ObCSTxInfo() = default;

ObCSTxInfo::~ObCSTxInfo() = default;

// ---------------------------------------------------------------------------
// calc_min_dep_lsn_: capture end_lsn first, then use a version-matched ready proof.
//   With async-index tables: durable row cursor on the primary, catalog position on standby.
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

int ObCSFetcher::get_rust_wal_recycle_limit(wal::LSN &min_lsn) const
{
  int ret = OB_SUCCESS;
  int64_t schema_version = 0;
  ObCSAsyncSchemaState state;
  min_lsn.reset();
  if (OB_FAIL(get_runtime_schema_version_(schema_version))) {
  } else if (OB_FAIL(get_async_schema_state(state))) {
  } else if (state.error_code_ != OB_SUCCESS
             || state.ready_schema_version_ != schema_version) {
    ret = OB_EAGAIN;
  } else if (state.has_async_index_) {
    // Only a live row source publishes the replay floor of a durable position.
    min_lsn = state.native_replay_lsn_;
    ret = min_lsn.is_valid() ? OB_SUCCESS : OB_EAGAIN;
  } else if (state.last_no_async_index_drained_schema_version_ != schema_version) {
    ret = OB_EAGAIN;
  } else {
    ret = get_min_dep_lsn(min_lsn);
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

  // The row source's restart position is independent of its scan position.
  if (native_source_) {
    min_lsn = wal::LSN(native_source_->replay_lsn_);
    return OB_SUCCESS;
  }
  min_lsn = current_lsn_;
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

int ObCSFetcher::get_async_schema_state(ObCSAsyncSchemaState &state) const
{
  if (!is_inited_) {
    return OB_NOT_INIT;
  }
  ObThreadCondGuard guard(schema_state_cond_);
  int ret = OB_SUCCESS;
  table_access::StreamReadinessSnapshot snapshot{};
  if (OB_FAIL(stream_readiness_->snapshot(snapshot))) {
    LOG_WARN("CSFetcher: fail to read stream readiness", KR(ret));
  } else {
    copy_readiness_snapshot(snapshot, state);
    state.native_replay_lsn_ = native_replay_lsn_;
  }
  return ret;
}

int ObCSFetcher::get_refresh_progress(
    const int64_t schema_version, const wal::LSN &fence, RefreshProgress &progress) const
{
  progress = RefreshProgress::Pending;
  if (!is_inited_) {
    return OB_NOT_INIT;
  }

  ObCSAsyncSchemaState state;
  const int ret = get_async_schema_state(state);
  if (ret != OB_SUCCESS) {
    return ret;
  }
  if (state.last_no_async_index_drained_schema_version_ >= schema_version) {
    progress = RefreshProgress::Drained;
  } else if (fence.is_valid() && ATOMIC_LOAD(&completed_end_lsn_) >= fence.val_) {
    // Primary row delivery advances the completed prefix only after the
    // destination transaction committed both its changes and its checkpoint.
    // Scan-only progress has no destination changes to commit.
    progress = RefreshProgress::CompletedFence;
  }
  return OB_SUCCESS;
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
      table_access::StreamReadinessSnapshot snapshot{state.ready_schema_version_,
          state.last_no_async_index_drained_schema_version_, state.has_async_index_, state.error_code_};
      ret = stream_readiness_->wait_once(schema_version, abs_timeout_us, snapshot, ready);
      copy_readiness_snapshot(snapshot, state);
    }
  }
  return ret;
}

int ObCSFetcher::wait_for_native_index_writes(
    const common::ObTabletID &tablet, const int64_t schema_version, const int64_t abs_timeout_us)
{
  if (!is_inited_) {
    return OB_NOT_INIT;
  }
  if (!tablet.is_valid() || schema_version <= 0) {
    return OB_INVALID_ARGUMENT;
  }
  ObThreadCondGuard guard(schema_state_cond_);
  while (!has_set_stop()) {
    // The table's write schema is the minimum consumer configuration it needs.
    // Readiness certifies the cursor and membership for the same publication.
    table_access::StreamReadinessSnapshot ready{};
    const int snapshot_ret = stream_readiness_->snapshot(ready);
    if (snapshot_ret != OB_SUCCESS) {
      return snapshot_ret;
    }
    if (ready.ready_version >= schema_version
        && ready.ready_version == native_base_tablets_schema_version_
        && ready.has_async
        && ready.error == OB_SUCCESS
        && native_replay_lsn_.is_valid()
        && is_native_base_tablet_(tablet.id())) {
      return OB_SUCCESS;
    }
    const int64_t remaining = abs_timeout_us - ObTimeUtility::current_time();
    if (remaining <= 0) {
      return OB_TIMEOUT;
    }
    const int wait_ret = schema_state_cond_.wait_us(remaining);
    if (wait_ret != OB_SUCCESS && wait_ret != OB_TIMEOUT) {
      return wait_ret;
    }
  }
  return OB_IN_STOP_STATE;
}

void ObCSFetcher::reset_async_schema_state()
{
  stream_readiness_->reset();
  {
    ObThreadCondGuard guard(schema_state_cond_);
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
  stream_readiness_->publish_ready(schema_version, has_async_index, advance_drained_version);
  schema_state_cond_.broadcast();
}

void ObCSFetcher::publish_schema_error_(const int error_code)
{
  ObThreadCondGuard guard(schema_state_cond_);
  stream_readiness_->publish_error(error_code);
  schema_state_cond_.broadcast();
}

// Check exactly schema_version.  A guard for another version is never accepted
// as proof for refresh/min_dep decisions.
int ObCSFetcher::check_has_async_index_tables_(
    const int64_t schema_version,
    bool &has_async,
    common::ObIArray<uint64_t> &base_tablets)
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
        for (int64_t i = 0; OB_SUCC(ret) && i < table_ids.count(); ++i) {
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
                if (!table_schema->is_in_deleting()) {
                  const schema::ObTableSchema *base = nullptr;
                  common::ObSEArray<common::ObTabletID, 8> tablets;
                  if (OB_FAIL(guard.get_table_schema(table_schema->get_data_table_id(), base))) {
                  } else if (OB_NOT_NULL(base) && OB_FAIL(base->get_tablet_ids(tablets))) {
                  }
                  for (int64_t j = 0; OB_SUCC(ret) && j < tablets.count(); ++j) {
                    ret = base_tablets.push_back(tablets.at(j).id());
                  }
                }
              }
            }
          }
        }
      }
    }
  }
  return ret;
}

int ObCSFetcher::drain_to_idle_(const int64_t schema_version)
{
  if (native_source_ && native_source_->outstanding_) {
    return OB_EAGAIN;
  }
  {
    ObThreadCondGuard guard(schema_state_cond_);
    native_base_tablets_.reset();
    native_base_tablets_schema_version_ = 0;
  }
  int ret = OB_SUCCESS;
  running_mode_ = IDLE; // Stop producing new tasks before taking the barrier.
  // Stop WAL callbacks and release the active iterator before publishing the
  // IDLE proof.  A later ACTIVE generation will bind a fresh handle and seek
  // from the last proven consumption position.
  unbind_log_();
  pending_ready_schema_version_ = 0;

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
  } else if (OB_FAIL(retire_native_position_())) {
  } else {
    DEBUG_SYNC(CS_FETCHER_AFTER_NO_ASYNC_DRAIN);
    publish_schema_state_(schema_version, false, true);
    dispatcher_->finish_refresh_source_change();
    LOG_INFO("CSFetcher: no-async schema is ready and drained",
             K(schema_version), K(drain_sn));
  }
  if (OB_FAIL(ret)) {
    publish_schema_error_(ret);
  }
  return ret;
}

int ObCSFetcher::refresh_catalog_(bool &iter_ready)
{
  table_access::ChangeStreamCatalog storage(*this);
  return table_access::refresh_change_stream_catalog(storage, iter_ready);
}

int64_t ObCSFetcher::get_current_processing_tx_count() const
{
  return tx_info_.size() + ATOMIC_LOAD(&native_pending_transactions_);
}

ObCSFetchPosition ObCSFetcher::get_fetch_position() const
{
  common::ObSpinLockGuard guard(fetch_position_lock_);
  return fetch_position_;
}

void ObCSFetcher::reset_fetch_position_()
{
  common::ObSpinLockGuard guard(fetch_position_lock_);
  fetch_position_ = {0, current_lsn_, current_scn_};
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
  } else {
    LOG_INFO("CSFetcher: min_dep_lsn refreshed in memory",
             K(candidate_min_lsn), K(published_min_lsn));
  }
}

int ObCSFetcher::release_committed_tx(const ObCSTxInfo &committed)
{
  int ret = common::OB_SUCCESS;
  ObCSTxInfo *tx = nullptr;
  const int64_t key = committed.tx_id_;
  if (OB_FAIL(tx_info_.erase_refactored(key, &tx))) {
    LOG_WARN("CSFetcher: fail to release committed tx", KR(ret), K(key));
  } else if (OB_NOT_NULL(tx)) {
    OB_DELETE(ObCSTxInfo, "CSTxInfo", tx);
  }
  return ret;
}

int ObCSFetcher::enqueue_native_commit_(
    const native_tx::ChangeCommitInfo &entry,
    const int64_t schema_version,
    const ObCSFetchPosition &position,
    ::rust::Box<native_tx::ChangeRowReaderHandle> &reader,
    int64_t &completion_sn)
{
  int ret = OB_SUCCESS;
  ObCSTxInfo *tx = nullptr;
  const wal::LSN first_lsn(entry.first_lsn);
  constexpr uint64_t max_signed = std::numeric_limits<int64_t>::max();
  if (!is_inited_ || OB_ISNULL(dispatcher_)) {
    ret = OB_NOT_INIT;
  } else if (entry.code != native_tx::Code::Ok
             || entry.tx_id == 0 || entry.tx_id > max_signed
             || entry.commit_version == 0 || entry.commit_version > max_signed
             || schema_version <= 0
             || !first_lsn.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_ISNULL(tx = OB_NEW(ObCSTxInfo, common::ObMemAttr("CSTxInfo")))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    tx->tx_id_ = entry.tx_id;
    tx->commit_version_ = entry.commit_version;
    tx->start_lsn_ = first_lsn;
    tx->schema_version_ = schema_version;
    tx->native_reader_.emplace(std::move(reader));
    const int64_t key = tx->tx_id_;
    if (OB_FAIL(tx_info_.set_refactored(key, tx))) {
    } else {
      // Publish the fetch position before the dispatcher can observe this transaction.
      {
        common::ObSpinLockGuard guard(fetch_position_lock_);
        fetch_position_ = position;
      }
      if (OB_FAIL(dispatcher_->push(tx, completion_sn))) {
        reset_fetch_position_();
        const int erase_ret = tx_info_.erase_refactored(key);
        if (OB_SUCCESS != erase_ret) {
          LOG_ERROR("CSFetcher: failed to undo native queue registration", KR(erase_ret), K(key));
          ob_abort();
        }
      }
    }
    if (OB_FAIL(ret)) {
      reader = std::move(*tx->native_reader_);
      OB_DELETE(ObCSTxInfo, "CSTxInfo", tx);
    }
  }
  return ret;
}

void ObCSFetcher::run1()
{
  lib::set_thread_name("CSFetcher");

  int ret = OB_SUCCESS;

  // Failed LS creation and recovery can remove WAL before this readiness gate.
  // After it, runtime teardown keeps WAL alive until the fetcher has joined.
  while (!has_set_stop()) {
    if (GCTX.in_bootstrap_ || GCTX.start_service_time_ <= 0
        || OB_ISNULL(GCTX.schema_service_)) {
      usleep(CS_FETCHER_INIT_RETRY_SLEEP_US);
    } else {
      break;
    }
  }

  bool iter_ready = false;
  bool schema_state_initialized = false;

  // Main state-machine loop.
  while (!has_set_stop()) {
    ret = OB_SUCCESS;

    // Schema publish only wakes this loop.  Fetcher itself scans and publishes
    // the versioned ready/drained proof.
    if ((!schema_state_initialized
         || REACH_TIME_INTERVAL(CS_FETCHER_SCHEMA_CHECK_INTERVAL_US))
        && OB_NOT_NULL(GCTX.schema_service_)) {
      const int schema_ret = refresh_catalog_(iter_ready);
      if (schema_ret == OB_SUCCESS) {
        schema_state_initialized = true;
      } else if (schema_ret != OB_IN_STOP_STATE) {
        LOG_WARN("CSFetcher: refresh async schema state failed", KR(schema_ret));
      }
    }

    // An outstanding dispatch serializes row delivery, but foreground writes
    // can use a refreshed schema while the durable replay position stays pinned.
    if (native_source_ && native_source_->outstanding_) {
      const int completed = finish_native_delivery_();
      if (completed != OB_SUCCESS && completed != OB_EAGAIN) {
        LOG_WARN("CSFetcher: reopening after native acknowledgement failure", KR(completed));
        unbind_log_();
        iter_ready = false;
      }
      continue;
    }

    // Publish the cached WAL dependency in either mode.
    try_update_min_dep_lsn_();

    // IDLE branch: wait for a schema publication, with a bounded timeout so
    // the in-memory min_dep_lsn still refreshes at least every five seconds.
    if (IDLE == running_mode_) {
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
        dispatcher_->finish_refresh_source_change();
        FLOG_INFO("CSFetcher: iterator initialized, starting consumption",
                  K(current_lsn_), K(current_scn_));
      }
      if (OB_FAIL(ret)) {
        unbind_log_();
        usleep(CS_FETCHER_INIT_FAIL_SLEEP_US);
        continue;
      }
    }

    // The standby catalog cursor can be replaced when promotion publishes an Engine.
    if (!native_source_ && REACH_TIME_INTERVAL(CS_FETCHER_INIT_FAIL_SLEEP_US)) {
      const int open_ret = open_native_source_();
      if (open_ret == OB_SUCCESS) {
        dispatcher_->finish_refresh_source_change();
      } else if (open_ret != OB_ENTRY_NOT_EXIST) {
        LOG_WARN("CSFetcher: native source promotion not ready", KR(open_ret));
      }
    }
    native_tx::CatalogPoll native_entry{};
    if (OB_FAIL(next_log_(native_entry))) {
      if (OB_ITER_END == ret || has_set_stop()) {
        continue;
      }
      if (native_source_) {
        LOG_WARN("CSFetcher: reopening native row source from durable position", KR(ret));
      }
      unbind_log_();
      iter_ready = false;
      usleep(CS_FETCHER_ITER_ERR_SLEEP_US);
      continue;
    } else if (native_source_) {
      continue;
    }

    if (native_entry.schema_version > INT64_MAX) {
      ret = OB_INVALID_DATA;
    } else {
      if (native_entry.kind == native_tx::CatalogPollKind::Schema) {
        const int64_t committed_version = static_cast<int64_t>(native_entry.schema_version);
        current_schema_version_ = std::max(current_schema_version_, committed_version);
        LOG_INFO("CSFetcher: applied native catalog boundary",
                 "lsn", native_entry.lsn, "scn", native_entry.scn,
                 K(committed_version), K(current_schema_version_));
      }
      ret = publish_native_progress_(native_entry.end_lsn, native_entry.scn);
    }
    if (OB_FAIL(ret)) {
      unbind_log_();
      iter_ready = false;
      usleep(CS_FETCHER_ITER_ERR_SLEEP_US);
    }
  }

  unbind_log_();
  FLOG_INFO("CSFetcher: stopped",
            "mode", running_mode_ == ACTIVE ? "ACTIVE" : "IDLE",
            K(current_lsn_), K(current_scn_), K(total_tx_committed_));
}

}  // namespace share
}  // namespace oceanbase
