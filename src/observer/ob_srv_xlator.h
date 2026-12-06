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
#ifndef _OCEABASE_OBSERVER_OB_SRV_XLATOR_H_
#define _OCEABASE_OBSERVER_OB_SRV_XLATOR_H_

#include "lib/utility/ob_macro_utils.h"
#include "rpc/frame/ob_req_translator.h"
#include "share/ob_server_struct.h"

union EP_CALLP_BUF;
RLOCAL_EXTERN(EP_CALLP_BUF, co_ep_callp_buf);

namespace oceanbase { namespace observer {

using rpc::frame::ObReqProcessor;
using common::ObIAllocator;

extern thread_local bool g_in_sync_dispatch;
ObIAllocator &get_sql_arena_allocator();

template <typename T> void worker_allocator_delete(T *&ptr) {
  if (NULL != ptr) { ptr->~T(); get_sql_arena_allocator().free(ptr); ptr = NULL; }
}

#if !defined(__linux__) || defined(__ANDROID__)
class ObSrvMySQLXlator : public rpc::frame::ObReqTranslator {
public:
  explicit ObSrvMySQLXlator(const share::ObGlobalContext &gctx) : gctx_(gctx) {}
  int translate(rpc::ObRequest &req, ObReqProcessor *&processor);
protected:
  ObReqProcessor *get_processor(rpc::ObRequest &) { return NULL; }
  int get_mp_connect_processor(ObReqProcessor *&ret_proc);
private:
  const share::ObGlobalContext &gctx_;
  DISALLOW_COPY_AND_ASSIGN(ObSrvMySQLXlator);
};
#endif

class ObSrvXlator : public rpc::frame::ObReqTranslator {
public:
#if defined(__linux__) && !defined(__ANDROID__)
  explicit ObSrvXlator(const share::ObGlobalContext &) {}
#else
  explicit ObSrvXlator(const share::ObGlobalContext &gctx)
      : mysql_xlator_(gctx) {}
  int th_init();
  int th_destroy();
#endif
  int release(ObReqProcessor *processor);
protected:
  ObReqProcessor *get_processor(rpc::ObRequest &);
private:
#if !defined(__linux__) || defined(__ANDROID__)
  ObReqProcessor *get_error_mysql_processor(const int ret);
  ObSrvMySQLXlator mysql_xlator_;
#endif
  DISALLOW_COPY_AND_ASSIGN(ObSrvXlator);
};

} } // namespace observer, oceanbase
#endif
