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

#ifndef OCEANBASE_SQL_ENGINE_DML_OB_TABLE_MODIFY_OP_
#define OCEANBASE_SQL_ENGINE_DML_OB_TABLE_MODIFY_OP_

#include "sql/engine/ob_operator.h"
#include "sql/engine/dml/ob_dml_ctx_define.h"
#include "sql/session/ob_inner_sql_connection.h"
#include "sql/engine/ob_exec_context.h"
#include "sql/engine/dml/ob_fk_checker.h"

namespace oceanbase
{
namespace sql
{

enum ObDmlSnapshotOptState
{
  WITHOUT_SNAPSHOT_OPT_STATE = 0,
  USE_RESPONSE_SNAPSHOT_STATE = 1,
  USE_STMT_SNAPSHOT_STATE = 2,
};
  
class ForeignKeyHandle
{
public:
  static int do_handle(ObTableModifyOp &op,
                       const ObDMLBaseCtDef &dml_ctdef,
                       ObDMLBaseRtDef &dml_rtdef);
  
private:
  static int value_changed(ObTableModifyOp &op,
                           const common::ObIArray<ObForeignKeyColumn> &columns,
                           const ObExprPtrIArray &old_row,
                           const ObExprPtrIArray &new_row,
                           bool &has_changed);
  static int check_exist(ObTableModifyOp &modify_op,
                         const ObForeignKeyArg &fk_arg,
                         const ObExprPtrIArray &row,
                         ObForeignKeyChecker *fk_checker,
                         bool expect_zero,
                         bool use_das_scan);
  static int check_exist_inner_sql(ObTableModifyOp &modify_op,
                                   const ObForeignKeyArg &fk_arg,
                                   const ObExprPtrIArray &row,
                                   bool expect_zero,
                                   bool iter_uncommitted_row);
  static int check_exist_scan_task(ObTableModifyOp &modify_op,
                                   const ObForeignKeyArg &fk_arg,
                                   const ObExprPtrIArray &row,
                                   ObForeignKeyChecker *fk_checker);
  static int cascade(ObTableModifyOp &modify_op, const ObForeignKeyArg &fk_arg,
                     const ObExprPtrIArray &old_row, const ObExprPtrIArray &new_row);
  
  static int set_null(ObTableModifyOp &modify_op, const ObForeignKeyArg &fk_arg,
                     const ObExprPtrIArray &old_row);
  
  static int gen_set(ObEvalCtx &eval_ctx, char *&buf, int64_t &len, int64_t &pos,
                     const common::ObIArray<ObForeignKeyColumn> &columns,
                     const ObExprPtrIArray &row, common::ObIAllocator &alloc,
                     const common::ObObjPrintParams &print_params);
  static int gen_where(ObEvalCtx &eval_ctx, char *&buf, int64_t &len, int64_t &pos,
                       const common::ObIArray<ObForeignKeyColumn> &columns,
                       const ObExprPtrIArray &row, common::ObIAllocator &alloc,
                       const common::ObObjPrintParams &print_params);
  static int gen_column_value(ObEvalCtx &ctx, char *&buf, int64_t &len, int64_t &pos,
                              const common::ObIArray<ObForeignKeyColumn> &columns,
                              const ObExprPtrIArray &row, const char *delimiter,
                              common::ObIAllocator &alloc,
                              const common::ObObjPrintParams &print_params, bool forbid_null);
  
  static int gen_column_null_value(ObEvalCtx &ctx, char *&buf, int64_t &len, int64_t &pos,
                              const common::ObIArray<ObForeignKeyColumn> &columns,
                              common::ObIAllocator &alloc,
                              const common::ObObjPrintParams &print_params);
  
  static int is_self_ref_row(ObEvalCtx &ctx, const ObExprPtrIArray &row,
                             const ObForeignKeyArg &fk_arg, bool &is_self_ref);
};

class ObTableModifyOp;
class ObTableModifySpec : public ObOpSpec
{
  OB_UNIS_VERSION_V(1);
public:
  ObTableModifySpec(common::ObIAllocator &alloc, const ObPhyOperatorType type);
  virtual ~ObTableModifySpec() {}

