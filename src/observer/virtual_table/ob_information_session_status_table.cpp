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

#include "ob_information_session_status_table.h"

#include "observer/ob_server_runtime_access.h"
#include "share/ob_time_utility2.h"
#include "sql/session/ob_sql_session_mgr.h"
#include "rpc/obmysql/ob_sql_sock_session.h"

namespace oceanbase
{
using namespace common;
using namespace share;

namespace observer
{
const char *const ObInfoSchemaSessionStatusTable::variables_name[] =
{
  "Threads_connected",
  "Uptime",
  "Compression",
  NULL,
};

ObInfoSchemaSessionStatusTable::ObInfoSchemaSessionStatusTable() :
    StatusTableScanner(), cur_session_(NULL), global_ctx_(NULL)
{
}

ObInfoSchemaSessionStatusTable::~ObInfoSchemaSessionStatusTable()
{
  reset();
}

void ObInfoSchemaSessionStatusTable::reset()
{
  ObVirtualTableScannerIterator::reset();
  cur_session_ = NULL;
  global_ctx_ = NULL;
}

int ObInfoSchemaSessionStatusTable::fetch_all_status(
    AllStatus &all_status)
{
  int ret = OB_SUCCESS;

  if (OB_ISNULL(global_ctx_) ||
      OB_ISNULL(get_observer_sql_session_mgr())) {
    ret = OB_ERR_UNEXPECTED;
    SERVER_LOG(WARN, "global_ctx_ is NULL or session_mgr_ is NULL", K(ret));
  } else {
    ObObj obj;
    for (int64_t i = 0; OB_SUCC(ret) && NULL != variables_name[i]; ++i) {
      obj.reset();
      switch (i) {
      case THREADS_CONNECTED: {
          int64_t session_cnt = 0;
          if (OB_FAIL(get_observer_sql_session_mgr()->get_session_count(session_cnt))) {
          } else {
            obj.set_int(session_cnt);
          }
          break;
        }
      case UPTIME: {
          int64_t uptime = ObTimeUtility2::extract_second(ObTimeUtility::current_time())
              - ObTimeUtility2::extract_second(global_ctx_->start_time_);
          obj.set_int(uptime);
          break;
        }
      case COMPRESSION: {
          const obmysql::ObSqlSockSession *sock_session = cur_session_->get_sock_desc().sock_desc_;
          const bool compressed = NULL != sock_session &&
              common::OB_MYSQL_COMPRESS_CS_TYPE == sock_session->conn_.get_cs_protocol_type();
          obj.set_varchar(compressed ? "ON" : "OFF");
          obj.set_collation_type(ObCharset::get_system_collation());
          break;
        }
      default: {
          ret = OB_ERR_UNEXPECTED;
          break;
        }
      }
      if (OB_SUCC(ret)) {
        if (OB_FAIL(all_status.set_refactored(variables_name[i], obj))) {
        }
      }
    }
  }

  return ret;
}

int ObInfoSchemaSessionStatusTable::inner_get_next_row(ObNewRow *&row)
{
  int ret = OB_SUCCESS;

  if (OB_ISNULL(allocator_) || OB_ISNULL(global_ctx_) || OB_ISNULL(cur_session_)) {
    ret = OB_NOT_INIT;
    SERVER_LOG(WARN, "allocator is NULL or gloabl_ctx_ or cur_session_ is NULL", K(ret),
               KP(allocator_), KP(global_ctx_), KP(cur_session_));
  } else {
    ret = read_status_row(row, ObModIds::OB_HASH_BUCKET_SESSION_STATUS_MAP);
  }
  return ret;
}

} // namespace observer
} // namespace oceanbase
