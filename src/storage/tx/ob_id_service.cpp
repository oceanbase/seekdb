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

#include "ob_id_service.h"
#include "rust/id_allocator.h"
#include "share/rc/ob_server_runtime.h"
#include "ob_timestamp_service.h"
#include "ob_trans_id_service.h"
#include "storage/tx_storage/ob_ls_service.h"

namespace oceanbase
{
using namespace share;
using namespace wal;
namespace transaction
{
struct CatalogObjectIdLog::AllocatorState final : id_allocator::IReservationLog
{
  explicit AllocatorState(CatalogObjectIdLog &log)
      : log_(log), catalog_oids_(id_allocator::new_allocator(OB_INITIAL_TEST_DATABASE_ID, 256, INT64_MAX))
  {}

  uint64_t recovered_floor() const noexcept override
  {
    return static_cast<uint64_t>(ATOMIC_LOAD(&log_.last_id_));
  }

  int32_t reserve(uint64_t upper, int64_t deadline) const noexcept override
  {
    return log_.reserve_through(static_cast<int64_t>(upper), deadline);
  }

  CatalogObjectIdLog &log_;
  rust::Box<id_allocator::Allocator> catalog_oids_;
};

CatalogObjectIdLog::CatalogObjectIdLog() = default;
CatalogObjectIdLog::~CatalogObjectIdLog() = default;

int CatalogObjectIdLog::init()
{
  service_type_ = CatalogObjectIdService;
  cb_.reset();
  allocator_.reset(new(std::nothrow) AllocatorState(*this));
  return allocator_ == nullptr ? OB_ALLOCATE_MEMORY_FAILED : OB_SUCCESS;
}

int CatalogObjectIdLog::allocate(uint64_t count, int64_t deadline, uint64_t &last)
{
  return allocator_ == nullptr ? OB_NOT_INIT
      : allocator_->catalog_oids_->allocate_ids(*allocator_, count, deadline, last);
}

int CatalogObjectIdLog::reserve_through(const int64_t upper, const int64_t deadline)
{
  while (ATOMIC_LOAD(&limited_id_) < upper) {
    if (common::ObTimeUtility::current_time() >= deadline) {
      return OB_TIMEOUT;
    }
    const int ret = submit_log_with_lock_(upper, upper);
    if (ret != OB_SUCCESS && ret != OB_EAGAIN) {
      return ret;
    }
    ob_usleep(1000);
  }
  return OB_SUCCESS;
}

void ObIDService::reset()
{
  service_type_ = INVALID_ID_SERVICE_TYPE;
  pre_allocated_range_ = 0;
  last_id_ = MIN_LAST_ID;
  tmp_last_id_ = 0;
  limited_id_ = MIN_LAST_ID;
  is_logging_ = false;
  rec_log_ts_.set_max();
  latest_log_ts_.reset();
  submit_log_ts_ = OB_INVALID_TIMESTAMP;
  ls_ = NULL;
}

int ObIDService::submit_log_with_lock_(const int64_t last_id, const int64_t limited_id)
{
  int ret = OB_SUCCESS;
  int locked = false;
  if (OB_UNLIKELY(!(locked = rwlock_.try_wrlock()))) {
    ret = OB_EAGAIN;
  } else if (OB_FAIL(submit_log_(last_id, limited_id))) {
    if (OB_EAGAIN == ret) {
      if (EXECUTE_COUNT_PER_SEC(10)) {
        TRANS_LOG(INFO, "submit log with lock", K(ret), K(service_type_), K(last_id), K(limited_id));
      }
    } else {
      if (REACH_TIME_INTERVAL(100 * 1000)) {
        TRANS_LOG(ERROR, "submit log fail", K(ret), K(service_type_), K(last_id), K(limited_id));
      }
    }
  } else {
    TRANS_LOG(INFO, "submit log with lock success", K(service_type_), K(last_id), K(limited_id));
  }
  if (locked) {
    rwlock_.unlock();
  }
  return ret;
}

int ObIDService::check_and_fill_ls()
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(ls_)) {
    ObLS *ls = nullptr;

    if (OB_FAIL(::oceanbase::share::server_service<::oceanbase::storage::ObLSService>()->get_ls(ls))) {
    } else {
      ls_ = ls;
      TRANS_LOG(INFO, "ls set success", KP(ls_));
    }
  }
  return ret;
}

