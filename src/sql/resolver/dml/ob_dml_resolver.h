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

#ifndef OCEANBASE_SQL_RESOLVER_DML_OB_DML_RESOLVER_H_
#define OCEANBASE_SQL_RESOLVER_DML_OB_DML_RESOLVER_H_
#include "sql/resolver/dml/ob_dml_stmt.h"
#include "sql/resolver/dml/ob_column_namespace_checker.h"
#include "sql/resolver/ob_stmt_resolver.h"
#include "rust/sql_parser.h"
#include "sql/resolver/expr/ob_raw_expr_resolver_impl.h"
#include "sql/resolver/expr/ob_raw_expr_util.h"
#include "sql/resolver/dml/ob_select_stmt.h"
#include "sql/resolver/expr/ob_shared_expr_resolver.h"
namespace oceanbase
{
namespace sql
{
class ObEqualAnalysis;
class ObChildStmtResolver;
class ObDelUpdStmt;
class ObSelectResolver;
class ObInsertResolver;
namespace binding {
class CatalogReader;
struct StoredExpressionContext;
struct StatementBinding;
struct TableBinding;
struct TableIndexHint;
struct AccessPathHint;
struct SamplingBinding;
struct ApproximateSortBinding;
struct VectorQueryOptionsBinding;
struct ValuesTableBinding;
struct UnnestSourceBinding;
struct JsonTableColumnBinding;
struct JsonTableSourceBinding;
struct BoundExpressions;
struct DerivedBinding;
struct OuterScope;
struct CteScope;
}

static char *str_to_lower(char *pszBuf, int64_t length);
/*
 * ResolverJoinInfo is used to store temporary join information that would only be used in resolver.
 */
struct ResolverJoinInfo {
  uint64_t table_id_;
  // using columns in joined tables (moved from joined table)
  common::ObSEArray<common::ObString, 1, common::ModulePageAllocator, true> using_columns_;
  // coalesce_exprs in joined tables (moved from joined table)
  common::ObSEArray<ObRawExpr *, 1, common::ModulePageAllocator, true> coalesce_expr_;

  ResolverJoinInfo() :
    table_id_(common::OB_INVALID_ID),
    using_columns_(),
    coalesce_expr_()
  {}

  ResolverJoinInfo(int64_t table_id) :
    table_id_(table_id),
    using_columns_(),
    coalesce_expr_()
  {}

  int assign(const ResolverJoinInfo &other);

  TO_STRING_KV(K_(table_id),
               K_(using_columns),
               K_(coalesce_expr));
};

struct ObDmlJtColDef
{
  ObDmlJtColDef()
    : col_base_info_(),
      table_id_(common::OB_INVALID_ID),
      regular_cols_(),
      nested_cols_(),
      error_expr_(nullptr),
      empty_expr_(nullptr) {}

