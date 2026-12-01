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

#ifndef _OB_CREATE_TABLE_RESOLVER_H
#define _OB_CREATE_TABLE_RESOLVER_H 1
#include "sql/resolver/ddl/ob_create_table_stmt.h"
#include "sql/resolver/ddl/ob_create_table_resolver_base.h"
#include "lib/container/ob_se_array.h"
#include "share/ob_rpc_struct.h"
#include "share/schema/ob_schema_struct.h"
#include "share/schema/ob_column_schema.h"
#include "share/config/ob_server_config.h"

namespace oceanbase
{
namespace sql
{

namespace command { struct CreateTableCompileAdapter; }

class ObCreateTableResolver: public ObCreateTableResolverBase
{
public:
  //store generated column and its' dependent expr.
  struct GenColExpr
  {
    GenColExpr(uint64_t col_id,
               ObRawExpr *gen_col_expr)
        : col_id_(col_id), gen_col_expr_(gen_col_expr)
    { }
    GenColExpr()
        : col_id_(common::OB_NOT_EXIST_COLUMN_ID), gen_col_expr_(NULL)
    { }
    TO_STRING_KV(K_(col_id), K_(gen_col_expr));

    ~GenColExpr() { }
    uint64_t col_id_;
    ObRawExpr *gen_col_expr_;
  };
  explicit ObCreateTableResolver(ObResolverParams &params);
  virtual ~ObCreateTableResolver();

  int resolve(const peg::Node &parse_tree);
  static int set_nullable_for_cta_column(ObSelectStmt *select_stmt,
                                  share::schema::ObColumnSchemaV2& column,
                                  const ObRawExpr *expr,
                                  const ObString &table_name,
                                  common::ObIAllocator &allocator,
                                  ObStmt *stmt);
private:
  friend struct command::CreateTableCompileAdapter;

  enum ResolveRule
    {
      RESOLVE_ALL = 0,
      RESOLVE_COL_ONLY,
      RESOLVE_NON_COL
    };
  // types and constants
private:
  // disallow copy
  DISALLOW_COPY_AND_ASSIGN(ObCreateTableResolver);
  // function members
  uint64_t gen_column_id();
  int64_t get_primary_key_size() const;
  int add_primary_key_part(const common::ObString &column_name, common::ObArray<ObColumnResolveStat> &stats, int64_t &pk_data_length);
  int add_hidden_tablet_seq_col();
  int check_column_name_duplicate(rust::Slice<const peg::Node> elements);
  int resolve_primary_key_node(const peg::Node &pk_node, common::ObArray<ObColumnResolveStat> &stats);
  int resolve_table_elements(rust::Slice<const peg::Node> elements,
                             common::ObArray<int> &idx_index_node,
                             common::ObArray<int> &foreign_key_node_position_list,
                             common::ObArray<int> &table_level_constraint_list,
                             const int resolve_rule);
  int resolve_table_elements_from_select(const peg::Node &query, bool specified_columns);

  int resolve_table_charset_info(rust::Slice<const peg::Node> options);
  //index
  int add_sort_column(const obcall::ObColumnSortItem &sort_column);
  int generate_index_arg(const bool process_heap_table_primary_key);
  int set_index_name();
  int set_index_option_to_arg();
  int set_storing_column();
  int resolve_index(rust::Slice<const peg::Node> elements, common::ObArray<int> &index_node_position_list);
  int resolve_index_node(const peg::Node &node);
  int resolve_index_name(
      const peg::Node *node,
      const common::ObString &first_column_name);
  int resolve_table_level_constraint_for_mysql(
      rust::Slice<const peg::Node> elements, ObArray<int> &constraint_position_list);
  int build_partition_key_info(share::schema::ObTableSchema &table_schema,
                               const bool is_subpart);
  //resolve partition option only used in ObCreateTableResolver now.
  int resolve_partition_option(const peg::Node *node,
                               share::schema::ObTableSchema &table_schema);
  //check generated column whether valid
  int check_generated_partition_column(share::schema::ObTableSchema &table_schema);
  ObRawExpr* find_gen_col_expr(const uint64_t column_id);
  int get_resolve_stats_from_table_schema(const share::schema::ObTableSchema &table_schema,
                                          ObArray<ObColumnResolveStat> &stats);
  virtual int get_table_schema_for_check(const share::schema::ObTableSchema *&table_schema) override;
  // Temporary table helper functions.

  typedef common::hash::ObPlacementHashSet<uint64_t, common::OB_MAX_USER_DEFINED_COLUMNS_COUNT> VPColumnIdHashSet;
  int add_inner_index_for_heap_gtt();
  int check_max_row_data_length(const ObTableSchema &table_schema);  
  int set_default_micro_index_clustered_(share::schema::ObTableSchema &table_schema);
  int resolve_primary_key_node_in_heap_table(const peg::Node &element,
                                            common::ObArray<ObColumnResolveStat> &stats);
  int resolve_single_column_primary_key_node(rust::Slice<const peg::Node> columns, ObTableSchema &tbl_schema, bool &process_heap_table_primary_key, ObString &first_column_name);
  int uk_or_heap_table_pk_add_to_index_list(ObArray<int> &index_node_position_list, const int32_t node_index);
  int check_building_domain_index_legal();

private:
  // data members
  uint64_t cur_column_id_;
  common::ObSEArray<uint64_t, 16> primary_keys_;
  common::hash::ObPlacementHashSet<share::schema::ObColumnNameHashWrapper, common::OB_MAX_COLUMN_NUMBER> column_name_set_;
  obcall::ObCreateIndexArg index_arg_;
  IndexNameSet current_index_name_set_;
  common::hash::ObHashSet<share::schema::ObIndexNameHashWrapper> index_aux_name_set_;
  common::ObSEArray<GenColExpr, 5> gen_col_exprs_;//store generated column and dependent exprs
  common::ObSEArray<ObRawExpr *, 5> constraint_exprs_;//store constraint exprs
  common::ObSEArray<ObString, 16> cols_with_nullable_specified_;//store cols with explicitly specified defination for CTAS

  uint64_t cur_udt_set_id_;
  common::ObSEArray<uint64_t, 4> vec_index_col_ids_;
  bool has_vec_index_;
  bool has_fts_index_;
  bool has_multivalue_index_;
};

} // end namespace sql
} // end namespace oceanbase

#endif /* _OB_CREATE_TABLE_RESOLVER_H */