int ObIDService::submit_log_(const int64_t last_id, const int64_t limited_id)
{
  int ret = OB_SUCCESS;
  if (is_logging_) {
    ret = OB_EAGAIN;
    if (EXECUTE_COUNT_PER_SEC(20)) {
      TRANS_LOG(INFO, "is logging");
    }
    if (submit_log_ts_ == OB_INVALID_TIMESTAMP) {
      ret = OB_ERR_UNEXPECTED;
      TRANS_LOG(WARN, "invalid argument", K(ret), K_(service_type), K_(latest_log_ts));
    } else if (ObTimeUtility::current_time() - submit_log_ts_ > SUBMIT_LOG_ALARM_INTERVAL) {
      if (log_interval_.reach()) {
        // ignore ret
        TRANS_LOG(ERROR, "submit log callback use too mush time", K_(submit_log_ts), K_(cb), K_(service_type), K_(latest_log_ts));
      }
    }
  } else if (last_id < 0 || limited_id < 0) {
    ret = OB_INVALID_ARGUMENT;
    TRANS_LOG(WARN, "invalid argument", K(ret), K(last_id), K(limited_id));
  } else if (limited_id <= ATOMIC_LOAD(&limited_id_)) {
    if (EXECUTE_COUNT_PER_SEC(10)) {
      TRANS_LOG(INFO, "no log required", K(limited_id), K(ATOMIC_LOAD(&limited_id_)));
    }
  } else if (OB_FAIL(check_and_fill_ls())) {
  } else {
    ObPresistIDLog ls_log(last_id, limited_id);
    wal::LSN lsn;
    SCN log_ts, base_scn;
    int64_t base_ts = 0;
    if (TimestampService == service_type_) {
      if (ATOMIC_LOAD(&tmp_last_id_) != 0) {
        base_ts = ATOMIC_LOAD(&tmp_last_id_);
      } else {
        base_ts = ATOMIC_LOAD(&last_id_);
      }
    }
    if (OB_FAIL(base_scn.convert_for_gts(base_ts))) {
    } else if (OB_FAIL(cb_.serialize_ls_log(ls_log, service_type_))) {
    } else {
      cb_.set_srv_type(service_type_);
      if (OB_FAIL(ls_->get_log_handler()->append(cb_.get_log_buf(), cb_.get_log_pos(), base_scn,
                                                 &cb_, lsn, log_ts))) {
        cb_.reset();
        if (REACH_TIME_INTERVAL(100 * 1000)) {
          TRANS_LOG(WARN, "submit ls log failed", KR(ret), K(service_type_));
        }
      } else {
        submit_log_ts_ = ObTimeUtility::current_time();
        cb_.set_log_ts(log_ts);
        cb_.set_limited_id(limited_id);
        is_logging_ = true;
        TRANS_LOG(INFO, "submit log success", K(service_type_), K(last_id), K(limited_id));
      }
    }
  }

  return ret;
}

int ObIDService::handle_submit_callback(const bool success, const int64_t limited_id, const SCN log_ts)
{
  int ret = OB_SUCCESS;
  WLockGuard guard(rwlock_);
  if (limited_id < 0 || !log_ts.is_valid()) {
    TRANS_LOG(WARN, "invalid argument", K(limited_id), K(log_ts));
  } else if (success) {
    if (ATOMIC_LOAD(&tmp_last_id_) != 0) {
      ATOMIC_STORE(&last_id_, tmp_last_id_);
      ATOMIC_STORE(&tmp_last_id_, 0);
    }
    (void)inc_update(&limited_id_, limited_id);
    rec_log_ts_.atomic_set(log_ts);
    latest_log_ts_.atomic_set(log_ts);
    if (OB_FAIL(update_id_meta(false))) {
    }
  } else {
    // do nothing
  }
  is_logging_ = false;
  const int64_t used_ts = ObTimeUtility::current_time() - submit_log_ts_;
  submit_log_ts_ = OB_INVALID_TIMESTAMP;
  cb_.reset();
  TRANS_LOG(INFO, "handle submit callback", K(service_type_), K(success), K(used_ts), K(log_ts), K(limited_id));
  return ret;
}

