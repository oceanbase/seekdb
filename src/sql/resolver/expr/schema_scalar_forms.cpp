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

#define USING_LOG_PREFIX SQL_RESV
#include "sql/resolver/expr/schema_scalar_forms.h"
#include "rust/sql_command.h"
#include "sql/engine/expr/cast_type_descriptor.h"
#include "sql/resolver/expr/ob_raw_expr_util.h"
#include "sql/session/ob_sql_session_info.h"

namespace oceanbase::sql {
using namespace common;
namespace {
using Op = command::PartitionOp;

ObObjType cast_target(Op operation)
{
  switch (operation) {
    case Op::CastSigned: return ObIntType;
    case Op::CastUnsigned: return ObUInt64Type;
    case Op::CastDecimal: return ObNumberType;
    case Op::CastFloat: return ObFloatType;
    case Op::CastDouble: return ObDoubleType;
    case Op::CastJson: return ObJsonType;
    case Op::CastDate: return ObDateType;
    case Op::CastTime: return ObTimeType;
    case Op::CastDateTime: return ObDateTimeType;
    case Op::CastYear: return ObYearType;
    case Op::CastChar:
    case Op::CastBinary: return ObCharType;
    case Op::CastVarBinary: return ObVarcharType;
    default: return ObMaxType;
  }
}

int cast_expression(const command::PartitionStep &step, ObRawExprFactory &factory,
                    ObSQLSessionInfo &session, ObRawExpr *input, ObRawExpr *&out)
{
  int ret = OB_SUCCESS;
  CastTypeDescriptor type;
  type.set_type(cast_target(step.operation));
  if (ob_is_string_tc(type.type())) {
    type.set_length(step.cast.length);
  } else {
    type.set_precision(step.cast.precision);
    type.set_scale(step.cast.scale);
  }
  ObCollationType collation = CS_TYPE_INVALID;
  if (step.operation == Op::CastBinary || step.operation == Op::CastVarBinary) {
    collation = CS_TYPE_BINARY;
  } else if (!step.charset.empty()) {
    ObString name(step.charset.size(), step.charset.data());
    const ObCharsetType charset = ObCharset::charset_type(name.trim());
    if (charset == CHARSET_INVALID) return OB_ERR_UNKNOWN_CHARSET;
    collation = ObCharset::get_default_collation(charset);
  } else {
    OZ(session.get_collation_connection(collation));
  }
  type.set_collation(collation);
  ObConstRawExpr *target = nullptr;
  ObSysFunRawExpr *call = nullptr;
  OZ(factory.create_raw_expr(T_INT, target));
  OZ(factory.create_raw_expr(T_FUN_SYS, call));
  if (OB_SUCC(ret)) {
    ObObj descriptor;
    descriptor.set_int(type.value());
    target->set_value(descriptor);
    call->set_func_name(N_CAST);
    call->set_cast_mode(CM_EXPLICIT_CAST);
    OZ(call->set_param_exprs(input, target));
    OZ(ObRawExprUtils::function_alias(factory, call));
    OZ(call->check_param_num());
    OX(out = call);
  }
  return ret;
}

int case_expression(Op operation, ObRawExprFactory &factory, const ObIArray<ObRawExpr *> &values,
                    int64_t begin, ObRawExpr *&out)
{
  int ret = OB_SUCCESS;
  const bool simple = operation == Op::SimpleCase;
  if (values.count() - begin < (simple ? 3 : 2)) return OB_ERR_UNEXPECTED;
  ObCaseOpRawExpr *expr = nullptr;
  OZ(factory.create_raw_expr(simple ? T_OP_ARG_CASE : T_OP_CASE, expr));
  if (OB_SUCC(ret) && simple) expr->set_arg_param_expr(values.at(begin++));
  while (OB_SUCC(ret) && begin + 1 < values.count()) {
    OZ(expr->add_when_param_expr(values.at(begin++)));
    OZ(expr->add_then_param_expr(values.at(begin++)));
  }
  ObRawExpr *otherwise = nullptr;
  if (OB_SUCC(ret)) {
    if (begin < values.count()) {
      otherwise = values.at(begin);
    } else {
      OZ(ObRawExprUtils::build_null_expr(factory, otherwise));
    }
    OX(expr->set_default_param_expr(otherwise));
    OZ(ObRawExprUtils::try_add_bool_expr(expr, factory));
    OX(out = expr);
  }
  return ret;
}
} // namespace

bool is_schema_scalar_form(Op operation)
{
  return operation == Op::SimpleCase || operation == Op::SearchedCase
      || operation == Op::Is || operation == Op::IsNot || cast_target(operation) != ObMaxType;
}

int schema_scalar_form(const command::PartitionStep &step, ObRawExprFactory &factory,
                       ObSQLSessionInfo &session, const ObIArray<ObRawExpr *> &values,
                       int64_t begin, ObRawExpr *&out)
{
  if (step.operation == Op::SimpleCase || step.operation == Op::SearchedCase) {
    return case_expression(step.operation, factory, values, begin, out);
  }
  if (step.operation == Op::Is || step.operation == Op::IsNot) {
    if (step.arity != 2) return OB_ERR_UNEXPECTED;
    int ret = OB_SUCCESS;
    ObOpRawExpr *expr = nullptr;
    OZ(factory.create_raw_expr(step.operation == Op::IsNot ? T_OP_IS_NOT : T_OP_IS, expr));
    OZ(expr->set_param_exprs(values.at(begin), values.at(begin + 1)));
    OX(out = expr);
    return ret;
  }
  if (step.arity != 1 || cast_target(step.operation) == ObMaxType) return OB_ERR_UNEXPECTED;
  return cast_expression(step, factory, session, values.at(begin), out);
}
} // namespace oceanbase::sql
