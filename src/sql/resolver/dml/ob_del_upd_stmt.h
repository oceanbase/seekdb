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

#ifndef OCEANBASE_SQL_DEL_UPD_STMT_H_
#define OCEANBASE_SQL_DEL_UPD_STMT_H_
#include "sql/resolver/ddl/ob_explain_stmt.h"
#include "lib/string/ob_string.h"
#include "sql/resolver/dml/ob_dml_stmt.h"

namespace oceanbase
{
namespace sql
{

/// assignment: column_expr = expr
struct ObAssignment
{
  ObColumnRefRawExpr *column_expr_;
  ObRawExpr *expr_;
  bool is_duplicated_; //for judging whether or not the column is updated repeatedly
  bool is_implicit_; // not in update set clause, but add for inner implement,
  bool is_predicate_column_; //mark whether update the predicate column
                     // see ObDMLResolver::resolve_additional_assignments().
  ObAssignment()
  {
    column_expr_ = NULL;
    expr_ = NULL;
    is_duplicated_ = false;
    is_implicit_ = false;
    is_predicate_column_ = false;
  }

  int deep_copy(ObIRawExprCopier &expr_factory,
                const ObAssignment &other);
  int assign(const ObAssignment &other);
  uint64_t hash(uint64_t seed) const
  {
    if (NULL != column_expr_) {
      seed = do_hash(*column_expr_, seed);
    }
    if (NULL != expr_) {
      seed = do_hash(*expr_, seed);
    }
    seed = do_hash(is_duplicated_, seed);

    return seed;
  }

  int hash(uint64_t &hash_val, uint64_t seed) const
  {
    hash_val = hash(seed);
    return OB_SUCCESS;
  }

  TO_STRING_KV(N_COLUMN, column_expr_,
               N_EXPR, expr_,
               K_(is_predicate_column));
};
typedef common::ObSEArray<ObAssignment, 16, common::ModulePageAllocator, true> ObAssignments;

// all assignments of one table
struct ObTableAssignment
{
  ObTableAssignment()
      : table_id_(OB_INVALID_ID),
        assignments_()
  {
  }
  static int expand_expr(ObRawExprFactory &expr_factory,
                         const common::ObIArray<ObAssignment> &assigns,
                         ObRawExpr *&expr);
  uint64_t table_id_;
  common::ObSEArray<ObAssignment, 4> assignments_;
  TO_STRING_KV(K_(table_id),
               N_ASSIGN, assignments_);
};

enum ObDmlTableType
{
  INVALID_TABLE = 0,
  DELETE_TABLE,
  UPDATE_TABLE,
  INSERT_TABLE,
  MERGE_TABLE,
};

class ObDmlTableInfo
{
public:
ObDmlTableInfo(ObDmlTableType table_type)
  : table_id_(OB_INVALID_ID),
    target_table_ref_id_(OB_INVALID_ID),
    ref_table_id_(OB_INVALID_ID),
    table_name_(),
    table_type_(table_type),
    column_exprs_(),
    check_constraint_exprs_(),
    view_check_exprs_(),
    part_ids_(),
    need_filter_null_(false)
  {}
  virtual ~ObDmlTableInfo() {}

  virtual int assign(const ObDmlTableInfo &other);

  virtual int deep_copy(ObIRawExprCopier &expr_copier,
                        const ObDmlTableInfo &other);

  virtual int iterate_stmt_expr(ObStmtExprVisitor &visitor);

  inline bool is_update_table() { return ObDmlTableType::UPDATE_TABLE == table_type_; }
  inline bool is_delete_table() { return ObDmlTableType::DELETE_TABLE == table_type_; }
  inline bool is_merge_table() { return ObDmlTableType::MERGE_TABLE == table_type_; }
  inline bool is_insert_table() const { return ObDmlTableType::INSERT_TABLE == table_type_; }

