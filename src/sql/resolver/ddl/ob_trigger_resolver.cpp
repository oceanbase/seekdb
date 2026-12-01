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
#include "sql/resolver/ddl/ob_trigger_resolver.h"
#include "sql/resolver/ddl/ob_trigger_source_builder.h"
#include "sql/resolver/ddl/ob_create_routine_resolver.h"
#include "sql/pl/ob_pl_package.h"
#include "sql/pl/ob_pl_build.h"
#include "share/schema/ob_trigger_info.h"

namespace oceanbase
{
namespace sql
{
using namespace common;
using namespace obcall;
using namespace share::schema;
using namespace pl;

namespace command
{
struct TriggerDefinitionAdapter
{
  ObTriggerResolver &resolver;
  TriggerMutationStmt *statement = nullptr;

  RoutineActorFact begin_create();
  TriggerTableFact prepare_header(const TriggerHeader &header);
  TriggerReferenceFact prepare_order(const peg::Node &reference, bool follows);
  int compile_body(const peg::Node &body);
  TriggerDropFact read_drop_target(const peg::Node &name);
};

static rust::Vec<uint8_t> trigger_bytes(const ObString &text)
{
  rust::Vec<uint8_t> bytes;
  bytes.reserve(text.length());
  for (const uint8_t byte : sql_bytes(text)) {
    bytes.push_back(byte);
  }
  return bytes;
}

RoutineActorFact TriggerDefinitionAdapter::begin_create()
{
  RoutineActorFact actor{};
  if (OB_ISNULL(statement = resolver.create_stmt<TriggerCreateStmt>())) {
    actor.code = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_ISNULL(resolver.session_info_) || OB_ISNULL(resolver.schema_checker_) ||
             OB_ISNULL(resolver.schema_checker_->get_schema_guard()) || OB_ISNULL(resolver.allocator_)) {
    actor.code = OB_ERR_UNEXPECTED;
  } else {
    const auto &session = *resolver.session_info_;
    actor.username = trigger_bytes(session.get_user_name());
    actor.host = trigger_bytes(session.get_host_name());
    actor.superuser = session.has_user_super_privilege();
    actor.internal = session.is_inner();
  }
  return actor;
}

TriggerTableFact TriggerDefinitionAdapter::prepare_header(const TriggerHeader &header)
{
  int ret = OB_SUCCESS;
  TriggerTableFact result{};
  auto &arg = static_cast<TriggerCreateStmt &>(*statement).physical();
  auto &trigger = arg.trigger_info_;
  arg.with_replace_ = false;
  trigger.set_owner_id(resolver.session_info_->get_user_id());
  ObString name;
  if (OB_FAIL(resolver.store_definer(syntax_text(header.definer.username), syntax_text(header.definer.host),
      header.definer.explicitly_named, trigger))) {
  } else if (OB_ISNULL(resolver.params_.syntax_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(resolver.resolve_schema_name(header.name, arg.trigger_database_, name))) {
  } else if (OB_FAIL(trigger.set_trigger_name(name))) {
  } else {
    ObString definition = resolver.params_.syntax_->source(header.definition);
    if (OB_FAIL(ObSQLUtils::convert_sql_text_to_schema_for_storing(*resolver.allocator_,
        resolver.session_info_->get_dtc_params(), definition))) {
    } else if (OB_FAIL(trigger.set_trigger_body(definition))) {
    } else {
      trigger.set_simple_dml_type();
      if (header.after) {
        trigger.add_after_row();
      } else {
        trigger.add_before_row();
      }
      switch (header.event) {
        case TriggerEvent::Insert: trigger.add_insert_event(); break;
        case TriggerEvent::Update: trigger.add_update_event(); break;
        case TriggerEvent::Delete: trigger.add_delete_event(); break;
      }
      trigger.set_enable();
      OZ (trigger.set_ref_old_name(ObTriggerResolver::REF_OLD));
      OZ (trigger.set_ref_new_name(ObTriggerResolver::REF_NEW));
      OZ (trigger.set_ref_parent_name(ObTriggerResolver::REF_PARENT));
      OZ (resolver.resolve_schema_name(header.table, arg.base_object_database_, arg.base_object_name_));
      OZ (resolver.resolve_base_object(arg, false));
      if (OB_SUCC(ret)) {
        result.database = trigger_bytes(arg.base_object_database_);
        result.table = trigger_bytes(arg.base_object_name_);
      }
    }
  }
  result.code = ret;
  return result;
}

TriggerReferenceFact TriggerDefinitionAdapter::prepare_order(const peg::Node &reference, bool follows)
{
  int ret = OB_SUCCESS;
  auto &trigger = static_cast<TriggerCreateStmt &>(*statement).physical().trigger_info_;
  TriggerReferenceFact fact{};
  ObString db_name;
  ObString ref_name;
  trigger.set_order_type(follows ? ObTriggerInfo::OT_FOLLOWS : ObTriggerInfo::OT_PRECEDES);
  if (OB_FAIL(resolver.resolve_schema_name(reference, db_name, ref_name))) {
  } else if (OB_FAIL(trigger.set_ref_trg_db_name(db_name))) {
  } else if (OB_FAIL(trigger.set_ref_trg_name(ref_name))) {
  } else {
    fact.name = trigger_bytes(ref_name);
    fact.has_database = !db_name.empty();
    if (fact.has_database) {
      const ObTriggerInfo *existing = nullptr;
      if (ref_name.empty()) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(resolver.schema_checker_->get_trigger_info(db_name, ref_name, existing))) {
      } else if (existing != nullptr) {
        fact.found = true;
        fact.same_table_and_event = ObTriggerInfo::is_same_timing_event(trigger, *existing)
            && trigger.get_base_object_id() == existing->get_base_object_id();
      }
    }
  }
  fact.code = ret;
  return fact;
}

int TriggerDefinitionAdapter::compile_body(const peg::Node &body)
{
  int ret = OB_SUCCESS;
  auto &arg = static_cast<TriggerCreateStmt &>(*statement).physical();
  const ObTableSchema *table = nullptr;
  if (OB_FAIL(resolver.resolve_trigger_body(body, arg))) {
  } else if (OB_FAIL(resolver.fill_package_info(arg.trigger_info_))) {
  } else if (OB_FAIL(resolver.schema_checker_->get_schema_guard()->get_table_schema(
      arg.trigger_info_.get_base_object_id(), table))) {
  } else if (OB_ISNULL(table)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(arg.based_schema_object_infos_.push_back(
      ObBasedSchemaObjectInfo(table->get_table_id(), TABLE_SCHEMA, table->get_schema_version())))) {
  } else {
    arg.error_info_.collect_error_info(&arg.trigger_info_);
  }
  return ret;
}

TriggerDropFact TriggerDefinitionAdapter::read_drop_target(const peg::Node &name)
{
  int ret = OB_SUCCESS;
  TriggerDropFact fact{};
  ObString database;
  ObString trigger_name;
  if (OB_ISNULL(statement = resolver.create_stmt<TriggerMutationStmt>())) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_ISNULL(resolver.session_info_) || OB_ISNULL(resolver.schema_checker_) ||
             OB_ISNULL(resolver.schema_checker_->get_schema_guard())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(resolver.resolve_schema_name(name, database, trigger_name))) {
  } else {
    auto &guard = *resolver.schema_checker_->get_schema_guard();
    const ObDatabaseSchema *db_schema = nullptr;
    const ObTriggerInfo *trigger = nullptr;
    const ObTableSchema *table = nullptr;
    if (OB_FAIL(guard.get_database_schema(database, db_schema))) {
    } else if (OB_ISNULL(db_schema)) {
      ret = OB_ERR_BAD_DATABASE;
      LOG_USER_ERROR(OB_ERR_BAD_DATABASE, database.length(), database.ptr());
    } else if (db_schema->is_or_in_recyclebin()) {
      ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
    } else if (db_schema->get_database_id() == OB_INVALID_ID) {
      ret = OB_ERR_BAD_DATABASE;
    } else if (OB_FAIL(guard.get_trigger_info(db_schema->get_database_id(), trigger_name, trigger))) {
    } else if (OB_ISNULL(trigger)) {
      ret = OB_ERR_TRIGGER_NOT_EXIST;
    } else if (trigger->is_in_recyclebin()) {
      ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
    } else if (OB_FAIL(guard.get_table_schema(trigger->get_base_object_id(), table))) {
    } else if (OB_ISNULL(table)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      fact.exists = true;
      fact.table = trigger_bytes(table->get_table_name_str());
    }

    if (ret == OB_ERR_BAD_DATABASE || ret == OB_ERR_TRIGGER_NOT_EXIST) {
      ret = OB_SUCCESS;
    }
    if (OB_SUCC(ret)) {
      fact.database = trigger_bytes(database);
      fact.name = trigger_bytes(trigger_name);
    }
  }
  fact.code = ret;
  return fact;
}

RoutineActorFact begin_trigger_definition(TriggerDefinitionAdapter &ctx) noexcept
{
  return ctx.begin_create();
}

TriggerTableFact prepare_trigger_header(TriggerDefinitionAdapter &ctx, TriggerHeader header) noexcept
{
  return ctx.prepare_header(header);
}

TriggerReferenceFact prepare_trigger_order(TriggerDefinitionAdapter &ctx, const peg::Node &reference,
    bool follows) noexcept
{
  return ctx.prepare_order(reference, follows);
}

int32_t compile_trigger_body(TriggerDefinitionAdapter &ctx, const peg::Node &body) noexcept
{
  return ctx.compile_body(body);
}

TriggerDropFact read_trigger_drop_target(TriggerDefinitionAdapter &ctx, const peg::Node &name) noexcept
{
  return ctx.read_drop_target(name);
}
} // namespace command

int ObTriggerResolver::resolve(const peg::Node &statement)
{
  int ret = OB_SUCCESS;
  command::TriggerDefinitionAdapter adapter{*this};
  auto binding = command::bind_trigger_definition(statement, adapter);
  using Status = command::TriggerBindingStatus;
  switch (binding->trigger_status()) {
    case Status::Bound:
      adapter.statement->set_request(std::move(binding));
      break;
    case Status::WrongStatement:
      ret = OB_INVALID_ARGUMENT;
      break;
    case Status::CatalogError:
      ret = binding->trigger_error_code();
      break;
    case Status::DefinerDenied:
      ret = OB_ERR_NO_PRIVILEGE;
      LOG_WARN("no privilege", K(ret));
      break;
    case Status::OrderReference: {
      const auto reference = binding->trigger_order_name();
      const auto name = ObString(static_cast<int32_t>(reference.size()),
          reinterpret_cast<const char *>(reference.data()));
      ObCStringHelper helper;
      ret = OB_ERR_TRG_ORDER;
      LOG_MYSQL_USER_ERROR(OB_ERR_TRG_ORDER, helper.convert(name));
      break;
    }
    case Status::Missing:
      ret = OB_ERR_TRIGGER_NOT_EXIST;
      LOG_MYSQL_USER_ERROR(OB_ERR_TRIGGER_NOT_EXIST);
      break;
  }
  return ret;
}

int ObTriggerResolver::store_definer(const ObString &username, const ObString &host, bool explicitly_named,
    ObTriggerInfo &trigger)
{
  int ret = OB_SUCCESS;
  if (explicitly_named) {
    const ObUserInfo *user = nullptr;
    if (OB_FAIL(schema_checker_->get_schema_guard()->get_user_info(username, host, user))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_ISNULL(user)) {
      LOG_USER_WARN(OB_ERR_USER_NOT_EXIST, username.length(), username.ptr());
      pl::ObPL::insert_error_msg(OB_ERR_USER_NOT_EXIST);
    }
  }
  if (OB_SUCC(ret)) {
    char text[OB_MAX_USER_NAME_LENGTH + OB_MAX_HOST_NAME_LENGTH + 2] = {};
    snprintf(text, sizeof(text), "%.*s@%.*s", username.length(), username.ptr(), host.length(), host.ptr());
    ObString qualified(text);
    if (OB_FAIL(ObSQLUtils::convert_sql_text_to_schema_for_storing(
        *allocator_, session_info_->get_dtc_params(), qualified))) {
    } else {
      ret = trigger.set_trigger_priv_user(qualified);
    }
  }
  return ret;
}

int ObTriggerResolver::resolve_trigger_body(const peg::Node &parse_node,
                                            ObCreateTriggerArg &trigger_arg)
{
  int ret = OB_SUCCESS;
  ObTriggerInfo &trigger_info = trigger_arg.trigger_info_;
  ObString tg_body;
  CK (OB_NOT_NULL(session_info_));
  CK (OB_NOT_NULL(params_.syntax_));
  OX (tg_body = params_.syntax_->source(parse_node));
  OZ (ObTriggerSourceBuilder::build_package_source(
      trigger_info,
      trigger_arg.base_object_database_,
      trigger_arg.base_object_name_,
      tg_body,
      session_info_->get_dtc_params()));
  if (OB_SUCC(ret)) {
    ObString procedure_source;
    ObParser parser(*allocator_, session_info_->get_sql_mode());
    ParsedSql syntax;
    OZ (ObTriggerSourceBuilder::build_procedure_source(
        trigger_info,
        *allocator_,
        trigger_arg.base_object_database_,
        trigger_arg.base_object_name_,
        tg_body,
        session_info_->get_dtc_params(),
        procedure_source));
    OZ (parser.parse_routine_body(procedure_source, syntax));
    if (OB_SUCC(ret)) {
      params_.tg_timing_event_ = static_cast<int64_t>(trigger_info.get_timing_event());
      HEAP_VAR(ObCreateRoutineResolver, resolver, params_) {
        bool saved_trigger_flag = session_info_->is_for_trigger_package();
        session_info_->set_for_trigger_package(true);
        const ParsedSql *saved_syntax = params_.syntax_;
        params_.syntax_ = &syntax;
        OZ (resolver.resolve(*syntax.statement()));
        params_.syntax_ = saved_syntax;
        // Regardless of whether the execution is successful, restore the original value of this variable
        session_info_->set_for_trigger_package(saved_trigger_flag);
      }
    }
  }
  return ret;
}

int ObTriggerResolver::resolve_schema_name(const peg::Node &parse_node,
                                           ObString &database_name,
                                           ObString &schema_name)
{
  int ret = OB_SUCCESS;
  OV (OB_NOT_NULL(session_info_));
  OZ (ObResolverUtils::resolve_sp_name(*session_info_, peg::name_parts(parse_node), *allocator_, database_name, schema_name));
  return ret;
}



int ObTriggerResolver::fill_package_info(ObTriggerInfo &trigger_info)

{
  int ret = OB_SUCCESS;
  char buf[OB_MAX_PROC_ENV_LENGTH];
  int64_t pos = 0;
  ObString pl_exec_env;
  OV (OB_NOT_NULL(session_info_));
  OZ (ObExecEnv::gen_exec_env(*session_info_, buf, OB_MAX_PROC_ENV_LENGTH, pos));
  OX (pl_exec_env.assign_ptr(buf, static_cast<int32_t>(pos)));
  OX (trigger_info.set_package_flag(0));
  OZ (trigger_info.set_package_exec_env(pl_exec_env));
  OX (trigger_info.set_sql_mode(session_info_->get_sql_mode()));
  return ret;
}

int ObTriggerResolver::resolve_base_object(ObCreateTriggerArg &tg_arg,
                                           bool search_public_schema) {
  int ret = OB_SUCCESS;
  uint64_t tg_db_id = OB_INVALID_ID;
  ObTriggerInfo &tg_info = tg_arg.trigger_info_;

  ObSchemaGetterGuard *schema_guard = schema_checker_->get_schema_guard();
  const ObTableSchema *table_schema = NULL;
  OV (OB_NOT_NULL(schema_guard));
  OZ (schema_checker_->get_database_id(tg_arg.trigger_database_, tg_db_id));
  OZ (schema_guard->get_table_schema( tg_arg.base_object_database_,
                                     tg_arg.base_object_name_,
                                     false/*is_index*/, table_schema));
  if (OB_FAIL(ret)) {
  } else if (OB_ISNULL(table_schema)) {
    ret = OB_TABLE_NOT_EXIST;
    ObCStringHelper names;
    LOG_MYSQL_USER_ERROR(OB_TABLE_NOT_EXIST, names.convert(tg_arg.base_object_database_),
                          names.convert(tg_arg.base_object_name_));
  }
  if (OB_FAIL(ret)) {
  } else if (OB_ISNULL(table_schema)) {
    ret = OB_ERR_BAD_TABLE;
  } else if (table_schema->is_in_recyclebin()) {
    ret = OB_ERR_OPERATION_ON_RECYCLE_OBJECT;
  } else if (!table_schema->is_user_table()) {
    ret = OB_NOT_SUPPORTED;
    LOG_USER_ERROR(OB_NOT_SUPPORTED, "simple dml trigger isn't used on user table");
  } else {
    uint64_t trigger_id = OB_INVALID_ID;
    const ObTriggerInfo *trigger_info = NULL;

    const ObIArray<uint64_t> &trigger_list = table_schema->get_trigger_list();
    if (tg_db_id != table_schema->get_database_id()) {
      ret = OB_ERR_TRIGGER_IN_WRONG_SCHEMA;
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < trigger_list.count(); i++) {
      OX (trigger_id = trigger_list.at(i));
      OZ (schema_guard->get_trigger_info( trigger_id, trigger_info), trigger_id);
      OV (OB_NOT_NULL(trigger_info), OB_ERR_UNEXPECTED, trigger_id);
    }
  }
  if (OB_SUCC(ret)) {
    tg_info.set_database_id(tg_db_id);
    tg_info.set_base_object_type(TABLE_SCHEMA);
    tg_info.set_base_object_id(table_schema->get_table_id());
  }
  return ret;
}

int ObTriggerResolver::analyze_trigger(ObSchemaGetterGuard &schema_guard,
                                       ObSQLSessionInfo *session_info,
                                       ObPlanCache &plan_cache,
                                       ObIPLSqlRuntime *pl_sql_runtime,
                                       pl::ObPL *pl_engine,
                                       ObMySQLProxy *sql_proxy,
                                       ObIAllocator &allocator,
                                       const ObTriggerInfo &trigger_info,
                                       const ObString &db_name,
                                       ObIArray<ObDependencyInfo> &dep_infos)
{
  int ret = OB_SUCCESS;
  CK (OB_LIKELY(OB_NOT_NULL(session_info)));
  CK (OB_LIKELY(OB_NOT_NULL(sql_proxy)));
  if (OB_SUCC(ret)) {
    HEAP_VARS_2((ObPLPackageAST, package_spec_ast, allocator),
                  (ObPLPackageAST, package_body_ast, allocator)) {
      ObPLPackageGuard package_guard{};
      const ObString &pkg_name = trigger_info.get_package_body_info().get_package_name();
      ObString source;
      ObPLBuilder builder(
          allocator, *session_info, plan_cache, pl_sql_runtime, pl_engine, nullptr, nullptr,
          schema_guard, package_guard, *sql_proxy);
      const ObPackageInfo &package_spec_info = trigger_info.get_package_spec_info();
      OZ (package_spec_ast.init(db_name,
                                package_spec_info.get_package_name(),
                                PL_PACKAGE_SPEC,
                                package_spec_info.get_database_id(),
                                package_spec_info.get_package_id(),
                                package_spec_info.get_schema_version(),
                                NULL));
      OZ (ObTriggerSourceBuilder::generate_package_source(
          trigger_info.get_trigger_spec_package_id(trigger_info.get_trigger_id()),
          source, true, schema_guard, allocator));
      OZ (builder.analyze_package(source, NULL, package_spec_ast, true));
      OZ (package_body_ast.init(db_name,
                                pkg_name,
                                PL_PACKAGE_BODY,
                                trigger_info.get_package_body_info().get_database_id(),
                                trigger_info.get_package_body_info().get_package_id(),
                                trigger_info.get_package_body_info().get_schema_version(),
                                &package_spec_ast));
      OZ (ObTriggerSourceBuilder::generate_package_source(
          trigger_info.get_trigger_body_package_id(trigger_info.get_trigger_id()),
          source, false, schema_guard, allocator));
      OZ (builder.analyze_package(source,
                                   &(package_spec_ast.get_body()->get_namespace()),
                                   package_body_ast,
                                   true));
      if (OB_SUCC(ret)) {
        OX (const_cast<ObTriggerInfo&>(trigger_info).set_analyze_flag(package_body_ast.get_analyze_flag()));
      }
    }
  }
  return ret;
}


const ObString ObTriggerResolver::REF_OLD = "OLD";
const ObString ObTriggerResolver::REF_NEW = "NEW";
const ObString ObTriggerResolver::REF_PARENT = "PARENT";

} // namespace sql
} // namespace oceanbase