  ObJtColBaseInfo col_base_info_;
  int64_t table_id_;
  common::ObSEArray<ObDmlJtColDef*, 4, common::ModulePageAllocator, true> regular_cols_;
  common::ObSEArray<ObDmlJtColDef*, 4, common::ModulePageAllocator, true> nested_cols_;
  ObRawExpr* error_expr_;
  ObRawExpr* empty_expr_;
  TO_STRING_KV(K_(col_base_info));
};

class ObDMLResolver : public ObStmtResolver
{
  class ObCteResolverCtx
  {
    friend class ObSelectResolver;
    friend class ObDMLResolver;
  public:
    ObCteResolverCtx():
      left_select_stmt_(NULL),
      is_with_clause_resolver_(false),
      current_cte_table_name_(""),
      is_recursive_cte_(false),
      is_cte_subquery_(false),
      cte_resolve_level_(0),
      cte_branch_count_(0),
      is_set_left_resolver_(false),
      is_set_all_(true),
      has_cte_param_list_(false),
      has_recursive_word_(false)
    {

    }
    virtual ~ObCteResolverCtx()
    {

    }
    inline void set_is_with_resolver(bool is_with_resolver) { is_with_clause_resolver_ = is_with_resolver; }
    inline void set_current_cte_table_name(const ObString& table_name) { current_cte_table_name_ = table_name; }
    inline ObString& get_current_cte_table_name() { return current_cte_table_name_; }
    inline bool is_with_resolver() const { return is_with_clause_resolver_; }
    inline void set_recursive(bool recursive) { is_recursive_cte_ = recursive; }
    inline void set_in_subquery() { is_cte_subquery_ = true; }
    inline bool is_in_subquery() { return cte_resolve_level_ >=2; }
    inline void reset_subquery_level() { cte_resolve_level_ = 0; }
    inline bool is_recursive() const { return is_recursive_cte_; }
    inline void set_left_select_stmt(ObSelectStmt* left_stmt) { left_select_stmt_ = left_stmt; }
    inline void set_set_all(bool all) { is_set_all_ = all; }
    inline bool invalid_recursive_union() { return  (nullptr != left_select_stmt_ && !is_set_all_); }
    inline bool more_than_two_branch() { return cte_branch_count_ >= 2; }
    inline void reset_branch_count() { cte_branch_count_ = 0; }
    inline void set_recursive_left_branch() { is_set_left_resolver_ = true; cte_branch_count_ ++; }
    inline void set_recursive_right_branch(ObSelectStmt* left_stmt, bool all) {
      is_set_left_resolver_ = false;
      cte_branch_count_ ++;
      left_select_stmt_ = left_stmt;
      is_set_all_ = all;
    }
    inline void set_has_param_list(bool has) { has_cte_param_list_ = has; }
    inline bool check_has_param_list() const { return has_cte_param_list_; }
    inline void set_has_recursive_word(bool has) { has_recursive_word_ = has; }
    inline bool check_has_recursive_word() const { return has_recursive_word_; }
    int assign(ObCteResolverCtx &cte_ctx) {
      left_select_stmt_ = cte_ctx.left_select_stmt_;
      is_with_clause_resolver_ = cte_ctx.is_with_clause_resolver_;
      current_cte_table_name_ = cte_ctx.current_cte_table_name_;
      is_recursive_cte_ = cte_ctx.is_recursive_cte_;
      is_cte_subquery_ = cte_ctx.is_cte_subquery_;
      cte_resolve_level_ = cte_ctx.cte_resolve_level_;
      cte_branch_count_ = cte_ctx.cte_branch_count_;
      is_set_left_resolver_ = cte_ctx.is_set_left_resolver_;
      is_set_all_ = cte_ctx.is_set_all_;
      has_cte_param_list_ = cte_ctx.has_cte_param_list_;
      has_recursive_word_ = cte_ctx.has_recursive_word_;
      return cte_col_names_.assign(cte_ctx.cte_col_names_);
    }
    TO_STRING_KV(K_(is_with_clause_resolver),
                 K_(current_cte_table_name),
                 K_(is_recursive_cte),
                 K_(is_cte_subquery),
                 K_(cte_resolve_level),
                 K_(cte_col_names),
                 K_(has_cte_param_list),
                 K_(has_recursive_word));
  private:
    ObSelectStmt* left_select_stmt_;
    bool is_with_clause_resolver_;
    ObString current_cte_table_name_;
    bool is_recursive_cte_;
    bool is_cte_subquery_;
    int64_t cte_resolve_level_;
    int64_t cte_branch_count_;
    common::ObArray<ObString> cte_col_names_;
    bool is_set_left_resolver_;
    bool is_set_all_;
    bool has_cte_param_list_;
    bool has_recursive_word_;
  };
public:
  explicit ObDMLResolver(ObResolverParams &params);
  virtual ~ObDMLResolver();
  friend class ObDefaultValueUtils;
  inline void set_current_level(int32_t level) { current_level_ = level; }
  inline int32_t get_current_level() const { return current_level_; }
  inline void set_current_view_level(int32_t level) { current_view_level_ = level; }
  inline int32_t get_current_view_level() const { return current_view_level_; }
  inline void set_view_ref_id(uint64_t ref_id) { view_ref_id_ = ref_id; }
  inline uint64_t get_view_ref_id() const { return view_ref_id_; }
  inline ObStmtScope get_current_scope() const { return current_scope_; }
  inline void set_parent_namespace_resolver(ObDMLResolver *parent_namespace_resolver)
  { parent_namespace_resolver_ = parent_namespace_resolver; }
  inline ObDMLResolver *get_parent_namespace_resolver() { return parent_namespace_resolver_; }
  inline ObColumnNamespaceChecker& get_column_namespace_checker() { return column_namespace_checker_; }
  virtual int resolve_column_ref_for_subquery(const ObQualifiedName &q_name, ObRawExpr *&real_ref_expr);
  int resolve_generated_column_expr(const common::ObString &expr_str,
                                    const TableItem &table_item,
                                    const share::schema::ObColumnSchemaV2 *column_schema,
                                    const ObColumnRefRawExpr &column,
                                    ObRawExpr *&ref_expr,
                                    const bool used_for_generated_column = true,
                                    ObDMLStmt *stmt = NULL);
  virtual int resolve_generated_query(const peg::Node &query, const peg::Node &table_node,
                              TableItem *&table_item);
  int resolve_hybrid_search_item(const peg::Node &table_node, TableItem *&table_item);
  int do_resolve_generate_table(const peg::Node &query, const peg::Node &table_node,
                                ObChildStmtResolver &child_resolver,
                                TableItem *&table_item);
  int extract_var_init_exprs(ObSelectStmt *ref_query, common::ObIArray<ObRawExpr*> &assign_exprs);
  int resolve_generate_table_item(ObSelectStmt *ref_query, const ObString &alias_name,
                                  TableItem *&tbl_item, uint64_t bound_id = OB_INVALID_ID);
  int resolve_joined_table(const peg::Node &parse_node, JoinedTable *&joined_table);
  int resolve_joined_table_item(const peg::Node &parse_node, JoinedTable *&joined_table);
  int resolve_function_table_item(const peg::Node &table_node,
                                  TableItem *&table_item);
  int resolve_unnest_table(const peg::Node &table_node, TableItem *&table_item);
  int create_unnest_table(TableItem *&table_item, common::ObString table_name, uint64_t table_id);
  int add_unnest_column(TableItem &table_item, common::ObString column_name);
  int resolve_json_table_item(const peg::Node &table_node,
                              TableItem *&table_item);


  int resolve_using_columns(rust::Slice<const peg::Node> columns, common::ObIArray<common::ObString> &column_names);
  int resolve_natural_join_columns(const JoinedTable &joined_table);
  int collect_table_column_names(const TableItem &table_item, common::ObIArray<common::ObString> &column_names);
  int transfer_using_to_on_expr(JoinedTable *&joined_table);
  int resolve_table_column_expr(const ObQualifiedName &q_name, ObRawExpr *&real_ref_expr);
  int resolve_join_table_column_item(const JoinedTable &joined_table,
                                     const common::ObString &column_name,
                                     ObRawExpr *&real_ref_expr);
  int resolve_str_const(const peg::Node &parse_tree, ObString& path_str);
  int resolve_single_table_column_item(const TableItem &table_item,
                                       const common::ObString &column_name,
                                       bool include_hidden,
                                       ColumnItem *&col_item);
  int get_target_column_list(ObSEArray<ColumnItem, 4> &target_list, ObString &tab_name, bool all_tab,
                            bool &tab_has_alias, TableItem *&tab_item, bool is_col = false);
  virtual int check_special_join_table(const TableItem &join_table, bool is_left_child, peg::JoinKind join_type);
  /**
   * Allocate memory for a `JoinedTable`
   * @param joined_table new `JoinedTable`
   */
  int alloc_joined_table_item(JoinedTable *&joined_table);


