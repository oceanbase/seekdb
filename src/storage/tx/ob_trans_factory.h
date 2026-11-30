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

#ifndef OCEANBASE_TRANSACTION_OB_TRANS_FACTORY_
#define OCEANBASE_TRANSACTION_OB_TRANS_FACTORY_

#include <stdint.h>
#include "lib/objectpool/ob_concurrency_objpool.h"
#include "storage/tx/ob_trans_define.h"

namespace oceanbase
{

namespace transaction
{
class ObTransCtx;
class ObTxCtx;
class TxCtxCache;
class ObLSTxCtxMgr;
class ObTxCommitCallbackTask;

class ObTxCtxFactory
{
public:
  static ObTxCtx *alloc(TxCtxCache *cache = nullptr);
  static void release(ObTransCtx *ctx);
private:
  static int64_t active_tx_ctx_count_;
  static int64_t total_release_tx_ctx_count_;
};

class ObLSTxCtxMgrFactory
{
public:
  static ObLSTxCtxMgr *alloc();
  static void release(ObLSTxCtxMgr *mgr);
private:
  static int64_t alloc_count_;
  static int64_t release_count_;
};

class ObTxCommitCallbackTaskFactory
{
public:
  static ObTxCommitCallbackTask *alloc();
  static void release(ObTxCommitCallbackTask *task);

private:
  static int64_t alloc_count_;
  static int64_t release_count_;
};

class MultiTxDataFactory
{
public:
  static void *alloc(const int64_t len);
  static void free(void *ptr);
};

} // transaction
} // oceanbase

#endif // OCEANBASE_TRANSACTION_OB_TRANS_FACTORY_