int ObIDService::replay(const void *buffer, const int64_t buf_size,
                        const wal::LSN &lsn, const SCN &log_scn)
{
  //TODO(scn)
  int ret = OB_SUCCESS;
  logservice::ObLogBaseHeader base_header;
  int64_t tmp_pos = 0;
  const char *log_buf = static_cast<const char *>(buffer);
  ObPresistIDLog ls_log;
  if (OB_FAIL(base_header.deserialize(log_buf, buf_size, tmp_pos))) {
  } else if (OB_FAIL(ls_log.deserialize((char *)buffer, buf_size, tmp_pos))) {
  } else if (OB_FAIL(handle_replay_result(ls_log.get_last_id(), ls_log.get_limit_id(), log_scn))) {
  } else {
    // do nothing
  }
  TRANS_LOG(INFO, "ObIDService replay", K(service_type_), K(ret), K(ls_log), K(base_header));
  return ret;
}

int ObIDService::handle_replay_result(const int64_t last_id, const int64_t limited_id, const SCN log_ts)
{
  int ret = OB_SUCCESS;
  WLockGuard guard(rwlock_);
  if (last_id < 0 || limited_id < 0 || !log_ts.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
    TRANS_LOG(WARN, "invalid argument", K(ret), K(last_id), K(limited_id), K(log_ts));
  } else {
    if (last_id != limited_id && limited_id == ATOMIC_LOAD(&limited_id_)) {
      (void)inc_update(&tmp_last_id_, last_id);
    } else {
      ATOMIC_STORE(&tmp_last_id_, 0);
    }
    (void)inc_update(&last_id_, limited_id);
    (void)inc_update(&limited_id_, limited_id);
    if (log_ts > latest_log_ts_.atomic_get()) {
      rec_log_ts_.atomic_set(log_ts);
      latest_log_ts_.atomic_set(log_ts);
      if (OB_FAIL(update_id_meta(false))) {
      }
    }
  }
  TRANS_LOG(INFO, "handle reply result", K(ret), K(service_type_), K(last_id), K(limited_id), K(log_ts));
  return ret;
}

int ObIDService::update_id_meta(const bool persist_change)
{
  int ret = OB_SUCCESS;

  if (OB_FAIL(check_and_fill_ls())) {
  } else if (persist_change) {
    ret = ls_->update_id_meta(service_type_,
                              ATOMIC_LOAD(&limited_id_),
                              latest_log_ts_.atomic_load(),
                              true /*persist_change*/);
  } else {
    ret = ls_->update_id_meta(service_type_,
                              ATOMIC_LOAD(&limited_id_),
                              latest_log_ts_.atomic_load(),
                              false /*persist_change*/);
  }

  if (OB_FAIL(ret)) {
  }

  return ret;
}

int ObIDService::flush(SCN &rec_scn)
{
  int ret = OB_SUCCESS;
  WLockGuard guard(rwlock_);
  SCN latest_rec_log_ts = rec_log_ts_.atomic_get();
  if (latest_rec_log_ts <= rec_scn) {
    latest_rec_log_ts = rec_log_ts_.atomic_get();
    if (OB_FAIL(update_id_meta(true))) {
    } else {
      rec_log_ts_.atomic_bcas(latest_rec_log_ts, SCN::max_scn());
    }
    TRANS_LOG(INFO, "flush", K(ret), K(service_type_), K(rec_log_ts_), K(limited_id_));
  }

  return ret;
}

SCN ObIDService::get_rec_scn()
{
  const SCN rec_log_ts = rec_log_ts_.atomic_get();
  TRANS_LOG(INFO, "get rec log scn", K(service_type_), K(rec_log_ts));
  return rec_log_ts;
}

