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
#include "share/schema/ddl_operation_version.h"
#include "ob_ddl_sql_service.h"
#include "lib/container/ob_se_array.h"

namespace oceanbase
{
using namespace common;
namespace share
{
namespace schema
{
int ObDDLSqlService::log_operation(ObSchemaOperation &operation, ObISQLClient &sql_client)
{
  int ret = OB_SUCCESS;
  ObSEArray<ObSchemaOperation, 1> operations;
  if (OB_FAIL(record_ddl_operation(operation))) {
  } else if (OB_FAIL(operations.push_back(operation))) {
  } else {
    ret = schema_service_.append_ddl_operations(sql_client, operations);
  }
  return ret;
}

int ObDDLSqlService::record_ddl_operation(const ObSchemaOperation &operation)
{
  return operation.is_valid() ? TSILastOper::record(operation.schema_version_) : OB_INVALID_ARGUMENT;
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
