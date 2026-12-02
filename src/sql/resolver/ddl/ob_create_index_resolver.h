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

#ifndef OCEANBASE_SQL_RESOLVER_DDL_OB_CREATE_INDEX_RESOLVER_H_
#define OCEANBASE_SQL_RESOLVER_DDL_OB_CREATE_INDEX_RESOLVER_H_ 1
#include "sql/resolver/ddl/ob_ddl_resolver.h"
#include "share/ob_rpc_struct.h"
namespace oceanbase
{
namespace obcall
{
struct ObCreateIndexArg;
}
namespace sql
{
class ObCreateIndexStmt;
namespace command
{
struct IndexDefinitionAdapter;
struct IndexColumnInput;
struct IndexBuildLayout;
} // namespace command
class ObCreateIndexResolver : public ObDDLResolver
{
public:
  explicit ObCreateIndexResolver(ObResolverParams &params);
  virtual ~ObCreateIndexResolver();

  virtual int resolve(const peg::Node &statement);
  ObCreateIndexStmt *get_create_index_stmt() { return static_cast<ObCreateIndexStmt*>(stmt_); };
protected:
  int resolve_index_columns(
      rust::Slice<const command::IndexColumnInput> columns,
      const int64_t index_keyname_value,
      bool has_vector_parameters,
      ObCreateIndexStmt *crt_idx_stmt,
      const share::schema::ObTableSchema *tbl_schema);
  int apply_index_definition_options(const command::BoundIndexOptions &options, ObCreateIndexStmt &stmt);
  int apply_index_layout(const share::schema::ObTableSchema &table,
      const command::IndexBuildLayout &layout);
  int add_sort_column(const obcall::ObColumnSortItem &sort_column);
  int fill_session_info_into_arg(const sql::ObSQLSessionInfo *session,
                                 ObCreateIndexStmt *crt_idx_stmt);
  int add_based_udt_info(const share::schema::ObTableSchema &tbl_schema);
private:
  friend struct command::IndexDefinitionAdapter;
  DISALLOW_COPY_AND_ASSIGN(ObCreateIndexResolver);
};
}  // namespace sql
}  // namespace oceanbase
#endif /* OCEANBASE_SRC_SQL_RESOLVER_DDL_OB_CREATE_INDEX_RESOLVER_H_ */
