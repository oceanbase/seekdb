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

#include "sql/resolver/cmd/ob_alter_system_resolver.h"
#include "sql/resolver/cmd/ob_alter_system_stmt.h"
#include "sql/resolver/ddl/ob_ddl_resolver.h"
#include "sql/resolver/ddl/ob_drop_table_stmt.h"
#include "sql/resolver/cmd/ob_variable_set_stmt.h"
#include "sql/resolver/ob_resolver_utils.h"
#include "share/ob_server_struct.h"
#include "share/ob_share_util.h"
#include "sql/syntax.h"

namespace oceanbase
{
using namespace common;
using namespace obcall;
using namespace share;
using namespace share::schema;
namespace sql
{
namespace command
{
namespace
{
rust::Vec<uint8_t> copy_configuration_text(const ObString &text)
{
  rust::Vec<uint8_t> bytes;
  bytes.reserve(text.length());
  for (const auto byte : sql_bytes(text)) {
    bytes.push_back(byte);
  }
  return bytes;
}

ConfigurationValue read_configuration_input(rust::Slice<const uint8_t> raw_name,
    ObResolverParams *params, const peg::Node *input)
{
  int ret = OB_SUCCESS;
  ObFixedLengthString<OB_MAX_CONFIG_NAME_LEN> name;
  ConfigurationValue result;
  result.value_capacity = OB_MAX_CONFIG_VALUE_LEN;
  result.comment_capacity = OB_MAX_CONFIG_INFO_LEN;
  if (OB_FAIL(name.assign(syntax_text(raw_name)))) {
  } else {
    ObString owned_name(name.size(), name.ptr());
    ObCharset::casedn(CS_TYPE_UTF8MB4_GENERAL_CI, owned_name);
    result.name = copy_configuration_text(name.str());
  }
  if (OB_SUCC(ret) && input != nullptr && params != nullptr) {
    HEAP_VAR(ObDDLResolver, resolver, *params) {
      ObObjParam value;
      ObDefaultValueRes resolved(value);
      if (OB_FAIL(resolver.resolve_default_value(*input, resolved))) {
      } else if (!resolved.is_literal_) {
        ret = OB_ERR_ILLEGAL_TYPE;
      } else {
        ObCollationType collation = ObCharset::get_system_collation();
        if (params->session_info_ != nullptr && params->session_info_->get_collation_connection(collation) != OB_SUCCESS) {
          collation = ObCharset::get_default_collation(ObCharset::get_default_charset());
        }
        ObArenaAllocator allocator(ObModIds::OB_SQL_COMPILE);
        ObCastCtx cast_ctx(&allocator, nullptr, 0, CM_NONE, collation, nullptr);
        ObString text;
        EXPR_GET_VARCHAR_V2(value, text);
        if (OB_SUCC(ret)) {
          result.value = copy_configuration_text(text);
        }
      }
    }
  }
  result.code = ret;
  return result;
}
} // namespace

ConfigurationValue read_configuration_value(ObResolverParams &params, rust::Slice<const uint8_t> name,
    const peg::Node &value) noexcept
{
  return read_configuration_input(name, &params, &value);
}

ConfigurationValue read_configuration_reset(rust::Slice<const uint8_t> name) noexcept
{
  return read_configuration_input(name, nullptr, nullptr);
}
} // namespace command

int RustManagementResolver::resolve(const peg::Node &statement)
{
  int ret = OB_SUCCESS;
  stmt::StmtType type = stmt::T_NONE;
  auto request = command::bind_management(statement, params_);
  RustManagementStmt *stmt = nullptr;
  const auto status = request->status();
  if (status == command::ManagementBindStatus::EmptyTaskId) {
    ret = OB_ERR_PARSER_SYNTAX;
  } else if (status == command::ManagementBindStatus::ManualIoCalibrationUnsupported) {
    ret = OB_NOT_SUPPORTED;
    LOG_USER_ERROR(OB_NOT_SUPPORTED, "manual I/O calibration");
  } else if (status == command::ManagementBindStatus::InvalidTablet) {
    ret = OB_INVALID_ARGUMENT;
    _LOG_USER_MSG(USER_ERROR, OB_INVALID_ARGUMENT, "%s requires an unsigned integer", "TABLET_ID");
  } else if (status == command::ManagementBindStatus::MixedTracepointSelectors) {
    ret = OB_NOT_SUPPORTED;
    LOG_USER_ERROR(OB_NOT_SUPPORTED, "Setting tp_no and tp_name simultaneously is");
  } else if (status == command::ManagementBindStatus::InvalidTracepointNumber) {
    ret = OB_INVALID_ARGUMENT;
  } else if (status == command::ManagementBindStatus::ConfigurationError) {
    ret = request->configuration_error();
  } else if (status == command::ManagementBindStatus::UnknownParameter) {
    ret = OB_ERR_SYS_CONFIG_UNKNOWN;
  } else if (status == command::ManagementBindStatus::InvalidOrganization) {
    ret = OB_OP_NOT_ALLOW;
  } else if (status == command::ManagementBindStatus::ConfigTextTooLong) {
    ret = OB_BUF_NOT_ENOUGH;
  } else if (status != command::ManagementBindStatus::Bound) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(statement_type(statement, type))) {
  } else if (OB_ISNULL(stmt = create_stmt<RustManagementStmt>())) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    stmt->set_stmt_type(type);
    stmt->request_.emplace(std::move(request));
  }
  return ret;
}

