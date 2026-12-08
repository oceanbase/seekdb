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
#include "sql/engine/cmd/ob_dcl_executor.h"
#include "share/ob_local_ddl_serial_call.h"
#include "query/command/ob_root_command_service.h"
#include "lib/encrypt/ob_encrypted_helper.h"
#include "sql/engine/cmd/ob_user_cmd_executor.h"
#include "sql/engine/ob_exec_context.h"
#include "sql/resolver/dcl/access_privilege_stmt.h"
#include "sql/sql_text.h"
#include "share/ob_debug_sync.h"

namespace oceanbase::sql
{
using namespace common;
using namespace obcall;
using namespace share::schema;

int PrivilegeChangeExecutor::execute(ObExecContext &ctx, PrivilegeChangeStmt &stmt)
{
  int ret = OB_SUCCESS;
  const auto *request = stmt.request();
  if (OB_ISNULL(GET_SQL_EXECUTOR_CTX(ctx))) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(request)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ret = request->execute_privilege_change(ctx, sql_bytes(stmt.get_ddl_arg().ddl_stmt_str_));
  }
  return ret;
}

namespace command
{
static ObPrivSet object_privilege_mask(peg::Privilege privilege, AccessScope scope)
{
  switch (privilege) {
    case peg::Privilege::Alter: return OB_PRIV_ALTER;
    case peg::Privilege::Create: return OB_PRIV_CREATE;
    case peg::Privilege::CreateUser: return OB_PRIV_CREATE_USER;
    case peg::Privilege::Delete: return OB_PRIV_DELETE;
    case peg::Privilege::Drop: return OB_PRIV_DROP;
    case peg::Privilege::GrantOption: return OB_PRIV_GRANT;
    case peg::Privilege::Insert: return OB_PRIV_INSERT;
    case peg::Privilege::Update: return OB_PRIV_UPDATE;
    case peg::Privilege::Select: return OB_PRIV_SELECT;
    case peg::Privilege::Index: return OB_PRIV_INDEX;
    case peg::Privilege::CreateView: return OB_PRIV_CREATE_VIEW;
    case peg::Privilege::ShowView: return OB_PRIV_SHOW_VIEW;
    case peg::Privilege::ShowDatabases: return OB_PRIV_SHOW_DB;
    case peg::Privilege::Super: return OB_PRIV_SUPER;
    case peg::Privilege::Process: return OB_PRIV_PROCESS;
    case peg::Privilege::File: return OB_PRIV_FILE;
    case peg::Privilege::ReplicationSlave: return OB_PRIV_REPL_SLAVE;
    case peg::Privilege::ReplicationClient: return OB_PRIV_REPL_CLIENT;
    case peg::Privilege::AlterSystem: return OB_PRIV_ALTER_SYSTEM;
    case peg::Privilege::Execute: return OB_PRIV_EXECUTE;
    case peg::Privilege::AlterRoutine: return OB_PRIV_ALTER_ROUTINE;
    case peg::Privilege::CreateRoutine: return OB_PRIV_CREATE_ROUTINE;
    case peg::Privilege::Shutdown: return OB_PRIV_SHUTDOWN;
    case peg::Privilege::Reload: return OB_PRIV_RELOAD;
    case peg::Privilege::LockTables: return OB_PRIV_LOCK_TABLE;
    case peg::Privilege::References: return OB_PRIV_REFERENCES;
    case peg::Privilege::CreateRole: return OB_PRIV_CREATE_ROLE;
    case peg::Privilege::DropRole: return OB_PRIV_DROP_ROLE;
    case peg::Privilege::Trigger: return OB_PRIV_TRIGGER;
    case peg::Privilege::Read: return OB_PRIV_READ;
    case peg::Privilege::Write: return OB_PRIV_WRITE;
    case peg::Privilege::CreateAiModel: return OB_PRIV_CREATE_AI_MODEL;
    case peg::Privilege::AlterAiModel: return OB_PRIV_ALTER_AI_MODEL;
    case peg::Privilege::DropAiModel: return OB_PRIV_DROP_AI_MODEL;
    case peg::Privilege::AccessAiModel: return OB_PRIV_ACCESS_AI_MODEL;
    case peg::Privilege::Usage: return OB_PRIV_SET_EMPTY;
    case peg::Privilege::All:
      switch (scope) {
        case AccessScope::Global: return OB_PRIV_ALL;
        case AccessScope::Database: return OB_PRIV_DB_ACC;
        case AccessScope::Table: return OB_PRIV_TABLE_ACC;
        case AccessScope::Routine: return OB_PRIV_ROUTINE_ACC;
      }
      break;
  }
  return OB_PRIV_SET_EMPTY;
}

AccessActorFact read_access_actor(const ObExecContext &ctx) noexcept
{
  int ret = OB_SUCCESS;
  AccessActorFact result{};
  const ObSQLSessionInfo *session = ctx.get_my_session();
  if (OB_ISNULL(session)) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(GCTX.schema_service_)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObSchemaGetterGuard guard;
    const ObUserInfo *actor = nullptr;
    OZ(GCTX.schema_service_->get_runtime_schema_guard(guard));
    OZ(guard.get_user_info(session->get_priv_user_id(), actor));
    if (OB_SUCC(ret) && actor != nullptr) {
      for (const auto byte : sql_bytes(actor->get_user_name_str())) {
        result.name.push_back(byte);
      }
      for (const auto byte : sql_bytes(actor->get_host_name_str())) {
        result.host.push_back(byte);
      }
    }
    const int reset_code = guard.reset();
    if (OB_SUCC(ret)) {
      ret = reset_code;
    }
  }
  result.code = ret;
  return result;
}

