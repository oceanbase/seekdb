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
#include "share/object/ob_obj_cast.h"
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

int ObVirtualTableScannerIterator::fill_shared_session_column(
    const uint64_t column_id, sql::ObSQLSessionInfo &session, ObObj &cell, char *peer_buf,
    const ObCollationType collation, const bool type_is_double, const int64_t current_time)
{
  int ret = OB_SUCCESS;
  switch (static_cast<SessionColumn>(column_id)) {
    case SessionColumn::ID: {
      cell.set_uint64(static_cast<uint64_t>(session.get_sid()));
      break;
    }
    case SessionColumn::USER: {
      if (session.get_is_deserialized()) {
        // The username cannot be read from a deserialized session.
        cell.set_varchar("");
      } else {
        cell.set_varchar(session.get_user_name());
      }
      cell.set_collation_type(collation);
      break;
    }
    case SessionColumn::HOST: {
      if (OB_FAIL(session.get_peer_addr().ip_port_to_string(peer_buf, common::OB_IP_PORT_STR_BUFF))) {
        ret = OB_ERR_UNEXPECTED;
        SERVER_LOG(WARN, "fail to get ip string", K(ret), "sess_info->get_peer_addr()", session.get_peer_addr());
      } else {
        cell.set_varchar(ObString::make_string(peer_buf));
        cell.set_collation_type(collation);
      }
      break;
    }
    case SessionColumn::DB_NAME: {
      if (0 == session.get_database_name().length()) {//session don't select database
        cell.set_varchar(ObString::make_string("NULL"));
      } else {
        cell.set_varchar(session.get_database_name());
      }
      cell.set_collation_type(collation);
      break;
    }
    case SessionColumn::COMMAND: {
      cell.set_varchar(ObString::make_string(session.get_mysql_cmd_str()));
      cell.set_collation_type(collation);
      break;
    }
    case SessionColumn::TIME: {
      set_session_state_time(cell, type_is_double,
          current_time - session.get_cur_state_start_time());
      break;
    }
    case SessionColumn::STATE: {
      cell.set_varchar(ObString::make_string(session.get_session_state_str()));
      cell.set_collation_type(collation);
      break;
    }
    case SessionColumn::INFO: {
      set_session_query_info(cell, session, collation);
      break;
    }
    case SessionColumn::MASTER_SESSID: {
      set_session_master_id(cell, session);
      break;
    }
    case SessionColumn::USER_CLIENT_IP: {
      set_nullable_session_string(cell, collation,
          [&session]() -> decltype(auto) { return session.get_client_ip(); });
      break;
    }
    case SessionColumn::USER_HOST: {
      set_nullable_session_string(cell, collation,
          [&session]() -> decltype(auto) { return session.get_host_name(); });
      break;
    }
    case SessionColumn::TRANS_ID: {
      uint64_t tx_id = session.get_tx_id();
      cell.set_uint64(tx_id);
      break;
    }
    case SessionColumn::THREAD_ID: {
      cell.set_uint64(
          static_cast<uint64_t>(session.get_thread_id()));
      break;
    }
    case SessionColumn::SSL_CIPHER: {
      set_nullable_session_string(cell, collation,
          [&session]() -> decltype(auto) { return session.get_ssl_cipher(); });
      break;
    }
    case SessionColumn::TRANS_STATE: {
      if (session.is_in_transaction()) {
        cell.set_varchar(
          session.get_tx_desc()->get_tx_state_str());
      } else {
        cell.set_varchar("");
      }
      cell.set_collation_type(collation);
      break;
    }
    default:
      ret = OB_ENTRY_NOT_EXIST;
      break;
  }
  return ret;
}

