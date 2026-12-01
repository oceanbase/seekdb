// Copyright (c) 2026 OceanBase.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

#define USING_LOG_PREFIX SQL_RESV
#include "sql/resolver/ddl/routine_mutation_command.h"
#include "query/command/ob_root_command_service.h"
#include "share/ob_local_ddl_serial_call.h"
#include "sql/engine/ob_exec_context.h"
#include "sql/resolver/ob_resolver_utils.h"
#include "sql/syntax.h"

namespace oceanbase::sql
{
using namespace common;
using namespace share::schema;

namespace
{
rust::Vec<uint8_t> routine_bytes(const ObString &name)
{
  rust::Vec<uint8_t> bytes;
  bytes.reserve(name.length());
  for (const uint8_t byte : sql_bytes(name)) {
    bytes.push_back(byte);
  }
  return bytes;
}
} // namespace

namespace command
{
struct RoutineCatalogAdapter
{
  RoutineMutationResolver &resolver;
  RoutineMutationStmt *statement = nullptr;
  const ObRoutineInfo *routine = nullptr;
  ObString database;
};

RoutineTargetFact read_routine_target(RoutineCatalogAdapter &ctx, const peg::Node &qualified_name,
    RoutineKind kind, bool alter) noexcept
{
  int ret = OB_SUCCESS;
  RoutineTargetFact fact{};
  ObString name;
  auto &resolver = ctx.resolver;
  const bool procedure = kind == RoutineKind::Procedure;
  if (OB_ISNULL(resolver.session_info_)) {
    ret = alter ? OB_ERR_UNEXPECTED : OB_NOT_INIT;
  } else if ((alter || procedure) && OB_ISNULL(resolver.schema_checker_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(resolver.allocator_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(ObResolverUtils::resolve_sp_name(*resolver.session_info_,
      peg::name_parts(qualified_name), *resolver.allocator_, ctx.database, name))) {
    if (ret == OB_ERR_NO_DB_SELECTED) {
      fact.needs_database = true;
      ret = OB_SUCCESS;
    }
  }
  if (OB_SUCC(ret) && !fact.needs_database && alter) {
    ctx.statement = resolver.create_stmt<RoutineAlterStmt>();
    if (OB_ISNULL(ctx.statement)) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else {
      ret = procedure
          ? resolver.schema_checker_->get_standalone_procedure_info(ctx.database, name, ctx.routine)
          : resolver.schema_checker_->get_standalone_function_info(ctx.database, name, ctx.routine);
    }
  }
  if (OB_SUCC(ret)) {
    fact.database = routine_bytes(ctx.database);
    fact.name = routine_bytes(ctx.routine != nullptr ? ctx.routine->get_routine_name() : name);
    fact.found = ctx.routine != nullptr;
  }
  fact.code = ret;
  return fact;
}

int32_t prepare_routine_alter(RoutineCatalogAdapter &ctx, rust::Slice<const RoutineChange> changes) noexcept
{
  int ret = OB_SUCCESS;
  auto &request = static_cast<RoutineAlterStmt &>(*ctx.statement).physical();
  if (OB_FAIL(ObDDLResolver::ob_add_ddl_dependency(ctx.routine->get_routine_id(),
      ROUTINE_SCHEMA, ctx.routine->get_schema_version(), request))) {
  } else {
    request.routine_info_ = *ctx.routine;
    auto &routine = request.routine_info_;
    for (size_t i = 0; OB_SUCC(ret) && i < changes.size(); ++i) {
      const auto &change = changes[i];
      switch (change.kind) {
        case CharacteristicKind::SecurityInvoker: routine.set_invoker_right(); break;
        case CharacteristicKind::SecurityDefiner: routine.clear_invoker_right(); break;
        case CharacteristicKind::Comment: ret = routine.set_comment(syntax_text(change.comment)); break;
        case CharacteristicKind::ContainsSql: routine.set_contains_sql(); break;
        case CharacteristicKind::NoSql: routine.set_no_sql(); break;
        case CharacteristicKind::ReadsSqlData: routine.set_reads_sql_data(); break;
        case CharacteristicKind::ModifiesSqlData: routine.set_modifies_sql_data(); break;
      }
    }
    if (OB_SUCC(ret)) {
      request.db_name_ = ctx.database;
      routine.set_routine_id(ctx.routine->get_routine_id());
      request.is_need_alter_ = true;
      request.error_info_.collect_error_info(&routine);
    }
  }
  return ret;
}

struct RoutineApplyAdapter
{
  ObExecContext &execution;
  RoutineMutationStmt &statement;
  ObString ddl_sql;
};

int32_t drop_standalone_routine(const RoutineApplyAdapter &ctx, RoutineDropInput drop) noexcept
{
  obcall::ObDropRoutineArg request;
  request.db_name_ = syntax_text(drop.database);
  request.routine_name_ = syntax_text(drop.name);
  request.routine_type_ = drop.kind == RoutineKind::Procedure ? ROUTINE_PROCEDURE_TYPE : ROUTINE_FUNCTION_TYPE;
  request.if_exist_ = drop.if_exists;
  request.ddl_stmt_str_ = ctx.ddl_sql;
  return share::local_ddl_serial_call([&] {
    return ctx.execution.root_command_service().drop_routine(request);
  });
}

int32_t alter_standalone_routine(RoutineApplyAdapter &ctx) noexcept
{
  auto &request = static_cast<RoutineAlterStmt &>(ctx.statement).physical();
  request.ddl_stmt_str_ = ctx.ddl_sql;
  return share::local_ddl_serial_call([&] {
    return ctx.execution.root_command_service().alter_routine(request);
  });
}
} // namespace command

int RoutineMutationResolver::resolve(const peg::Node &statement)
{
  int ret = OB_SUCCESS;
  command::RoutineCatalogAdapter adapter{*this};
  auto request = command::bind_routine_mutation(statement, adapter);
  using Status = command::RoutineMutationStatus;
  switch (request->routine_status()) {
    case Status::Bound:
      if (adapter.statement == nullptr) {
        adapter.statement = create_stmt<RoutineMutationStmt>();
      }
      if (OB_ISNULL(adapter.statement)) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else {
        adapter.statement->set_request(std::move(request));
      }
      break;
    case Status::WrongStatement:
      ret = OB_INVALID_ARGUMENT;
      break;
    case Status::CatalogError:
      ret = request->routine_catalog_code();
      break;
    case Status::NoDatabase:
      ret = OB_ERR_NO_DB_SELECTED;
      break;
    case Status::Missing: {
      ret = OB_ERR_SP_DOES_NOT_EXIST;
      const auto database = syntax_text(request->routine_database());
      const auto name = syntax_text(request->routine_name());
      const char *kind = request->routine_kind() == command::RoutineKind::Procedure ? "PROCEDURE" : "FUNCTION";
      LOG_USER_ERROR(OB_ERR_SP_DOES_NOT_EXIST, kind, database.length(), database.ptr(), name.length(), name.ptr());
      break;
    }
  }
  return ret;
}

int RoutineMutationExecutor::execute(ObExecContext &ctx, RoutineMutationStmt &stmt)
{
  int ret = OB_SUCCESS;
  command::RoutineApplyAdapter adapter{ctx, stmt, {}};
  if (OB_ISNULL(stmt.request())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(stmt.get_first_stmt(adapter.ddl_sql))) {
  } else {
    ret = stmt.request()->execute_routine_mutation(adapter);
  }
  return ret;
}

} // namespace oceanbase::sql