  virtual bool is_dml_operator() const override { return true; }
  //This interface is only allowed to be used in a single-table DML operator,
  //it is invalid when multiple tables are modified in one DML operator
  int get_single_table_ref_id(common::ObTableID &table_ref_id,
                              common::ObTableID &ref_table_id) const
  {
    const ObDMLBaseCtDef *dml_ctdef = nullptr;
    int ret = get_single_dml_ctdef(dml_ctdef);
    if (common::OB_SUCCESS == ret) {
      table_ref_id = dml_ctdef->das_base_ctdef_.table_id_;
      ref_table_id = dml_ctdef->das_base_ctdef_.index_tid_;
    }
    return ret;
  }
  //This interface is only allowed to be used in a single-table DML operator,
  //it is invalid when multiple tables are modified in one DML operator
  virtual int get_single_dml_ctdef(const ObDMLBaseCtDef *&dml_ctdef) const
  {
    UNUSED(dml_ctdef);
    return common::OB_NOT_IMPLEMENT;
  }
  void set_has_dynamic_tablets(bool v) { has_dynamic_tablets_ = v; }
  bool has_dynamic_tablets() const { return has_dynamic_tablets_; }
  inline bool use_dist_das() const { return use_dist_das_; }
public:
  // Expr frame info for partial expr serialization. (serialize is not need for it self)
  ObExprFrameInfo *expr_frame_info_;
  ObExpr *ab_stmt_id_; //mark the stmt id for array binding batch execution
  union {
    uint64_t flags_;
    struct {
      uint64_t is_ignore_                       : 1;
      uint64_t gi_above_                        : 1;
      uint64_t is_returning_                    : 1;
      uint64_t is_pdml_index_maintain_          : 1; // indicates whether the current dml operator is the operator used for index maintenance in pdml (index maintain)
      uint64_t has_dynamic_tablets_             : 1; // Prepare all possible target tablets for PDML row movement or upsert.
      uint64_t use_dist_das_                    : 1;
      uint64_t is_pdml_update_split_            : 1; // Mark whether delete, insert op is split from update
      uint64_t check_fk_batch_                  : 1; // mark if the foreign key constraint can be checked in batch    
      uint64_t is_pdml_                         : 1;
      uint64_t need_foreign_key_check_          : 1; // mark if need foreign key check  
      uint64_t need_trigger_fire_               : 1; // mark if need trigger fire
      uint64_t reserved_                        : 53;
    };
  };
  int64_t das_dop_; // default is 0
private:
  DISALLOW_COPY_AND_ASSIGN(ObTableModifySpec);
};

class ObTableModifyOpInput : public ObOpInput
{
public:
  friend class ObTableModifyOp;
  OB_UNIS_VERSION_V(1);
public:
  ObTableModifyOpInput(ObExecContext &ctx, const ObOpSpec &spec)
    : ObOpInput(ctx, spec),
      table_access_(nullptr),
      tablet_access_(nullptr)
  { }
  virtual ~ObTableModifyOpInput() { }
  virtual void reset()
  {
    table_access_ = nullptr;
    tablet_access_ = nullptr;
  }
  inline void set_tablet_access(DASRuntimeTabletAccess *tablet_access) { tablet_access_ = tablet_access; }
  inline DASRuntimeTabletAccess *get_tablet_access() { return tablet_access_; }
  inline DASRuntimeTableAccess *get_table_access() { return table_access_; }
  const ObTableModifySpec &get_spec() const
  {
    return static_cast<const ObTableModifySpec &>(spec_);
  }
  TO_STRING_KV(KPC_(table_access), KPC_(tablet_access));
protected:
  DASRuntimeTableAccess *table_access_;
  DASRuntimeTabletAccess *tablet_access_; //for single table modify op
private:
  DISALLOW_COPY_AND_ASSIGN(ObTableModifyOpInput);
};

class ObTableModifyOp: public ObOperator
{
public:
  ObTableModifyOp(ObExecContext &ctx, const ObOpSpec &spec, ObOpInput *input);
  virtual ~ObTableModifyOp() {}

  virtual int inner_switch_iterator() override;

  int is_valid();

  sql::ObSQLSessionInfo::StmtSavedValue &get_saved_session()
  {
    if (NULL == saved_session_) {
      saved_session_ = new (saved_session_buf_) sql::ObSQLSessionInfo::StmtSavedValue();
    }
    return *saved_session_;
  }

