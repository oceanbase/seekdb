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

#ifndef SRC_OBSERVER_VIRTUAL_TABLE_TABLET_ITER_H_
#define SRC_OBSERVER_VIRTUAL_TABLE_TABLET_ITER_H_

#include "common/row/ob_row.h"
#include "lib/guard/ob_shared_guard.h"
#include "observer/omt/ob_server_runtime_controller.h"
#include "sql/ob_scanner.h"
#include "observer/virtual_table/ob_virtual_table_scanner_iterator.h"
#include "share/rc/ob_server_runtime.h"
#include "storage/meta_mem/ob_tablet_handle.h"

namespace oceanbase
{
namespace storage
{
class ObTabletIterator;
}
namespace observer
{
class ObVirtualTableTabletIter : public common::ObVirtualTableScannerIterator
{
public:
  ObVirtualTableTabletIter();
  virtual ~ObVirtualTableTabletIter();
  int init(common::ObIAllocator *allocator, common::ObAddr &addr);
public:
  static int init_iterator(common::ObIAllocator *allocator,
                           bool &is_initialized,
                           void *&iter_buf,
                           common::ObIAllocator *&iter_allocator);
  static int fetch_next_tablet(void *iter_buf,
                               storage::ObTabletIterator *&tablet_iter,
                               common::ObArenaAllocator &tablet_allocator,
                               storage::ObTabletHandle &tablet_handle);
  virtual int inner_get_next_row(common::ObNewRow *&row) = 0;
  virtual void reset();
protected:
  int get_next_tablet();
protected:
  common::ObAddr addr_;
  storage::ObTabletIterator *tablet_iter_;
  common::ObArenaAllocator tablet_allocator_;
  storage::ObTabletHandle tablet_handle_;
  char ip_buf_[common::OB_IP_STR_BUFF];
  void *iter_buf_;
private:
  static int allocate_iterator_buffer(bool is_initialized, common::ObIAllocator *allocator, void *&iter_buf);
  DISALLOW_COPY_AND_ASSIGN(ObVirtualTableTabletIter);
};

}
}
#endif /* SRC_OBSERVER_VIRTUAL_TABLE_TABLET_ITER_H_ */