// ===== trigger package source macro DSL (moved together with the function family from trigger_info.cpp) =====
#define MODE_DELIMITER  ('`')

/************************* mysql mode package *************************/
#define SPEC_BEGIN_MYSQL \
  "PACKAGE %c%.*s%c \n"
#define SPEC_BEFORE_ROW_MYSQL \
  "PROCEDURE before_row(IN OLD %c%.*s%c.%c%.*s%c%%ROWTYPE, INOUT NEW %c%.*s%c.%c%.*s%c%%ROWTYPE);\n"
#define SPEC_AFTER_ROW_MYSQL \
  "PROCEDURE after_row(IN OLD %c%.*s%c.%c%.*s%c%%ROWTYPE, IN NEW %c%.*s%c.%c%.*s%c%%ROWTYPE);\n"
#define SPEC_END_MYSQL \
  "END;\n"

#define PACKAGE_SPEC_FMT_MYSQL \
  SPEC_BEGIN_MYSQL \
  SPEC_BEFORE_ROW_MYSQL \
  SPEC_AFTER_ROW_MYSQL \
  SPEC_END_MYSQL

#define BODY_BEGIN_MYSQL \
  "PACKAGE BODY %c%.*s%c \n"
#define BODY_BEFORE_ROW_MYSQL \
  "PROCEDURE before_row(IN OLD %c%.*s%c.%c%.*s%c%%ROWTYPE, INOUT NEW %c%.*s%c.%c%.*s%c%%ROWTYPE) \n" \
  "BEGIN\n" \
  "%.*s%s" \
  "END;\n"