  const ObTableModifySpec &get_spec() const
  {
    return static_cast<const ObTableModifySpec &>(spec_);
  }
  ObTableModifyOpInput *get_input() const
  {
    return static_cast<ObTableModifyOpInput *>(input_);
  }

  virtual void destroy() override
  {
    dml_rtctx_.cleanup();
    trigger_clear_exprs_.reset();
    fk_checkers_.reset();
    last_store_row_.reset();
    ObOperator::destroy();
  }

public:
  int open_inner_conn();
  int close_inner_conn();
  int begin_nested_session(bool skip_cur_stmt_tables);
  int end_nested_session();
  int execute_write(const char *sql);
  int execute_write(const char *sql, int64_t &affected_rows);
  int execute_read(const char *sql, common::ObMySQLProxy::MySQLResult &res);
  int check_stack();
  bool is_nested_session() { return ObSQLUtils::is_nested_sql(&ctx_); }
  bool is_fk_nested_session() { return ObSQLUtils::is_fk_nested_sql(&ctx_); }
  bool need_foreign_key_checks() { return need_foreign_key_check_; }
  bool has_before_row_trigger(const ObDMLBaseCtDef &dml_ctdef) { return dml_ctdef.is_primary_index_ && dml_ctdef.trig_ctdef_.all_tm_points_.has_before_row(); }
  bool has_after_row_trigger(const ObDMLBaseCtDef &dml_ctdef) { return dml_ctdef.is_primary_index_ && dml_ctdef.trig_ctdef_.all_tm_points_.has_after_row(); }
  bool need_foreign_key_check(const ObDMLBaseCtDef &dml_ctdef) { return dml_ctdef.is_primary_index_ && dml_ctdef.fk_args_.count() > 0; }
  bool need_ai_column_process(const ObDMLBaseCtDef &dml_ctdef) const;
  bool need_after_row_process(const ObDMLBaseCtDef &dml_ctdef) { return need_foreign_key_check(dml_ctdef) || has_after_row_trigger(dml_ctdef) || need_ai_column_process(dml_ctdef); }
  void set_execute_single_row() { execute_single_row_ = true; }
  void unset_execute_single_row() { execute_single_row_ = false; }
  bool get_execute_single_row() const { return execute_single_row_; }
  bool is_fk_root_session();
  const ObObjPrintParams &get_obj_print_params() { return obj_print_params_; }
  int init_foreign_key_operation();
  void clear_dml_evaluated_flag();
  void clear_dml_evaluated_flag(int64_t parent_cnt, ObExpr **parent_exprs);
  void clear_dml_evaluated_flag(ObExpr *clear_expr);

  ObDMLModifyRowsList& get_dml_modify_row_list() { return dml_modify_rows_;}
  int submit_all_dml_task();

  int perform_batch_fk_check();
protected:
  OperatorOpenOrder get_operator_open_order() const;

  template <typename CtDefGroups, typename RtDefGroups, typename InitRtDef, typename MarkWriting>
  int open_das_tables(const CtDefGroups &ctdefs, RtDefGroups &rtdefs, bool reset_trigger_exprs,
                      InitRtDef init_rtdef, MarkWriting mark_writing)
  {
    int ret = rtdefs.allocate_array(ctx_.get_allocator(), ctdefs.count());
    if (reset_trigger_exprs) {
      trigger_clear_exprs_.reset();
    }
    fk_checkers_.reset();
    for (int64_t i = 0; OB_SUCC(ret) && i < rtdefs.count(); ++i) {
      auto &runtime_group = rtdefs.at(i);
      const auto &compile_group = ctdefs.at(i);
      ret = runtime_group.allocate_array(ctx_.get_allocator(), compile_group.count());
      for (int64_t j = 0; OB_SUCC(ret) && j < runtime_group.count(); ++j) {
        ret = init_rtdef(runtime_group, j, *compile_group.at(j));
      }
      if (OB_SUCC(ret) && !runtime_group.empty()) {
        mark_writing(compile_group, runtime_group.at(0));
      }
    }
    return ret;
  }

  static void clear_table_writing_flag(DASRuntimeTableAccess *table_access)
  {
    if (OB_NOT_NULL(table_access)) {
      table_access->is_writing_ = false;
    }
  }

