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

#include "storage/access/ob_sample_iter_helper.h"
#include "storage/ddl/ob_tablet_ddl_kv.h"

#define USING_LOG_PREFIX STORAGE

namespace oceanbase {
namespace storage {

using namespace blocksstable;

#define CONSTRUCT_SAMPLE_ITER(ITER_TYPE, ITER_PTR)                             \
  do {                                                                         \
    void *buf = nullptr;                                                       \
    if (OB_FAIL(ret)) {                                                        \
    } else if (nullptr == ITER_PTR) {                                          \
      if (OB_ISNULL(buf = scan_param_.allocator_->alloc(sizeof(ITER_TYPE)))) { \
        ret = OB_ALLOCATE_MEMORY_FAILED;                                       \
        STORAGE_LOG(WARN, "Fail to allocate memory", K(ret));                  \
      } else {                                                                 \
        ITER_PTR = new (buf) ITER_TYPE(scan_param_.sample_info_);              \
      }                                                                        \
    }                                                                          \
  } while (0)

int ObGetSampleIterHelper::get_sample_iter(ObBlockSampleIterator *&sample_iter,
                                           ObQueryRowIterator *&main_iter,
                                           ObMultipleScanMerge *scan_merge,
                                           const data_plane::ILocalReadView *local_view)
{
  int ret = OB_SUCCESS;
  CONSTRUCT_SAMPLE_ITER(ObBlockSampleIterator, sample_iter);
  // TODO : @yuanzhe block sample uses a different initialization logic and different open interface
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(static_cast<ObBlockSampleIterator *>(sample_iter)
                         ->open(*scan_merge,
                                main_table_ctx_,
                                table_scan_range_.get_ranges(),
                                get_table_param_,
                                scan_param_.scan_flag_.is_reverse_scan(),
                                local_view, scan_param_.op_))) {
  } else {
    main_iter = sample_iter;
    main_table_ctx_.use_fuse_row_cache_ = false;
  }
  return ret;
}

int ObGetSampleIterHelper::get_sample_iter(ObDDLBlockSampleIterator *&sample_iter,
                                           ObQueryRowIterator *&main_iter,
                                           ObMultipleScanMerge *scan_merge)
{
  int ret = OB_SUCCESS;
  CONSTRUCT_SAMPLE_ITER(ObDDLBlockSampleIterator, sample_iter);
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(static_cast<ObDDLBlockSampleIterator *>(sample_iter)
                         ->open(*scan_merge,
                                main_table_ctx_,
                                table_scan_range_.get_ranges().at(0),
                                get_table_param_,
                                scan_param_.scan_flag_.is_reverse_scan()))) {
  } else {
    main_iter = sample_iter;
    main_table_ctx_.use_fuse_row_cache_ = false;
  }
  return ret;
}

#undef CONSTRUCT_SAMPLE_ITER

}  // namespace storage
}  // namespace oceanbase
