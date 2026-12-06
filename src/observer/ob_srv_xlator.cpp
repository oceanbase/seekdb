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

#define USING_LOG_PREFIX SERVER

#include "observer/ob_srv_xlator.h"
#include "share/rpc/ob_server_task.h"
#include "rpc/ob_sql_request_operator.h"
#include "rpc/frame/ob_req_processor.h"
#if !defined(__linux__) || defined(__ANDROID__)
#include "observer/mysql/obmp_connect.h"
#include "observer/mysql/obmp_native.h"
#include "observer/mysql/obmp_error.h"
#endif


using namespace oceanbase::observer;
using namespace oceanbase::lib;
using namespace oceanbase::rpc;
using namespace oceanbase::sql;
using namespace oceanbase::common;
using namespace oceanbase::obmysql;

#define NEW_MYSQL_PROCESSOR(ObMySQLP, ...)                              \
  do {                                                                  \
    ObIAllocator *alloc = &THIS_WORKER.get_sql_arena_allocator() ;      \
    ObMySQLP *p = OB_NEWx(ObMySQLP, alloc, __VA_ARGS__);                \
    if (OB_ISNULL(p)) {                                                 \
      ret = OB_ALLOCATE_MEMORY_FAILED;                                  \
    } else if (OB_FAIL(p->init())) {                                    \
      SERVER_LOG(ERROR, "Init " #ObMySQLP "fail", K(ret));              \
      worker_allocator_delete(p);                                       \
      p = NULL;                                                         \
    } else {                                                            \
      processor = p;                                                    \
    }                                                                   \
  } while (0)

thread_local bool oceanbase::observer::g_in_sync_dispatch = false;

ObIAllocator &oceanbase::observer::get_sql_arena_allocator() {
  if (g_in_sync_dispatch) {
    static thread_local common::ObArenaAllocator sync_arena(common::ObModIds::OB_SQL_REQUEST);
    return sync_arena;
  }
  return THIS_WORKER.get_sql_arena_allocator();
}

int ObSrvXlator::th_init()
{
  int ret = common::OB_SUCCESS;
  if (OB_FAIL(mysql_xlator_.th_init())) {
  }
  return ret;
}

int ObSrvXlator::th_destroy()
{
  int ret = common::OB_SUCCESS;
  if (OB_FAIL(mysql_xlator_.th_destroy())) {
  }
  return ret;
}

#if !defined(__linux__) || defined(__ANDROID__)
struct ErrorProcessorBuffer
{
  alignas(ObMPError) char data[sizeof(ObMPError)];
};

_RLOCAL(ErrorProcessorBuffer, error_processor_buffer);
#endif

int ObSrvMySQLXlator::translate(rpc::ObRequest &req, ObReqProcessor *&processor)
{
#if defined(__linux__) && !defined(__ANDROID__)
  UNUSED(req);
  processor = nullptr;
  return OB_NOT_SUPPORTED;
#else
  int ret = OB_SUCCESS;
  processor = NULL;

  if (ObRequest::OB_MYSQL != req.get_type()) {
    LOG_ERROR("can't translate non-mysql request");
    ret = OB_ERR_UNEXPECTED;
  } else if (req.is_in_connected_phase()) {
    ret = get_mp_connect_processor(processor);
  } else {
    ObSMConnection *connection = SQL_REQ_OP.get_sql_session(&req);
    if (OB_ISNULL(connection) || !connection->native_connection_) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      NEW_MYSQL_PROCESSOR(MPNative, gctx_);
    }
  }

  return ret;
#endif
}

ObReqProcessor *ObSrvXlator::get_processor(ObRequest &req)
{
  int ret = OB_SUCCESS;
  ObReqProcessor *processor = NULL;

  // 1. create processor by request type.
  if (req.get_discard_flag() == true) {
    ret = OB_WAITQUEUE_TIMEOUT;
#if !defined(__linux__) || defined(__ANDROID__)
  } else if (ObRequest::OB_MYSQL == req.get_type()) {
    ret = mysql_xlator_.translate(req, processor);
#endif
  } else if (ObRequest::OB_TASK == req.get_type()) {
    processor = &static_cast<rpc::ObSrvTask&>(req).get_processor();
  } else {
    LOG_WARN("can't translate packet", "type", req.get_type());
    ret = OB_UNKNOWN_PACKET;
  }

  // destroy processor if alloc before but translate fail.
  if (OB_FAIL(ret) && NULL != processor) {
    worker_allocator_delete(processor);
    processor = NULL;
  }

#if !defined(__linux__) || defined(__ANDROID__)
  if (OB_ISNULL(processor)) {
    if (ObRequest::OB_MYSQL == req.get_type()) {
      processor = get_error_mysql_processor(ret);
      (static_cast<ObMPError*>(processor))->set_need_disconnect(true);
    }
  }
#endif

  return processor;
}


int ObSrvXlator::release(ObReqProcessor *processor)
{
  int ret = OB_SUCCESS;
#if !defined(__linux__) || defined(__ANDROID__)
  const char *epbuf = (&error_processor_buffer)->data;
#endif
  if (NULL == processor) {
    ret = OB_INVALID_ARGUMENT;
    LOG_ERROR("invalid argument", K(processor), K(ret));
#if !defined(__linux__) || defined(__ANDROID__)
  } else if (reinterpret_cast<char*>(processor) == epbuf) {
    processor->destroy();
    processor->~ObReqProcessor();
#endif
  } else {
    processor->destroy();

    // task request is allocated when new task composed, then delete
    // here.
    ObRequest *req = const_cast<ObRequest*>(processor->get_ob_request());
    ObRequest::Type req_type = (ObRequest::Type)processor->get_req_type();
    if (ObRequest::OB_TASK == req_type) {
      ob_delete(req);
      req = NULL;
    } else {
      worker_allocator_delete(processor);
      processor = NULL;
    }
  }
  return ret;
}

#if !defined(__linux__) || defined(__ANDROID__)
ObReqProcessor *ObSrvXlator::get_error_mysql_processor(const int ret)
{
  char *epbuf = (&error_processor_buffer)->data;
  ObMPError *p = new (&epbuf[0]) ObMPError(ret);
  return p;
}

int ObSrvMySQLXlator::get_mp_connect_processor(ObReqProcessor *&ret_proc)
{
  int ret = OB_SUCCESS;
  ObMPConnect *proc = NULL;
  void *buf = THIS_WORKER.get_sql_arena_allocator().alloc(sizeof(ObMPConnect));
  if (OB_ISNULL(buf)) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
    LOG_ERROR("failed to allocate memory for ObMPConnect", K(ret));
  } else  {
    proc = new(buf) ObMPConnect(gctx_);
    if (OB_FAIL(proc->init())) {
      LOG_ERROR("init ObMPConnect fail", K(ret));
      worker_allocator_delete(proc);
      proc = NULL;
    }
  }
  ret_proc = proc;
  return ret;
}
#endif
