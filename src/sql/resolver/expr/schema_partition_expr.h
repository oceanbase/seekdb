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

#include "lib/container/ob_iarray.h"
#include "lib/string/ob_string.h"

namespace oceanbase::share::schema { class ObTableSchema; }

namespace oceanbase::sql {
class ObStmtFactory;
class ObDeleteStmt;
class ObDMLStmt;
struct TableItem;
class ObRawExpr;
class ObRawExprFactory;
class ObSQLSessionInfo;
struct ObQualifiedName;
namespace command { struct PartitionProgram; }
enum class SchemaColumnUse { Generated, Default };
int materialize_schema_expr(const command::PartitionProgram &program, ObRawExprFactory &factory,
                            ObSQLSessionInfo &session, ObRawExpr *&expr, common::ObIArray<ObQualifiedName> &columns);
int build_schema_column_expr(ObRawExprFactory &factory, ObSQLSessionInfo &session,
                             const common::ObString &source, SchemaColumnUse use, ObRawExpr *&expr,
                             common::ObIArray<ObQualifiedName> &columns);
int build_schema_partition_expr(ObRawExprFactory &factory, ObSQLSessionInfo &session,
                                const common::ObString &source, bool explicit_key, ObRawExpr *&expr,
                                common::ObIArray<ObQualifiedName> &columns);
int init_schema_partition_stmt(ObStmtFactory &factory, ObSQLSessionInfo &session,
                               TableItem &table, ObDeleteStmt *&stmt);
int bind_schema_partition(ObRawExprFactory &factory, ObSQLSessionInfo &session,
                          const share::schema::ObTableSchema &schema, bool subpartition,
                          const TableItem &table, ObDMLStmt &stmt, ObRawExpr *&expr);
int bind_schema_partitions(ObRawExprFactory &factory, ObSQLSessionInfo &session,
                           const share::schema::ObTableSchema &schema, const TableItem &table,
                           ObDMLStmt &stmt);
} // namespace oceanbase::sql