  int resolve_table_partition_expr(const TableItem &table_item, const share::schema::ObTableSchema &table_schema);
  int resolve_fk_table_partition_expr(const TableItem &table_item, const ObTableSchema &table_schema);

  int resolve_foreign_key_constraint(const TableItem *table_item);

  // map parent key column name to foreign key column name
  int map_to_fk_column_name(const ObTableSchema &child_table_schema,
                            const ObTableSchema &parent_table_schema,
                            const ObForeignKeyInfo &fk_info,
                            const ObString &pk_col_name,
                            ObString &fk_col_name);
  int resolve_columns_for_fk_partition_expr(ObRawExpr *&expr,
                                            ObIArray<ObQualifiedName> &columns,
                                            const TableItem &table_item, // table_item of dml table(child_table)
                                            const ObTableSchema &parent_table_schema,
                                            const ObForeignKeyInfo *fk_info);
  virtual int resolve_column_ref_expr(const ObQualifiedName &q_name, ObRawExpr *&real_ref_expr);
  int resolve_sql_expr(const peg::Node &node, ObRawExpr *&expr,
                       ObArray<ObQualifiedName> *input_columns = NULL);
  int resolve_partition_expr(const TableItem &table_item,
                             const share::schema::ObTableSchema &table_schema,
                             const share::schema::ObPartitionFuncType part_type,
                             const common::ObString &part_str,
                             ObRawExpr *&expr,
                             bool for_fk = false,
                             const ObForeignKeyInfo *fk_info = nullptr);
  static int resolve_special_expr_static(const ObTableSchema *table_schema,
                                         const ObSQLSessionInfo &session_info,
                                         ObRawExprFactory &expr_factory,
                                         ObRawExpr *&expr,
                                         bool& has_default,
                                         const ObResolverUtils::PureFunctionCheckStatus
                                               check_status);

  void set_query_ref_exec_params(ObIArray<ObExecParamRawExpr*> *query_ref_exec_params)
  {
    query_ref_exec_params_ = query_ref_exec_params;
  }
  ObIArray<ObExecParamRawExpr*> *get_query_ref_exec_params() { return query_ref_exec_params_; }
  int build_heap_table_hidden_pk_expr(ObRawExpr *&expr, const ObColumnRefRawExpr *ref_expr);
  static int copy_schema_expr(ObRawExprFactory &factory,
                              ObRawExpr *expr,
                              ObRawExpr *&new_expr);


  ObDMLStmt *get_stmt();
  void set_upper_insert_resolver(ObInsertResolver *insert_resolver) {
    upper_insert_resolver_ = insert_resolver; }
  int estimate_values_table_stats(ObValuesTableDef &table_def);
protected:
  int generate_pl_data_type(ObRawExpr *expr, pl::ObPLDataType &pl_data_type);
  int resolve_into_variables(rust::Slice<const peg::Node> variables,
                             ObIArray<ObString> &user_vars,
                             ObIArray<ObRawExpr*> &pl_vars,
                             ObSelectStmt *select_stmt);
  int apply_into_variable_casts(ObSelectStmt &select_stmt);
  int resolve_sys_vars(common::ObArray<ObVarInfo> &sys_vars);
  int check_expr_param(const ObRawExpr &expr);
  int check_col_param_on_expr(ObRawExpr *expr);
  int resolve_columns_field_list_first(ObRawExpr *&expr, ObArray<ObQualifiedName> &columns, ObSelectStmt* sel_stmt);
  int replace_col_ref_prefix(ObQualifiedName &col_ref, uint64_t idx, ObQualifiedName &q_name, bool &try_success);
  int replace_col_ref_prefix(ObQualifiedName &q_name);
  int resolve_columns(ObRawExpr *&expr, common::ObArray<ObQualifiedName> &columns);
  int try_resolve_external_symbol(ObQualifiedName &q_name,
                                  ObIArray<ObQualifiedName> &columns,
                                  ObIArray<ObRawExpr*> &real_exprs,
                                  ObRawExpr *&real_ref_expr,
                                  bool &is_external);
  int try_resolve_sql_symbol(ObQualifiedName &q_name,
                             ObIArray<ObQualifiedName> &columns,
                             ObIArray<ObRawExpr*> &real_exprs,
                             ObRawExpr *&real_ref_expr,
                             bool keey_ret = false);
  int resolve_qualified_identifier(ObQualifiedName &q_name,
                                   ObIArray<ObQualifiedName> &columns,
                                   ObIArray<ObRawExpr*> &real_exprs,
                                   ObRawExpr *&real_ref_expr);
  int resolve_basic_column_ref(const ObQualifiedName &q_name, ObRawExpr *&real_ref_expr);
  int resolve_basic_column_item(const TableItem &table_item,
                                const common::ObString &column_name,
                                bool include_hidden,
                                ColumnItem *&col_item,
                                ObDMLStmt *stmt = NULL);
  int adjust_values_desc_position(ObInsertTableInfo& table_info,
                                  ObIArray<int64_t> &value_idxs);
public:
  virtual int resolve_table(const peg::Node &parse_tree, TableItem *&table_item);
  int lower_stored_column(const TableItem &table, const share::schema::ObColumnSchemaV2 &column,
                          ObDMLStmt &stmt, ObRawExpr *&expr);
  int lower_derived_column(const TableItem &table, uint64_t ordinal, ObRawExpr *&expr);
  int lower_bound_query_relation(const binding::DerivedBinding &bound,
                                 const binding::CatalogReader &catalog,
                                 const binding::OuterScope *outer,
                                 const binding::CteScope *ctes,
                                 const ObString *cte_name, ObSelectStmt *&query, bool lateral = false);
  int lower_bound_common_tables(const binding::StatementBinding &result, const binding::CatalogReader &catalog,
                                const binding::OuterScope *outer, const binding::CteScope &local_ctes,
                                ObDMLStmt &stmt);
  int lower_bound_values_table(const binding::ValuesTableBinding &source, binding::BoundExpressions &expressions,
                               uint64_t table_id, TableItem *&item);
  int lower_bound_generator(const ObString &alias, const ObString &name, ObRawExpr &argument,
                            uint64_t table_id, TableItem *&item);
  int lower_bound_unnest(const binding::UnnestSourceBinding &source, const ObString &table_name,
                         uint64_t table_id, binding::BoundExpressions &expressions, TableItem *&item);
  int lower_bound_json_table(const binding::JsonTableSourceBinding &source, const ObString &alias,
                             uint64_t table_id, binding::BoundExpressions &expressions, TableItem *&item);
  int materialize_json_table(ObRawExpr &document, const ObString &alias, uint64_t table_id,
                             const peg::Node &path,
                             rust::Slice<const binding::JsonTableColumnBinding> layout, TableItem *&item);
  int lower_bound_sources(binding::BoundExpressions &expressions, bool register_namespace);
  int lower_write_sources(const binding::StatementBinding &bound, const binding::CatalogReader &catalog,
                          ObIArray<ObRawExpr *> &coalesced);
  int lower_bound_table(const binding::TableBinding &relation, const share::schema::ObTableSchema &schema,
                        uint64_t occurrence_id, ObDMLStmt &stmt, TableItem *&item);
  int lower_bound_view_relation(const binding::TableBinding &relation,
                                const binding::StatementBinding &bound,
                                const binding::CatalogReader &catalog,
                                uint64_t occurrence_id, TableItem *&item);
  int attach_subquery(ObQueryRefRawExpr &reference, ObSelectStmt &query);
  int share_resolved_expr(ObRawExpr *&expr);
  int resolve_all_basic_table_columns(const TableItem &table_item,
                                      bool included_hidden,
                                      common::ObIArray<ColumnItem> *column_items);
  int resolve_all_generated_table_columns(const TableItem &table_item,
                                          common::ObIArray<ColumnItem> &column_items);
protected:
  int lower_access_path_hint(const binding::AccessPathHint &bound, ObOptHint *&opt_hint);
  virtual int resolve_generate_table(const peg::Node &table_node,
                                          TableItem *&tbl_item);

