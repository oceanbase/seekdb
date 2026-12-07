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

#pragma once

#include "share/schema/ob_table_schema.h"

namespace oceanbase::sql {
class ObRawExpr;
class ObSQLSessionInfo;
class ObSelectStmt;
struct SelectItem;
struct ColumnItem;

int fill_column_with_subschema(const ObRawExpr &expr, ObSQLSessionInfo &session,
                               share::schema::ObColumnSchemaV2 &column);
int resolve_default_value_and_expr_from_select_item(const SelectItem &item, ColumnItem &column,
                                                    const ObSelectStmt *stmt);
int add_view_column_infos(ObSelectStmt &stmt, share::schema::ObTableSchema &table,
                          common::ObIAllocator &alloc, ObSQLSessionInfo &session,
                          const common::ObIArray<common::ObString> &names,
                          const common::ObIArray<common::ObString> &comments);
} // namespace oceanbase::sql