int64_t encode_access_privilege(peg::Privilege privilege, AccessScope scope) noexcept
{
  return object_privilege_mask(privilege, scope);
}

static int append_privilege_columns(
    ObIArray<std::pair<ObString, ObPrivType>> &columns, rust::Slice<const AccessColumnInput> input)
{
  int ret = OB_SUCCESS;
  for (const auto &entry : input) {
    if (OB_FAIL(columns.push_back(std::make_pair(syntax_text(entry.name), entry.mask)))) {
      break;
    }
  }
  return ret;
}

int32_t apply_object_grant(const ObExecContext &ctx, AccessTargetInput target, int64_t mask,
    rust::Slice<const AccessColumnInput> columns, rust::Slice<const NewUserInput> members,
    bool auto_create, rust::Slice<const uint8_t> ddl_sql) noexcept
{
  int ret = OB_SUCCESS;
  ObGrantArg request;
  ObArenaAllocator allocator;
  const auto *session = ctx.get_my_session();
  if (OB_ISNULL(session) || OB_ISNULL(GCTX.schema_service_)) {
    ret = OB_NOT_INIT;
  } else if (members.empty()) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    request.priv_level_ = access_privilege_level(target.scope);
    request.object_type_ = access_privilege_object(target.kind);
    request.object_id_ = target.id;
    request.priv_set_ = mask;
    request.db_ = syntax_text(target.database);
    request.table_ = syntax_text(target.name);
    request.ddl_stmt_str_ = syntax_text(ddl_sql);
    request.need_create_user_ = auto_create;
    request.has_create_user_priv_ = session->get_user_priv_set() & OB_PRIV_CREATE_USER;
    request.is_inner_ = session->is_inner();

    for (const auto &member : members) {
      if (OB_FAIL(ret)) {
        break;
      }
      ObString password = syntax_text(member.password);
      OZ(request.users_passwd_.push_back(syntax_text(member.account.name)));
      OZ(request.hosts_.push_back(syntax_text(member.account.host)));
      if (OB_SUCC(ret) && member.encrypt && !password.empty()) {
        char *buffer = static_cast<char *>(allocator.alloc(ENC_BUF_LEN));
        if (OB_ISNULL(buffer)) {
          ret = OB_ALLOCATE_MEMORY_FAILED;
        } else {
          ObString encrypted;
          OZ(account_security::encrypt_passwd(password, encrypted, buffer, ENC_BUF_LEN));
          password = encrypted;
        }
      }
      OZ(request.users_passwd_.push_back(password));
    }
    OZ(append_privilege_columns(request.column_names_priv_, columns));
    if (OB_SUCC(ret)) {
      const auto actor = read_access_actor(ctx);
      if (actor.code != OB_SUCCESS) {
        ret = actor.code;
      } else {
        request.grantor_ = syntax_text(rust::Slice<const uint8_t>(actor.name.data(), actor.name.size()));
        request.grantor_host_ = syntax_text(rust::Slice<const uint8_t>(actor.host.data(), actor.host.size()));
        OZ(share::local_ddl_serial_call([&] { return ctx.root_command_service().grant(request); }));
      }
    }
  }
  return ret;
}

