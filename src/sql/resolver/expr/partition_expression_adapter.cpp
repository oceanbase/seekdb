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

#include "sql/resolver/expr/partition_expression_adapter.h"
#include "lib/ob_date_unit_type.h"
#include "share/schema/legacy_ddl.h"
#include "sql/resolver/expr/ob_raw_expr.h"
#include "sql/resolver/expr/ob_raw_expr_util.h"
#include <string_view>

namespace oceanbase::sql
{
using namespace common;
namespace
{
using Check = command::PartitionExpressionCheck;
using Kind = command::PartitionExpressionClass;
using Operand = command::PartitionOperand;

std::string_view partition_operator(ObItemType type)
{
  switch (type) {
    case T_OP_EQ: return "=";
    case T_OP_NSEQ: return "<=>";
    case T_OP_LE: return "<=";
    case T_OP_LT: return "<";
    case T_OP_GE: return ">=";
    case T_OP_GT: return ">";
    case T_OP_NE: return "<>";
    case T_OP_IS: return "is";
    case T_OP_BIT_OR: return "|";
    case T_OP_BIT_AND: return "&";
    case T_OP_BIT_XOR: return "^";
    case T_OP_BIT_NEG: return "~";
    case T_OP_BIT_LEFT_SHIFT: return "<<";
    case T_OP_BIT_RIGHT_SHIFT: return ">>";
    case T_OP_DIV: return "/";
    case T_OP_REGEXP: return "regexp";
    default: return "";
  }
}

std::string_view partition_builtin(ObItemType type)
{
  // Use resolved engine identities for aliases and internal calls.
  switch (type) {
    case T_FUN_SYS_CAST: return "cast";
    case T_FUN_SYS_DAY: return "day";
    case T_FUN_SYS_DAY_OF_MONTH: return "dayofmonth";
    case T_FUN_SYS_DAY_OF_WEEK: return "dayofweek";
    case T_FUN_SYS_DAY_OF_YEAR: return "dayofyear";
    case T_FUN_SYS_DATE_DIFF: return "datediff";
    case T_FUN_SYS_EXTRACT: return "extract";
    case T_FUN_SYS_HOUR: return "hour";
    case T_FUN_SYS_MICROSECOND: return "microsecond";
    case T_FUN_SYS_MINUTE: return "minute";
    case T_FUN_SYS_MONTH: return "month";
    case T_FUN_SYS_QUARTER: return "quarter";
    case T_FUN_SYS_SECOND: return "second";
    case T_FUN_SYS_TIME_TO_SEC: return "time_to_sec";
    case T_FUN_SYS_TO_DAYS: return "to_days";
    case T_FUN_SYS_FROM_DAYS: return "from_days";
    case T_FUN_SYS_TO_SECONDS: return "to_seconds";
    case T_FUN_SYS_TIME_TO_USEC: return "time_to_usec";
    case T_FUN_SYS_UNIX_TIMESTAMP: return "unix_timestamp";
    case T_FUN_SYS_WEEKDAY_OF_DATE: return "weekday";
    case T_FUN_SYS_YEAR: return "year";
    case T_FUN_SYS_YEARWEEK_OF_DATE: return "yearweek";
    case T_FUN_SYS_WEEK_OF_YEAR: return "weekofyear";
    case T_FUN_SYS_WEEK: return "week";
    case T_FUN_SYS_ADDR_TO_PART_ID: return "addr_to_part_id";
    case T_OP_ABS: return "abs";
    case T_FUN_SYS_CEIL: return "ceil";
    case T_FUN_SYS_CEILING: return "ceiling";
    case T_FUN_SYS_FLOOR: return "floor";
    default: return "";
  }
}

rust::Slice<const uint8_t> partition_expression_bytes(std::string_view name)
{
  return {reinterpret_cast<const uint8_t *>(name.data()), name.size()};
}

Operand partition_operand_type(const ObRawExpr &expr)
{
  if (!expr.is_column_ref_expr()) {
    return Operand::Other;
  }
  switch (expr.get_result_type().get_type()) {
    case ObDateType:
    case ObMySQLDateType: return Operand::Date;
    case ObDateTimeType:
    case ObMySQLDateTimeType: return Operand::DateTime;
    case ObTimeType: return Operand::Time;
    case ObTimestampType: return Operand::Timestamp;
    default: return Operand::Other;
  }
}

int validate_extract_operand(const ObRawExpr &expr)
{
  if (expr.get_param_count() != 2) {
    return OB_ERR_UNEXPECTED;
  }
  const ObRawExpr *unit_expr = expr.get_param_expr(0);
  const ObRawExpr *arg = ObRawExprUtils::skip_implicit_cast(expr.get_param_expr(1));
  if (unit_expr == nullptr || arg == nullptr || unit_expr->get_expr_class() != ObRawExpr::EXPR_CONST) {
    return OB_ERR_UNEXPECTED;
  }
  int64_t unit = DATE_UNIT_MAX;
  static_cast<const ObConstRawExpr &>(*unit_expr).get_value().get_int(unit);
  const char *name = unit >= 0 && unit < DATE_UNIT_MAX
      ? ob_date_unit_type_str(static_cast<ObDateUnitType>(unit)) : "";
  return command::accepts_partition_operand(Check::Extract, partition_operand_type(*arg),
      partition_expression_bytes(name)) ? OB_SUCCESS : OB_ERR_WRONG_EXPR_IN_PARTITION_FUNC_ERROR;
}

int validate_partition_arguments(const ObRawExpr &expr, Check check)
{
  for (int64_t i = 0; i < expr.get_param_count(); ++i) {
    const ObRawExpr *arg = expr.get_param_expr(i);
    if (arg == nullptr) {
      return OB_ERR_UNEXPECTED;
    }
    if (check != Check::NoTimestamp) {
      arg = ObRawExprUtils::skip_implicit_cast(arg);
      if (arg == nullptr) {
        return check == Check::NonCalendar ? OB_ERR_UNEXPECTED : OB_INVALID_ARGUMENT;
      }
    }
    if (!command::accepts_partition_operand(check, partition_operand_type(*arg), {})) {
      return OB_ERR_WRONG_EXPR_IN_PARTITION_FUNC_ERROR;
    }
  }
  return OB_SUCCESS;
}

class PartitionExpressionVisitor final : public ObRawExprVisitor
{
public:
  explicit PartitionExpressionVisitor(bool check_operands, bool columns = false)
    : check_operands_(check_operands), columns_(columns) {}