  template <typename RtDefGroups, typename CloseTable>
  int close_das_tables(RtDefGroups &rtdefs, CloseTable close_table)
  {
    int ret = common::OB_SUCCESS;
    if (common::OB_SUCCESS == ctx_.get_errcode()) {
      for (int64_t i = 0; OB_SUCC(ret) && i < rtdefs.count(); ++i) {
        if (!rtdefs.at(i).empty()) {
          ret = close_table(i, rtdefs.at(i).at(0));
        }
      }
    }
    for (int64_t i = 0; i < rtdefs.count(); ++i) {
      rtdefs.at(i).release_array();
    }
    return ret;
  }

  template <typename RtDefGroups>
  int close_das_tables(RtDefGroups &rtdefs)
  {
    return close_das_tables(rtdefs, [](int64_t, auto &primary_rtdef) {
      clear_table_writing_flag(primary_rtdef.das_rtdef_.table_access_);
      return common::OB_SUCCESS;
    });
  }
  virtual int inner_open();
  virtual int inner_close();
  int close_after_table_cleanup(int table_ret);

  int get_gi_task();
  //It is used for the execution without routing through DAS.
  //In this case, the DML operator only allows to modify a single table,
  //and the table access is specified by the scheduling framework.
  int resolve_single_table_access();

  virtual int inner_rescan() override;

  template <typename Close, typename Open>
  int rescan_table_for_each(Close close_table, Open open_table)
  {
    int ret = OB_SUCCESS;
    if (OB_FAIL(ObTableModifyOp::inner_rescan())) {
    } else if (OB_UNLIKELY(iter_end_)) {
      //do nothing
    } else if (OB_FAIL(close_table())) {
    } else if (OB_FAIL(open_table())) {
    }
    return ret;
  }

  virtual int inner_get_next_row() override;
  virtual int check_need_exec_single_row();
  int get_next_row_from_child();
  //Override this interface to complete the write semantics of the DML operator,
  //and write a row to the DAS Write Buffer according to the specific DML behavior
  virtual int write_row_to_das_buffer() { return common::OB_NOT_IMPLEMENT; }
  //Override this interface to post process the DML info after
  //writing all data to the storage or returning one row
  //such as: set affected_rows to query context, rewrite some error code
  virtual int write_rows_post_proc(int last_errno)
  { UNUSED(last_errno); return common::OB_NOT_IMPLEMENT; }

  int init_das_dml_ctx();
  //to merge array binding cusor info when array binding is executed in batch mode
  int merge_implict_cursor(int64_t affected_rows,
                           int64_t found_rows,
                           int64_t matched_rows,
                           int64_t duplicated_rows);

  int prepare_implict_cursor(int64_t affected_rows,
                             int64_t found_rows,
                             int64_t matched_rows_,
                             int64_t duplicated_rows_,
                             ObImplicitCursorInfo &implicit_cursor);

  int replace_implict_cursor(int64_t insert_rows,
                             int64_t update_rows,
                             int64_t delete_rows,
                             int64_t found_rows);
  int discharge_das_write_buffer();
  virtual void record_err_for_load_data(int err_ret, int row_num) { UNUSED(err_ret); UNUSED(row_num); }
public:
  common::ObMySQLProxy *sql_proxy_;
  common::sqlclient::ObISQLConnectionGuard inner_conn_guard_;
  ObIInnerSQLConnection *inner_conn_;
  ObIInnerSQLConnection::SavedValue saved_conn_;
  bool need_foreign_key_check_;
  bool need_close_conn_;

  ObObjPrintParams obj_print_params_;
  bool iter_end_;
  ObDMLRtCtx dml_rtctx_;
  bool execute_single_row_;
  ObSEArray<ObExpr *, 4> trigger_clear_exprs_;
  ObDMLModifyRowsList dml_modify_rows_;
  ObSEArray<ObForeignKeyChecker *, 4> fk_checkers_;
  ObChunkDatumStore::ShadowStoredRow last_store_row_;
private:
  ObSQLSessionInfo::StmtSavedValue *saved_session_;
  char saved_session_buf_[sizeof(ObSQLSessionInfo::StmtSavedValue)] __attribute__((aligned (16)));;

  // used by check_rowkey_whether_distinct
  static const int64_t MIN_ROWKEY_DISTINCT_BUCKET_NUM = 1 * 1024;
  static const int64_t MAX_ROWKEY_DISTINCT_BUCKET_NUM = 1 * 1024 * 1024;
};

}  // namespace sql
}  // namespace oceanbase
#endif
