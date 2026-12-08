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

#ifndef OBDEV_SRC_SQL_DAS_ITER_OB_DAS_SCAN_ITER_H_
#define OBDEV_SRC_SQL_DAS_ITER_OB_DAS_SCAN_ITER_H_

#include "sql/das/iter/ob_das_iter.h"
#include "sql/das/ob_das_scan_op.h"
namespace oceanbase
{
namespace common {
class ObITabletScan;
}

namespace storage {
class ObTableScanParam;
}

namespace sql
{

class ObDASScanCtDef;

// DASScanIter is a wrapper class for storage iter, it doesn't require eval_ctx or exprs like other iters.
struct ObDASScanIterParam : public ObDASIterParam
{
public:
  ObDASScanIterParam()
    : ObDASIterParam(ObDASIterType::DAS_ITER_SCAN),
      scan_ctdef_(nullptr)
  {}
  const ObDASScanCtDef *scan_ctdef_;
  virtual bool is_valid() const override
  {
    return nullptr != scan_ctdef_ && ObDASIterParam::is_valid();
  }
};

class ObDASScanIter : public ObDASIter
{
public:
  ObDASScanIter()
    : ObDASIter(ObDASIterType::DAS_ITER_SCAN),
      tsc_service_(nullptr),
      result_(nullptr),
      scan_param_(nullptr),
      datum_lookup_keys_()
  {}
  virtual ~ObDASScanIter() {}
  common::ObNewRowIterator *&get_output_result_iter() { return result_; }

  void set_scan_param(storage::ObTableScanParam &scan_param) { scan_param_ = &scan_param; }
  storage::ObTableScanParam &get_scan_param() { return *scan_param_; }

  virtual int do_table_scan() override;
  int count_tablet_rows(int64_t &rows);
  virtual int rescan() override;
  int reuse_result_for_rescan();
  virtual int advance_scan() override;
  virtual void clear_evaluated_flag() override;

  virtual int get_diagnosis_info(common::ObRowDiagnosisInfo *diagnosis_info) override {
    return result_->get_diagnosis_info(diagnosis_info);
  };
  virtual int set_scan_rowkey(ObEvalCtx *eval_ctx,
                              const ObIArray<ObExpr *> &rowkey_exprs,
                              const ObDASScanCtDef *lookup_ctdef,
                              ObIAllocator *alloc,
                              int64_t group_id) override;
  // Ordinary local index-back only; functional/virtual scan callers keep their
  // range-based contracts through set_scan_rowkey().
  int set_scan_datum_rowkey(ObEvalCtx *eval_ctx,
                           const ObIArray<ObExpr *> &rowkey_exprs,
                           const ObDASScanCtDef *lookup_ctdef,
                           ObIAllocator *alloc,
                           int64_t group_id);

protected:
  virtual int inner_init(ObDASIterParam &param) override;
  virtual int inner_reuse() override;
  virtual int inner_release() override;
  virtual int inner_get_next_row() override;
  virtual int inner_get_next_rows(int64_t &count, int64_t capacity) override;

private:
  int add_datum_lookup_key(ObEvalCtx &eval_ctx,
                           const ObIArray<ObExpr *> &rowkey_exprs,
                           ObIAllocator &allocator,
                           int64_t group_id);
  common::ObITabletScan *tsc_service_;
  common::ObNewRowIterator *result_;
  // must ensure the lifecycle of scan param is longer than scan iter.
  storage::ObTableScanParam *scan_param_;
  ObSEArray<storage::DatumLookupKey, 8> datum_lookup_keys_;
};


}  // namespace sql
}  // namespace oceanbase



#endif /* OBDEV_SRC_SQL_DAS_ITER_OB_DAS_SCAN_ITER_H_ */