#define BODY_AFTER_ROW_MYSQL \
  "PROCEDURE after_row(IN OLD %c%.*s%c.%c%.*s%c%%ROWTYPE, IN NEW %c%.*s%c.%c%.*s%c%%ROWTYPE) \n" \
  "BEGIN\n" \
  "%.*s%s" \
  "END;\n"
#define BODY_END_MYSQL \
  "END;\n"

#define PACKAGE_BODY_FMT_MYSQL \
  BODY_BEGIN_MYSQL \
  BODY_BEFORE_ROW_MYSQL \
  BODY_AFTER_ROW_MYSQL \
  BODY_END_MYSQL  \
/************************* mysql mode package *************************/

/************************* mysql mode procedure *************************/
#define TRIGGER_PROCEDURE_MYSQL \
  "CREATE PROCEDURE %c%.*s%c(IN OLD %c%.*s%c.%c%.*s%c%%ROWTYPE, %.*s NEW %c%.*s%c.%c%.*s%c%%ROWTYPE) \n" \
  "%.*s \n"
/************************* mysql mode procedure *************************/

namespace oceanbase
{
namespace sql
{

void ObTriggerSourceBuilder::calculate_source_sizes(const ObTriggerInfo &trigger_info,
                                             const ObString &base_object_database,
                                             const ObString &base_object_name,
                                             int64_t &spec_size, int64_t &body_size)
{
  const int64_t spec_params_size = trigger_info.get_trigger_name().length() +
                                   base_object_database.length() * 4 +
                                   base_object_name.length() * 4;
  const int64_t body_params_size = spec_params_size + trigger_info.get_trigger_body().length();
  spec_size = STRLEN(PACKAGE_SPEC_FMT_MYSQL) + spec_params_size;
  body_size = STRLEN(PACKAGE_BODY_FMT_MYSQL) + body_params_size;
  return;
}

int ObTriggerSourceBuilder::fill_package_spec(const ObTriggerInfo &trigger_info,
                                            const ObString &base_object_database,
                                            const ObString &base_object_name,
                                            const int64_t spec_size,
                                            ObString &spec_source,
                                            ObIAllocator &alloc)
{
  int ret = OB_SUCCESS;
  const ObString &trigger_name = trigger_info.get_trigger_name();
  char delimiter = MODE_DELIMITER;
  char *buf = static_cast<char *>(alloc.alloc(spec_size));
  int64_t buf_len = spec_size;
  int64_t pos = 0;
  OV (OB_NOT_NULL(buf), OB_ALLOCATE_MEMORY_FAILED);
  OZ (BUF_PRINTF(SPEC_BEGIN_MYSQL,
                 delimiter, trigger_name.length(), trigger_name.ptr(), delimiter));
  if (OB_SUCC(ret)) {
    OZ (fill_row_routine_spec(SPEC_BEFORE_ROW_MYSQL,
                              trigger_info, base_object_database,
                              base_object_name, buf, buf_len, pos, true));
    OZ (fill_row_routine_spec(SPEC_AFTER_ROW_MYSQL,
                              trigger_info, base_object_database,
                              base_object_name, buf, buf_len, pos, false));
  }
  OZ (BUF_PRINTF(SPEC_END_MYSQL));
  OX (spec_source.assign_ptr(buf, static_cast<int32_t>(pos)));
  OX (LOG_DEBUG("TRIGGER", K(spec_source)));
  return ret;
}

int ObTriggerSourceBuilder::fill_package_body(const ObTriggerInfo &trigger_info,
                                            const ObString &base_object_database,
                                            const ObString &base_object_name,
                                            const int64_t body_size,
                                            const TriggerContext &trigger_ctx,
                                            ObString &body_source,
                                            ObIAllocator &alloc)
{
  int ret = OB_SUCCESS;
  const ObString &trigger_name = trigger_info.get_trigger_name();
  char delimiter = MODE_DELIMITER;
  char *buf = static_cast<char *>(alloc.alloc(body_size));
  int64_t buf_len = body_size;
  int64_t pos = 0;
  OV (OB_NOT_NULL(buf), OB_ALLOCATE_MEMORY_FAILED);
  OZ (BUF_PRINTF(BODY_BEGIN_MYSQL,
                 delimiter, trigger_name.length(), trigger_name.ptr(), delimiter));
  if (OB_SUCC(ret)) {
    OZ (fill_row_routine_body(trigger_info, base_object_database, base_object_name,
                              trigger_ctx, buf, buf_len, pos, true));
    OZ (fill_row_routine_body(trigger_info, base_object_database, base_object_name,
                              trigger_ctx, buf, buf_len, pos, false));
  }
  OZ (BUF_PRINTF(BODY_END_MYSQL));
  OX (body_source.assign_ptr(buf, static_cast<int32_t>(pos)));
  return ret;
}

}  // namespace sql
}  // namespace oceanbase

