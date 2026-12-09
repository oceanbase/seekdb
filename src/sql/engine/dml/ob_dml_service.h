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

#ifndef DEV_SRC_SQL_ENGINE_DML_OB_DML_SERVICE_H_
#define DEV_SRC_SQL_ENGINE_DML_OB_DML_SERVICE_H_
#include "sql/engine/dml/ob_dml_ctx_define.h"
#include "share/rc/ob_server_runtime.h"
#include "sql/das/ob_das_context.h"
#include "ob_table_modify_op.h"

namespace oceanbase
{
namespace sql
{
class ObTableModifyOp;
class ObDMLService
{
public:
  static int eval_old_row_tablet(const DmlOldRowRoute &route, ObEvalCtx &eval_ctx, common::ObTabletID &tablet_id);
  static bool check_cascaded_reference(const ObExpr *expr, const ObExprPtrIArray &row);

  static int check_row_null(const ObExprPtrIArray &row,
                            ObEvalCtx &eval_ctx,
                            int64_t row_num,
                            const ColContentIArray &column_infos,
                            bool is_ignore,
                            bool is_single_value,
                            ObTableModifyOp &dml_op);
  static int check_column_type(const ExprFixedArray &dml_row,
                               int64_t row_num,
                               const common::ObIArray<ColumnContent> &column_infos,
                               ObTableModifyOp &dml_op);
  static int check_rowkey_is_null(const ObExprPtrIArray &row,
                                  int64_t rowkey_cnt,
                                  ObEvalCtx &eval_ctx,
                                  bool &is_null);
  static int check_rowkey_whether_distinct(const ObExprPtrIArray &row,
                                           DistinctType distinct_algo,
                                           ObEvalCtx &eval_ctx,
                                           ObExecContext &root_ctx,
                                           ObRowkey &table_rowkey,
                                           SeRowkeyDistCtx *rowkey_dist_ctx,
                                           bool &is_dist);
  
  static int create_rowkey_check_hashset(int64_t estimate_row,
                                           ObExecContext *root_ctx,
                                           SeRowkeyDistCtx *&rowkey_dist_ctx);
  
  static int check_table_cycle(const DASTableIdList* parent_table_set, 
                               const uint64_t table_id, bool &exist);
  static int delete_table_id_from_parent_table_set(ObDMLRtCtx &dml_rtctx, const ObDMLBaseCtDef &dml_ctdef);
  static int check_lob_column_changed(ObEvalCtx &eval_ctx, 
              const ObExpr& old_expr, ObDatum& old_datum,
              const ObExpr& new_expr, ObDatum& new_datum,
              int64_t& result);
  static int check_row_whether_changed(const ObUpdCtDef &upd_ctdef, ObUpdRtDef &upd_rtdef, ObEvalCtx &eval_ctx);
  static int filter_row_for_check_cst(const ExprFixedArray &cst_exprs,
                                      ObEvalCtx &eval_ctx,
                                      bool &filtered);

  static int filter_row_for_view_check(const ExprFixedArray &cst_exprs,
                                      ObEvalCtx &eval_ctx,
                                      bool &filtered);
  static int init_heap_table_pk_for_ins(const ObInsCtDef &ins_ctdef,
                                        ObEvalCtx &eval_ctx);
  static int process_insert_row(const ObInsCtDef &ins_ctdef,
                                ObInsRtDef &ins_rtdef,
                                ObTableModifyOp &dml_op,
                                bool &is_check_cst_violated_ignored);
  static int check_column_null(ObEvalCtx &eval_ctx,
                               const ObExprPtrIArray &row,
                               const ColumnContent &column_info,
                               ObDatum &datum,
                               const bool is_ignore,
                               const bool is_single_value,
                               const ObSQLMode sql_mode);
  static int check_geometry_type(ObEvalCtx &eval_ctx,
                                 const ExprFixedArray &dml_row,
                                 const ColumnContent &column_info,
                                 common::ObIAllocator &allocator,
                                 ObDatum &datum);
  static int check_filter_row(const ObInsCtDef &ins_ctdef,
                              ObEvalCtx &eval_ctx,
                              bool &is_skipped);
  static int process_delete_row(const ObDelCtDef &del_ctdef,
                                ObDelRtDef &del_rtdef,
                                bool &is_skipped,
                                ObTableModifyOp &dml_op);
  static int process_lock_row(const ObLockCtDef &lock_ctdef,
                                ObLockRtDef &lock_rtdef,
                                bool &is_skipped,
                                ObTableModifyOp &dml_op);
  static int process_update_row(const ObUpdCtDef &upd_ctdef,
                                ObUpdRtDef &upd_rtdef,
                                bool &is_skipped,
                                ObTableModifyOp &dml_op);
  static int insert_row(const ObInsCtDef &ins_ctdef,
                        ObInsRtDef &ins_rtdef,
                        const DASRuntimeTabletAccess *tablet_access,
                        ObDMLRtCtx &dml_rtctx,
                        ObChunkDatumStore::StoredRow *&stored_row);
  static int insert_row(const ObDASInsCtDef &ins_ctdef,
                        ObDASInsRtDef &ins_rtdef,
                        const DASRuntimeTabletAccess *tablet_access,
                        ObDMLRtCtx &das_rtctx,
                        const ExprFixedArray &new_row,
                        ObChunkDatumStore::StoredRow *&stored_row,
                        bool force_text_embedding = false);
  static int delete_row(const ObDelCtDef &del_ctdef,
                        ObDelRtDef &del_rtdef,
                        const DASRuntimeTabletAccess *tablet_access,
                        ObDMLRtCtx &dml_rtctx,
                        ObChunkDatumStore::StoredRow *&stored_row);
  static int update_row(const ObDASUpdCtDef &ctdef,
                        ObDASUpdRtDef &rtdef,
                        const DASRuntimeTabletAccess *tablet_access,
                        ObDMLRtCtx &dml_rtctx,
                        const ExprFixedArray &full_row);
  static int update_row(const ObUpdCtDef &upd_ctdef,
                        ObUpdRtDef &upd_rtdef,
                        const DASRuntimeTabletAccess *old_tablet_access,
                        const DASRuntimeTabletAccess *new_tablet_access,
                        ObDMLRtCtx &dml_rtctx,
                        ObChunkDatumStore::StoredRow *&old_row,
                        ObChunkDatumStore::StoredRow *&new_row,
                        ObChunkDatumStore::StoredRow *&full_row);