  int visit(ObConstRawExpr &) override { return OB_SUCCESS; }
  int visit(ObExecParamRawExpr &) override { return OB_SUCCESS; }
  int visit(ObVarRawExpr &) override { return OB_SUCCESS; }
  int visit(ObOpPseudoColumnRawExpr &) override { return OB_SUCCESS; }
  int visit(ObPlQueryRefRawExpr &) override { return OB_SUCCESS; }
  int visit(ObColumnRefRawExpr &) override { return OB_SUCCESS; }
  int visit(ObQueryRefRawExpr &expr) override { return validate(expr, Kind::Query); }
  int visit(ObCaseOpRawExpr &expr) override { return validate(expr, Kind::Case); }
  int visit(ObAggFunRawExpr &expr) override { return validate(expr, Kind::Aggregate); }
  int visit(ObMatchFunRawExpr &expr) override { return validate(expr, Kind::FullText); }
  int visit(ObSetOpRawExpr &expr) override { return validate(expr, Kind::Set); }
  int visit(ObAliasRefRawExpr &expr) override { return validate(expr, Kind::Alias); }
  int visit(ObOpRawExpr &expr) override
  {
    return validate(expr, Kind::Operator, partition_operator(expr.get_expr_type()));
  }
  int visit(ObSysFunRawExpr &expr) override
  {
    return validate(expr, Kind::Builtin, partition_builtin(expr.get_expr_type()),
        expr.has_flag(IS_OP_OPERAND_IMPLICIT_CAST));
  }

private:
  int validate(ObRawExpr &expr, Kind kind, std::string_view name = "", bool implicit_cast = false) const
  {
    const command::PartitionExpressionFacts facts{
        kind, partition_expression_bytes(name), implicit_cast, check_operands_, columns_,
        kind == Kind::Operator && ob_is_integer_type(expr.get_result_type().get_type())};
    const auto check = command::check_partition_expression(facts);
    switch (check) {
      case Check::Accept: return OB_SUCCESS;
      case Check::Disallowed: return OB_ERR_PARTITION_FUNCTION_IS_NOT_ALLOWED;
      case Check::IntegerRequired: return OB_ERR_VALUES_IS_NOT_INT_TYPE_ERROR;
      case Check::Unexpected: return OB_ERR_UNEXPECTED;
      case Check::Extract: return validate_extract_operand(expr);
      case Check::NoTimestamp:
      case Check::DateOrDateTime:
      case Check::TimeOrDateTime:
      case Check::Timestamp:
      case Check::NonCalendar:
        return validate_partition_arguments(expr, check);
    }
    return OB_ERR_UNEXPECTED;
  }

  bool check_operands_;
  bool columns_;
};
} // namespace

int validate_partition_functions(ObRawExpr &expr)
{
  PartitionExpressionVisitor visitor(false);
  return expr.preorder_accept(visitor);
}

int validate_partition_operands(ObRawExpr &expr, share::schema::ObPartitionFuncType method)
{
  PartitionExpressionVisitor visitor(true, method == share::schema::PARTITION_FUNC_TYPE_RANGE_COLUMNS
      || method == share::schema::PARTITION_FUNC_TYPE_LIST_COLUMNS);
  return expr.preorder_accept(visitor);
}
} // namespace oceanbase::sql