int ObIDService::get_number(const int64_t range, const int64_t base_id, int64_t &start_id, int64_t &end_id)
{
  int ret = OB_SUCCESS;
  int64_t tmp_id = 0;
  const int64_t last_id = ATOMIC_LOAD(&last_id_);
  int64_t limit_id = ATOMIC_LOAD(&limited_id_);
  const int64_t allocated_range = min(min(limit_id - base_id, limit_id - last_id), range);
  if (allocated_range <= 0) {
    ret = OB_EAGAIN;
  } else {
    if (base_id > last_id) {
      if (ATOMIC_BCAS(&last_id_, last_id, base_id + allocated_range)) {
        tmp_id = base_id;
      } else {
        tmp_id = ATOMIC_FAA(&last_id_, allocated_range);
      }
    } else {
      tmp_id = ATOMIC_FAA(&last_id_, allocated_range);
    }
    limit_id = ATOMIC_LOAD(&limited_id_);
    if (tmp_id >= limit_id) {
      ret = OB_EAGAIN;
    } else {
      start_id = tmp_id;
      end_id = min(start_id + allocated_range, limit_id);
    }
  }
  if (OB_EAGAIN == ret || (limited_id_ - last_id_) < (pre_allocated_range_ * 2 / 3)) {
    const int64_t pre_allocated_id = min(max_pre_allocated_id_(base_id), max(base_id, limited_id_) + max(range * 10, pre_allocated_range_));
    submit_log_with_lock_(pre_allocated_id, pre_allocated_id);
  }
  // thread local, 4 seconds
  // Rate-limit this process-wide diagnostic.
  if (TC_REACH_TIME_INTERVAL(4000000)) {
    TRANS_LOG(INFO, "get number", K(ret), K(service_type_), K(range), K(base_id), K(start_id), K(end_id));
  }
	return ret;
}

int ObIDService::prepare_next_number(const int64_t base_id)
{
  int ret = OB_SUCCESS;
  if (base_id < 0) {
    ret = OB_INVALID_ARGUMENT;
    TRANS_LOG(WARN, "invalid number preparation request", K(ret), K_(service_type), K(base_id));
  } else {
    const int64_t last_id = ATOMIC_LOAD(&last_id_);
    const int64_t limited_id = ATOMIC_LOAD(&limited_id_);
    const int64_t next_id = max(base_id, last_id);
    if (limited_id > next_id) {
      return OB_SUCCESS;
    }
    const int64_t max_pre_allocated_id = max_pre_allocated_id_(base_id);
    const int64_t pre_allocated_step = max(static_cast<int64_t>(10), pre_allocated_range_);
    const int64_t pre_allocated_id = max_pre_allocated_id <= next_id
        || pre_allocated_step >= max_pre_allocated_id - next_id
        ? max_pre_allocated_id
        : next_id + pre_allocated_step;
    const int submit_ret = submit_log_with_lock_(pre_allocated_id, pre_allocated_id);
    ret = OB_SUCCESS == submit_ret ? OB_EAGAIN : submit_ret;
  }
  return ret;
}


int64_t ObIDService::max_pre_allocated_id_(const int64_t base_id)
{
  int64_t max_pre_allocated_id = INT64_MAX;
  if (TimestampService == service_type_) {
    if (base_id > ATOMIC_LOAD(&limited_id_)) {
      (void)inc_update(&last_id_, base_id);
    }
    max_pre_allocated_id = ATOMIC_LOAD(&last_id_) + 2 * pre_allocated_range_;
  }
  return max_pre_allocated_id;
}