namespace oceanbase
{
namespace sql
{

int ObTriggerSourceBuilder::generate_simple(const ObTriggerInfo &trigger_info,
                                             const ObString &base_object_database,
                                             const ObString &base_object_name,
                                             const ObString &trigger_body,
                                             const ObDataTypeCastParams &dtc_params,
                                             ObString &spec_source,
                                             ObString &body_source,
                                             ObIAllocator &alloc,
                                             const PackageSourceType type)
{
  int ret = OB_SUCCESS;
  ObString *declare_str = NULL;
  ObString *execute_str = NULL;
  ObString *tg_body = NULL;
  TriggerContext trigger_ctx;
  int64_t spec_size = 0;
  int64_t body_size = 0;

  OX (trigger_ctx.select_simple_sections(trigger_info, declare_str, execute_str, tg_body));
  OX (LOG_DEBUG("TRIGGER", K(*declare_str), K(*execute_str)));
  OV (OB_NOT_NULL(declare_str) && OB_NOT_NULL(execute_str) && OB_NOT_NULL(tg_body));

  OX (*tg_body = trigger_body);
  OZ (ObSQLUtils::convert_sql_text_to_schema_for_storing(alloc, dtc_params, *tg_body));
  OX (calculate_source_sizes(trigger_info, base_object_database, base_object_name, spec_size, body_size));
  if (BODY_ONLY != type) {
    OZ (fill_package_spec(trigger_info, base_object_database, base_object_name,
                          spec_size, spec_source, alloc));
  }
  if (SPEC_ONLY != type) {
    OZ (fill_package_body(trigger_info, base_object_database, base_object_name,
                          body_size, trigger_ctx, body_source, alloc));
  }
  OX (LOG_INFO("TRIGGER", K(spec_source), K(body_source)));
  return ret;
}

}  // namespace sql
}  // namespace oceanbase

