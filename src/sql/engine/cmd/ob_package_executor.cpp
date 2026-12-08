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

#define USING_LOG_PREFIX SQL_ENG
#include "ob_package_executor.h"
#include "share/ob_local_ddl_serial_call.h"
#include "query/command/ob_root_command_service.h"
#include "sql/resolver/ddl/ob_create_package_stmt.h"
#include "sql/engine/ob_exec_context.h"
#include "sql/sql_text.h"

namespace oceanbase
{
namespace sql
{
using namespace common;
using namespace share::schema;

namespace command
{
struct PackageApplyAdapter
{
  ObExecContext &execution;
  obcall::ObCreatePackageArg *physical;
  ObString ddl;
};

int32_t write_package_definition(PackageApplyAdapter &ctx) noexcept
{
  ctx.physical->ddl_stmt_str_ = ctx.ddl;
  return share::local_ddl_serial_call([&] {
    return ctx.execution.root_command_service().create_package(*ctx.physical);
  });
}

int32_t drop_bound_package(const PackageApplyAdapter &ctx, rust::Slice<const uint8_t> database,
    rust::Slice<const uint8_t> name, bool body) noexcept
{
  obcall::ObDropPackageArg arg;
  arg.db_name_ = syntax_text(database);
  arg.package_name_ = syntax_text(name);
  arg.package_type_ = body ? PACKAGE_BODY_TYPE : PACKAGE_TYPE;
  arg.ddl_stmt_str_ = ctx.ddl;
  return share::local_ddl_serial_call([&] {
    return ctx.execution.root_command_service().drop_package(arg);
  });
}
} // namespace command

int PackageCommandExecutor::execute(ObExecContext &ctx, PackageCommandStmt &stmt)
{
  int ret = OB_SUCCESS;
  auto *physical = stmt.get_stmt_type() == stmt::T_CREATE_PACKAGE
      ? &static_cast<PackageCreateStmt &>(stmt).get_create_package_arg() : nullptr;
  command::PackageApplyAdapter adapter{ctx, physical, {}};
  if (OB_ISNULL(stmt.request())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(stmt.get_first_stmt(adapter.ddl))) {
  } else {
    ret = stmt.request()->execute_package(adapter);
  }
  return ret;
}
} // namespace sql
} // namespace oceanbase