void ObIDService::get_virtual_info(int64_t &last_id, int64_t &limited_id, SCN &rec_scn,
                                   SCN &latest_log_ts, int64_t &pre_allocated_range,
                                   int64_t &submit_log_ts)
{
  RLockGuard guard(rwlock_);
  last_id = last_id_;
  limited_id = limited_id_;
  rec_scn = rec_log_ts_;
  latest_log_ts = latest_log_ts_;
  pre_allocated_range = pre_allocated_range_;
  submit_log_ts = submit_log_ts_;
  TRANS_LOG(INFO, "id service get virtual info", K_(last_id), K_(limited_id), K_(rec_log_ts),
            K_(latest_log_ts), K_(pre_allocated_range), K_(submit_log_ts));
}

void ObIDService::get_all_id_service_type(int64_t *service_type)
{
  for(int i=0; i<MAX_SERVICE_TYPE; i++) {
    service_type[i] = i;
  }
}

int ObIDService::get_id_service(const int64_t id_service_type, ObIDService *&id_service)
{
  int ret = OB_SUCCESS;
  switch (id_service_type) {
  case transaction::ObIDService::TimestampService:
    id_service = (ObIDService *)::oceanbase::share::server_service<::oceanbase::transaction::ObTimestampService>();
    break;
  case transaction::ObIDService::TransIDService:
    id_service = (ObIDService *)::oceanbase::share::server_service<::oceanbase::transaction::ObTransIDService>();
    break;
  case transaction::ObIDService::CatalogObjectIdService:
    id_service = ::oceanbase::share::server_service<CatalogObjectIdLog>();
    break;
  default:
    ret = OB_ERR_UNEXPECTED;
    TRANS_LOG(ERROR, "get wrong id_service_type", K(ret), K(id_service_type));
  }

  return ret;
}

int ObIDService::update_id_service(const ObAllIDMeta &id_meta)
{
  int ret = OB_SUCCESS;

  for(int i = 0; i < ObIDService::MAX_SERVICE_TYPE && OB_SUCC(ret); i++) {
    ObIDService *id_service = NULL;
    int64_t limited_id = 0;
    SCN latest_log_ts = SCN::min_scn();
    if (OB_FAIL(id_meta.get_id_meta(i, limited_id, latest_log_ts))) {
    } else if (OB_FAIL(get_id_service(i, id_service))) {
    } else if (OB_ISNULL(id_service)) {
      ret = OB_ERR_UNEXPECTED;
      TRANS_LOG(WARN, "id service is null", K(ret));
    } else {
      (void) id_service->update_limited_id(limited_id, latest_log_ts);
    }
  }

  return ret;
}

void ObIDService::update_limited_id(const int64_t limited_id, const SCN latest_log_ts)
{
  WLockGuard guard(rwlock_);
  (void)inc_update(&last_id_, limited_id);
  (void)inc_update(&limited_id_, limited_id);
  rec_log_ts_.set_max();
  latest_log_ts_.atomic_set(latest_log_ts);
}

OB_SERIALIZE_MEMBER(ObPresistIDLog, last_id_, limit_id_);

void ObPresistIDLogCb::reset()
{
  id_srv_type_ = ObIDService::INVALID_ID_SERVICE_TYPE;
  limited_id_ = 0;
  log_ts_.reset();
  pos_ = 0;
  memset(log_buf_, 0, sizeof(log_buf_));
}

int ObPresistIDLogCb::serialize_ls_log(ObPresistIDLog &ls_log, int64_t service_type)
{
  int ret = OB_SUCCESS;
  switch (service_type) {
    case ObIDService::ServiceType::CatalogObjectIdService: {
      logservice::ObLogBaseHeader base_header(logservice::ObLogBaseType::CATALOG_OBJECT_ID_LOG_BASE_TYPE,
                                               logservice::ObReplayBarrierType::NO_NEED_BARRIER,
                                               service_type);
      ret = base_header.serialize(log_buf_, MAX_LOG_BUFF_SIZE, pos_);
      break;
    }
    case ObIDService::ServiceType::TimestampService: {
      logservice::ObLogBaseHeader
        base_header(logservice::ObLogBaseType::TIMESTAMP_LOG_BASE_TYPE,
                    logservice::ObReplayBarrierType::NO_NEED_BARRIER,
                    service_type);
      if (OB_FAIL(base_header.serialize(log_buf_, MAX_LOG_BUFF_SIZE, pos_))) {
      }
      break;
    }
    case ObIDService::ServiceType::TransIDService: {
      logservice::ObLogBaseHeader
        base_header(logservice::ObLogBaseType::TRANS_ID_LOG_BASE_TYPE,
                    logservice::ObReplayBarrierType::NO_NEED_BARRIER,
                    service_type);
      if (OB_FAIL(base_header.serialize(log_buf_, MAX_LOG_BUFF_SIZE, pos_))) {
      }
      break;
    }
    default: {
      ret = OB_ERR_UNEXPECTED;
      TRANS_LOG(WARN, "unknown service type", K(service_type));
      break;
    }
  }
  if (OB_SUCC(ret)) {
    if (OB_FAIL(ls_log.serialize(log_buf_, MAX_LOG_BUFF_SIZE, pos_))) {
    }
  }
  return ret;
}