  int resolve_lateral_generated_table(const peg::Node &table_node,
                                            TableItem *&tbl_item);


  int check_stmt_has_snapshot_query(ObDMLStmt *stmt, bool check_all, bool &has_fq);
  virtual int resolve_basic_table(const peg::Node &parse_tree, TableItem *&table_item);
  int resolve_snapshot_query_node(const peg::Node *time_node, TableItem *table_item);
  int lower_snapshot(ObRawExpr &value, TableItem &table);
  int check_snapshot_expr_validity(ObRawExpr *expr, bool &has_column);
  int set_snapshot_info_for_view(ObSelectStmt *select_stmt, TableItem *table_item);
  int resolve_base_or_alias_table_item_normal(const uint64_t database_id,
                                              const common::ObString &db_name,
                                              const bool &is_db_explicit,
                                              const common::ObString &tbl_name,
                                              const common::ObString &alias_name,
                                              TableItem *&tbl_item,
                                              bool cte_table_fisrt,
                                              uint64_t real_dep_obj_id);
  int resolve_columns_for_partition_expr(ObRawExpr *&expr, ObIArray<ObQualifiedName> &columns,
                                         const TableItem &table_item,
                                         bool is_hidden);
  int resolve_and_split_sql_expr(const peg::Node &node, common::ObIArray<ObRawExpr*> &and_exprs);
  int resolve_and_split_sql_expr_with_bool_expr(const peg::Node &node,
                                                ObIArray<ObRawExpr*> &and_exprs);
  int resolve_where_clause(const peg::Node *expression);
  int resolve_order_clause(rust::Slice<const peg::Node> order_items, bool is_for_set_query = false);
  int resolve_limit_clause(const peg::Node *node, bool disable_offset = false);
  int resolve_approx_clause(const binding::ApproximateSortBinding *bound = nullptr);
  int read_approximate_index(const ObColumnRefRawExpr &column, ObItemType type,
                             bool &is_match, bool &is_index_valid);
  int apply_vector_index_params(const binding::VectorQueryOptionsBinding &bound);
public:
  int resolve_hints(rust::Slice<const peg::Node> hints);
  int resolve_outline_data_hints();
protected:
  int inner_resolve_hints(rust::Slice<const peg::Node> hints,
                          const bool filter_embedded_hint,
                          bool &get_outline_data,
                          ObGlobalHint &global_hint,
                          ObIArray<ObHint*> &resolved_hints,
                          ObString &qb_name);
  virtual int resolve_order_item(const peg::Node &sort_node, OrderItem &order_item);

