/*
 * Copyright (c) 2026 OceanBase.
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

#pragma once

#include <optional>
#include "lib/container/ob_se_array.h"
#include "lib/string/ob_string.h"
#include "rust/sql_binding.h"

namespace oceanbase::common {
class ObIAllocator;
class ObString;
class ObObjParam;
template <typename T>
class ObIArray;
}

namespace oceanbase::share::schema {
class ObColumnSchemaV2;
}

namespace oceanbase::sql {

class ObDMLStmt;
class ObSelectStmt;
class ObDMLResolver;
class ObConstRawExpr;
class ObRawExpr;
class ObRawExprFactory;
class ObColumnRefRawExpr;
class ObSQLSessionInfo;
struct ObResolverParams;
struct ObQueryCtx;
struct ObWindow;
struct TableItem;
struct ColumnItem;

namespace binding {

// Retains successful translations while trying the native and compatibility paths of one statement.
class HybridSearchQueries {
public:
  explicit HybridSearchQueries(ObResolverParams &params);
  ~HybridSearchQueries();
  HybridSearchQueries(const HybridSearchQueries &) = delete;
  HybridSearchQueries &operator=(const HybridSearchQueries &) = delete;
  bool find(const peg::Node &source, common::ObString &sql) const;
  int remember(const peg::Node &source, const common::ObString &sql);

private:
  struct Query {
    const peg::Node *source;
    common::ObString sql;
  };
  ObResolverParams &params_;
  HybridSearchQueries *previous_;
  common::ObSEArray<Query, 2> queries_;
};

int translate_hybrid_search_query(ObResolverParams &params, const peg::Node &source,
                                  common::ObString &query);
int enable_hybrid_search_rowid(ObQueryCtx &query);

struct InsertSelectUpdate {
  const CatalogReader &target;
  const peg::Node *syntax = nullptr;
  std::optional<StatementBinding> binding;
  common::ObSEArray<ObRawExpr *, 4> columns;
};

bool is_candidate(const peg::Node &syntax, const ObResolverParams &params,
                  bool allow_insert_source = false, bool generated_hybrid_query = false);
int bind(const peg::Node &syntax, const ObResolverParams &params,
         bool safe_updates, CatalogReader &catalog, StatementBinding &result,
         rust::Slice<const ValuesTargetColumn> values_target = {},
         const InsertSelectUpdate *insert = nullptr, bool allow_found_rows = false,
         TableRequest creating_view = {}, bool generated_hybrid_query = false);
int lower_partitions(rust::Slice<const peg::Node> nodes, const share::schema::ObTableSchema &schema,
                     common::ObIAllocator &allocator, common::ObIArray<uint64_t> &ids,
                     common::ObIArray<common::ObString> &names);
int lower_partitions(const PartitionBinding &bound, const share::schema::ObTableSchema &schema,
                     common::ObIAllocator &allocator, common::ObIArray<uint64_t> &ids,
                     common::ObIArray<common::ObString> &names);
int report_error(const Diagnostic &result);
int lower_collation_literal(ObRawExprFactory &factory, common::ObCollationType collation, ObRawExpr *&expression);
int try_lower_load_value(const peg::Node &syntax, ObResolverParams &params, bool case_sensitive_table_names,
                         ObRawExpr *&expression, bool &bound);
int lower_numeric_signs(ObRawExprFactory &factory, int64_t negations, ObRawExpr *&expression);
void lower_window_frame(const WindowFrame &frame, ObWindow &window);
int lower_window_offsets(ObRawExprFactory &factory, ObWindow &window);

int initialize_column(const share::schema::ObTableSchema &table_schema,
                      const share::schema::ObColumnSchemaV2 &column_schema,
                      const TableItem &table, ObResolverParams &params, ColumnItem &column);

int lower_table(const TableBinding &relation, const share::schema::ObTableSchema &schema,
                uint64_t occurrence_id, ObDMLStmt &stmt, ObResolverParams &params,
                ObDMLResolver &resolver, TableItem *&item);
int lower_write_relation(const StatementBinding &bound, const CatalogReader &catalog,
                          uint64_t occurrence_id, ObDMLStmt &stmt, ObResolverParams &params,
                          ObDMLResolver &resolver, TableItem *&item);
const StatementBinding *view_definition(const StatementBinding &bound, size_t relation);
int register_view_version(ObDMLStmt &stmt, const share::schema::ObTableSchema &schema,
                          common::ObIAllocator &allocator);
int finish_expanded_view(TableItem &item, ObSelectStmt &query,
                         const share::schema::ObTableSchema &schema, ObResolverParams &params);

int lower_column(uint64_t column_id, const share::schema::ObTableSchema &schema,
                 TableItem &table, ObDMLStmt &stmt, ObResolverParams &params,
                 ObRawExpr *&expr, ObDMLResolver *stored_column_resolver = nullptr);

int lower_filter(const StatementBinding &result, const CatalogReader &catalog,
                 ObDMLStmt &stmt, ObResolverParams &params,
                 ObDMLResolver &resolver,
                 const common::ObIArray<ObRawExpr *> *coalesced = nullptr);

int lower_write_tail(const StatementBinding &result, const CatalogReader &catalog,
                     ObDMLStmt &stmt, ObResolverParams &params, ObDMLResolver &resolver,
                     const common::ObIArray<ObRawExpr *> *coalesced = nullptr);

int lower_assignments(const StatementBinding &result, const rust::Vec<AssignmentBinding> &assignments,
                      const CatalogReader &catalog,
                      ObDMLStmt &stmt, ObResolverParams &params, ObDMLResolver &resolver,
                      common::ObIArray<ObColumnRefRawExpr *> &targets,
                      common::ObIArray<ObRawExpr *> &values,
                      const common::ObIArray<ObRawExpr *> *source_columns = nullptr,
                      const common::ObIArray<ObRawExpr *> *coalesced = nullptr);

void apply_scalar_parameter(const common::ObObjParam &value, bool binary_protocol,
                            const ObSQLSessionInfo &session, ObConstRawExpr &expr);

} // namespace binding
} // namespace oceanbase::sql