void ObVirtualTableScannerIterator::set_session_total_cpu_time(
    ObObj &cell, const sql::ObSQLSessionInfo &session, const int64_t current_time)
{
  if (sql::ObSQLSessionState::QUERY_ACTIVE == session.get_session_state()) {
    const double time_sec = static_cast<double>(
        session.get_retry_active_time() + current_time - session.get_cur_state_start_time()) / 1000000;
    cell.set_double(time_sec);
  } else {
    const double time_sec = static_cast<double>(session.get_retry_active_time()) / 1000000;
    cell.set_double(time_sec);
  }
  cell.set_scale(6);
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

int StatusTableScanner::read_status_row(ObNewRow *&row, const lib::ObLabel &bucket_label)
{
  int ret = OB_SUCCESS;
  if (!start_to_read_) {
    ObObj *cells = NULL;
    const int64_t col_count = output_column_ids_.count();
    if (OB_ISNULL(cells = cur_row_.cells_)) {
      ret = OB_ERR_UNEXPECTED;
      SERVER_LOG(WARN, "cur row cell is NULL", K(ret));
    } else if (OB_UNLIKELY(col_count < 0 ||
                           col_count > STATUS_COLUMN_COUNT)) {
      ret = OB_ERR_UNEXPECTED;
      SERVER_LOG(WARN, "column count error ", K(ret), K(col_count));
    } else if (OB_UNLIKELY(col_count > reserved_column_cnt_)) {
      ret = OB_ERR_UNEXPECTED;
      SERVER_LOG(WARN, "cells count error", K(ret), K(col_count),
                 K(reserved_column_cnt_));
    } else {
      AllStatus all_status;
      if (OB_FAIL(all_status.create(STATUS_MAP_BUCKET_NUM,
                                    bucket_label))) {
      } else if (OB_FAIL(fetch_all_status(all_status))) {
      } else {
        ObObj casted_cell;
        const ObDataTypeCastParams dtc_params
                = sql::ObBasicSessionInfo::create_dtc_params(session_);
        ObCastCtx cast_ctx(allocator_, &dtc_params, CM_NONE, ObCharset::get_system_collation());
        AllStatus::const_iterator it_begin = all_status.begin();
        AllStatus::const_iterator it_end = all_status.end();
        for (; OB_SUCC(ret) && it_begin != it_end; ++it_begin) {
          uint64_t cell_idx = 0;
          for (int64_t j = 0; OB_SUCC(ret) && j < col_count; ++j) {
            uint64_t col_id = output_column_ids_.at(j);
            switch (col_id) {
            case VARIABLE_NAME: {
                cells[cell_idx].set_varchar(it_begin->first);
                cells[cell_idx].set_collation_type(
                    ObCharset::get_default_collation(
                        ObCharset::get_default_charset()));
                break;
              }
            case VARIABLE_VALUE: {
                casted_cell.reset();
                const ObObj *res_cell = NULL;
                if (OB_FAIL(ObObjCaster::to_type(ObVarcharType, cast_ctx, it_begin->second,
                                                   casted_cell, res_cell))) {
                } else if (OB_ISNULL(res_cell)) {
                  ret = OB_ERR_UNEXPECTED;
                  SERVER_LOG(ERROR, "succ to cast to ObVarcharType, but res_cell is NULL",
                             K(ret), K(it_begin->second));
                } else {
                  cells[cell_idx] = *res_cell;
                }
                break;
              }
            default: {
                ret = OB_ERR_UNEXPECTED;
                SERVER_LOG(WARN, "invalid column id", K(ret), K(cell_idx), K(j),
                           K(output_column_ids_), K(col_id));
                break;
              }
            }
            if (OB_SUCC(ret)) {
              ++cell_idx;
            }
          }
          if (OB_SUCCESS == ret && OB_FAIL(scanner_.add_row(cur_row_))) {
            SERVER_LOG(WARN, "fail to add row", K(ret), K(cur_row_));
          }
        }
        if (OB_SUCC(ret)) {
          scanner_it_ = scanner_.begin();
          start_to_read_ = true;
        }
      }
      // No need to consider the return code, memory must be released regardless of success or failure
      int tmp_ret = OB_SUCCESS;
      if (OB_SUCCESS != (tmp_ret = all_status.destroy())) {
        SERVER_LOG(WARN, "fail to destroy all status", K(tmp_ret));
        ret = tmp_ret;
      }
    }
  }
  if (OB_SUCCESS == ret && start_to_read_) {
    if (OB_FAIL(scanner_it_.get_next_row(cur_row_))) {
      if (OB_ITER_END != ret) {
        SERVER_LOG(WARN, "fail to get next row", K(ret));
      }
    } else {
      row = &cur_row_;
    }
  }
  return ret;
}

}/* ns observer*/
}/* ns oceanbase */