int32_t apply_global_revoke(const ObExecContext &ctx, int64_t mask, bool all, uint64_t member,
    rust::Slice<const uint8_t> ddl_sql) noexcept
{
  ObRevokeUserArg request;
  request.priv_set_ = mask;
  request.revoke_all_ = all;
  request.user_id_ = member;
  request.ddl_stmt_str_ = syntax_text(ddl_sql);
  return share::local_ddl_serial_call([&] { return ctx.root_command_service().revoke_user(request); });
}

int32_t apply_database_revoke(const ObExecContext &ctx, rust::Slice<const uint8_t> db, int64_t mask,
    uint64_t member, rust::Slice<const uint8_t> ddl_sql) noexcept
{
  ObRevokeDBArg request;
  request.db_ = syntax_text(db);
  request.priv_set_ = mask;
  request.user_id_ = member;
  request.ddl_stmt_str_ = syntax_text(ddl_sql);
  return share::local_ddl_serial_call([&] { return ctx.root_command_service().revoke_database(request); });
}

template <typename Request>
static void initialize_object_revoke(Request &request, AccessTargetInput target, int64_t mask,
    AccessActorInput actor, uint64_t member, rust::Slice<const uint8_t> ddl_sql)
{
  request.db_ = syntax_text(target.database);
  request.priv_set_ = mask;
  request.obj_id_ = target.id;
  request.obj_type_ = static_cast<uint64_t>(access_privilege_object(target.kind));
  request.grantor_id_ = 0;
  request.grantor_ = syntax_text(actor.name);
  request.grantor_host_ = syntax_text(actor.host);
  request.user_id_ = member;
  request.ddl_stmt_str_ = syntax_text(ddl_sql);
}

int32_t apply_table_revoke(const ObExecContext &ctx, AccessTargetInput target, int64_t mask,
    rust::Slice<const AccessColumnInput> columns, AccessActorInput actor, uint64_t member,
    rust::Slice<const uint8_t> ddl_sql) noexcept
{
  int ret = OB_SUCCESS;
  ObRevokeTableArg request;
  initialize_object_revoke(request, target, mask, actor, member, ddl_sql);
  request.table_ = syntax_text(target.name);
  if (OB_FAIL(append_privilege_columns(request.column_names_priv_, columns))) {
  } else {
    DEBUG_SYNC(BEFORE_REVOKE_TABLE);
    ret = share::local_ddl_serial_call([&] { return ctx.root_command_service().revoke_table(request); });
  }
  return ret;
}

int32_t apply_routine_revoke(const ObExecContext &ctx, AccessTargetInput target, int64_t mask,
    AccessActorInput actor, uint64_t member, rust::Slice<const uint8_t> ddl_sql) noexcept
{
  ObRevokeRoutineArg request;
  initialize_object_revoke(request, target, mask, actor, member, ddl_sql);
  request.routine_ = syntax_text(target.name);
  return share::local_ddl_serial_call([&] { return ctx.root_command_service().revoke_routine(request); });
}
} // namespace command
} // namespace oceanbase::sql