  static int split_upd_to_del_and_ins(const ObUpdCtDef &upd_ctdef,
                                      ObUpdRtDef &upd_rtdef,
                                      const DASRuntimeTabletAccess *old_tablet_access,
                                      const DASRuntimeTabletAccess *new_tablet_access,
                                      ObDMLRtCtx &dml_rtctx,
                                      ObChunkDatumStore::StoredRow *&old_row,
                                      ObChunkDatumStore::StoredRow *&new_row);

  static int delete_row(const ObDASDelCtDef &ctdef,
                        ObDASDelRtDef &rtdef,
                        const DASRuntimeTabletAccess *tablet_access,
                        ObDMLRtCtx &das_rtctx,
                        const ExprFixedArray &old_row,
                        ObChunkDatumStore::StoredRow *&stored_row);

  static int lock_row(const ObDASLockCtDef &dlock_ctdef,
                      ObDASLockRtDef &dlock_rtdef,
                      const DASRuntimeTabletAccess *tablet_access,
                      ObDMLRtCtx &das_rtctx,
                      const ExprFixedArray &old_row);

  static int lock_row(const ObLockCtDef &lock_ctdef,
                      ObLockRtDef &lock_rtdef,
                      const DASRuntimeTabletAccess *tablet_access,
                      ObDMLRtCtx &dml_rtctx);

  static int insert_local_rows(data_plane::ILocalStatementWriter &tx,
                               const common::ObTabletID &tablet,
                               const ObDASDMLBaseCtDef &def,
                               const transaction::ObTxReadSnapshot &snapshot,
                               int64_t deadline,
                               blocksstable::ObDatumRow *rows, int64_t count,
                               bool base_row_inserted = false);

  static int init_das_dml_rtdef(ObDMLRtCtx &dml_rtctx,
                                const ObDASDMLBaseCtDef &das_ctdef,
                                ObDASDMLBaseRtDef &das_rtdef,
                                const DASTableAccessMeta *access_meta);
  static int init_related_das_rtdef(ObDMLRtCtx &dml_rtctx,
                                    const DASDMLCtDefArray &das_ctdefs,
                                    DASDMLRtDefArray &das_rtdefs);
  static int init_ins_rtdef(ObDMLRtCtx &dml_rtctx,
                            ObInsRtDef &ins_rtdef,
                            const ObInsCtDef &ins_ctdef,
                            ObIArray<ObExpr*> &clear_exprs,
                            ObIArray<ObForeignKeyChecker*> &fk_checkers);
  static int init_trigger_for_insert(ObDMLRtCtx &dml_rtctx,
                                     const ObInsCtDef &ins_ctdef,
                                     ObInsRtDef &ins_rtdef,
                                     ObIArray<ObExpr*> &clear_exprs);
  static int init_del_rtdef(ObDMLRtCtx &dml_rtctx, ObDelRtDef &del_rtdef, const ObDelCtDef &del_ctdef);
  static int init_trigger_for_delete(ObDMLRtCtx &dml_rtctx, const ObDelCtDef &del_ctdef, ObDelRtDef &del_rtdef);
  static int init_upd_rtdef(ObDMLRtCtx &dml_rtctx,
                            ObUpdRtDef &upd_rtdef,
                            const ObUpdCtDef &upd_ctdef,
                            ObIArray<ObExpr*> &clear_exprs,
                            ObIArray<ObForeignKeyChecker*> &fk_checkers);
  static int init_das_ins_rtdef_for_update(ObDMLRtCtx &dml_rtctx,
                                           const ObUpdCtDef &upd_ctdef,
                                           ObUpdRtDef &upd_rtdef);
  static int init_das_del_rtdef_for_update(ObDMLRtCtx &dml_rtctx,
                                           const ObUpdCtDef &upd_ctdef,
                                           ObUpdRtDef &upd_rtdef);
  static int init_das_lock_rtdef_for_update(ObDMLRtCtx &dml_rtctx,
                                           const ObUpdCtDef &upd_ctdef,
                                           ObUpdRtDef &upd_rtdef);
  static int init_trigger_for_update(ObDMLRtCtx &dml_rtctx,
                                      const ObUpdCtDef &upd_ctdef,
                                      ObUpdRtDef &upd_rtdef,
                                      ObTableModifyOp &dml_op,
                                      ObIArray<ObExpr*> &clear_exprs);
  static int init_lock_rtdef(ObDMLRtCtx &dml_rtctx,
                             const ObLockCtDef &lock_ctdef,
                             ObLockRtDef &lock_rtdef,
                             int64_t wait_ts);
  static int set_update_hidden_pk(ObEvalCtx &eval_ctx,
                                  const ObUpdCtDef &upd_ctdef,
                                  const common::ObTabletID &tablet_id);