  int add_column_to_stmt(const TableItem &table_item,
                         const share::schema::ObColumnSchemaV2 &col,
                         common::ObIArray<ObColumnRefRawExpr*> &column_ids,
                         ObDMLStmt *stmt = NULL);
  int add_all_rowkey_columns_to_stmt(const TableItem &table_item,
                                     common::ObIArray<ObColumnRefRawExpr*> &column_ids,
                                     ObDMLStmt *stmt = NULL);
  int build_nvl_expr(const ColumnItem *column_item, ObRawExpr *&expr1, ObRawExpr *&expr2);
  int build_nvl_expr(const ColumnItem *column_schema, ObRawExpr *&expr);
  /*
   * Resolve some 'special' expressions, which include:
   * 1. aggregate functions
   * 2. 'in' function
   * 3. operator expr(recursively on its children)
   */
  virtual int resolve_special_expr(ObRawExpr *&expr, ObStmtScope scope);
  int build_autoinc_nextval_expr(ObRawExpr *&expr,
                                 const uint64_t autoinc_table_id,
                                 const uint64_t autoinc_col_id,
                                 const ObString autoinc_table_name,
                                 const ObString autoinc_column_name);
  int fill_doc_id_expr_param(
      const uint64_t table_id,
      const uint64_t index_tid,
      const ObTableSchema *table_schema,
      ObRawExpr *&doc_id_expr,
      ObDMLStmt *stmt = NULL);
  int fill_vec_id_expr_param(
    const uint64_t table_id,
    const uint64_t index_tid,
    const ObTableSchema *table_schema,
    ObRawExpr *&vec_id_expr,
    ObDMLStmt *stmt = NULL);
  int fill_ivf_vec_expr_param(
    const uint64_t table_id,
    const uint64_t index_tid,
    const uint64_t column_id, // index column
    const ObColumnSchemaV2 *column_schema, // generate column schema
    const ObTableSchema *table_schema,
    bool need_dist_algo_expr,
    ObRawExpr *&expr,
    ObDMLStmt *stmt = NULL);
  int fill_embedded_vec_expr_param(
    const uint64_t table_id,
    const uint64_t index_tid,
    const uint64_t column_id,
    const ObTableSchema *table_schema,
    ObRawExpr *&vec_id_expr,
    ObDMLStmt *stmt = NULL);
  virtual int resolve_subquery_info(const common::ObIArray<ObSubQueryInfo> &subquery_info);
  virtual int resolve_inlist_info(common::ObIArray<ObInListInfo> &inlist_infos);
  int expand_mvt_arguments(const common::ObIArray<ObAggFunRawExpr *> &aggregates,
                           common::ObIArray<ObQualifiedName> &names);
  virtual int resolve_aggr_exprs(ObRawExpr *&expr, common::ObIArray<ObAggFunRawExpr*> &aggr_exprs,
                                 const bool need_analyze = true);
  virtual int resolve_win_func_exprs(ObRawExpr *&expr, common::ObIArray<ObWinFunRawExpr*> &win_exprs);
  int do_resolve_subquery_info(const ObSubQueryInfo &subquery_info, ObChildStmtResolver &child_resolver);
  int resolve_sample_clause(const peg::Node *sample_node,
                            TableItem &table_item);
  int lower_sampling(const binding::SamplingBinding &bound, TableItem &table);
  int generate_ddl_sample_info_if_needed(TableItem &table_item);

protected:
  int check_basic_column_generated(const ObColumnRefRawExpr *col_expr,
                                  ObDMLStmt *dml_stmt,
                                  bool &is_generated);
  virtual int expand_view(TableItem &view_item);
  int do_expand_view(TableItem &view_item, ObChildStmtResolver &view_resolver);
  int check_pad_generated_column(const ObSQLMode sql_mode,
                                 const share::schema::ObTableSchema &table_schema,
                                 const share::schema::ObColumnSchemaV2 &column_schema,
                                 bool is_link = false);
  int build_padding_expr(const ObSQLSessionInfo *session,
                         const ColumnItem *column,
                         ObRawExpr *&expr);

  int build_padding_expr(const ObSQLSessionInfo *session,
                         const share::schema::ObColumnSchemaV2 *column_schema,
                         ObRawExpr *&expr);

  int build_padding_expr(const ObSQLMode sql_mode,
                        const share::schema::ObColumnSchemaV2 *column_schema,
                        ObRawExpr *&expr,
                        const ObLocalSessionVar *local_vars = NULL,
                        int64_t local_var_id = OB_INVALID_INDEX_INT64);

  // check in sys view or show statement
  virtual int check_in_sysview(bool &in_sysview) const;
public:
  int resolve_table_relation_factor_wrapper(const peg::Node *table_node,
                                            uint64_t &database_id,
                                            common::ObString &table_name,
                                            common::ObString &db_name,
                                            bool &is_db_explicit);

protected:
  int resolve_table_relation_factor(const peg::Node *node,
                                    uint64_t &database_id,
                                    common::ObString &table_name,
                                    common::ObString &db_name,
                                    bool &is_db_explicit);
  int resolve_table_relation_factor_normal(const peg::Node *node,
                                           uint64_t &database_id,
                                           common::ObString &table_name,
                                           common::ObString &db_name);
  int resolve_table_relation_factor_normal(const peg::Node *node,
                                           uint64_t &database_id,
                                           common::ObString &table_name,
                                           common::ObString &db_name,
                                           bool &is_db_expilicit);

  /*
   *
   */
  int resolve_is_expr(ObRawExpr *&expr, bool &replace_happened);
  int resolve_autoincrement_column_is_null(ObRawExpr *&expr);
  int resolve_not_null_date_column_is_null(ObRawExpr *&expr, const ObRawExprResType* col_type);
  int resolve_partition_expr(const peg::Node &part_expr_node, ObRawExpr *&expr, common::ObIArray<ObQualifiedName> &columns);

  void report_user_error_msg(int &ret, const ObRawExpr *root_expr, const ObQualifiedName &q_name) const;
  bool is_need_add_additional_function(const ObRawExpr *expr);
  int add_additional_function_according_to_type(const ColumnItem *column,
                                                ObRawExpr *&expr,
                                                ObStmtScope scope,
                                                bool need_padding,
                                                bool in_insert_value_list = false);
  int try_add_padding_expr_for_column_conv(const ColumnItem *column, ObRawExpr *&expr);
  int resolve_generated_column_expr_temp(TableItem &table_item, const share::schema::ObTableSchema &table_schema);
  int deduce_generated_exprs(common::ObIArray<ObRawExpr*> &exprs);
  int resolve_external_name(ObQualifiedName &q_name,
                            ObIArray<ObQualifiedName> &columns,
                            ObIArray<ObRawExpr*> &real_exprs,
                            ObRawExpr *&expr);
  int check_disable_parallel_state(ObRawExpr *expr);
  int resolve_geo_mbr_column();
  int build_prefix_index_compare_expr(ObRawExpr &column_expr,
                                      ObRawExpr *prefix_expr,
                                      ObItemType type,
                                      ObRawExpr &value_expr,
                                      ObRawExpr *escape_expr,
                                      ObRawExpr *&new_op_expr);

