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


#include "ob_trans_factory.h"
#include "lib/worker.h"
#include "query/session/ob_session_access.h"
#include "share/rc/ob_server_runtime.h"
#include "share/ob_server_struct.h"
#include "ob_tx_ctx.h"
#include "tx_ctx_cache.h"

namespace oceanbase
{

using namespace common;

namespace transaction
{
int64_t ObTxCtxFactory::active_tx_ctx_count_ CACHE_ALIGNED = 0;
int64_t ObTxCtxFactory::total_release_tx_ctx_count_ CACHE_ALIGNED = 0;

int64_t ObLSTxCtxMgrFactory::alloc_count_ = 0;
int64_t ObLSTxCtxMgrFactory::release_count_ = 0;
ObTxCtx *ObTxCtxFactory::alloc(TxCtxCache *cache)
{
  int tmp_ret = OB_SUCCESS;
  ObTxCtx *ctx = NULL;

  // During restart, the number of transaction contexts is relatively large
  // and cannot be limited, otherwise there will be circular dependencies.
  if (ATOMIC_LOAD(&active_tx_ctx_count_) > MAX_TX_CTX_COUNT && GCTX.status_ == ObServiceStatus::SS_SERVING) {
    TRANS_LOG_RET(ERROR, tmp_ret, "transaction context memory alloc failed", K_(active_tx_ctx_count));
    tmp_ret = OB_TRANS_CTX_COUNT_REACH_LIMIT;
  } else {
    if (nullptr == cache) {
      auto *session = lib::Worker::registered_session();
      if (session != nullptr) {
        cache = static_cast<TxCtxCache *>(query::ObSessionAccess::get_tx_ctx_cache(session, true));
      }
    }
    if (nullptr != cache) {
      ctx = cache->alloc();
    } else {
      TxCtxCache::Node *node = TxCtxCache::alloc_node(nullptr);
      ctx = nullptr == node ? nullptr : TxCtxCache::node_to_ctx(node);
    }
  }
  if (NULL != ctx) {
    (void)ATOMIC_FAA(&active_tx_ctx_count_, 1);
  }
  if (REACH_TIME_INTERVAL(TRANS_MEM_STAT_INTERVAL)) {
    TRANS_LOG(INFO, "ObTxCtx statistics", K_(active_tx_ctx_count), K_(total_release_tx_ctx_count));
    (void)ATOMIC_STORE(&total_release_tx_ctx_count_, 0);
  }

  (void) tmp_ret; // make compiler happy
  return ctx;
}

void ObTxCtxFactory::release(ObTransCtx *ctx)
{
  if (OB_ISNULL(ctx)) {
    TRANS_LOG_RET(ERROR, OB_ERR_UNEXPECTED, "context pointer is null when released", KP(ctx));
  } else {
    ObTxCtx *tx_ctx = static_cast<ObTxCtx *>(ctx);
    tx_ctx->destroy();
    TxCtxCache::free(tx_ctx);
    (void)ATOMIC_FAA(&active_tx_ctx_count_, -1);
    (void)ATOMIC_FAA(&total_release_tx_ctx_count_, 1);
    ctx = NULL;
  }
}

//ObLSTxCtxMgrFactory
ObLSTxCtxMgr *ObLSTxCtxMgrFactory::alloc()
{
  void *ptr = NULL;
  ObLSTxCtxMgr *partition_trans_ctx_mgr = NULL;
  ObMemAttr memattr(ObModIds::OB_PARTITION_TRANS_CTX_MGR, ObCtxIds::TRANS_CTX_MGR_ID);
  if (REACH_TIME_INTERVAL(TRANS_MEM_STAT_INTERVAL)) {
    TRANS_LOG(INFO, "ObLSTxCtxMgr statistics",
      K_(alloc_count), K_(release_count), "used", alloc_count_ - release_count_);
  }
  if (NULL != (ptr = ob_malloc(sizeof(ObLSTxCtxMgr), memattr))) {
    partition_trans_ctx_mgr = new(ptr) ObLSTxCtxMgr;
    (void)ATOMIC_FAA(&alloc_count_, 1);
  }
  TRANS_LOG(INFO, "alloc ls tx ctx mgr", KP(partition_trans_ctx_mgr));
  return partition_trans_ctx_mgr;
}

void ObLSTxCtxMgrFactory::release(ObLSTxCtxMgr *partition_trans_ctx_mgr)
{
  if (OB_ISNULL(partition_trans_ctx_mgr)) {
    TRANS_LOG_RET(ERROR, OB_ERR_UNEXPECTED, "ObLSTxCtxMgr pointer is null when released",
      KP(partition_trans_ctx_mgr));
  } else {
    partition_trans_ctx_mgr->~ObLSTxCtxMgr();
    ob_free(partition_trans_ctx_mgr);
    TRANS_LOG(INFO, "release ls tx ctx mgr", KP(partition_trans_ctx_mgr));
    partition_trans_ctx_mgr = NULL;
    (void)ATOMIC_FAA(&release_count_, 1);
  }
}

int64_t ObTxCommitCallbackTaskFactory::alloc_count_ = 0;
int64_t ObTxCommitCallbackTaskFactory::release_count_ = 0;

ObTxCommitCallbackTask *ObTxCommitCallbackTaskFactory::alloc()
{
  if (REACH_TIME_INTERVAL(TRANS_MEM_STAT_INTERVAL)) {
    TRANS_LOG(INFO, "trans factory statistics",
              "object_name", "ObTxCommitCallbackTask",
              "label", "ObModIds::OB_END_TRANS_CB_TASK",
              K_(alloc_count), K_(release_count), "used", alloc_count_ - release_count_);
  }
  auto *task = rp_alloc(ObTxCommitCallbackTask, ObModIds::OB_END_TRANS_CB_TASK);
  if (nullptr != task) {
    (void)ATOMIC_FAA(&alloc_count_, 1);
  }
  return task;
}

void ObTxCommitCallbackTaskFactory::release(ObTxCommitCallbackTask *object)
{
  if (OB_ISNULL(object)) {
    TRANS_LOG_RET(WARN, OB_ERR_UNEXPECTED, "object is null", KP(object));
  } else {
    object->destroy();
    rp_free(object, ObModIds::OB_END_TRANS_CB_TASK);
    (void)ATOMIC_FAA(&release_count_, 1);
  }
}

void *MultiTxDataFactory::alloc(const int64_t len)
{
  return server_malloc(len, "MultiTxData");
}

void MultiTxDataFactory::free(void *ptr)
{
  if (NULL != ptr) {
    server_free(ptr);
  }
}

} // transaction
} // oceanbase