namespace oceanbase
{
namespace sql
{

int ObTriggerSourceBuilder::generate_package_source(const uint64_t tg_package_id,
                                      common::ObString &source,
                                      bool is_header,
                                      share::schema::ObSchemaGetterGuard &schema_guard,
                                      common::ObIAllocator &alloc)
{
  int ret = OB_SUCCESS;
  ParsedSql syntax;
  const ObTriggerInfo *trigger_info = nullptr;
  OZ (schema_guard.get_trigger_info(ObTriggerInfo::get_package_trigger_id(tg_package_id), trigger_info));
  CK (OB_NOT_NULL(trigger_info));
  if (OB_SUCC(ret)) {
    ObParser parser(alloc, trigger_info->get_sql_mode());
    OZ (parser.parse(trigger_info->get_trigger_body(), syntax, TRIGGER_MODE));
    CK (OB_NOT_NULL(syntax.statement()));
    const ObSimpleTableSchemaV2 *table_schema = nullptr;
    const ObDatabaseSchema *base_db_schema = nullptr;
    ObString spec_source;
    ObString body_source;
    OZ (schema_guard.get_simple_table_schema(trigger_info->get_base_object_id(), table_schema));
    CK (OB_NOT_NULL(table_schema));
    OZ (schema_guard.get_database_schema(table_schema->get_database_id(), base_db_schema));
    CK (OB_NOT_NULL(base_db_schema));
    if (OB_SUCC(ret)) {
      const auto &body = peg::trigger_body(peg::trigger_definition(*syntax.statement()));
      OZ (generate_simple(*trigger_info, base_db_schema->get_database_name_str(),
                           table_schema->get_table_name_str(), syntax.source(body),
                           ObDataTypeCastParams(), spec_source, body_source,
                           alloc, is_header ? SPEC_ONLY : BODY_ONLY));
    }
    OX (source = is_header ? spec_source : body_source);
  }
  return ret;
}

int ObTriggerSourceBuilder::replace_table_name_in_body(ObTriggerInfo &trigger_info,
                                              common::ObIAllocator &alloc,
                                              const common::ObString &base_object_database,
                                              const common::ObString &base_object_name)
{
  UNUSED(base_object_database);
  int ret = OB_SUCCESS;
  ObParser parser(alloc, trigger_info.get_sql_mode());
  ParsedSql syntax;
  OZ (parser.parse(trigger_info.get_trigger_body(), syntax, TRIGGER_MODE));
  CK (OB_NOT_NULL(syntax.statement()));
  if (OB_SUCC(ret)) {
    const auto names = peg::name_parts(peg::trigger_table(peg::trigger_definition(*syntax.statement())));
    const auto &table = names[names.size() - 1];
    const auto span = table.span();
    const ObString source = syntax.source();
    ObSqlString rewritten;
    OZ (rewritten.append(source.ptr(), span.start));
    OZ (rewritten.append("`"));
    for (int64_t i = 0; OB_SUCC(ret) && i < base_object_name.length(); ++i) {
      if (base_object_name.ptr()[i] == '`') {
        OZ (rewritten.append("``"));
      } else {
        OZ (rewritten.append(base_object_name.ptr() + i, 1));
      }
    }
    OZ (rewritten.append("`"));
    OZ (rewritten.append(source.ptr() + span.end, source.length() - span.end));
    OZ (trigger_info.set_trigger_body(rewritten.string()));
  }
  return ret;
}

}  // namespace sql
}  // namespace oceanbase