  int add_column_for_schema(
      share::schema::ObColumnSchemaV2 &col,
      share::schema::ObTableSchema *&view_schema,
      const ObString *col_name,
      bool is_rowkey,
      bool is_depend_col);

  int check_json_table_column_constrain(ObDmlJtColDef *col_def);

  int resolve_json_table_column_type(const peg::Node &column, bool ordinality,
                                     ObDataType &data_type,
                                     ObDmlJtColDef *col_def);
  int generate_json_table_output_column_item(TableItem *table_item,
                                          const ObDataType &data_type,
                                          const ObString &column_name,
                                          int64_t column_id,
                                          ColumnItem *&col_item);
  int resolve_json_table_regular_column(const binding::JsonTableColumnBinding &bound, TableItem *table_item,
                                        ObDmlJtColDef *&col_def);
  int resolve_json_table_nested_column(const peg::Node &syntax, ObDmlJtColDef *&col_def);
  int lower_json_table_columns(rust::Slice<const binding::JsonTableColumnBinding> layout,
                               size_t begin, size_t end, TableItem *table_item, ObDmlJtColDef *definition);
  int resolve_json_table_column_item(const TableItem &table_item,
                                         const ObString &column_name,
                                         ColumnItem *&col_item);
  int resolve_json_table_column_all_items(const TableItem &table_item,
                                          ObIArray<ColumnItem> &col_items);

  int resolve_function_table_column_item(const TableItem &table_item,
                                         ObIArray<ColumnItem> &col_items);

  int resolve_function_table_column_item(const TableItem &table_item,
                                         const common::ObString &column_name,
                                         ColumnItem *&col_item);
  int resolve_function_table_column_item(const TableItem &table_item,
                                         const common::ObObjMeta &meta_type,
                                         const common::ObAccuracy &accuracy,
                                         const ObString &column_name,
                                         uint64_t column_id,
                                         ColumnItem *&col_item);
  int resolve_generated_table_column_item(const TableItem &table_item,
                                          const common::ObString &column_name,
                                          ColumnItem *&col_item,
                                          ObDMLStmt *stmt = NULL,
                                          const uint64_t column_id = OB_INVALID_ID,
                                          const int64_t select_item_offset = 0,
                                          const bool skip_check = false);
  int erase_redundant_generated_table_column_flag(const ObSelectStmt &ref_stmt, const ObRawExpr *ref_expr, ObColumnRefRawExpr &col_expr) const;

  // for cte
  int add_cte_table_to_children(ObChildStmtResolver& child_resolver, const ObString *cur_rcte_name = NULL);
  void set_non_record(bool record) { with_clause_without_record_ = record; };
  int check_current_CTE_name_exist(const ObString &var_name, bool &dup_name);
  int check_CTE_name_exist(const ObString &var_name, bool &dup_name, TableItem *&table_item);
  int set_cte_ctx(ObCteResolverCtx &cte_ctx, bool copy_col_name = true, bool in_subquery = false);
  int add_cte_table_item(TableItem *table_item,  bool &dup_name);
  int get_opt_alias_colnames_for_recursive_cte(ObCteResolverCtx &ctx, rust::Slice<const peg::Node> columns);
  int init_cte_resolver(ObSelectResolver &select_resolver, rust::Slice<const peg::Node> columns, ObString& table_name, bool has_recursive_word);
  int add_fake_schema(ObSelectStmt* left_stmt);
  int make_recursive_cte_schema(const ObString &name, ObSelectStmt &anchor,
                                const ObIArray<ObString> &columns,
                                share::schema::ObTableSchema *&schema);
  int resolve_basic_table_without_cte(const peg::Node &parse_tree, TableItem *&table_item);
  int resolve_basic_table_with_cte(const peg::Node &parse_tree, TableItem *&table_item);
  int resolve_cte_table(const peg::Node &parse_tree, const TableItem *CTE_table_item, TableItem *&table_item);
  int resolve_recursive_cte_table(const peg::Node &parse_tree, TableItem *&table_item);
  int resolve_with_clause_opt_alias_colnames(rust::Slice<const peg::Node> columns, TableItem *&table_item);
  int resolve_with_clause_subquery(const peg::Node &parse_tree, TableItem *&table_item, bool has_recursive_word);
  int resolve_with_clause(const peg::Node &query, bool same_level = false);

  int add_check_constraint_to_stmt(const TableItem *table_item,
                                   const share::schema::ObTableSchema *table_schema,
                                   ObIArray<int64_t> *check_flags = NULL);
  virtual const ObString get_view_db_name() const { return ObString(); }
  virtual const ObString get_view_name() const { return ObString(); }

  int check_table_item_with_gen_col_using_udf(const TableItem *table_item, bool &ans);

  bool get_joininfo_by_id(int64_t table_id, ResolverJoinInfo *&join_info);

  int generate_check_constraint_exprs(const TableItem *table_item,
                                      const share::schema::ObTableSchema *table_schema,
                                      common::ObIArray<ObRawExpr*> &check_exprs,
                                      ObIArray<int64_t> *check_flags = NULL);
  int gen_values_table_column_items(const int64_t column_cnt,
                                    const ObIArray<ObRawExprResType> &res_types,
                                    TableItem &table_item);
  int resolve_match_against_expr(ObMatchFunRawExpr &expr);
  int resolve_es_match_expr(ObMatchFunRawExpr &expr);
private:
  int resolve_function_table_column_item_udf(const TableItem &table_item,
                                             common::ObIArray<ColumnItem> &col_items);
  int resolve_function_table_column_item_sys_func(const TableItem &table_item,
                                                  common::ObIArray<ColumnItem> &col_items);
  int check_table_exist_or_not(uint64_t &database_id,
                               common::ObString &table_name,
                               common::ObString &db_name);
  int check_stmt_order_by(const ObSelectStmt *stmt);

