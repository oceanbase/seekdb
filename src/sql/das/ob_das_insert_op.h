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

#ifndef DEV_SRC_SQL_DAS_OB_DAS_INSERT_OP_H_
#define DEV_SRC_SQL_DAS_OB_DAS_INSERT_OP_H_
#include "sql/das/ob_das_task.h"
#include "sql/engine/basic/ob_chunk_datum_store.h"
#include "sql/das/ob_das_dml_ctx_define.h"
namespace oceanbase
{
namespace sql
{
class ObDASConflictIterator : public blocksstable::ObDatumRowIterator
{
public:
  ObDASConflictIterator(const ObjMetaFixedArray &output_types,
                        common::ObIAllocator &alloc)
    : output_types_(output_types),
      allocator_(alloc)
  {
  }

  ~ObDASConflictIterator() {};

  void reset();
  int add_local_row(const blocksstable::ObDatumRow &row,
                    const common::ObIArray<int32_t> *projector = nullptr);
  virtual int get_next_row(blocksstable::ObDatumRow *&row) override;

private:
  const ObjMetaFixedArray &output_types_;
  common::ObIAllocator &allocator_;
  common::ObSEArray<blocksstable::ObDatumRow *, 8> local_rows_;
  int64_t local_index_ = 0;
};

class ObDASInsertOp : public ObIDASTaskOp
{
public:
  ObDASInsertOp(common::ObIAllocator &op_alloc);
  virtual ~ObDASInsertOp() = default;

  virtual int open_op() override;
  virtual int release_op() override;
  virtual int record_task_result_to_rtdef() override;
  virtual int init_task_info(uint32_t row_extend_size) override;
  virtual const ObDASBaseCtDef *get_ctdef() const override { return ins_ctdef_; }
  virtual ObDASBaseRtDef *get_rtdef() override { return ins_rtdef_; }
  int write_row(const ExprFixedArray &row,
                ObEvalCtx &eval_ctx,
                ObChunkDatumStore::StoredRow *&stored_row);
  int64_t get_row_cnt() const { return insert_buffer_.get_row_cnt(); }
  ObDASWriteBuffer &get_insert_buffer() { return insert_buffer_; }
  void set_das_ctdef(const ObDASInsCtDef *ins_ctdef) { ins_ctdef_ = ins_ctdef; }
  void set_das_rtdef(ObDASInsRtDef *ins_rtdef) { ins_rtdef_ = ins_rtdef; }
  virtual int dump_data() const override
  {
    return insert_buffer_.dump_data(*ins_ctdef_);
  }

  blocksstable::ObDatumRowIterator *get_duplicated_result()
  { return result_; }

  int64_t get_affected_rows() { return affected_rows_; }
  bool get_is_duplicated() { return is_duplicated_; }

  INHERIT_TO_STRING_KV("parent", ObIDASTaskOp,
                       KPC_(ins_ctdef),
                       KPC_(ins_rtdef),
                       K_(insert_buffer));

private:
  int insert_local_rows();
  int insert_local_rows_ignoring_duplicates();
  int insert_local_rows_with_fetch();
private:
  const ObDASInsCtDef *ins_ctdef_;
  ObDASInsRtDef *ins_rtdef_;
  ObDASWriteBuffer insert_buffer_;
  blocksstable::ObDatumRowIterator *result_;
  int64_t affected_rows_;  // local execute result, no need to serialize
  bool is_duplicated_;  // local execute result, no need to serialize
};
}  // namespace sql
}  // namespace oceanbase
#endif /* DEV_SRC_SQL_DAS_OB_DAS_INSERT_OP_H_ */
