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
#include "storage/tx_storage/ob_log_storage_adapter.h"

#include "logservice/ob_log_handler.h"
#include "storage/ls/ob_ls.h"
#include "storage/tx_storage/ob_ls_service.h"
#include "storage/tx_storage/ob_memstore_freezer.h"

namespace oceanbase
{
namespace storage
{

ObLogStorageAdapter::ObLogStorageAdapter()
    : is_inited_(false),
      ls_service_(nullptr),
      memstore_freezer_(nullptr)
{}

ObLogStorageAdapter::~ObLogStorageAdapter()
{
  destroy();
}

int ObLogStorageAdapter::init(
    ObLSService *ls_service,
    ObMemstoreFreezer *memstore_freezer)
{
  int ret = OB_SUCCESS;
  if (is_inited_) {
    ret = OB_INIT_TWICE;
  } else if (OB_ISNULL(ls_service) || OB_ISNULL(memstore_freezer)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ls_service_ = ls_service;
    memstore_freezer_ = memstore_freezer;
    is_inited_ = true;
    LOG_INFO("log storage adapter initialized", KP(ls_service_),
        KP(memstore_freezer_));
  }
  return ret;
}

void ObLogStorageAdapter::destroy()
{
  is_inited_ = false;
  ls_service_ = nullptr;
  memstore_freezer_ = nullptr;
}

int ObLogStorageAdapter::replay(const int16_t type, const char *payload, const int64_t size,
                                const wal::LSN &lsn, const share::SCN &scn)
{
  int ret = OB_SUCCESS;
  ObLS *ls = nullptr;
  const int64_t start_ts = common::ObTimeUtility::fast_current_time();
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(ls_service_->get_ls(ls))) {
  } else {
    ret = ls->replay(static_cast<logservice::ObLogBaseType>(type), payload, size, lsn, scn);
  }

  const int64_t replay_cost = common::ObTimeUtility::fast_current_time() - start_ts;
  if (replay_cost > MAX_SINGLE_REPLAY_WARNING_TIME_THRESHOLD) {
    if (replay_cost > MAX_SINGLE_REPLAY_ERROR_TIME_THRESHOLD
        && !get_replay_is_writing_throttling() && !lib::is_mini_mode()) {
      LOG_ERROR_RET(OB_ERR_TOO_MUCH_TIME, "replay handler is slow", K(type), K(lsn), K(scn), K(replay_cost));
    } else {
      LOG_WARN_RET(OB_ERR_TOO_MUCH_TIME, "replay handler is slow", K(type), K(lsn), K(scn), K(replay_cost));
    }
  }
  return ret;
}

int ObLogStorageAdapter::wait_append_sync()
{
  int ret = OB_SUCCESS;
  ObLS *ls = nullptr;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(ls_service_->get_ls(ls))) {
  } else if (OB_ISNULL(ls->get_log_handler())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ls->get_log_handler()->wait_append_sync();
  }
  return ret;
}

int64_t ObLogStorageAdapter::replay_memstore_headroom()
{
  return !is_inited_ || OB_ISNULL(memstore_freezer_)
      ? 0 : memstore_freezer_->replay_memstore_headroom();
}

int ObLogStorageAdapter::get_log_handler(
    logservice::ObLogHandler *&log_handler)
{
  int ret = OB_SUCCESS;
  ObLS *ls = nullptr;
  log_handler = nullptr;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(ls_service_->get_ls(ls))) {
  } else if (OB_ISNULL(log_handler = ls->get_log_handler())) {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

int ObLogStorageAdapter::get_unrecyclable_log_disk_size(
    int64_t &unrecyclable_log_disk_size)
{
  int ret = OB_SUCCESS;
  ObLS *ls = nullptr;
  unrecyclable_log_disk_size = 0;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(ls_service_->get_ls(ls))) {
  } else {
    logservice::ObLogHandler *log_handler = ls->get_log_handler();
    wal::LSN end_lsn;
    const wal::LSN base_lsn = ls->get_clog_base_lsn();
    if (OB_ISNULL(log_handler)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(log_handler->get_end_lsn(end_lsn))) {
    } else if (end_lsn < base_lsn) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      unrecyclable_log_disk_size = end_lsn - base_lsn;
    }
  }
  return ret;
}

} // namespace storage
} // namespace oceanbase
