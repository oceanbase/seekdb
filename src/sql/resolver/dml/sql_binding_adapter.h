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

#include "rust/sql_binding.h"

namespace oceanbase::common {
class ObObjParam;
}

namespace oceanbase::share::schema {
class ObColumnSchemaV2;
}

namespace oceanbase::sql {

class ObDMLStmt;
class ObConstRawExpr;
class ObRawExpr;
class ObSQLSessionInfo;
struct ObResolverParams;
struct TableItem;
struct ColumnItem;

namespace binding {

bool is_candidate(const peg::Node &syntax, const ObResolverParams &params,
                  bool allow_insert_source = false);
int bind(const peg::Node &syntax, const ObResolverParams &params,
                   bool safe_updates, CatalogReader &catalog, StatementBinding &result);
int report_error(const StatementBinding &result);

int initialize_column(const share::schema::ObTableSchema &table_schema,
                      const share::schema::ObColumnSchemaV2 &column_schema,
                      const TableItem &table, ObResolverParams &params, ColumnItem &column);

int lower_table(const TableBinding &relation, const share::schema::ObTableSchema &schema,
                uint64_t occurrence_id, ObDMLStmt &stmt, ObResolverParams &params,
                TableItem *&item);

int lower_column(uint64_t column_id, const share::schema::ObTableSchema &schema,
                 TableItem &table, ObDMLStmt &stmt, ObResolverParams &params,
                 ObRawExpr *&expr);

int lower_filter(const StatementBinding &result, const CatalogReader &catalog,
                 ObDMLStmt &stmt, ObResolverParams &params);

void apply_scalar_parameter(const common::ObObjParam &value, bool binary_protocol,
                            const ObSQLSessionInfo &session, ObConstRawExpr &expr);

} // namespace binding
} // namespace oceanbase::sql
