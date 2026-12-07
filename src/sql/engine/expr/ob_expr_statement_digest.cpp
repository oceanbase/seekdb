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
#include "ob_expr_statement_digest.h"
#include "rust/sql_command.h"
#include "sql/parse_diagnostic.h"
#include "sql/parser_stack.h"
#include "sql/session/ob_sql_session_info.h"
#include "query/engine/expr/ob_expr_lob_utils.h"
#include "sql/engine/expr/ob_datum_cast.h"
#include "sql/engine/ob_exec_context.h"
#include "share/ob_encryption_util.h"

using namespace oceanbase::common;
using namespace oceanbase::share;

namespace oceanbase
{
namespace sql
{

static int calc_digest_text(ObIAllocator &allocator, const ObString query, ObCollationType collation,
                            ObSQLMode sql_mode, ObString &text)
{
  using namespace command;
  return run_parser<DigestStackBounds>([&](DigestStackBounds bounds, bool &stack_limit) -> int {
    auto result = statement_digest_text(
        {reinterpret_cast<const uint8_t *>(query.ptr()), static_cast<size_t>(query.length())},
        read_parser_mode<DigestSqlMode>(sql_mode), collation == CS_TYPE_BINARY,
        is_no_unsigned_subtraction(sql_mode), bounds);
    const ObString bytes(result.text.size(), reinterpret_cast<const char *>(result.text.data()));
    switch (result.status) {
      case DigestStatus::Ok:
        return ob_write_string(allocator, bytes, text);
      case DigestStatus::Syntax:
        return report_parse_error(bytes, result.error_start, result.error_end);
      case DigestStatus::Empty: return OB_ERR_EMPTY_QUERY;
      case DigestStatus::Argument:
        LOG_USER_ERROR(OB_INVALID_ARGUMENT, "digest function");
        return OB_INVALID_ARGUMENT;
      case DigestStatus::InvalidOutline:
        LOG_USER_ERROR(OB_INVALID_OUTLINE, "? appears at invalid position in sql_text");
        return OB_INVALID_OUTLINE;
      case DigestStatus::StackLimit:
        stack_limit = true;
        return OB_SIZE_OVERFLOW;
      case DigestStatus::Unsupported: return OB_NOT_SUPPORTED;
      default: return OB_ERR_UNEXPECTED;
    }
  });
}

ObExprStatementDigest::ObExprStatementDigest(ObIAllocator &alloc)
    : ObStringExprOperator(alloc, T_FUN_SYS_STATEMENT_DIGEST, N_STATEMENT_DIGEST, 1, NOT_VALID_FOR_GENERATED_COL)
{
}

ObExprStatementDigest::~ObExprStatementDigest()
{
}

int ObExprStatementDigest::calc_result_type1(ObExprResType &type,
                                 ObExprResType &type1,
                                 common::ObExprTypeCtx &type_ctx) const
{
  int ret = OB_SUCCESS;
  ObExprResType tmp_type;
  type.set_varchar();
  type.set_collation_type(type_ctx.get_coll_type());
  type.set_collation_level(CS_LEVEL_COERCIBLE);
  type.set_length(OB_MAX_SQL_ID_LENGTH);
  type1.set_calc_type(ObVarcharType);
  OZ (aggregate_charsets_for_string_result(tmp_type, &type1, 1, type_ctx));
  OX (type1.set_calc_collation_type(tmp_type.get_collation_type()));
  OX (type1.set_calc_collation_level(tmp_type.get_collation_level()));
  return ret;
}

int ObExprStatementDigest::cg_expr(ObExprCGCtx &, const ObRawExpr &, ObExpr &rt_expr) const
{
  int ret = OB_SUCCESS;
  rt_expr.eval_func_ = &ObExprStatementDigest::eval_statement_digest;
  return ret;
}

int ObExprStatementDigest::eval_statement_digest(const ObExpr &expr, ObEvalCtx &ctx, ObDatum &expr_datum)
{
  int ret = OB_SUCCESS;
  ObDatum *arg = NULL;
  ObSQLSessionInfo *session = NULL;
  if (OB_ISNULL(session = ctx.exec_ctx_.get_my_session())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(expr.eval_param_value(ctx, arg))) {
  } else if (arg->is_null()) {
    expr_datum.set_null();
  } else{
    ObString sql_str = arg->get_string();
    ObString digest_str;
    ObString hash_str;
    ObEvalCtx::TempAllocGuard alloc_guard(ctx);
    ObIAllocator &calc_alloc = alloc_guard.get_allocator();
    if (OB_FAIL(calc_digest_text(calc_alloc, sql_str, expr.args_[0]->datum_meta_.cs_type_,
                                 session->get_sql_mode(), digest_str))) {
    } else if (OB_FAIL(ObHashUtil::hash(OB_HASH_MD5, digest_str, calc_alloc, hash_str))) {
    } else if (OB_FAIL(ObDatumHexUtils::hex(expr, hash_str, ctx, calc_alloc, expr_datum))) {
    }
  }
  return ret;
}

ObExprStatementDigestText::ObExprStatementDigestText(ObIAllocator &alloc)
    : ObStringExprOperator(alloc, T_FUN_SYS_STATEMENT_DIGEST_TEXT, N_STATEMENT_DIGEST_TEXT, 1, NOT_VALID_FOR_GENERATED_COL)
{
}

ObExprStatementDigestText::~ObExprStatementDigestText()
{
}

int ObExprStatementDigestText::calc_result_type1(ObExprResType &type,
                                 ObExprResType &type1,
                                 common::ObExprTypeCtx &type_ctx) const
{
  int ret = OB_SUCCESS;
  type.set_clob();
  type1.set_calc_type(ObVarcharType);
  OZ (aggregate_charsets_for_string_result(type, &type1, 1, type_ctx));
  OX (type1.set_calc_collation_type(type.get_collation_type()));
  OX (type1.set_calc_collation_level(type.get_collation_level()));
  type.set_length(OB_MAX_MYSQL_VARCHAR_LENGTH);
  return ret;
}

int ObExprStatementDigestText::cg_expr(ObExprCGCtx &, const ObRawExpr &, ObExpr &rt_expr) const
{
  int ret = OB_SUCCESS;
  rt_expr.eval_func_ = &ObExprStatementDigestText::eval_statement_digest_text;
  return ret;
}

int ObExprStatementDigestText::eval_statement_digest_text(const ObExpr &expr, ObEvalCtx &ctx, ObDatum &expr_datum)
{
  int ret = OB_SUCCESS;
  ObDatum *arg = NULL;
  ObSQLSessionInfo *session = NULL;
  if (OB_ISNULL(session = ctx.exec_ctx_.get_my_session())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(expr.eval_param_value(ctx, arg))) {
  } else if (arg->is_null()) {
    expr_datum.set_null();
  } else{
    // result must be clob
    ObString sql_str = arg->get_string();
    ObString digest_str;
    ObString res_str;
    const ObCollationType in_cs_type = expr.args_[0]->datum_meta_.cs_type_;
    const ObCollationType res_cs_type = expr.datum_meta_.cs_type_;
    ObEvalCtx::TempAllocGuard alloc_guard(ctx);
    ObIAllocator &calc_alloc = alloc_guard.get_allocator();
    if (OB_FAIL(calc_digest_text(calc_alloc, sql_str, in_cs_type, session->get_sql_mode(), digest_str))) {
    } else if (OB_FAIL(ObCharset::charset_convert(calc_alloc, digest_str, in_cs_type, res_cs_type, res_str,
        ObCharset::COPY_STRING_ON_SAME_CHARSET))) {
    } else if (OB_FAIL(ObTextStringHelper::string_to_templob_result(expr, ctx, expr_datum, res_str))) {
    }
  }
  return ret;
}

}
}
