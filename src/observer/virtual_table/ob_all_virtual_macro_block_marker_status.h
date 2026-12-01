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

#ifndef SRC_OBSERVER_VIRTUAL_TABLE_OB_ALL_VIRTUAL_MACRO_BLOCK_MARKER_STATUS_H_
#define SRC_OBSERVER_VIRTUAL_TABLE_OB_ALL_VIRTUAL_MACRO_BLOCK_MARKER_STATUS_H_

#include "observer/virtual_table/ob_virtual_table_scanner_iterator.h"
#include "sql/ob_scanner.h"
#include "common/row/ob_row.h"
#include "storage/blocksstable/ob_block_sstable_struct.h"
namespace oceanbase::storage_io { struct BlockOwner; }

namespace oceanbase
{
namespace observer
{

class ObAllVirtualMacroBlockMarkerStatus: public common::ObVirtualTableScannerIterator
{
public:
  ObAllVirtualMacroBlockMarkerStatus();
  virtual ~ObAllVirtualMacroBlockMarkerStatus();

  int init (const storage_io::BlockOwner &block_file);
  virtual int inner_get_next_row(common::ObNewRow *&row);
  virtual void reset();

private:
  char svr_ip_[common::MAX_IP_ADDR_LENGTH];
  char comment_[common::MAX_TABLE_COMMENT_LENGTH];
  blocksstable::ObMacroBlockMarkerStatus marker_status_;
  bool is_end_;
  DISALLOW_COPY_AND_ASSIGN(ObAllVirtualMacroBlockMarkerStatus);
};


}// observer
}// oceanbase
#endif /* SRC_OBSERVER_VIRTUAL_TABLE_OB_ALL_VIRTUAL_MACRO_BLOCK_MARKER_STATUS_H_ */
