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

#ifndef OCEANBASE_COMMON_OB_VIRTUAL_TABLE_SCANNER_ITERATOR_
#define OCEANBASE_COMMON_OB_VIRTUAL_TABLE_SCANNER_ITERATOR_

#include "lib/allocator/page_arena.h"
#include "lib/hash/ob_hashmap.h"
#include "lib/net/ob_addr.h"
#include "observer/virtual_table/ob_virtual_table_iterator.h"
#include "sql/ob_scanner.h"
#include "common/row/ob_row.h"

namespace oceanbase
{
namespace common
{
class ObVirtualTableScannerIterator : public common::ObVirtualTableIterator
{
public:
  ObVirtualTableScannerIterator();
  virtual ~ObVirtualTableScannerIterator();
  virtual void reset();
protected:
  template <typename Fill>
  int next_scanner_row(ObNewRow *&row, Fill fill)
  {
    int ret = OB_SUCCESS;
    if (!start_to_read_) {
      if (OB_FAIL(fill())) {
      } else {
        start_to_read_ = true;
      }
    }
    if (OB_SUCC(ret)) {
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

  template <typename SessionMgr, typename FillScanner>
  int next_session_scanner_row(ObNewRow *&row, SessionMgr *session_mgr, FillScanner &fill_scanner)
  {
    if (nullptr == session_mgr) {
      const int ret = OB_NOT_INIT;
      SERVER_LOG(WARN, "sessionMgr is NULL", K(ret));
      return ret;
    }
    return next_scanner_row(row, [&]() {
      int ret = OB_SUCCESS;
      if (OB_FAIL(fill_scanner.init(allocator_, &scanner_, session_, &cur_row_,
                                    output_column_ids_, schema_guard_, table_schema_))) {
      } else if (OB_FAIL(session_mgr->for_each_session(fill_scanner))) {
      } else {
        scanner_it_ = scanner_.begin();
      }
      return ret;
    });
  }

  enum class SessionColumn : uint64_t
  {
    ID = OB_APP_MIN_COLUMN_ID,
    USER,
    HOST,
    DB_NAME,
    COMMAND,
    SQL_ID,
    TIME,
    STATE,
    INFO,
    MASTER_SESSID,
    USER_CLIENT_IP,
    USER_HOST,
    TRANS_ID,
    THREAD_ID,
    SSL_CIPHER,
    TRACE_ID,
    TRANS_STATE,
  };

  static int fill_shared_session_column(
      uint64_t column_id, sql::ObSQLSessionInfo &session, ObObj &cell, char *peer_buf,
      ObCollationType collation, bool type_is_double, int64_t current_time);
  static void set_session_total_cpu_time(
      ObObj &cell, const sql::ObSQLSessionInfo &session, int64_t current_time);

  static bool is_session_query_command(const sql::ObSQLSessionInfo &session);
  static void set_session_state_time(ObObj &cell, bool type_is_double, int64_t elapsed_us);
  static void set_session_query_info(
      ObObj &cell, const sql::ObSQLSessionInfo &session, ObCollationType collation);
  static void set_session_master_id(ObObj &cell, const sql::ObSQLSessionInfo &session);
  static bool is_valid_tx_timestamp(int64_t timestamp)
  {
    return 0 <= timestamp && INT64_MAX != timestamp;
  }

  template <typename GetValue>
  static void set_nullable_session_string(ObObj &cell, ObCollationType collation, GetValue get_value)
  {
    if (get_value().empty()) {
      cell.set_null();
    } else {
      cell.set_varchar(get_value());
      cell.set_collation_type(collation);
    }
  }

  template <typename Iterator>
  void reset_server_scan(ObString &ipstr, int32_t &port, Iterator &iter,
                         ObArenaAllocator *arena = nullptr)
  {
    port = 0;
    ipstr.reset();
    iter.reset();
    if (nullptr != arena) {
      arena->reuse();
    }
    start_to_read_ = false;
  }

  template <typename Init>
  int init_server_scan(ObString &ipstr, int32_t &port, Init init)
  {
    int ret = OB_SUCCESS;
    if (!start_to_read_) {
      if (OB_FAIL(init())) {
      } else {
        start_to_read_ = true;
        ret = get_server_ip_and_port(ipstr, port);
      }
    }
    return ret;
  }

  int get_server_ip_and_port(ObString &ipstr, int32_t &port);
  common::ObScanner scanner_;
  common::ObScanner::Iterator scanner_it_;
  bool start_to_read_;
private:
  DISALLOW_COPY_AND_ASSIGN(ObVirtualTableScannerIterator);
};

class StatusTableScanner : public ObVirtualTableScannerIterator
{
protected:
  using AllStatus = hash::ObHashMap<ObString, ObObj>;
  virtual int fetch_all_status(AllStatus &all_status) = 0;
  int read_status_row(ObNewRow *&row, const lib::ObLabel &bucket_label);

private:
  static constexpr int64_t STATUS_COLUMN_COUNT = 2;
  static constexpr int64_t STATUS_MAP_BUCKET_NUM = 10;
  enum Column {
    VARIABLE_NAME = OB_APP_MIN_COLUMN_ID,
    VARIABLE_VALUE,
  };
};

}
}
#endif /* OCEANBASE_COMMON_OB_VIRTUAL_TABLE_SCANNER_ITERATOR_ */
