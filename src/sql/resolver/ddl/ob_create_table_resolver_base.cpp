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

#define USING_LOG_PREFIX SQL_RESV
#include "rust/config.h"
#include "rust/sql_command.h"
#include "sql/resolver/ddl/ob_create_table_resolver_base.h"

namespace oceanbase
{
using namespace common;
using namespace obcall;
using namespace share;
using namespace share::schema;
namespace sql
{
ObCreateTableResolverBase::ObCreateTableResolverBase(ObResolverParams &params)
    : ObDDLResolver(params)
{
}

ObCreateTableResolverBase::~ObCreateTableResolverBase()
{
}

int ObCreateTableResolverBase::resolve_partition_option(
    const command::BoundPartition &definition, ObTableSchema &table_schema)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(stmt_) || OB_ISNULL(allocator_) || OB_ISNULL(session_info_)) {
    ret = OB_NOT_INIT;
    SQL_RESV_LOG(WARN, "failed to build partition key info", KR(ret), KP(session_info_));
  } else if (!definition.levels.empty()) {
    ret = apply_partition(static_cast<ObCreateTableStmt *>(stmt_), definition, table_schema);
  }
  return ret;
}

int ObCreateTableResolverBase::add_primary_key_part(const ObString &column_name,
                                                    ObTableSchema &table_schema,
                                                    const int64_t cur_rowkey_size,
                                                    int64_t &pk_data_length,
                                                    ObColumnSchemaV2 *&col)
{
  int ret = OB_SUCCESS;
  col = NULL;
  int64_t length = 0;
  if (OB_ISNULL(session_info_)) {
    ret = OB_NOT_INIT;
    SQL_RESV_LOG(WARN, "session is null", KP(session_info_), K(ret));
  } else if (OB_ISNULL(col = table_schema.get_column_schema(column_name))) {
    ret = OB_ERR_KEY_COLUMN_DOES_NOT_EXITS;
    LOG_USER_ERROR(OB_ERR_KEY_COLUMN_DOES_NOT_EXITS, column_name.length(), column_name.ptr());
    SQL_RESV_LOG(WARN, "column does not exists", K(ret), K(column_name));
  } else if (OB_FAIL(check_add_column_as_pk_allowed(*col))) {
  } else if (col->get_rowkey_position() > 0) {
    ret = OB_ERR_COLUMN_DUPLICATE;
    LOG_USER_ERROR(OB_ERR_COLUMN_DUPLICATE, column_name.length(), column_name.ptr());
  } else if (OB_USER_MAX_ROWKEY_COLUMN_NUMBER == cur_rowkey_size) {
    ret = OB_ERR_TOO_MANY_ROWKEY_COLUMNS;
    LOG_USER_ERROR(OB_ERR_TOO_MANY_ROWKEY_COLUMNS, OB_USER_MAX_ROWKEY_COLUMN_NUMBER);
  } else if (OB_FALSE_IT(col->set_nullable(false))
             || OB_FALSE_IT(col->set_rowkey_position(cur_rowkey_size + 1))) {
  } else if (OB_FAIL(table_schema.set_rowkey_info(*col))) {
  } else if (!col->is_string_type()) {
    /* do nothing */
  } else if (OB_FAIL(col->get_byte_length(length, false))) {
  } else if (length <= 0) {
    ret = OB_ERR_WRONG_KEY_COLUMN;
    LOG_USER_ERROR(OB_ERR_WRONG_KEY_COLUMN, column_name.length(), column_name.ptr());
  } else {
    if (col->is_string_lob()) {
      length = 0;
    }
    if ((pk_data_length += length) > OB_MAX_USER_ROW_KEY_LENGTH) {
      ret = OB_ERR_TOO_LONG_KEY_LENGTH;
      LOG_USER_ERROR(OB_ERR_TOO_LONG_KEY_LENGTH, OB_MAX_USER_ROW_KEY_LENGTH);
    }
  }
  return ret;
}


}//end namespace sql
}//end namespace oceanbase