namespace oceanbase
{
namespace sql
{

int ObTriggerSourceBuilder::build_package_source(
    ObTriggerInfo &trigger_info,
    const ObString &base_object_database,
    const ObString &base_object_name,
    const ObString &trigger_body,
    const ObDataTypeCastParams &dtc_params)
{

  int ret = OB_SUCCESS;
  ObString spec_source;
  ObString body_source;
  ObIAllocator *allocator = trigger_info.get_allocator();
  OV (OB_NOT_NULL(allocator));
  if (OB_SUCC(ret)) {
    OZ (generate_simple(trigger_info, base_object_database, base_object_name,
                        trigger_body, dtc_params,
                        spec_source, body_source, *allocator));
  }
  OZ (trigger_info.set_package_spec_source(spec_source));
  OZ (trigger_info.set_package_body_source(body_source));
  return ret;
}

int ObTriggerSourceBuilder::build_procedure_source(
    const ObTriggerInfo &trigger_info,
    ObIAllocator &allocator,
    const common::ObString &base_object_database,
    const common::ObString &base_object_name,
    const ObString &trigger_body,
    const ObDataTypeCastParams &dtc_params,
    ObString &procedure_source)
{
  int ret = OB_SUCCESS;
  ObString proc_source;
  int64_t proc_size = 0;
  int64_t proc_params_size;
  ObString tg_body;
  char *buf = NULL;
  int64_t buf_len = 0;
  int64_t pos = 0;
  char delimiter = MODE_DELIMITER;
  int32_t param_new_inout_len = trigger_info.has_after_row_point() ? 2 : 5; // IN or INOUT
  tg_body = trigger_body;
  if (OB_SUCC(ret)) {
    proc_params_size = trigger_info.get_trigger_name().length() +
                       base_object_database.length() * 2 +
                       base_object_name.length() * 2 +
                       param_new_inout_len;
    proc_size = proc_params_size + tg_body.length() + STRLEN(TRIGGER_PROCEDURE_MYSQL);
    buf = static_cast<char *>(allocator.alloc(proc_size));
    buf_len = proc_size;
    OV (OB_NOT_NULL(buf), OB_ALLOCATE_MEMORY_FAILED);
    OZ (BUF_PRINTF(TRIGGER_PROCEDURE_MYSQL,
                   delimiter, trigger_info.get_trigger_name().length(),
                   trigger_info.get_trigger_name().ptr(), delimiter,
                   delimiter, base_object_database.length(), base_object_database.ptr(), delimiter,
                   delimiter, base_object_name.length(), base_object_name.ptr(), delimiter,
                   param_new_inout_len, trigger_info.has_after_row_point() ? "IN" : "INOUT",
                   delimiter, base_object_database.length(), base_object_database.ptr(), delimiter,
                   delimiter, base_object_name.length(), base_object_name.ptr(), delimiter,
                   tg_body.length(), tg_body.ptr()));
    OX (procedure_source.assign_ptr(buf, static_cast<int32_t>(pos)));
  }
  return ret;
}

}  // namespace sql
}  // namespace oceanbase

