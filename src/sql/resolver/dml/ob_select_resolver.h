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

#ifndef _OB_SELECT_RESOLVER_H
#define _OB_SELECT_RESOLVER_H
#include "sql/syntax.h"
#include "sql/resolver/dml/ob_select_stmt.h"
#include "sql/resolver/dml/ob_dml_resolver.h"
#include "sql/resolver/dml/ob_standard_group_checker.h"
#include "sql/rewrite/ob_stmt_comparer.h"
#include "lib/utility/ob_smart_call.h"

# define SYNTHETIC_FIELD_NAME "Name_exp_"

namespace oceanbase
{
namespace sql
{
struct ObExternalFileFormat;
namespace binding {
class CatalogReader;
struct StatementBinding;
struct DerivedBinding;
struct BoundExpressions;
struct OuterScope;
struct CteScope;
struct CteDeclaration;
struct InsertSelectUpdate;
struct FileOutputBinding;
}

// Provide an interface class for parsing various subqueries, including where subqueries, union subqueries, view subqueries, generated table subqueries
// The purpose of this is to hide some details of subquery parsing, without passing the entire dml resolver structure to the subquery parsing function
// Avoid seeing too many properties during the call, reduce coupling
class ObChildStmtResolver
{
public:
  ObChildStmtResolver()
    : parent_aggr_level_(-1) {}
  virtual int resolve_child_stmt(const peg::Node &parse_tree) = 0;
  virtual int add_parent_cte_table_item(TableItem *table_item) = 0;
  virtual ObSelectStmt *get_child_stmt() = 0;
  void set_parent_aggr_level(int64_t parent_aggr_level) { parent_aggr_level_ = parent_aggr_level; }
protected:
  // When this level does not decrement by 1, it means that the child stmt is a subquery located within an aggregate function
  // Note that at this point, the aggregate function has not been pushed up, this level is not the final level of the aggregate function
  int64_t parent_aggr_level_;
};

class ObSelectResolver: public ObDMLResolver, public ObChildStmtResolver
{
public:
  explicit ObSelectResolver(ObResolverParams &params);
  virtual ~ObSelectResolver();

  virtual int resolve(const peg::Node &parse_tree);
  int resolve(const peg::Node &parse_tree, binding::InsertSelectUpdate *insert_update);
  ObSelectStmt *get_select_stmt();
  void set_calc_found_rows(bool found_rows) { has_calc_found_rows_ = found_rows; }
  void set_has_top_limit(bool has_top_limit) {has_top_limit_ = has_top_limit; }
  virtual int resolve_child_stmt(const peg::Node &parse_tree)
  { return SMART_CALL(resolve(parse_tree)); }
  virtual ObSelectStmt *get_child_stmt() { return get_select_stmt(); }
  virtual bool is_select_resolver() const { return true; }
  inline bool can_produce_aggr() const
  { return T_FIELD_LIST_SCOPE == current_scope_ ||
           T_HAVING_SCOPE == current_scope_ ||
           T_ORDER_SCOPE == current_scope_ ||
           T_NAMED_WINDOWS_SCOPE == current_scope_; }
  int add_aggr_expr(ObAggFunRawExpr *&final_aggr_expr);
  int add_unsettled_column(ObRawExpr *column_expr);
  void set_in_set_query(bool in_set_query) { in_set_query_ = in_set_query; }
  bool is_in_set_query() const { return in_set_query_; }
  void set_is_sub_stmt(bool in_subquery) { is_sub_stmt_ = in_subquery; }
  bool is_substmt() const { return is_sub_stmt_; }
  void set_in_exists_subquery(bool in_exists_subquery) { in_exists_subquery_ = in_exists_subquery; }
  bool is_in_exists_subquery() const { return in_exists_subquery_; }
  virtual int resolve_column_ref_expr(const ObQualifiedName &q_name, ObRawExpr *&real_ref_expr);
  void set_is_left_child(const bool is_left_child) { is_left_child_ = is_left_child; }
  void set_having_has_self_column() { having_has_self_column_ = true; }
  bool has_having_self_column() const { return having_has_self_column_; }
  void assign_grouping() { has_grouping_ = true; }
  void reassign_grouping() { has_grouping_ = false; }
  inline bool has_grouping() const { return has_grouping_; };
  void set_has_group_by_clause() { has_group_by_clause_ = true; }
  inline bool has_group_by_clause() const { return has_group_by_clause_; };
  static int validate_recursive_cte_reference(const ObSelectStmt &stmt);
  int check_auto_gen_column_names();

