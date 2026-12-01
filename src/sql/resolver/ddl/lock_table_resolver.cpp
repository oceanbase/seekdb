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
#include "sql/resolver/ddl/lock_table_resolver.h"

#include "rust/config.h"
#include "sql/resolver/ddl/ob_lock_table_stmt.h"

namespace oceanbase::sql {
using namespace common;

namespace command
{
struct TableLockCompiler
{
  LockTableResolver &resolver;

  CompiledTableLock compile(const peg::Node &node)
  {
    int ret = OB_SUCCESS;
    uint64_t identifier = 0;
    TableItem *table = nullptr;
    if (OB_FAIL(resolver.resolve_table(node, table))) {
    } else if (OB_ISNULL(table)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (table->is_function_table() || table->is_json_table()) {
      ret = OB_WRONG_TABLE_NAME;
    } else {
      identifier = table->ref_id_;
    }
    return {ret, identifier};
  }
};

CompiledTableLock compile_table_lock_target(TableLockCompiler &ctx, const peg::Node &node) noexcept
{
  return ctx.compile(node);
}
} // namespace command

int LockTableResolver::resolve(const peg::Node &node)
{
  int ret = OB_SUCCESS;
  ObLockTableStmt *statement = nullptr;
  if (OB_ISNULL(session_info_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(statement = create_stmt<ObLockTableStmt>())) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    command::TableLockCompiler compiler{*this};
    auto bound = command::bind_table_lock(node, config::enable_lock_priority(), compiler);
    if (OB_SUCC(ret = bound->table_lock_bind_status())) {
      statement->bind(std::move(bound));
    }
  }
  return ret;
}

} // namespace oceanbase::sql
