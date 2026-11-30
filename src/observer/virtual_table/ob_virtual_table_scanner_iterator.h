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

  template <typename Fill>
  int next_session_scanner_row(const bool has_session_mgr, ObNewRow *&row, Fill fill)
  {
    int ret = OB_SUCCESS;
    if (!has_session_mgr) {
      ret = OB_NOT_INIT;
      SERVER_LOG(WARN, "sessionMgr is NULL", K(ret));
    } else {
      ret = next_scanner_row(row, [&]() {
        int fill_ret = fill();
        if (OB_SUCCESS == fill_ret) {
          scanner_it_ = scanner_.begin();
        }
        return fill_ret;
      });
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
}
}
#endif /* OCEANBASE_COMMON_OB_VIRTUAL_TABLE_SCANNER_ITERATOR_ */