  TO_STRING_KV(K_(table_id),
               K_(target_table_ref_id),
               K_(ref_table_id),
               K_(table_name),
               K_(table_type),
               K_(column_exprs),
               K_(check_constraint_exprs),
               K_(view_check_exprs),
               K_(need_filter_null));
  //
  // e.g.:
  //   create view V as select * from T1 as T;
  //   update V set ...;
  //
  //   table_id_: table_id_ of V table item
  //   target_table_ref_id_: table_id_ of T table item
  //   ref_table_id: ref_id_ of T table item
  //
  //
  uint64_t table_id_; // table id for the view table item
  uint64_t target_table_ref_id_; // table id for the updated table
  uint64_t ref_table_id_; // refer table id for the updated table
  common::ObString table_name_;
  ObDmlTableType table_type_;
  common::ObSEArray<ObColumnRefRawExpr*, 8, common::ModulePageAllocator, true> column_exprs_;
  // check exprs for each dml table
  common::ObSEArray<ObRawExpr*, 8, common::ModulePageAllocator, true> check_constraint_exprs_;
  // check exprs for updatable view
  common::ObSEArray<ObRawExpr*, 8, common::ModulePageAllocator, true> view_check_exprs_;
  //partition used for base table
  common::ObSEArray<ObObjectID, 1, common::ModulePageAllocator, true> part_ids_;
  bool need_filter_null_;
};

class ObDeleteTableInfo: public ObDmlTableInfo
{
public:
  ObDeleteTableInfo() :
      ObDmlTableInfo(ObDmlTableType::DELETE_TABLE)
  {
  }
  virtual ~ObDeleteTableInfo()
  {
  }
};

class ObUpdateTableInfo: public ObDmlTableInfo
{
public:
  ObUpdateTableInfo() :
      ObDmlTableInfo(ObDmlTableType::UPDATE_TABLE),
      assignments_()
  {
  }
  virtual ~ObUpdateTableInfo()
  {
  }


  int deep_copy(ObIRawExprCopier &expr_copier,
                const ObUpdateTableInfo &other);

  int iterate_stmt_expr(ObStmtExprVisitor &visitor) override;

  TO_STRING_KV(K_(table_id),
               K_(target_table_ref_id),
               K_(ref_table_id),
               K_(table_name),
               K_(table_type),
               K_(column_exprs),
               K_(check_constraint_exprs),
               K_(view_check_exprs),
               K_(need_filter_null),
               K_(assignments));
  ObAssignments assignments_;
};

class ObInsertTableInfo: public ObDmlTableInfo
{
public:
  ObInsertTableInfo() :
      ObDmlTableInfo(ObDmlTableType::INSERT_TABLE),
      is_replace_(false),
      values_desc_(),
      values_vector_(),
      column_conv_exprs_(),
      assignments_(),
      column_in_values_vector_()
  {
  }
  ObInsertTableInfo(ObDmlTableType dml_type) :
      ObDmlTableInfo(dml_type),
      is_replace_(false),
      values_desc_(),
      values_vector_(),
      column_conv_exprs_(),
      part_generated_col_dep_cols_(),
      assignments_(),
      column_in_values_vector_()
  {
  }
  virtual ~ObInsertTableInfo()
  {
  }
  int assign(const ObInsertTableInfo &other);

  int deep_copy(ObIRawExprCopier &expr_copier,
                const ObInsertTableInfo &other);

  int iterate_stmt_expr(ObStmtExprVisitor &visitor) override;

  TO_STRING_KV(K_(table_id),
               K_(target_table_ref_id),
               K_(ref_table_id),
               K_(table_name),
               K_(table_type),
               K_(column_exprs),
               K_(check_constraint_exprs),
               K_(view_check_exprs),
               K_(is_replace),
               K_(values_desc),
               K_(values_vector),
               K_(column_conv_exprs),
               K_(part_generated_col_dep_cols),
               K_(assignments),
               K_(column_in_values_vector));
  bool is_replace_;  // replace semantic for mysql
  // The following two variables together describe the VALUES structure of INSERT
  // For example: INSERT INTO T1 (i, j, k) VALUES (1,2,3),(4,5,6)
  //  - values_desc_ size is 3, inside it saves the column reference expr of columns i, j, k
  //  - value_vectors_ of size is 6, storing the contents of the expressions 1,2,3,4,5,6
  common::ObSEArray<ObColumnRefRawExpr*, 16, common::ModulePageAllocator, true> values_desc_;
  common::ObSEArray<ObRawExpr*, 16, common::ModulePageAllocator, true> values_vector_;
  common::ObSEArray<ObRawExpr*, 16, common::ModulePageAllocator, true> column_conv_exprs_;
  // if generated col is partition key in heap table, we need to store all dep cols,
  // eg:
  //  create table t1(c0 int, c1 int, c2 int as (c0 + c1)) partition by hash(c2);
  //  insert into t1(c0) values(1);
  // part_generated_col_dep_cols_ store c1.
  common::ObSEArray<ObColumnRefRawExpr*, 16, common::ModulePageAllocator, true> part_generated_col_dep_cols_;
  ObAssignments assignments_;
  common::ObSEArray<ObRawExpr*, 16, common::ModulePageAllocator, true> column_in_values_vector_;
};

class ObMergeTableInfo: public ObInsertTableInfo
{
public:
  ObMergeTableInfo() :
      ObInsertTableInfo(ObDmlTableType::MERGE_TABLE),
      source_table_id_(OB_INVALID_ID),
      target_table_id_(OB_INVALID_ID),
      match_condition_exprs_(),
      insert_condition_exprs_(),
      update_condition_exprs_(),
      delete_condition_exprs_()
  {
  }
  virtual ~ObMergeTableInfo()
  {
  }