int FlushDagWarningsResolver::resolve(const peg::Node &statement)
{
  return create_stmt<ObFlushDagWarningsStmt>() == nullptr ? OB_ALLOCATE_MEMORY_FAILED : OB_SUCCESS;
}

int ObFlushCacheResolver::resolve(const peg::Node &statement)
{
  int ret = OB_SUCCESS;
  ObFlushCacheStmt *stmt = nullptr;
  if (OB_ISNULL(session_info_)) ret = OB_ERR_UNEXPECTED;
  else if (OB_ISNULL(stmt = create_stmt<ObFlushCacheStmt>())) ret = OB_ALLOCATE_MEMORY_FAILED;
  else {
    auto &argument = stmt->flush_cache_arg_;
    switch (peg::cache_flush_kind(statement)) {
      case peg::CacheKind::Plan: argument.cache_type_ = CACHE_TYPE_PLAN; break;
      case peg::CacheKind::Procedure: argument.cache_type_ = CACHE_TYPE_PL_OBJ; break;
      case peg::CacheKind::PreparedStatement: argument.cache_type_ = CACHE_TYPE_PS_OBJ; break;
      case peg::CacheKind::Library: argument.cache_type_ = CACHE_TYPE_LIB_CACHE; break;
    }
    if (peg::cache_flush_has_namespace(statement)) {
      if (argument.cache_type_ != CACHE_TYPE_LIB_CACHE) {
        ret = OB_NOT_SUPPORTED;
        LOG_USER_ERROR(OB_NOT_SUPPORTED, "only support lib cache's cache evict by namespace, other type");
      } else {
        const auto text = peg::cache_flush_namespace(statement);
        argument.ns_type_ = ObLibCacheRegister::get_ns_type_by_name(syntax_text(text));
        if (text.empty() || argument.ns_type_ <= ObLibCacheNameSpace::NS_INVALID
            || argument.ns_type_ >= ObLibCacheNameSpace::NS_MAX) ret = OB_ERR_UNEXPECTED;
      }
    }
    const auto filter = peg::cache_flush_filter(statement);
    if (OB_SUCC(ret) && filter != peg::CacheFilter::All) {
      if (argument.cache_type_ != CACHE_TYPE_PLAN && argument.cache_type_ != CACHE_TYPE_PL_OBJ) {
        ret = OB_NOT_SUPPORTED;
        LOG_USER_ERROR(OB_NOT_SUPPORTED, "only support plan cache's fine-grained cache evict, other type");
      } else {
        const auto &value = peg::cache_flush_filter_value(statement);
        if (filter == peg::CacheFilter::SqlId) {
          const auto text = peg::expression_literal(value).text;
          if (text.size() > OB_MAX_SQL_ID_LENGTH + 1) ret = OB_INVALID_ARGUMENT;
          else OZ(ob_write_string(*allocator_, syntax_text(text), argument.sql_id_));
        } else {
          if (value.kind() == peg::NodeKind::Parameter) {
            argument.schema_id_ = peg::placeholder_index(value);
          } else {
            OZ(ObResolverUtils::resolve_unsigned_integer(value, "SCHEMA_ID", argument.schema_id_));
          }
        }
        OX(argument.is_fine_grained_ = true);
      }
    }
    ObSchemaGetterGuard schema_guard;
    if (OB_SUCC(ret) && OB_ISNULL(GCTX.schema_service_)) ret = OB_ERR_UNEXPECTED;
    OZ(GCTX.schema_service_->get_runtime_schema_guard(schema_guard));
    if (OB_SUCC(ret) && peg::cache_flush_has_databases(statement)) {
      if (!argument.is_fine_grained_) {
        ret = OB_NOT_SUPPORTED;
        LOG_USER_ERROR(OB_NOT_SUPPORTED, "flushing cache in database level at coarse flushing");
      } else {
        const auto text = peg::cache_flush_databases(statement);
        ObString databases(syntax_text(text));
        while (OB_SUCC(ret) && !databases.empty()) {
          ObString database = databases.split_on(',').trim();
          if (database.empty() && databases.find(',') == nullptr) {
            database = databases;
            databases.reset();
          }
          if (!database.empty()) {
            uint64_t id = OB_INVALID_ID;
            if (OB_FAIL(schema_guard.get_database_id(database, id)) || id == OB_INVALID_ID) ret = OB_ERR_BAD_DATABASE;
            else OZ(argument.push_database(id));
          }
        }
      }
    }
  }
  return ret;
}

int ObFlushKVCacheResolver::resolve(const peg::Node &statement)
{
  int ret = OB_SUCCESS;
  ObFlushKVCacheStmt *stmt = create_stmt<ObFlushKVCacheStmt>();
  if (OB_ISNULL(stmt)) ret = OB_ALLOCATE_MEMORY_FAILED;
  else if (peg::kv_cache_has_name(statement)) {
    const auto name = peg::kv_cache_name(statement);
    if (name.empty()) ret = OB_ERR_UNEXPECTED;
    else OZ(stmt->cache_name_.assign(syntax_text(name)));
  }
  return ret;
}

} // namespace sql
} // namespace oceanbase
