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

#ifndef OCEANBASE_SRC_SQL_RESOLVER_DDL_OB_CREATE_PROCEDURE_STMT_H_
#define OCEANBASE_SRC_SQL_RESOLVER_DDL_OB_CREATE_PROCEDURE_STMT_H_

#include <optional>
#include <utility>
#include "rust/cxx.h"
#include "lib/allocator/ob_allocator.h"
#include "share/ob_rpc_struct.h"
#include "sql/syntax.h"
#include "sql/resolver/ddl/ob_ddl_stmt.h"
namespace oceanbase
{
namespace sql
{
namespace command
{
struct RoutineDefinitionBinding;
}
class ObCreateRoutineStmt : public ObDDLStmt
{
public:
  command::DispatchRoute dispatch_route() const override;
  explicit ObCreateRoutineStmt(common::ObIAllocator *name_pool);
  ObCreateRoutineStmt();
  ~ObCreateRoutineStmt() override;

  void set_binding(rust::Box<command::RoutineDefinitionBinding> binding);
  const command::RoutineDefinitionBinding *binding() const;

  obcall::ObCreateRoutineArg &get_routine_arg() { return routine_arg_; }
  const obcall::ObCreateRoutineArg &get_routine_arg() const { return routine_arg_; }
  virtual obcall::ObDDLArg &get_ddl_arg() { return routine_arg_; }
  VIRTUAL_TO_STRING_KV(K_(routine_arg));

private:
  DISALLOW_COPY_AND_ASSIGN(ObCreateRoutineStmt);
  obcall::ObCreateRoutineArg routine_arg_;
  std::optional<rust::Box<command::RoutineDefinitionBinding>> binding_;
};

}
}

#endif /* OCEANBASE_SRC_SQL_RESOLVER_DDL_OB_CREATE_PROCEDURE_STMT_H_ */