  int iterate_stmt_expr(ObStmtExprVisitor &visitor) override;

  TO_STRING_KV(K_(table_id),
               K_(target_table_ref_id),
               K_(ref_table_id),
               K_(table_name),
               K_(table_type),
               K_(column_exprs),
               K_(check_constraint_exprs),
               K_(view_check_exprs),
               K_(is_replace),
               K_(values_desc),
               K_(values_vector),
               K_(column_conv_exprs),
               K_(assignments),
               K_(match_condition_exprs),
               K_(insert_condition_exprs),
               K_(update_condition_exprs),
               K_(delete_condition_exprs));
  uint64_t source_table_id_;
  uint64_t target_table_id_;
  common::ObSEArray<ObRawExpr*, 16, common::ModulePageAllocator, true> match_condition_exprs_;
  common::ObSEArray<ObRawExpr*, 16, common::ModulePageAllocator, true> insert_condition_exprs_;
  common::ObSEArray<ObRawExpr*, 16, common::ModulePageAllocator, true> update_condition_exprs_;
  common::ObSEArray<ObRawExpr*, 16, common::ModulePageAllocator, true> delete_condition_exprs_;
};

struct ObUniqueConstraintInfo
{
  ObUniqueConstraintInfo()
      : table_id_(common::OB_INVALID_ID),
        index_tid_(common::OB_INVALID_ID),
        constraint_name_(),
        constraint_columns_()
  {
  }
  TO_STRING_KV(K_(table_id),
               K_(index_tid),
               K_(constraint_name),
               K_(constraint_columns));
  inline void reset()
  {
    table_id_ = common::OB_INVALID_ID;
    index_tid_ = common::OB_INVALID_ID;
    constraint_name_.reset();
    constraint_columns_.reset();
  }
  int assign(const ObUniqueConstraintInfo &other);
  uint64_t table_id_;
  uint64_t index_tid_;
  common::ObString constraint_name_;
  common::ObSEArray<ObColumnRefRawExpr*, 8, common::ModulePageAllocator, true> constraint_columns_;
};
class ObDelUpdStmt : public ObDMLStmt
{
public:
  explicit ObDelUpdStmt(stmt::StmtType type)
      : ObDMLStmt(type),
        group_param_exprs_(),
        ignore_(false),
        has_global_index_(false),
        ab_stmt_id_expr_(nullptr),
        dml_source_from_join_(false),
        pdml_disabled_(false)
  { }
  virtual ~ObDelUpdStmt() { }
  common::ObIArray<ObRawExpr*> &get_group_param_exprs() { return group_param_exprs_; }
  const common::ObIArray<ObRawExpr*> &get_group_param_exprs() const { return group_param_exprs_; }
  int deep_copy_stmt_struct(ObIAllocator &allocator,
                            ObRawExprCopier &expr_factory,
                            const ObDMLStmt &other) override;
  int assign(const ObDelUpdStmt &other);
  virtual void set_ignore(bool ignore) { ignore_ = ignore; }
  virtual bool is_ignore() const { return ignore_; }
  bool has_global_index() const { return has_global_index_; }
  void set_has_global_index(bool has_global_index) { has_global_index_ |= has_global_index; }
  bool is_dml_table_from_join() const;
  int update_base_tid_cid();
  virtual int iterate_stmt_expr(ObStmtExprVisitor &visitor) override;

