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

#include "observer/virtual_table/ob_virtual_table_scanner_iterator.h"
#include "share/rc/ob_server_runtime.h"
#include "sql/session/ob_sql_session_info.h"
using namespace oceanbase::common;
namespace oceanbase
{
namespace common
{

ObVirtualTableScannerIterator::ObVirtualTableScannerIterator()
    : ObVirtualTableIterator(),
      scanner_(),
      scanner_it_(),
      start_to_read_(false)
{
}

ObVirtualTableScannerIterator::~ObVirtualTableScannerIterator()
{
}

bool ObVirtualTableScannerIterator::is_session_query_command(const sql::ObSQLSessionInfo &session)
{
  return obmysql::COM_QUERY == session.get_mysql_cmd() ||
         obmysql::COM_STMT_EXECUTE == session.get_mysql_cmd() ||
         obmysql::COM_STMT_PREPARE == session.get_mysql_cmd();
}

void ObVirtualTableScannerIterator::set_session_state_time(
    ObObj &cell, const bool type_is_double, const int64_t elapsed_us)
{
  if (type_is_double) {
    cell.set_double(static_cast<double>(elapsed_us) / 1000000);
    cell.set_scale(6);
  } else {
    cell.set_int(elapsed_us / 1000000);
  }
}

void ObVirtualTableScannerIterator::set_session_query_info(
    ObObj &cell, const sql::ObSQLSessionInfo &session, const ObCollationType collation)
{
  if (is_session_query_command(session)) {
    cell.set_varchar(session.get_current_query_string());
    cell.set_collation_type(collation);
  } else {
    cell.set_null();
  }
}

void ObVirtualTableScannerIterator::set_session_master_id(
    ObObj &cell, const sql::ObSQLSessionInfo &session)
{
  if (sql::ObBasicSessionInfo::INVALID_SESSID == session.get_master_sessid()) {
    cell.set_null();
  } else {
    cell.set_uint64(session.get_master_sessid());
  }
}

int ObVirtualTableScannerIterator::get_server_ip_and_port(ObString &ipstr, int32_t &port)
{

  int ret = OB_SUCCESS;
  char ipbuf[common::OB_IP_STR_BUFF];
  const common::ObAddr &addr = GCTX.self_addr();
  if (!addr.ip_to_string(ipbuf, sizeof(ipbuf))) {
    SERVER_LOG(ERROR, "ip to string failed");
    ret = OB_ERR_UNEXPECTED;
  } else {
    ipstr = ObString::make_string(ipbuf);
    if (OB_FAIL(ob_write_string(*allocator_, ipstr, ipstr))) {
    }
    port = addr.get_port();
  }
  return ret;
}

void ObVirtualTableScannerIterator::reset()
{
  scanner_it_.reset();
  scanner_.reset();
  start_to_read_ = false;
  ObVirtualTableIterator::reset();
}

}/* ns observer*/
}/* ns oceanbase */