  void set_is_top_stmt(bool is_top_stmt) { is_top_stmt_ = is_top_stmt; }
  bool is_top_stmt() const { return is_top_stmt_; }
  void set_has_resolved_field_list(bool has_resolved_field_list) { has_resolved_field_list_ = has_resolved_field_list; }
  bool has_resolved_field_list() const { return has_resolved_field_list_; }
  // function members
  TO_STRING_KV(K_(has_calc_found_rows),
               K_(has_top_limit),
               K_(in_set_query),
               K_(is_sub_stmt),
               K_(is_top_stmt),
               K_(has_resolved_field_list));

protected:
  int resolve_set_query(const peg::Node &parse_node);
  int do_resolve_set_query_in_recursive_cte(const peg::Node &parse_tree);
  int do_resolve_set_query_in_normal(const peg::Node &parse_tree);
  int resolve_set_query_hint();
  virtual int do_resolve_set_query(const peg::Node &parse_tree,
                                   ObSelectStmt *&child_stmt,
                                   const bool is_left_child = false);
  int set_stmt_set_type(ObSelectStmt *select_stmt, peg::SetOperator operation);
  int check_recursive_cte_limited();
  int resolve_normal_query(const peg::Node &parse_node);
  int try_bind_query(const peg::Node &parse_tree, bool &handled, binding::InsertSelectUpdate *insert_update);
  int lower_bound_query(const binding::StatementBinding &result,
                        const binding::CatalogReader &catalog,
                        bool insert_source, const binding::OuterScope *outer = nullptr,
                        const binding::CteScope *ctes = nullptr,
                        const binding::CteDeclaration *cte = nullptr,
                        binding::InsertSelectUpdate *insert_update = nullptr);
  int lower_bound_set(const binding::StatementBinding &bound,
                      const binding::CatalogReader &catalog,
                      const binding::OuterScope *outer,
                      const binding::CteScope *ctes, const binding::CteDeclaration *cte);
  int lower_bound_values(binding::BoundExpressions &expressions);
  int lower_bound_output_target(const binding::StatementBinding &bound);
  int lower_bound_query_relation(const binding::DerivedBinding &bound,
                                 const binding::CatalogReader &catalog,
                                 const binding::OuterScope *outer,
                                 const binding::CteScope *ctes,
                                 const ObString *cte_name, ObSelectStmt *&query);
  friend struct binding::BoundExpressions;
  virtual int check_special_join_table(const TableItem &join_table, bool is_left_child, peg::JoinKind join_type) override;
  int add_parent_cte_table_item(TableItem *table_item);
  int resolve_from_clause(rust::Slice<const peg::Node> sources);
  int resolve_field_list(rust::Slice<const peg::Node> projections);
  int resolve_star(const peg::Node &node);
  int resolve_group_clause(const peg::Node *node);
  int resolve_groupby_node(const peg::Node *group_node,
                           const peg::Node *group_sort_node,
                           common::ObIArray<ObRawExpr*> &groupby_exprs,
                           common::ObIArray<ObRawExpr*> &rollup_exprs,
                           common::ObIArray<OrderItem> &order_items,
                           bool &has_explicit_dir,
                           bool is_groupby_expr,
                           int group_expr_level);
  int resolve_group_by_sql_expr(const peg::Node *group_node,
                                const peg::Node *group_sort_node,
                                common::ObIArray<ObRawExpr*> &groupby_exprs,
                                common::ObIArray<ObRawExpr*> &rollup_exprs,
                                common::ObIArray<OrderItem> &order_items,
                                ObSelectStmt *select_stmt,
                                bool &has_explicit_dir,
                                bool is_groupby_expr);
  int resolve_group_by_list(const peg::Node *node,
                            common::ObIArray<ObRawExpr*> &groupby_exprs,
                            common::ObIArray<ObRawExpr*> &rollup_exprs,
                            common::ObIArray<OrderItem> &order_items,
                            bool &has_explicit_dir);
  int resolve_for_update_clause(const peg::Node *node);
  int set_for_update_mysql(ObSelectStmt &stmt, const int64_t wait_us, bool skip_locked);
  int set_for_update_recursive(ObSelectStmt &stmt,
                               const int64_t wait_us,
                               bool skip_locked,
                               ObColumnRefRawExpr *col = NULL);
  int resolve_for_update_clause_mysql(const peg::Node &node);
  int resolve_all_fake_cte_table_columns(const TableItem &table_item, common::ObIArray<ColumnItem> *column_items);

  int check_unsupported_operation_in_recursive_branch();
  int check_recursive_cte_usage(const ObSelectStmt &select_stmt);