  void set_ab_stmt_id_expr(ObRawExpr *ab_stmt_id) { ab_stmt_id_expr_ = ab_stmt_id; }
  ObRawExpr *get_ab_stmt_id_expr() const { return ab_stmt_id_expr_; }
  virtual uint64_t get_trigger_events() const = 0;
  common::ObIArray<ObRawExpr *> &get_sharding_conditions() { return sharding_conditions_; }
  const common::ObIArray<ObRawExpr *> &get_sharding_conditions() const { return sharding_conditions_; }
  int check_part_key_is_updated(const common::ObIArray<ObAssignment> &assigns,
                                bool &is_updated) const;
  virtual int get_assignments_exprs(ObIArray<ObRawExpr*> &exprs) const;
  virtual int get_dml_table_infos(ObIArray<ObDmlTableInfo*>& dml_table_info) = 0;
  virtual int get_dml_table_infos(ObIArray<const ObDmlTableInfo*>& dml_table_info) const = 0;
  virtual int get_view_check_exprs(ObIArray<ObRawExpr*>& view_check_exprs) const;
  virtual int get_value_exprs(ObIArray<ObRawExpr *> &value_exprs) const;
  virtual int remove_table_item_dml_info(const TableItem* table);
  int has_dml_table_info(const uint64_t table_id, bool &has) const;
  int check_dml_need_filter_null();
  int extract_need_filter_null_table(const JoinedTable *cur_table, ObIArray<uint64_t> &table_ids);
  void set_dml_source_from_join(bool from_join) { dml_source_from_join_ = from_join; }
  inline bool dml_source_from_join() const { return dml_source_from_join_; }
  int check_dml_source_from_join();
  bool is_pdml_disabled() const { return pdml_disabled_; }
  void set_pdml_disabled() { pdml_disabled_ = true; }
protected:
  template <typename TableInfoArray>
  int assign_dml_table_infos(const ObDelUpdStmt &other,
                             TableInfoArray &tables, const TableInfoArray &other_tables)
  {
    int ret = ObDelUpdStmt::assign(other);
    return OB_SUCC(ret) ? tables.assign(other_tables) : ret;
  }

  template <typename TableInfoArray>
  static bool has_modified_table(const TableInfoArray &tables, const uint64_t ref_table_id)
  {
    bool found = false;
    for (int64_t i = 0; !found && i < tables.count(); ++i) {
      const auto *table = tables.at(i);
      if (nullptr != table && table->ref_table_id_ == ref_table_id) {
        found = true;
      }
    }
    return found;
  }

  template <typename TableInfoArray>
  static int append_view_check_exprs(const TableInfoArray &tables, ObIArray<ObRawExpr *> &exprs)
  {
    int ret = common::OB_SUCCESS;
    for (int64_t i = 0; OB_SUCC(ret) && i < tables.count(); ++i) {
      const auto *table = tables.at(i);
      if (nullptr == table) {
        ret = common::OB_ERR_UNEXPECTED;
      } else {
        ret = append(exprs, table->view_check_exprs_);
      }
    }
    return ret;
  }

  template <typename TableInfoArray>
  static int remove_dml_table_info(const TableItem *table, TableInfoArray &table_info)
  {
    int ret = OB_SUCCESS;
    int64_t idx = 0;
    if (OB_ISNULL(table)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      for (; idx < table_info.count(); ++idx) {
        if (OB_ISNULL(table_info.at(idx))) {
          ret = OB_ERR_UNEXPECTED;
        } else if (table_info.at(idx)->table_id_ == table->table_id_) {
          break;
        }
      }
      if (idx >= table_info.count()) {
        // not find, do nothing
      } else if (table_info.count() == 1) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(table_info.remove(idx))) {
      }
    }
    return ret;
  }

  common::ObSEArray<ObRawExpr*, 16, common::ModulePageAllocator, true> group_param_exprs_;
  bool ignore_;
  bool has_global_index_;
  // for insert and merge stmt
  common::ObSEArray<ObRawExpr *, 16, common::ModulePageAllocator, true> sharding_conditions_;
  ObRawExpr *ab_stmt_id_expr_; //for array binding batch execution to mark the stmt id
  bool dml_source_from_join_;
  bool pdml_disabled_;  //  pdml is disabled after some transformation like or-expansion
};
}
}

#endif // OCEANBASE_SQL_DEL_UPD_STMT_H_