int ObPresistIDLogCb::on_success()
{
  int ret = OB_SUCCESS;

  switch (id_srv_type_) {
    case ObIDService::ServiceType::CatalogObjectIdService: {
      auto *service = ::oceanbase::share::server_service<CatalogObjectIdLog>();
      if (OB_ISNULL(service)) {
        ret = OB_NOT_INIT;
      } else {
        service->test_lock();
        ret = service->handle_submit_callback(true, limited_id_, log_ts_);
      }
      break;
    }
    case ObIDService::ServiceType::TimestampService: {
      transaction::ObTimestampService *timestamp_service = nullptr;
      if (OB_ISNULL(timestamp_service = ::oceanbase::share::server_service<::oceanbase::transaction::ObTimestampService>())) {
        ret = OB_ERR_UNEXPECTED;
        TRANS_LOG(WARN, "timestamp service is null", K(ret));
      } else {
        timestamp_service->test_lock();
        if (OB_FAIL(timestamp_service->handle_submit_callback(true, limited_id_, log_ts_))) {
        }
        TRANS_LOG(INFO, "timestamp service handle log callback", K(ret), K_(limited_id), K_(log_ts));
      }
      break;
    }
    case ObIDService::ServiceType::TransIDService: {
      transaction::ObTransIDService *trans_id_service = nullptr;
      if (OB_ISNULL(trans_id_service = ::oceanbase::share::server_service<::oceanbase::transaction::ObTransIDService>())) {
        ret = OB_ERR_UNEXPECTED;
        TRANS_LOG(WARN, "trans id service is null", K(ret));
      } else {
        trans_id_service->test_lock();
        if (OB_FAIL(trans_id_service->handle_submit_callback(true, limited_id_, log_ts_))) {
        }
        TRANS_LOG(INFO, "trans id service handle log callback", K(ret), K_(limited_id), K_(log_ts));
      }
      break;
    }
    default: {
      ret = OB_ERR_UNEXPECTED;
      TRANS_LOG(WARN, "unknown service type", K(*this));
      break;
    }
  }
  TRANS_LOG(INFO, "ObPresistIDLogCb on success", KR(ret), K(*this));
  return ret;
}

