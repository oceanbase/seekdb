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

#ifndef OCEANBASE_STORAGE_OB_SAMPLE_ITER_HELPER_H
#define OCEANBASE_STORAGE_OB_SAMPLE_ITER_HELPER_H

#include "storage/access/ob_block_sample_iterator.h"
#include "storage/access/ob_ddl_block_sample_iterator.h"

namespace oceanbase {
namespace storage {
class ObMultipleMultiScanMerge;

class ObGetSampleIterHelper {
public:
  ObGetSampleIterHelper(const ObTableScanRange &table_scan_range,
                        ObTableAccessContext &main_table_ctx,
                        ObTableScanParam &scan_param,
                        ObGetTableParam &get_table_param)
      : table_scan_range_(table_scan_range),
        main_table_ctx_(main_table_ctx),
        scan_param_(scan_param),
        get_table_param_(get_table_param)
  {}

  int get_sample_iter(ObBlockSampleIterator *&sample_iter,
                      ObQueryRowIterator *&main_iter,
                      ObMultipleScanMerge *scan_merge,
                      const data_plane::ILocalReadView *local_view);
  int get_sample_iter(ObDDLBlockSampleIterator *&sample_iter,
                      ObQueryRowIterator *&main_iter,
                      ObMultipleScanMerge *scan_merge);

private:
  const ObTableScanRange &table_scan_range_;
  ObTableAccessContext &main_table_ctx_;
  ObTableScanParam &scan_param_;
  ObGetTableParam &get_table_param_;
};

}  // namespace storage
}  // namespace oceanbase

#endif