  int resolve_ora_rowscn_pseudo_column(const ObQualifiedName &q_name, ObRawExpr *&real_ref_expr);
  int resolve_pseudo_column(const ObQualifiedName &q_name, ObRawExpr *&real_ref_expr);
  int get_all_column_ref(ObRawExpr *expr, common::ObIArray<ObColumnRefRawExpr*> &arr);

  int convert_udf_to_agg_expr(ObRawExpr *&expr,
                              ObRawExpr *parent_expr,
                              ObExprResolveContext &ctx);

  int resolve_partition_id_conditions(ObRawExpr *&expr, ObIArray<ObQualifiedName> &columns);
  int reset_calc_part_id_param_exprs(ObRawExpr *&expr, ObIArray<ObQualifiedName> &columns);

  int check_index_table_has_partition_keys(const ObTableSchema *index_schema,
                                           const ObPartitionKeyInfo &partition_keys,
                                           bool &has_part_key);

  ///////////functions for sql hint/////////////
  int resolve_global_hint(const peg::Node &hint_node,
                          ObGlobalHint &global_hint,
                          bool &resolved_hint);
  int resolve_transform_hint(const peg::Node &hint_node,
                             bool &resolved_hint,
                             ObIArray<ObHint*> &hints);
  int resolve_optimize_hint(const peg::Node &hint_node,
                            bool &resolved_hint,
                            ObIArray<ObHint*> &hints);
  int resolve_table_parallel_hint(const peg::Node &hint_node, ObOptHint *&opt_hint);
  int resolve_union_merge_hint(const peg::Node &hint_node, ObOptHint *&opt_hint);
  int lower_table_index_hints(const TableItem &table, const rust::Vec<binding::TableIndexHint> &hints);
  int resolve_join_order_hint(const peg::Node &hint_node, ObOptHint *&opt_hint);
  int resolve_join_hint(const peg::Node &hint_node, ObIArray<ObHint*> &hints);
  int resolve_join_filter_hint(const peg::Node &hint_node, ObOptHint *&opt_hint);
  int resolve_window_distribution_hint(const peg::Node &hint_node, ObOptHint *&opt_hint);
  int resolve_pq_map_hint(const peg::Node &hint_node, ObOptHint *&opt_hint);
  int resolve_pq_distribute_hint(const peg::Node &hint_node, ObOptHint *&opt_hint);
  int resolve_pq_set_hint(const peg::Node &hint_node, ObOptHint *&opt_hint);
  int resolve_pq_subquery_hint(const peg::Node &hint_node, ObOptHint *&opt_hint);
  int resolve_normal_pq_hint(const peg::Node &hint_node, ObOptHint *&opt_hint);
  int resolve_view_merge_hint(const peg::Node &hint_node, ObTransHint *&result);
  int resolve_or_expand_hint(const peg::Node &hint_node, ObTransHint *&result);
  int resolve_materialize_hint(const peg::Node &hint_node, ObTransHint *&result);
  int resolve_coalesce_sq_hint(const peg::Node &hint_node, ObTransHint *&result);
  int resolve_count_to_exists_hint(const peg::Node &hint_node, ObTransHint *&result);
  int resolve_semi_to_inner_hint(const peg::Node &hint_node, ObTransHint *&result);
  int resolve_left_to_anti_hint(const peg::Node &hint_node, ObTransHint *&result);
  int resolve_eliminate_join_hint(const peg::Node &hint_node, ObTransHint *&result);
  int resolve_place_group_by_hint(const peg::Node &hint_node, ObTransHint *&result);
  int resolve_win_magic_hint(const peg::Node &hint_node, ObTransHint *&result);
  int resolve_normal_transform_hint(const peg::Node &hint_node, ObTransHint *&result);
  int resolve_normal_optimize_hint(const peg::Node &hint_node, ObOptHint *&result);
  int resolve_aggregation_hint(const peg::Node &hint_node, ObOptHint *&result);
  int resolve_tb_name_list(rust::Slice<const peg::Node> groups,
                           ObIArray<ObHint::TablesInHint> &tables);
  int resolve_tables_in_leading_hint(const peg::Node &node, ObLeadingTable &leading);
  int resolve_simple_table_list_in_hint(const peg::Node &node,
                                        ObIArray<ObTableInHint> &tables);
  int resolve_table_relation_in_hint(const peg::Node &node, ObTableInHint &table);
  int resolve_qb_name_node(const peg::Node *name, ObString &qb_name);
  int resolve_multi_qb_name_list(rust::Slice<const peg::Node> groups,
                                 ObIArray<QbNameList> &names);
  int resolve_qb_name_list(rust::Slice<const peg::Node> names, ObIArray<ObString> &result);
  int resolve_table_dynamic_sampling_hint(const peg::Node &node, ObOptHint *&hint);
  int get_ddl_schema_in_insert_into_select_clause(const ObTableSchema *&ddl_table_schema);
public:
  //////////end of functions for sql hint/////////////

private:
  int try_lower_stored_check(const peg::Node &node, const TableItem &table, const share::schema::ObTableSchema &schema,
                             ObRawExpr *&expr, bool &handled);
  int try_lower_stored_expression(const peg::Node &node, const TableItem &table,
                                  const share::schema::ObTableSchema &schema, ObDMLStmt &stmt,
                                  binding::StoredExpressionContext mode, ObRawExpr *&expr, bool &handled);
  int resolve_table_check_constraint_items(const TableItem *table_item,
                                           const ObTableSchema *table_schema);
  int resolve_table_constraint_items(const TableItem *table_item,
                                           const ObTableSchema *table_schema);
  int find_table_index_infos(const ObString &index_name,
                             const TableItem *table_item,
                             bool &find_it,
                             int64_t &table_id,
                             int64_t &ref_id);
  int replace_col_udt_qname(ObQualifiedName& q_name);

  int replace_pl_relative_expr_to_question_mark(ObRawExpr *&real_ref_expr);
  bool check_expr_has_colref(ObRawExpr *expr);

