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

#define USING_LOG_PREFIX SHARE_SCHEMA
#include "ob_ddl_sql_service.h"
#include "share/inner_table/ob_load_inner_table_schema.h"
#include "share/ob_server_struct.h"

namespace oceanbase
{
using namespace common;
namespace share
{
namespace schema
{
// A valid SQL execution context records the corresponding __all_ddl_operation row.
int ObDDLSqlService::log_operation(
  ObSchemaOperation &schema_operation,
  common::ObISQLClient &sql_client,
  common::ObSqlString *public_sql_string /*= NULL*/)
{
  int ret = OB_SUCCESS;
  ObSqlString tmp_sql_string;
  ObSqlString *sql_string = (NULL != public_sql_string ? public_sql_string : &tmp_sql_string);
  ObDMLSqlSplicer ddl_operation_dml;
  int64_t affected_rows = 0;
  if (OB_ISNULL(sql_string)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (FALSE_IT(sql_string->reuse())) {
  } else if (OB_FAIL(log_operation_dml(schema_operation, ddl_operation_dml))) {
  } else if (OB_FAIL(ddl_operation_dml.splice_insert_sql(OB_ALL_DDL_OPERATION_TNAME, *sql_string))) {
  } else if (OB_FAIL(sql_client.write(sql_string->ptr(), affected_rows))) {
  } else if (affected_rows != 1) {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

static int remember_ddl_operation_version(const ObSchemaOperation &operation)
{
  int ret = OB_SUCCESS;
  auto *last_operation = GET_TSI(TSILastOper);
  if (!operation.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_ISNULL(last_operation)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    last_operation->last_operation_schema_version_ = operation.schema_version_;
  }
  return ret;
}

int ObDDLSqlService::log_operation_dml(const ObSchemaOperation &operation, ObDMLSqlSplicer &fields)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(remember_ddl_operation_version(operation))) {
  } else if (OB_FAIL(gen_ddl_operation_dml(operation, fields))) {
  }
  return ret;
}

template <typename Fields>
static int write_ddl_operation_fields(const ObSchemaOperation &schema_operation, Fields &ddl_operation_dml)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!schema_operation.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ddl_operation_dml.add_column("schema_version", schema_operation.schema_version_))) {
  } else if (OB_FAIL(ddl_operation_dml.add_column("user_id",
          schema_operation.user_id_))) {
  } else if (OB_FAIL(ddl_operation_dml.add_column("database_id",
          schema_operation.database_id_))) {
  } else if (OB_FAIL(ddl_operation_dml.add_column("database_name",
          ObHexEscapeSqlStr(schema_operation.database_name_?:"")))) {
  } else if (OB_FAIL(ddl_operation_dml.add_column("column_id",
          schema_operation.column_id_))) {
  } else if (OB_FAIL(ddl_operation_dml.add_column("table_id",
          schema_operation.table_id_))) {
  } else if (OB_FAIL(ddl_operation_dml.add_column("table_name",
          ObHexEscapeSqlStr(schema_operation.table_name_?:"")))) {
  } else if (OB_FAIL(ddl_operation_dml.add_column("operation_type", schema_operation.op_type_))) {
  } else if (OB_FAIL(ddl_operation_dml.add_column("ddl_stmt_str",
          ObHexEscapeSqlStr(schema_operation.ddl_stmt_str_?:"")))) {
  } else if (OB_FAIL(ddl_operation_dml.add_gmt_modified())) {
  }
  return ret;
}

int ObDDLSqlService::gen_ddl_operation_dml(const ObSchemaOperation &operation, ObDMLSqlSplicer &fields)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(write_ddl_operation_fields(operation, fields))) {
  } else if (OB_FAIL(fields.finish_row())) {
  }
  return ret;
}

int ObDDLSqlService::log_bootstrap_operation_fields(const ObSchemaOperation &operation,
    BootstrapCatalogFields &fields)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(remember_ddl_operation_version(operation))) {
  } else if (OB_FAIL(write_ddl_operation_fields(operation, fields))) {
  }
  return ret;
}

int ObDDLSqlService::log_nop_operation(const ObSchemaOperation &schema_operation,
                                       const int64_t new_schema_version,
                                       const common::ObString &ddl_sql_str,
                                       common::ObISQLClient &sql_client)
{
  int ret = OB_SUCCESS;
  ObSchemaOperation ddl_schema_op;
  ddl_schema_op = schema_operation;
  ddl_schema_op.ddl_stmt_str_ = ddl_sql_str;

  if (OB_INVALID_VERSION == new_schema_version) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ddl_schema_op.schema_version_ = new_schema_version;
  }
  if (OB_FAIL(ret)) {
  } else if (OB_INVALID_VERSION == ddl_schema_op.schema_version_) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(log_operation(ddl_schema_op, sql_client))) {
  }
  return ret;
}

} //end of schema
} //end of share
} //end of oceanbase
