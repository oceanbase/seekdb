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
#include "sql/resolver/expr/literal_value.h"
#include "rust/sql_binding.h"
#include "sql/resolver/ob_stmt.h"
#include "sql/ob_sql_utils.h"
#include "query/engine/expr/ob_item_type.h"
#include "lib/utility/ob_tracepoint.h"

namespace oceanbase::sql {
using namespace common;

static double strntod(const char *str, size_t str_len,
                                ObItemType type, char **endptr, int *err)
{
  double result = 0.0;
  if ((ObCharset::strcmp(CS_TYPE_UTF8MB4_GENERAL_CI, str,
                    str_len,"BINARY_DOUBLE_NAN", strlen("BINARY_DOUBLE_NAN")) == 0)
            || (ObCharset::strcmp(CS_TYPE_UTF8MB4_GENERAL_CI, str,
                    str_len, "BINARY_FLOAT_NAN", strlen("BINARY_FLOAT_NAN")) == 0)
            || (ObCharset::strcmp(CS_TYPE_UTF8MB4_GENERAL_CI, str,
                    str_len, "-BINARY_FLOAT_NAN", strlen("-BINARY_FLOAT_NAN")) == 0)
            || (ObCharset::strcmp(CS_TYPE_UTF8MB4_GENERAL_CI, str,
                    str_len, "-BINARY_DOUBLE_NAN", strlen("-BINARY_DOUBLE_NAN")) == 0)) {
    result = NAN;
  } else if ((ObCharset::strcmp(CS_TYPE_UTF8MB4_GENERAL_CI, str, str_len,
                            "BINARY_DOUBLE_INFINITY", strlen("BINARY_DOUBLE_INFINITY")) == 0)
           || (ObCharset::strcmp(CS_TYPE_UTF8MB4_GENERAL_CI, str, str_len,
                            "BINARY_FLOAT_INFINITY", strlen("BINARY_FLOAT_INFINITY")) == 0)) {
    result = INFINITY;
  } else if ((ObCharset::strcmp(CS_TYPE_UTF8MB4_GENERAL_CI, str, str_len,
                            "-BINARY_DOUBLE_INFINITY", strlen("-BINARY_DOUBLE_INFINITY")) == 0)
           || (ObCharset::strcmp(CS_TYPE_UTF8MB4_GENERAL_CI, str, str_len,
                            "-BINARY_FLOAT_INFINITY", strlen("-BINARY_FLOAT_INFINITY")) == 0)) {
    result = -INFINITY;
  } else {
    result = ObCharset::strntodv2(str, str_len, endptr, err);
  }
  return result;
}

static int set_string_val_charset(ObIAllocator &allocator,
                                            ObObjParam &val, ObString &charset, ObObj &result_val,
                                            bool is_strict_mode,
                                            bool return_ret)
{
  int ret = OB_SUCCESS;
  ObCharsetType charset_type = CHARSET_INVALID;
  if (CHARSET_INVALID == (charset_type = ObCharset::charset_type(charset.trim()))) {
    ret = OB_ERR_UNKNOWN_CHARSET;
    LOG_USER_ERROR(OB_ERR_UNKNOWN_CHARSET, charset.length(), charset.ptr());
  } else {
    // use the default collation of the specified charset
    ObCollationType collation_type = ObCharset::get_default_collation(charset_type);
    val.set_collation_type(collation_type);
    ObLength length = static_cast<ObLength>(ObCharset::strlen_char(val.get_collation_type(),
          val.get_string_ptr(),
          val.get_string_len()));
    val.set_length(length);

    //pad 0 front.
    const ObCharsetInfo *cs = ObCharset::get_charset(collation_type);
    if (OB_ISNULL(cs)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (cs->mbminlen > 0 && val.get_string_len() % cs->mbminlen != 0) {
      int64_t align_offset = cs->mbminlen - val.get_string_len() % cs->mbminlen;
      char *buf = NULL;
      if (OB_UNLIKELY(NULL == (buf = static_cast<char*>(allocator.alloc(val.get_string_len() + align_offset))))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else {
        MEMSET(buf, 0, align_offset);
        MEMCPY(buf + align_offset, val.get_string_ptr(), val.get_string_len());
        val.set_string(val.get_type(), buf, static_cast<int32_t>(val.get_string_len() + align_offset));
      }
    }
    // To be consistent with MySQL error reporting, we check if the string is valid here, just a check, if invalid then report an error, no other operations are performed
    // check_well_formed_str's ret_error parameter is true, the is_strict_mode parameter is invalid, therefore is_strict_mode is directly passed as true here
    if (OB_SUCC(ret) && OB_FAIL(ObSQLUtils::check_well_formed_str(val, result_val, is_strict_mode, return_ret))) {
    }
  }
  return ret;
}

int resolve_numeric_literal(const NumericLiteral &literal,
                                            const NumericLiteralOptions &options,
                                            ObIAllocator &allocator,
                                            ObObjParam &val,
                                            ObString &literal_prefix)
{
  int ret = OB_SUCCESS;
  val.set_result_flag(NOT_NULL_FLAG);
  switch (literal.kind) {
    case NumericKind::Float:
    case NumericKind::Double: {
      const ObItemType type = literal.kind == NumericKind::Double ? T_DOUBLE : T_FLOAT;
      int err = 0;
      double value = 0;
      char *endptr = NULL;
      value = strntod(literal.text.ptr(), static_cast<int32_t>(literal.text.length()),
                      type, &endptr, &err);
      if (EOVERFLOW == err) {
        literal_prefix.assign_ptr(literal.text.ptr(), static_cast<int32_t>(literal.text.length()));
        ret = OB_ERR_ILLEGAL_VALUE_FOR_TYPE;
        LOG_USER_ERROR(OB_ERR_ILLEGAL_VALUE_FOR_TYPE, "double", literal_prefix.length(),
                      literal_prefix.ptr());
      } else {
        if (literal.kind == NumericKind::Double) {
          val.set_double(value);
        } else {
          val.set_float(value);
        }
        val.set_length(static_cast<int16_t>(literal.text.length()));
        ObString tmp_input(static_cast<int32_t>(literal.text.length()), literal.text.ptr());
        _LOG_DEBUG("finish parse double from str, tmp_input=%.*s, value=%.30lf, ret=%d, type=%d, literal_prefix=%.*s",
                   tmp_input.length(), tmp_input.ptr(), value, ret, type, literal_prefix.length(), literal_prefix.ptr());
      }
      val.set_param_meta(val.get_meta());
      break;
    }
    case NumericKind::Unsigned:
    case NumericKind::Integer: {
      if (literal.kind == NumericKind::Integer) {
        val.set_int(static_cast<int64_t>(literal.integer));
      } else {
        val.set_uint64(literal.integer);
      }
      val.set_scale(0);
      const bool infer_decimal_integer = !options.from_pl && options.decimal_int
          && !ObStmt::is_ddl_stmt(options.statement_type, true)
          && !ObStmt::is_show_stmt(options.statement_type);
      const int16_t formalized_prec = binding::integral_literal_precision(
          static_cast<int16_t>(literal.text.length()), infer_decimal_integer, options.arithmetic,
          options.min_integer_precision);
      val.set_precision(formalized_prec);
      val.set_length(static_cast<int16_t>(literal.text.length()));
      val.set_param_meta(val.get_meta());
      LOG_DEBUG("resolve integer constant", K(val), K(val.get_meta()), K(formalized_prec), K(options.statement_type), K(lbt()));
      break;
    }
    case NumericKind::Decimal: {
      int16_t precision = PRECISION_UNKNOWN_YET;
      int16_t scale = SCALE_UNKNOWN_YET;
      number::ObNumber nmb;
      ObDecimalInt *decint = nullptr;
      int16_t len = 0;
      ObString tmp_string(static_cast<int32_t>(literal.text.length()), literal.text.ptr());
      bool use_decimalint_as_result = false;
      int tmp_ret = OB_E(EventTable::EN_ENABLE_ORA_DECINT_CONST) OB_SUCCESS;

      if (options.decimal_int && !options.from_pl && OB_SUCC(tmp_ret)) {
        // If decimal int type is enabled, T_NUMBER is parsed as decimal int
        int32_t val_len = 0;
        ret = wide::from_string(literal.text.ptr(), literal.text.length(), allocator, scale, precision,
                                val_len, decint);
        len = static_cast<int16_t>(val_len);
        // Scientific decimal literals such as +.12e-3 have scale = 5 and
        // precision = 2, so ObNumber is used.
        use_decimalint_as_result = (precision <= OB_MAX_DECIMAL_POSSIBLE_PRECISION
                                    && scale <= OB_MAX_DECIMAL_POSSIBLE_PRECISION
                                    && scale >= 0
                                    && precision >= scale);
      }
      if (use_decimalint_as_result) {
        // do nothing, result type is decimal int
      } else if (NULL != tmp_string.find('e') || NULL != tmp_string.find('E')) {
        ret = nmb.from_sci(literal.text.ptr(), static_cast<int32_t>(literal.text.length()), allocator, &precision, &scale);
        len = static_cast<int16_t>(literal.text.length());
      } else {
        ret = nmb.from(literal.text.ptr(), static_cast<int32_t>(literal.text.length()), allocator, &precision, &scale);
        len = static_cast<int16_t>(literal.text.length());
      }
      if (OB_FAIL(ret)) {
        if (OB_INTEGER_PRECISION_OVERFLOW == ret) {
        } else if (OB_NUMERIC_OVERFLOW == ret) {
          LOG_WARN("numeric overflow");
        } else {
        }
      } else {
        if (use_decimalint_as_result) {
          val.set_decimal_int(len, scale, decint);
          val.set_precision(precision);
          val.set_scale(scale);
          val.set_length(len);
        } else {
          val.set_number(nmb);
          val.set_precision(precision);
          val.set_scale(scale);
          val.set_length(len);
        }
      }
      val.set_param_meta(val.get_meta());
      break;
    }
  }
  return ret;
}

int resolve_string_literal(const ObString &text, ObObjType value_type,
                          ObCollationType connection_collation, const ObString *charset,
                          bool binary_introducer, ObIAllocator &allocator, ObObjParam &val)
{
  int ret = OB_SUCCESS;
  val.set_string(value_type, text);
  if (text.length() > OB_MAX_LONGTEXT_LENGTH) {
    ret = OB_ERR_INVALID_INPUT_ARGUMENT;
  } else if (charset == nullptr) {
    val.set_collation_type(connection_collation);
  } else {
    ObString charset_name = *charset;
    ObObj result_val;
    ret = set_string_val_charset(allocator, val, charset_name, result_val,
                                                 false, binary_introducer);
  }
  val.set_collation_level(CS_LEVEL_COERCIBLE);
  if (OB_SUCC(ret)) {
    val.set_length(static_cast<ObLength>(ObCharset::strlen_char(val.get_collation_type(),
        val.get_string_ptr(), val.get_string_len())));
    val.set_length_semantics(LS_CHAR);
  }
  val.set_param_meta(val.get_meta());
  return ret;
}
} // namespace oceanbase::sql