  static int copy_heap_table_hidden_pk(ObEvalCtx &eval_ctx,
                                       const ObUpdCtDef &upd_ctdef);

  static int get_heap_table_hidden_pk(const common::ObTabletID &tablet_id,
                                      uint64_t &pk);

  static int set_heap_table_hidden_pk(const ObInsCtDef &ins_ctdef,
                                      const common::ObTabletID &tablet_id,
                                      ObEvalCtx &eval_ctx);
  static int check_dml_tablet_validity(ObDMLRtCtx &dml_rtctx,
                                       const DASRuntimeTabletAccess &tablet_access,
                                       const ExprFixedArray &row,
                                       const ObDMLBaseCtDef &dml_ctdef,
                                       ObDMLBaseRtDef &dml_rtdef);
  static bool has_nested_delete_ctx(const uint64_t table_id, DASDelCtxList &del_ctx_list);
  static int get_nested_delete_ctx(const uint64_t table_id,
                                   DASDelCtxList &del_ctx_list,
                                   SeRowkeyDistCtx *&rowkey_dist_ctx);
  static int handle_after_processing_single_row(ObDMLModifyRowsList *dml_modify_rows);
  static int handle_after_processing_single_row(ObDMLModifyRowNode &modify_row);
  static int handle_after_processing_multi_row(ObDMLModifyRowsList *dml_modify_rows, ObTableModifyOp *op);
  // static int handle_after_processing_batch(const ObTableModifyOp *op,
  //                                           ObDMLModifyRowsList *dml_modify_rows);
  static int handle_after_row_processing(ObTableModifyOp *op, ObDMLModifyRowsList *dml_modify_rows);
  static int init_ob_rowkey( ObIAllocator &allocator, const int64_t rowkey_cnt, ObRowkey &table_rowkey);
  static int add_trans_info_datum(ObExpr *trans_info_expr,
                                  ObEvalCtx &eval_ctx,
                                  ObChunkDatumStore::StoredRow *stored_row);
  static int init_fk_checker_array(ObDMLRtCtx &dml_rtctx,
                                   const ObDMLBaseCtDef &dml_ctdef,
                                   FkCheckerArray &fk_checker_array);
  static int log_user_error_inner(int ret,
                                  int64_t row_num,
                                  common::ObString &column_name,
                                  ObExecContext &ctx,
                                  const ObObjType column_type);
  static int get_root_exec_ctx_for_fk_cascading(ObExecContext *ctx, ObExecContext* &needed_ctx);

private:
  template <int N>
  static int write_row_to_das_op(const ObDASDMLBaseCtDef &ctdef,
                                 ObDASDMLBaseRtDef &rtdef,
                                 const DASRuntimeTabletAccess *tablet_access,
                                 ObDMLRtCtx &dml_rtctx,
                                 const ExprFixedArray &row,
                                 ObExpr *trans_info_expr, // debug info for 4377 defensive check
                                 ObChunkDatumStore::StoredRow *&stored_row,
                                 bool force_text_embedding = false);
  template <typename T>
  static const DASTableAccessMeta *get_table_access_meta(const T *multi_ctdef);
  static int check_nested_sql_legality(ObExecContext &ctx, common::ObTableID ref_table_id);
  static int add_related_index_info(const DASRuntimeTabletAccess &tablet_access,
                                    const DASDMLCtDefArray &related_ctdefs,
                                    DASDMLRtDefArray &related_rtdefs,
                                    ObIDASTaskOp &das_op);
  static int convert_exprs_to_row(const ExprFixedArray &exprs,
                                  ObEvalCtx &eval_ctx,
                                  ObDMLBaseRtDef &dml_rtdef,
                                  common::ObIAllocator &allocator);
  static int build_batch_fk_check_tasks(const ObDMLBaseCtDef &dml_ctdef,
                                        ObDMLBaseRtDef &dml_rtdef);
};

}  // namespace sql
}  // namespace oceanbase
#endif /* DEV_SRC_SQL_ENGINE_DML_OB_DML_SERVICE_H_ */
