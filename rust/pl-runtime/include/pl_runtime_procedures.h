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

#pragma once

#include "rust/cxx.h"

namespace oceanbase::sql::peg
{
struct Node;
}

namespace oceanbase::pl
{
struct NativeSqlPrepareContext;
class ObPLBlockNS;

namespace runtime
{
struct ProcedureSignatures;
struct PackageVariable;
struct PackageCursor;
struct RoutineType;
struct SqlArgumentType;
struct EnumSetDefinition;
enum class SqlOperandContext : std::uint8_t;
enum class VariableArgumentScope : std::uint8_t;
ProcedureSignatures lookup_procedure(const NativeSqlPrepareContext &context, const sql::peg::Node &call) noexcept;
bool package_name_exists(const NativeSqlPrepareContext &context, rust::Slice<const std::uint8_t> name) noexcept;
PackageVariable lookup_package_variable(const NativeSqlPrepareContext &context, rust::Slice<const std::uint8_t> name) noexcept;
PackageCursor lookup_package_cursor(const NativeSqlPrepareContext &context, rust::Slice<const std::uint8_t> name) noexcept;
bool package_cursor_declared(const ObPLBlockNS &scope, rust::Slice<const std::uint8_t> name) noexcept;
bool overload_cast_supported(const RoutineType &source, const RoutineType &target, bool source_decimal_int) noexcept;
SqlArgumentType session_argument_type(const NativeSqlPrepareContext &context,
                                      rust::Slice<const std::uint8_t> name,
                                      VariableArgumentScope scope) noexcept;
SqlArgumentType sql_argument_type(const NativeSqlPrepareContext &context, rust::Slice<const std::uint8_t> sql,
                                  rust::Slice<const RoutineType> inputs, SqlOperandContext operand) noexcept;
bool record_types_compatible(const NativeSqlPrepareContext &context, std::uint64_t source, std::uint64_t target) noexcept;
EnumSetDefinition local_enum_set(const NativeSqlPrepareContext &context, const sql::peg::Node &syntax,
                                 rust::Slice<const std::uint8_t> name) noexcept;
}
}
