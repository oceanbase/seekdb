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
#include "sql/resolver/cmd/ob_kill_resolver.h"
#include "sql/resolver/cmd/ob_kill_stmt.h"
#include "sql/resolver/ob_resolver_utils.h"
namespace oceanbase
{
using namespace oceanbase::common;
namespace sql
{
namespace command
{
struct SessionKillCompiler
{
  ObResolverParams &params;
  ObRawExpr *target = nullptr;
};

int32_t compile_session_kill_target(SessionKillCompiler &ctx, const peg::Node &target) noexcept
{
  return ObResolverUtils::resolve_const_expr(ctx.params, target, ctx.target, nullptr);
}
} // namespace command

int ObKillResolver::resolve(const peg::Node &statement)
{
  int ret = OB_SUCCESS;
  ObKillStmt *kill = create_stmt<ObKillStmt>();
  if (kill == nullptr) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    command::SessionKillCompiler compiler{params_};
    auto request = command::bind_session_kill(statement, compiler);
    if (OB_SUCC(ret = request->kill_bind_status())) {
      kill->bind(std::move(request), compiler.target);
    }
  }
  return ret;
}
} // namespace sql
} // namespace oceanbase
