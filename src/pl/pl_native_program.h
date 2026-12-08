/*
 * Copyright (c) 2026 OceanBase.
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

#pragma once

#include "ob_pl.h"
#include "rust/pl_runtime.h"
#include "sql/ob_spi.h"

#include <optional>
#include <utility>
#include <variant>
#include <vector>

namespace oceanbase::pl
{
inline constexpr size_t TRIGGER_TEMPORARIES = 2;

struct NativeBinding
{
  common::ObObjMeta meta_;
  common::ObAccuracy accuracy_;
  bool read_local_ = false;
};

struct NativeRowField
{
  int64_t parameter_;
  int64_t member_;
  common::ObDataType type_;
  bool written_;
};

struct NativeOutputs
{
  std::vector<common::ObDataType> types_;
  std::vector<const common::ObIArray<common::ObString> *> enum_labels_;
};

struct NativeSql
{
  common::ObString text_;
  common::ObString prepared_text_;
  sql::stmt::StmtType kind_;
  bool for_update_;
  NativeOutputs outputs_;
  std::vector<sql::ObSPIService::BoundSessionOutput> session_outputs_;
  std::vector<size_t> diagnostic_slots_;
  bool stacked_diagnostics_;
};

struct NativeCall
{
  struct LocalOutput
  {
    int64_t slot_;
  };
  struct TypedOutput
  {
    common::ObDataType type_;
    const common::ObIArray<common::ObString> *enum_labels_;
    common::ObObjType integer_source_;
    uint8_t checked_integer_width_;
  };
  struct SessionOutput
  {
    int64_t expression_;
  };
  struct RowOutput
  {
    common::ObDataType type_;
    uint64_t type_info_id_;
    bool has_input_;
  };
  struct Output
  {
    int64_t argument_;
    std::variant<LocalOutput, TypedOutput, SessionOutput, RowOutput> target_;
  };
  struct SqlArgument
  {
    int64_t expression_;
    size_t row_slot_;
  };
  struct HostInput
  {
    int64_t argument_;
    int64_t expression_;
  };
  struct ExpressionInput
  {
    size_t argument_;
    size_t input_start_;
    int64_t expression_;
    std::vector<size_t> slots_;
  };
  struct RecordInput
  {
    size_t argument_;
    size_t parameter_;
  };

  uint64_t package_id_;
  uint64_t routine_id_;
  std::vector<Output> outputs_;
  std::vector<SqlArgument> sql_arguments_;
  std::vector<size_t> sql_input_slots_;
  int deferred_error_ = OB_SUCCESS;
  std::vector<HostInput> host_inputs_ = {};
  std::vector<ExpressionInput> expression_inputs_ = {};
  size_t expression_input_start_ = 0;
  std::vector<size_t> host_defaults_ = {};
  std::vector<RecordInput> record_inputs_ = {};
};

struct NativeInterface
{
  common::ObString entry_;
  std::vector<int64_t> outputs_;
  bool returns_value_;
};

struct NativeSqlScalar
{
  int64_t expression_;
  std::vector<size_t> input_slots_;
  bool returns_value_;
  size_t local_slot_count_ = 0;
};

struct NativeVariableTarget
{
  common::ObString name_;
  sql::ObSetVar::SetScopeType scope_;
};

struct NativeSessionAssignment
{
  std::variant<int64_t, NativeVariableTarget> target_;
  bool is_default_;
  std::optional<NativeSqlScalar> sql_value_;
  bool decimal_arithmetic_ = false;
};

struct NativeSessionRead
{
  common::ObString variable_;
};

struct NativeTypedAssignment
{
  common::ObDataType type_;
  bool not_null_;
  std::optional<NativeSqlScalar> sql_value_;
  bool uses_trigger_diagnostics_ = false;
  bool sql_value_is_converted_ = false;
};

struct NativeSignalInputs
{
  int64_t errno_expression_;
  int64_t message_expression_;
  std::vector<size_t> input_slots_;
  size_t local_slot_count_ = 0;
};

struct NativeDynamicSql
{
  int64_t sql_expression_;
  int64_t target_expression_;
  common::ObDataType target_type_;
  bool not_null_;
  int64_t integer_range_;
};

struct NativeCursor
{
  size_t slot_;
  runtime::StatementOp action_;
  common::ObString sql_;
  common::ObString prepared_sql_;
  bool for_update_;
  bool hidden_rowid_;
  NativeOutputs outputs_;
  std::optional<uint64_t> package_id_ = std::nullopt;
  std::vector<int64_t> package_sql_parameters_ = {};
  std::vector<sql::ObSPIService::BoundSessionOutput> session_outputs_ = {};
};

struct NativeCommand
{
  std::variant<NativeSql, NativeCall, NativeInterface, NativeCursor,
      NativeSessionAssignment, NativeSessionRead, NativeSqlScalar, NativeDynamicSql,
      NativeTypedAssignment, NativeSignalInputs> operation_;
  std::vector<NativeBinding> bind_types_;
};

struct NativeRoutine
{
  NativeRoutine(rust::Box<runtime::PreparedRoutine> &&program,
                rust::Vec<size_t> &&outputs,
                std::vector<NativeCommand> &&commands,
                std::vector<NativeRowField> &&row_fields,
                bool has_handlers,
                bool uses_sql_expressions,
                size_t cursor_slots)
    : program_(std::move(program)), outputs_(std::move(outputs)), commands_(std::move(commands)),
      row_fields_(std::move(row_fields)),
      has_handlers_(has_handlers), uses_sql_expressions_(uses_sql_expressions), cursor_slots_(cursor_slots)
  {}

  rust::Box<runtime::PreparedRoutine> program_;
  rust::Vec<size_t> outputs_;
  std::vector<NativeCommand> commands_;
  std::vector<NativeRowField> row_fields_;
  bool has_handlers_;
  bool uses_sql_expressions_;
  size_t cursor_slots_;
};

NativeRoutine *prepare_native_routine(ObPLFunction &function, ObPLStmtBlock *body,
                                      const sql::ObSQLSessionInfo &session);
struct NativeSqlPrepareContext
{
  common::ObIAllocator &allocator_;
  sql::ObSQLSessionInfo &session_;
  share::schema::ObSchemaGetterGuard &schema_guard_;
  sql::ObIPLSqlRuntime *runtime_;
  ObPLFunctionAST &ast_;
  common::ObString source_;
  const ObPLBlockNS *package_body_ = nullptr;
  const ObPLBlockNS *package_spec_ = nullptr;
  const ObRecordType *trigger_rows_[2] = {};
};

bool native_division_by_zero_is_error(const sql::ObSQLSessionInfo &session);
int compile_routine_body(const share::schema::ObRoutineInfo &routine, const sql::ParsedSql &syntax,
                         const NativeSqlPrepareContext &context, std::optional<runtime::BodyCompilation> &result);
int compile_trigger_body(const peg::Node &syntax, NativeSqlPrepareContext &context,
                         const ObRecordType *old_row, const ObRecordType *new_row,
                         bool writable_new, common::ObString &route_sql);
int compile_package_routine_body(const peg::Node &syntax, NativeSqlPrepareContext &context,
                                 const ObPLRoutineInfo &routine, common::ObString &route_sql,
                                 const ObPLRoutineInfo *header = nullptr, bool *tried_before_resolver = nullptr);
int prepare_routine_sql(NativeSqlPrepareContext &context,
                            const rust::Vec<runtime::BoundSql> &sql_commands,
                            std::vector<NativeCommand> &commands,
                            common::ObString *route_sql = nullptr,
                            const std::vector<NativeRowField> &row_fields = {});
bool is_native_trigger_body(const ObPLFunction &function);

inline bool is_host_record_argument(const ObPLFunction &function, int64_t slot)
{
  return slot >= 0 && slot < function.get_arg_count() && function.get_variables().at(slot).is_record_type();
}

inline runtime::ScalarKind native_text_kind(common::ObCollationType collation)
{
  switch (collation) {
    case common::CS_TYPE_UTF8MB4_BIN: return runtime::ScalarKind::Utf8mb4Bin;
    case common::CS_TYPE_UTF8MB4_GENERAL_CI: return runtime::ScalarKind::Utf8mb4GeneralCi;
    case common::CS_TYPE_UTF8MB4_UNICODE_CI: return runtime::ScalarKind::Utf8mb4UnicodeCi;
    default: return runtime::ScalarKind::Null;
  }
}

inline bool is_native_text_collation(common::ObCollationType collation)
{
  return native_text_kind(collation) != runtime::ScalarKind::Null;
}

inline bool is_native_text(const common::ObObjMeta &meta)
{
  return (meta.is_varchar() || meta.is_char() || meta.is_text())
      && is_native_text_collation(meta.get_collation_type());
}

inline bool is_native_binary(const common::ObObjMeta &meta)
{
  return meta.is_varbinary_or_binary() || meta.is_blob();
}

inline bool is_native_document(const common::ObObjMeta &meta)
{
  return meta.is_json() || meta.is_geometry();
}

inline bool is_native_decimal(const common::ObObjMeta &meta)
{
  return meta.get_type() == common::ObNumberType || meta.is_decimal_int();
}

inline runtime::ScalarKind native_temporal_kind(common::ObObjType type)
{
  using Kind = runtime::ScalarKind;
  switch (type) {
    case common::ObDateType: return Kind::Date;
    case common::ObDateTimeType: return Kind::DateTime;
    case common::ObMySQLDateType: return Kind::CalendarDate;
    case common::ObMySQLDateTimeType: return Kind::CalendarDateTime;
    case common::ObTimestampType: return Kind::Timestamp;
    case common::ObTimeType: return Kind::Time;
    case common::ObYearType: return Kind::Year;
    default: return Kind::Null;
  }
}

inline bool is_native_temporal(common::ObObjType type)
{
  return native_temporal_kind(type) != runtime::ScalarKind::Null;
}

bool read_native_scalar(const common::ObObj &object, runtime::Scalar &value);

} // namespace oceanbase::pl