namespace oceanbase
{
namespace sql
{

void ObTriggerSourceBuilder::TriggerContext::select_simple_sections(
    const ObTriggerInfo &trigger_info,
    ObString *&declaration,
    ObString *&execution,
    ObString *&body)
{
  if (trigger_info.has_before_row_point()) {
    declaration = &before_row_declare_;
    execution = &before_row_execute_;
  } else if (trigger_info.has_after_row_point()) {
    declaration = &after_row_declare_;
    execution = &after_row_execute_;
  }
  body = &trigger_body_;
}

int ObTriggerSourceBuilder::fill_row_routine_body(const ObTriggerInfo &trigger_info,
                                         const ObString &base_object_database,
                                         const ObString &base_object_name,
                                         const TriggerContext &trigger_ctx,
                                         char *buf, int64_t buf_len, int64_t &pos,
                                         const bool is_before_row)
{
  int ret = OB_SUCCESS;
  char delimiter = MODE_DELIMITER;
  const char *body_fmt = is_before_row ? BODY_BEFORE_ROW_MYSQL : BODY_AFTER_ROW_MYSQL;
  OV (OB_NOT_NULL(body_fmt));
  OV (OB_NOT_NULL(buf));
  OV (!base_object_database.empty());
  OV (!base_object_name.empty());
  if (OB_FAIL(ret)) {

  } else {
    const ObString &tg_body = is_before_row ? (trigger_info.has_before_row_point() ? trigger_ctx.trigger_body_ : "")
                                            : (trigger_info.has_after_row_point() ? trigger_ctx.trigger_body_ : "");
    OZ (BUF_PRINTF(body_fmt,
                   delimiter, base_object_database.length(), base_object_database.ptr(), delimiter,
                   delimiter, base_object_name.length(), base_object_name.ptr(), delimiter,
                   delimiter, base_object_database.length(), base_object_database.ptr(), delimiter,
                   delimiter, base_object_name.length(), base_object_name.ptr(), delimiter,
                   tg_body.length(), tg_body.ptr(), tg_body.empty() ? "" : ";\n"));
  }
  return ret;
}

int ObTriggerSourceBuilder::fill_row_routine_spec(const char *spec_fmt,
                                         const ObTriggerInfo &trigger_info,
                                         const ObString &base_object_database,
                                         const ObString &base_object_name,
                                         char *buf, int64_t buf_len, int64_t &pos,
                                         const bool is_before_row)
{
  int ret = OB_SUCCESS;
  char delimiter = MODE_DELIMITER;
  OV (OB_NOT_NULL(spec_fmt));
  OV (OB_NOT_NULL(buf));
  OV (!base_object_database.empty());
  OV (!base_object_name.empty());
  OZ (BUF_PRINTF(spec_fmt,
                 delimiter, base_object_database.length(), base_object_database.ptr(), delimiter,
                 delimiter, base_object_name.length(), base_object_name.ptr(), delimiter,
                 delimiter, base_object_database.length(), base_object_database.ptr(), delimiter,
                 delimiter, base_object_name.length(), base_object_name.ptr(), delimiter));
  return ret;
}

}  // namespace sql
}  // namespace oceanbase