  int resolve_values_table_item(const peg::Node &table_node, TableItem *&table_item);
  int resolve_values_table_for_select(const peg::Node &table_node,
                                      ObValuesTableDef &table_values);
  int resolve_row_alias_value(int64_t index, ObRawExpr *&expr);
  int resolve_values_table_for_insert(const peg::Node &table_node,
                                      ObValuesTableDef &table_values);
  int get_values_res_types(const ObIArray<ObRawExprResType> &cur_values_types,
                           ObIArray<ObRawExprResType> &res_types);
  int try_add_cast_to_values(const ObIArray<ObRawExprResType> &res_types,
                             ObIArray<ObRawExpr*> &values_vector);
  int refine_generate_table_column_name(rust::Slice<const peg::Node> columns,
                                        ObSelectStmt &select_stmt);
  int replace_column_ref(ObIArray<ObRawExpr*> &values_vector,
                         ObIArray<ObColumnRefRawExpr*> &values_desc,
                         ObRawExpr *&expr);
  int build_row_for_empty_values(ObIArray<ObRawExpr*> &values_vector);
  friend struct binding::BoundExpressions;
  int check_match_against_expr(ObIArray<ObMatchFunRawExpr*> &match_exprs, const ObStmtScope scope, bool &is_match);
  int resolve_match_against_exprs(ObRawExpr *&expr,
                                  ObIArray<ObMatchFunRawExpr*> &match_exprs,
                                  const ObStmtScope scope);
  int resolve_match_against_expr_with_match_phrase_mode(ObRawExpr *&expr, ObMatchFunRawExpr *&cur_match_expr, const ObStmtScope scope);
  int resolve_match_index(const ColumnReferenceSet &match_column_set,
                          const ObTableSchema &table_schema,
                          ObMatchFunRawExpr &match_against);
  int build_and_check_true_expr(ObRawExpr *const_expr,
                                ObItemType compare_op,
                                bool &is_true,
                                ObIArray<ObExprConstraint> &constraints);
  int add_udt_dependency(const pl::ObUserDefinedType &udt_type);
  int add_obj_to_llc_bitmap(const ObObj &obj, char *llc_bitmap, double &num_null);
  int compute_values_table_row_count(ObValuesTableDef &table_def);
protected:
  struct GenColumnExprInfo {
    GenColumnExprInfo():
      dependent_expr_(NULL),
      stmt_(NULL),
      table_item_(NULL),
      column_name_() {}
    TO_STRING_KV(
      K_(dependent_expr),
      K_(stmt),
      K_(table_item),
      K_(column_name)
    );
    ObRawExpr* dependent_expr_; // real expression of the generated column
    ObDMLStmt* stmt_; // the stmt where the generated column resides
    TableItem* table_item_; // generate columnbelongs to table
    common::ObString column_name_;  // generate column name
  };
  int add_parent_gen_col_exprs(const ObArray<GenColumnExprInfo> &gen_col_exprs);

  int check_domain_id_need_column_ref_expr(
      ObDMLStmt &stmt,
      ObSchemaGetterGuard *schema_guard,
      bool &need_column_ref_expr,
      const ObColumnSchemaV2 *col_schema);
  int check_need_fill_ivf_vec_expr_param(const ObDMLStmt &stmt,
                                         const ObColumnSchemaV2 &column_schema,
                                         ObRawExpr *ref_expr,
                                         bool &need_fill,
                                         bool &need_dist_algo_expr);
  int get_ivf_index_type_if_ddl(
      const ObDMLStmt &stmt,
      bool &is_ddl,
      ObIndexType &index_type);
  int check_need_fill_embedded_vec_expr_param(const ObDMLStmt &stmt,
                                              const ObColumnSchemaV2 &column_schema,
                                              bool &need_fill);

protected:
  ObStmtScope current_scope_;
  int32_t current_level_;
  bool field_list_first_;
  ObDMLResolver *parent_namespace_resolver_;
  ObColumnNamespaceChecker column_namespace_checker_;
  //these generated column exprs are not the reference by query expression,
  //just some expr template in schema,
  //only the generated column expr referenced by query can be deposited to stmt
  common::ObArray<GenColumnExprInfo > gen_col_exprs_ ;

  ObIArray<ObExecParamRawExpr *> *query_ref_exec_params_;


  /*
   * In the parsing of the with clause, we cannot add the parsed table to the global_dependency_table
   * that affects whether this plan needs to enter trans_service.
   * For example:
   * with cte (select * from t1) select 1 from dual;
   * If added, the above statement will enter trans_service, and an error will be reported later because it actually detects that the related table's
   * partition target set is empty.
   * */
  bool with_clause_without_record_;
  bool is_prepare_stage_;
  bool in_pl_;
  bool resolve_alias_for_subquery_;
  int32_t current_view_level_;
  uint64_t view_ref_id_;
  bool is_resolving_view_;
  common::ObSEArray<ResolverJoinInfo, 1, common::ModulePageAllocator, true> join_infos_;
  //store parent cte tables
  common::ObSEArray<TableItem *, 4, common::ModulePageAllocator, true> parent_cte_tables_;
  //store cte tables of current level
  common::ObSEArray<TableItem *, 4, common::ModulePageAllocator, true> current_cte_tables_;

  ObSharedExprResolver expr_resv_ctx_;
  /*these member is only for with clause*/
  ObCteResolverCtx cte_ctx_;

  //store json table column info
  common::ObSEArray<ObDmlJtColDef *, 1, common::ModulePageAllocator, true> json_table_infos_;

  //for values table used to insert stmt:insert into table values row()....
  ObInsertResolver *upper_insert_resolver_;
protected:
  DISALLOW_COPY_AND_ASSIGN(ObDMLResolver);
};

}  // namespace sql
}  // namespace oceanbase
#endif /* OCEANBASE_SQL_RESOLVER_DML_OB_DML_RESOLVER_H_ */