int ObPresistIDLogCb::on_failure()
{
  int ret = OB_SUCCESS;

  switch (id_srv_type_) {
    case ObIDService::ServiceType::CatalogObjectIdService: {
      auto *service = ::oceanbase::share::server_service<CatalogObjectIdLog>();
      if (OB_ISNULL(service)) {
        ret = OB_NOT_INIT;
      } else {
        service->test_lock();
        ret = service->handle_submit_callback(false, limited_id_, log_ts_);
      }
      break;
    }
    case ObIDService::ServiceType::TimestampService: {
      transaction::ObTimestampService *timestamp_service = nullptr;
      if (OB_ISNULL(timestamp_service = ::oceanbase::share::server_service<::oceanbase::transaction::ObTimestampService>())) {
        ret = OB_ERR_UNEXPECTED;
        TRANS_LOG(WARN, "timestamp service is null", K(ret));
      } else {
        if (OB_FAIL(timestamp_service->handle_submit_callback(false, limited_id_, log_ts_))) {
        }
        TRANS_LOG(INFO, "timestamp service handle log callback", K(ret), K_(limited_id), K_(log_ts));
      }
      break;
    }
    case ObIDService::ServiceType::TransIDService: {
      transaction::ObTransIDService *trans_id_service = nullptr;
      if (OB_ISNULL(trans_id_service = ::oceanbase::share::server_service<::oceanbase::transaction::ObTransIDService>())) {
        ret = OB_ERR_UNEXPECTED;
        TRANS_LOG(WARN, "trans id service is null", K(ret));
      } else {
        if (OB_FAIL(trans_id_service->handle_submit_callback(false, limited_id_, log_ts_))) {
        }
        TRANS_LOG(INFO, "trans id service handle log callback", K(ret), K_(limited_id), K_(log_ts));
      }
      break;
    }
    default: {
      ret = OB_ERR_UNEXPECTED;
      TRANS_LOG(WARN, "unknown service type", K(*this));
      break;
    }
  }
  TRANS_LOG(INFO, "ObPresistIDLogCb on failure", KR(ret), K(*this));
  return ret;
}

OB_SERIALIZE_MEMBER(ObIDMeta, limited_id_, latest_log_ts_);

OB_DEF_SERIALIZE(ObAllIDMeta)
{
  int ret = OB_SUCCESS;
  OB_UNIS_ENCODE_ARRAY(id_meta_, count_);
  return ret;
}

OB_DEF_SERIALIZE_SIZE(ObAllIDMeta)
{
  int64_t len = 0;
  OB_UNIS_ADD_LEN_ARRAY(id_meta_, count_);
  return len;
}

OB_DEF_DESERIALIZE(ObAllIDMeta)
{
  int ret = OB_SUCCESS;
  int64_t count = 0;

  OB_UNIS_DECODE(count);
  if (OB_SUCC(ret)) {
    count_ = min(count_, count);
  }
  OB_UNIS_DECODE_ARRAY(id_meta_, count_);
  return ret;
}

void ObAllIDMeta::update_all_id_meta(const ObAllIDMeta &all_id_meta)
{
  ObSpinLockGuard lock_guard(lock_);
  for(int i=0; i<ObIDService::MAX_SERVICE_TYPE; i++) {
    (void)inc_update(&id_meta_[i].limited_id_, all_id_meta.id_meta_[i].limited_id_);
    id_meta_[i].latest_log_ts_.inc_update(all_id_meta.id_meta_[i].latest_log_ts_);
  }
}

int ObAllIDMeta::update_id_meta(const int64_t service_type,
                                const int64_t limited_id,
                                const SCN &latest_log_ts)
{
  int ret = OB_SUCCESS;
  ObSpinLockGuard lock_guard(lock_);
  if (service_type <= ObIDService::INVALID_ID_SERVICE_TYPE ||
      service_type >= ObIDService::MAX_SERVICE_TYPE) {
    ret = OB_INVALID_ARGUMENT;
    TRANS_LOG(WARN, "invalid argument", K(ret), K(service_type));
  } else {
    (void)inc_update(&id_meta_[service_type].limited_id_, limited_id);
    id_meta_[service_type].latest_log_ts_.inc_update(latest_log_ts);
  }
  return ret;
}

int ObAllIDMeta::get_id_meta(const int64_t service_type,
                             int64_t &limited_id,
                             SCN &latest_log_ts) const
{
  int ret = OB_SUCCESS;
  ObSpinLockGuard lock_guard(lock_);
  if (service_type <= ObIDService::INVALID_ID_SERVICE_TYPE ||
      service_type >= ObIDService::MAX_SERVICE_TYPE) {
    ret = OB_INVALID_ARGUMENT;
    TRANS_LOG(WARN, "invalid argument", K(ret), K(service_type));
  } else {
    limited_id = id_meta_[service_type].limited_id_;
    latest_log_ts = id_meta_[service_type].latest_log_ts_;
  }
  return ret;
}

}
}
