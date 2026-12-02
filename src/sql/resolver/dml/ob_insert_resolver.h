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
// Copyright 2014 Alibaba Inc. All RightsReserved.
// Author:
// Normalizer:

#ifndef OCEANBASE_SQL_RESOLVER_DML_OB_INSERT_RESOLVER_H_
#define OCEANBASE_SQL_RESOLVER_DML_OB_INSERT_RESOLVER_H_
#include "lib/hash/ob_placement_hashset.h"
#include "sql/resolver/dml/ob_del_upd_resolver.h"
#include "sql/resolver/dml/ob_insert_stmt.h"
namespace oceanbase
{
namespace sql
{
class ObSelectResolver;
namespace binding {
class CatalogReader;
struct StatementBinding;
struct Diagnostic;
struct BoundExpressions;
struct InsertSelectUpdate;
}

class ObInsertResolver : public ObDelUpdResolver
{
public:
public:
  explicit ObInsertResolver(ObResolverParams &params);
  virtual ~ObInsertResolver();
  virtual int resolve(const peg::Node &query);
  const ObInsertStmt *get_insert_stmt() const { return static_cast<const ObInsertStmt*>(stmt_); }
  ObInsertStmt *get_insert_stmt()
  {
    return static_cast<ObInsertStmt*>(stmt_);
  }
  bool has_row_alias() const { return row_alias_source_ != nullptr; }
  bool is_row_alias_source(const peg::Node &query) const { return row_alias_source_ == &query; }
protected:
  int process_values_function(ObRawExpr *&expr) override;
  virtual int mock_values_column_ref(const ObColumnRefRawExpr *column_ref) override;
  virtual int resolve_order_item(const peg::Node &sort_node, OrderItem &order_item) override;
  virtual int resolve_column_ref_expr(const ObQualifiedName &q_name, ObRawExpr *&real_ref_expr) override;
private:
  friend struct binding::BoundExpressions;
  int expose_insert_source_column(ObRawExpr &source, ObRawExpr *&expr);
  int resolve_insert_clause(const peg::Node &query);
  int resolve_insert_field(const peg::Node &query, binding::CatalogReader &catalog,
                           binding::StatementBinding &bound, TableItem *&table_item);
  int resolve_insert_values(rust::Slice<const peg::Node> rows, bool columns_explicit,
                            ObInsertTableInfo &table_info);
  int prepare_insert_rows(int64_t row_count, ObInsertTableInfo &table_info);
  int lower_bound_insert_rows(const binding::StatementBinding &bound, const binding::CatalogReader &catalog);
  int materialize_insert_value(ObRawExpr *expr, const ObColumnRefRawExpr &column,
                               ObInsertTableInfo &table_info, common::ObArray<ObRawExpr *> &row);
  int resolve_generated_partition_defaults(ObInsertTableInfo &table_info);
  int build_row_for_empty_brackets(common::ObArray<ObRawExpr *> &value_row,
                                   ObInsertTableInfo &table_info);
  int resolve_insert_assign(rust::Slice<const peg::Node> assignments,
                            const binding::StatementBinding &bound, const binding::CatalogReader &catalog);
  int resolve_bound_insert_assignments(const binding::StatementBinding &bound,
                                       const rust::Vec<binding::AssignmentBinding> &assignments,
                                       const binding::Diagnostic &diagnostic,
                                       const binding::CatalogReader &catalog,
                                       common::ObIArray<ObTableAssignment> &tables_assign, ObStmtScope scope,
                                       const binding::StatementBinding &write_target,
                                       const common::ObIArray<ObRawExpr *> *source_columns = nullptr);
  int fill_insert_stmt_default_value();
  int check_and_fill_default_value(int64_t col_index, const ColumnItem *column);
  int check_and_build_default_expr(const ColumnItem *column, ObRawExpr* &expr);
  int fill_default_value_for_empty_brackets();
  int set_insert_columns();
  int set_insert_values();
  int replace_auto_increment_values();
  int replace_column_ref(common::ObArray<ObRawExpr *> &value_row, ObRawExpr *&expr);
  int set();
  int resolve_source(const peg::Node &query, TableItem *table_item,
                     const binding::StatementBinding &bound, const binding::CatalogReader &catalog,
                     binding::InsertSelectUpdate &update);
  int resolve_insert_update_assignment(rust::Slice<const peg::Node> assignments, ObInsertTableInfo &table_info,
                                       const binding::StatementBinding &bound,
                                       const binding::CatalogReader &catalog,
                                       const binding::InsertSelectUpdate &source_update);
  int replace_column_to_default(ObRawExpr *&origin);
  int resolve_insert_constraint();
  int check_view_insertable();
  int check_insert_select_field(ObInsertStmt &insert_stmt,
                                ObSelectStmt &select_stmt);

  int replace_column_with_mock_column(ObColumnRefRawExpr *gen_col,
                                      ObColumnRefRawExpr *value_desc);

  ObSelectResolver *&get_sub_select_resolver() {
    return sub_select_resolver_;
  }
  int add_column_conv_for_diagnosis(ObInsertStmt *insert_stmt,
                                    ObSelectStmt *select_stmt,
                                    TableItem* table_item);
  DISALLOW_COPY_AND_ASSIGN(ObInsertResolver);
private:
  int64_t row_count_;
  ObSelectResolver *sub_select_resolver_;
  bool autoinc_col_added_;
  const peg::Node *row_alias_source_;
};
}  // namespace sql
}  // namespace oceanbase
#endif /* OCEANBASE_SQL_RESOLVER_DML_OB_INSERT_RESOLVER_H_ */
