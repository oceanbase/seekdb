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

#include "storage/ls/ob_tx_loop_worker.h"
#include "share/rc/ob_server_runtime.h"
#include "storage/concurrency_control/ob_weak_read_util.h"
#include "storage/tx_storage/ob_ls_service.h"
#include "storage/ls/ob_ls.h"

namespace oceanbase
{

using namespace share;
using namespace logservice;

namespace transaction
{

int ObTxLoopWorker::server_module_init(ObTxLoopWorker *& ka)
{
  return ka->init();
}

int ObTxLoopWorker::init()
{
  int ret = OB_SUCCESS;

  TRANS_LOG(INFO, "[Tx Loop Worker] init");

  return ret;
}

int ObTxLoopWorker::start()
{
  int ret = OB_SUCCESS;

  TRANS_LOG(INFO, "[Tx Loop Worker] start");
  if (OB_FAIL(timer_.init("TxLoopWorkerTimer", ObMemAttr("TxLoopWorker")))) {
  } else if (OB_FAIL(timer_.schedule(*this, LOOP_INTERVAL, true/*is_repeat*/))) {
  } else {
    stop_flag_ = false;
    // TRANS_LOG(INFO, "[Tx Loop Worker] start keep alive thread succeed", K(ret));
  }

  return ret;
}

void ObTxLoopWorker::stop()
{
  TRANS_LOG(INFO, "[Tx Loop Worker] stop");
  if (!stop_flag_) {
    timer_.stop();
    stop_flag_ = true;
  }
}

void ObTxLoopWorker::wait()
{
  TRANS_LOG(INFO, "[Tx Loop Worker] wait");
  timer_.wait();
}

void ObTxLoopWorker::destroy()
{
  TRANS_LOG(INFO, "[Tx Loop Worker] destroy");
  timer_.destroy();
  reset();
}

void ObTxLoopWorker::reset()
{
  stop_flag_ = true;
}

void ObTxLoopWorker::runTimerTask()
{
  lib::set_thread_name("TxLoopWorker");
  storage::ObLS *ls = nullptr;
  auto *service = share::server_service<storage::ObLSService>();
  if (OB_NOT_NULL(service) && OB_SUCCESS == service->get_ls(ls)) {
    do_keep_alive_(ls, SCN::invalid_scn(), MinStartScnStatus::UNKOWN);
    do_update_ls_weak_read_ts_(ls);
    const int64_t deadline = ObTimeUtility::current_time() + 100000;
    (void)service->refresh_bounded_transaction_read(deadline);
  }
}

void ObTxLoopWorker::do_keep_alive_(ObLS *ls_ptr, const SCN &min_start_scn, MinStartScnStatus status)
{
  int ret = OB_SUCCESS;

  if (OB_FAIL(ls_ptr->get_keep_alive_ls_handler()->try_submit_log(min_start_scn, status))) {
  } else if (REACH_TIME_INTERVAL(KEEP_ALIVE_PRINT_INFO_INTERVAL)) {
    ls_ptr->get_keep_alive_ls_handler()->print_stat_info();
  } else {
    // do nothing
  }

  UNUSED(ret);
}

void ObTxLoopWorker::do_update_ls_weak_read_ts_(ObLS *ls_ptr)
{
  int ret = OB_SUCCESS;
  SCN version;
  bool need_skip = false;
  const int64_t max_stale_time = ObWeakReadUtil::max_stale_time_for_weak_consistency();
  if (OB_FAIL(ls_ptr->get_ls_wrs_handler()->generate_ls_weak_read_snapshot_version(
                 *ls_ptr, need_skip, version, max_stale_time))) {
    if (REACH_TIME_INTERVAL(5 * 1000 * 1000)) {
      TRANS_LOG(WARN, "[Tx Loop Worker] generate ls weak read snapshot version fail", K(ret));
    }
  }
  UNUSED(ret);
}

}
}