  //resolve select into
  int resolve_into_clause(const peg::Node &query);
  // resolve_star related functions
  int resolve_star_for_table_groups();
  int find_joined_table_group_for_table(const uint64_t table_id, int64_t &jt_idx);
  int find_select_columns_for_join_group(const int64_t jt_idx, common::ObArray<SelectItem> *sorted_select_items);
  int find_select_columns_for_joined_table_recursive(const JoinedTable *jt,
                                                     common::ObIArray<SelectItem> *sorted_select_items);
  int coalesce_select_columns_for_joined_table(const common::ObIArray<SelectItem> *left,
                                               const common::ObIArray<SelectItem> *right,
                                               const ObJoinType type,
                                               const common::ObIArray<common::ObString> &using_columns,
                                               common::ObIArray<SelectItem> *coalesced_columns);
  int expand_target_list(const TableItem &table_item, common::ObIArray<SelectItem> &target_list);
  int recursive_find_coalesce_expr(const JoinedTable *&joined_table,
                                   const common::ObString &cname,
                                   ObRawExpr *&coalesce_expr);
  int resolve_having_clause(const peg::Node *node);
  int resolve_named_windows_clause(rust::Slice<const peg::Node> windows);
  int check_correlated_column_ref(const ObSelectStmt &select_stmt, ObRawExpr *expr, bool &correalted_query);
  virtual int resolve_order_item(const peg::Node &sort_node, OrderItem &order_item);
  virtual int resolve_order_item_by_pos(int64_t pos, OrderItem &order_item, ObSelectStmt *select_stmt);
  virtual int resolve_aggr_exprs(ObRawExpr *&expr, common::ObIArray<ObAggFunRawExpr*> &aggr_exprs,
                                 const bool need_analyze = true);
  virtual int resolve_win_func_exprs(ObRawExpr *&expr, common::ObIArray<ObWinFunRawExpr*> &win_exprs);
  int resolve_column_ref_in_all_namespace(const ObQualifiedName &q_name, ObRawExpr *&real_ref_expr);
  /**
   * resolve column real ref expr, search order: alias name first, followed by table column
   * @param q_name, column name
   * @param real_ref_expr, column real ref expr
   */
  int resolve_column_ref_alias_first(const ObQualifiedName &q_name, ObRawExpr *&real_ref_expr);
  int resolve_column_ref_table_first(const ObQualifiedName& q_name, ObRawExpr*& real_ref_expr, bool need_further_match_alias = true);
  int resolve_column_ref_for_having(const ObQualifiedName &q_name, ObRawExpr *&real_ref_expr);
  int resolve_table_column_ref(const ObQualifiedName &q_name, ObRawExpr *&real_ref_expr);
  int resolve_alias_column_ref(const ObQualifiedName &q_name, ObRawExpr *&real_ref_expr);
  int resolve_column_ref_in_group_by(const ObQualifiedName &q_name, ObRawExpr *&real_ref_expr);
public:
  int resolve_all_function_table_columns(const TableItem &table_item, ObIArray<ColumnItem> *column_items);
  int resolve_all_json_table_columns(const TableItem &table_item, ObIArray<ColumnItem> *column_items);
  int resolve_all_generated_table_columns(const TableItem &table_item, common::ObIArray<ColumnItem> *column_items);
protected:
  virtual int set_select_item(SelectItem &select_item, bool is_auto_gen);
  int resolve_query_options(rust::Slice<const peg::Node> options);
  virtual int resolve_subquery_info(const common::ObIArray<ObSubQueryInfo> &subquery_info);
  virtual int resolve_column_ref_for_subquery(const ObQualifiedName &q_name, ObRawExpr *&real_ref_expr);
  int check_column_ref_in_group_by_or_field_list(const ObRawExpr *column_ref) const;
  int wrap_alias_column_ref(const ObQualifiedName &q_name, ObRawExpr *&real_ref_expr);
  virtual int check_in_sysview(bool &in_sysview) const override;
  int check_group_by();
  int check_grouping_columns();
  int check_grouping_columns(ObSelectStmt &stmt, ObRawExpr *&expr);
  int check_window_exprs();
  int check_udt_set_query();
  int check_win_func_arg_valid(ObSelectStmt *select_stmt,
                               const ObItemType func_type,
                               common::ObIArray<ObRawExpr *> &arg_exp_arr,
                               common::ObIArray<ObRawExpr *> &partition_exp_arr);
  int check_query_is_recursive_union(const peg::Node &parse_tree, bool &recursive_union);
  int do_check_node_in_cte_recursive_union(const peg::Node* node, bool &recursive_union);
  int check_set_child_stmt_pullup(const ObSelectStmt &child_stmt, bool &enable_pullup);
  int append_set_branch(ObSelectStmt &statement, ObSelectStmt &child, bool pull_up);
  int check_set_child_into_pullup(ObSelectStmt &select_stmt, ObSelectStmt &child_stmt, bool is_first_child);
private:
  int lower_bound_file_output(const binding::FileOutputBinding &output, ObSelectIntoItem &into_item);
  int resolve_file_output(const peg::FileOutputDefinition &output, ObSelectIntoItem &into_item);
  int resolve_output_literal(const peg::Node &node, common::ObObj &value);
  int resolve_output_fields(rust::Slice<const peg::Node> fields, ObSelectIntoItem &into_item);
  int resolve_output_file_options(rust::Slice<const peg::Node> options, ObSelectIntoItem &into_item);
  int resolve_output_format(rust::Slice<const peg::Node> options, ObSelectIntoItem &into_item);
  int resolve_output_format_option(const peg::Node &node, ObExternalFileFormat &format);
  int resolve_output_format_string(const peg::Node &node, common::ObCharsetType charset,
                                   common::ObString &value);

  int get_refindex_from_named_windows(const peg::Node &reference,
                                      rust::Slice<const peg::Node> windows,
                                      int64_t& ref_idx);
  int check_ntile_compatiable_with_mysql(ObWinFunRawExpr *win_expr);
  int check_ntile_validity(const ObRawExpr *expr,
                           bool &is_valid);
  int check_ntile_validity(const ObSelectStmt *expr,
                           bool &is_valid);
  int check_orderby_type_validity(ObWinFunRawExpr *win_expr);
  int check_duplicated_name_window(ObString &name,
                                   const ObIArray<ObString> &resolved_name_list);
  int can_find_group_column(ObRawExpr *&col_expr,
                            const common::ObIArray<ObRawExpr*> &exprs,
                            bool &can_find,
                            ObStmtCompareContext *check_context = NULL);
  int check_subquery_return_one_column(const ObRawExpr &expr, bool is_exists_param = false);

  int mark_nested_aggr_if_required(const ObIArray<ObAggFunRawExpr*> &aggr_exprs);

  int recursive_check_grouping_columns(ObSelectStmt *stmt, ObRawExpr *expr, bool is_in_aggr_expr);

  int is_need_check_col_dup(const ObRawExpr *expr, bool &need_check);

  int resolve_shared_order_item(OrderItem &order_item, ObSelectStmt *select_stmt);
  int recursive_check_auto_gen_column_names(ObSelectStmt *select_stmt, bool in_outer_stmt);
  int recursive_update_column_name(ObSelectStmt *select_stmt, ObRawExpr *expr);
  
  int add_alias_from_dot_notation(ObRawExpr *sel_expr, SelectItem& select_item);

  int check_and_mark_aggr_in_having_scope(ObSelectStmt *select_stmt);
  int mark_aggr_in_order_by_scope(ObSelectStmt *select_stmt);
  int check_aggr_in_select_scope(ObSelectStmt *select_stmt);
  int mark_aggr_in_select_scope(ObSelectStmt *select_stmt);
  
  int try_resolve_values_table_from_union(const peg::Node &parse_node, bool &resolve_happened);
  int check_union_to_values_table_valid(const peg::Node &parse_node,
                                        const ObSelectStmt &select_stmt,
                                        ObIArray<const peg::Node *> &leaf_nodes,
                                        bool &is_valid);
  int check_union_leaf_to_values_table_valid(const peg::Node &parse_node, bool &is_valid);
  int resolve_values_table_from_union(const ObIArray<const peg::Node *> &leaf_nodes,
                                      ObValuesTableDef *&table_def);
protected:
  // data members
  bool has_calc_found_rows_;
  bool has_top_limit_;
  // Used to identify whether the current query is the left or right branch of a set query (UNION/INTERSECT/EXCEPT)
  bool in_set_query_;
  // Used to indicate whether the current query is a subquery.
  bool is_sub_stmt_;
  // query is subquery in exists
  bool in_exists_subquery_;
  ObStandardGroupChecker standard_group_checker_;
  bool is_left_child_;
  uint64_t auto_name_id_;
  // denote having exists ref columns that belongs to current stmt
  bool having_has_self_column_;
  bool has_grouping_;
  // Used to identify whether the current query has a group by clause
  bool has_group_by_clause_;
  bool has_nested_aggr_;
  // Is the current query the outermost select, only used for star expansion
  bool is_top_stmt_;
  // Whether the field list of the current query is parsed successfully, used for column schema persistence when force view parsing fails
  bool has_resolved_field_list_;
private:
  // disallow copy
  DISALLOW_COPY_AND_ASSIGN(ObSelectResolver);
};



} // end namespace sql
} // end namespace oceanbase

#endif /* _OB_SELECT_RESOLVER_H */
