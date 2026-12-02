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

#define USING_LOG_PREFIX SQL_RESV
#include "sql/resolver/dml/ob_select_resolver.h"
#include "sql/resolver/dml/sql_binding_adapter.h"
#include "sql/resolver/cmd/ob_load_data_stmt.h"
#include "sql/engine/cmd/ob_load_data_parser.h"
#include "sql/code_generator/ob_column_index_provider.h"
#include "sql/code_generator/ob_static_engine_expr_cg.h"
#include "sql/ob_sql_utils.h"
#include "sql/engine/ob_exec_context.h"
#include "share/config/ob_config_helper.h"

namespace oceanbase::sql {
using namespace common;

namespace {
int set_output_literal(ObIAllocator &allocator, const ObString &text,
                       ObCollationType collation, ObObj &value)
{
  int ret = OB_SUCCESS;
  ObString owned;
  OZ(ob_write_string(allocator, text, owned));
  OX(value.set_varchar(owned));
  OX(value.set_collation_type(collation));
  return ret;
}

int set_output_charset(const ObString &charset, ObSelectIntoItem &item)
{
  int ret = OB_SUCCESS;
  const auto charset_type = ObCharset::charset_type(charset.trim());
  if (charset_type == CHARSET_INVALID) {
    ret = OB_ERR_UNKNOWN_CHARSET;
    LOG_USER_ERROR(OB_ERR_UNKNOWN_CHARSET, charset.length(), charset.ptr());
  } else if (charset_type == CHARSET_UTF16) {
    ret = OB_NOT_SUPPORTED;
    LOG_USER_ERROR(OB_NOT_SUPPORTED, "upload data using utf16");
  } else {
    item.cs_type_ = ObCharset::get_default_collation(charset_type);
  }
  return ret;
}

int lower_file_size(const binding::FileSettingBinding &setting, int64_t &size)
{
  using Kind = binding::FileSizeKind;
  int ret = OB_SUCCESS;
  switch (setting.size) {
    case Kind::Bytes:
      size = setting.integer;
      break;
    case Kind::Capacity: {
      ObSqlString text;
      bool valid = false;
      const auto bytes = rust::Slice<const uint8_t>(setting.text.data(), setting.text.size());
      const ObString value = syntax_text(bytes);
      OZ(text.append(value.ptr(), value.length()));
      OX(size = ObConfigCapacityParser::get(text.ptr(), valid, false, true));
      if (OB_SUCC(ret) && !valid) { ret = OB_ERR_PARSE_SQL; }
      break;
    }
    case Kind::InvalidInteger:
      ret = OB_INVALID_ARGUMENT;
      _LOG_USER_MSG(USER_ERROR, OB_INVALID_ARGUMENT, "%s requires an unsigned integer", "Output size");
      break;
    case Kind::Negative:
      size = -1;
      break;
  }
  if (OB_SUCC(ret) && size < 0) {
    ret = OB_INVALID_ARGUMENT;
    LOG_USER_ERROR(OB_INVALID_ARGUMENT, "size, size value should not be negative");
  }
  return ret;
}
}

int ObSelectResolver::lower_bound_file_output(const binding::FileOutputBinding &output,
                                              ObSelectIntoItem &item)
{
  using Kind = binding::FileFieldKind;
  int ret = OB_SUCCESS;
  item.into_type_ = output.dumpfile ? T_INTO_DUMPFILE : T_INTO_OUTFILE;
  item.is_optional_ = output.optionally_enclosed;
  const auto collation = params_.session_info_->get_local_collation_connection();
  for (const auto &field : output.fields) {
    if (OB_FAIL(ret)) { break; }
    ObObj value;
    if (field.parameter >= 0) {
      value.set_unknown(field.parameter);
    } else {
      const auto bytes = rust::Slice<const uint8_t>(field.bytes.data(), field.bytes.size());
      OZ(set_output_literal(*allocator_, syntax_text(bytes), field.binary ? CS_TYPE_BINARY : collation, value));
    }
    switch (field.kind) {
      case Kind::Name: {
        OX(item.outfile_name_ = value);
        if (output.has_charset) {
          const auto bytes = rust::Slice<const uint8_t>(output.charset.data(), output.charset.size());
          OZ(set_output_charset(syntax_text(bytes), item));
        }
        break;
      }
      case Kind::FieldTerminated:
        OX(item.field_str_ = value);
        break;
      case Kind::LineTerminated:
        OX(item.line_str_ = value);
        break;
      case Kind::Enclosed:
      case Kind::Escaped:
        value.meta_.set_char();
        value.set_collation_type(collation);
        OX((field.kind == Kind::Enclosed ? item.closed_cht_ : item.escaped_cht_) = value);
        break;
    }
  }
  if (OB_SUCC(ret) && output.invalid_delimiter) {
    ret = OB_WRONG_FIELD_TERMINATORS;
  }
  if (OB_SUCC(ret) && !output.csv.empty()) {
    OZ(lower_bound_csv(output.csv, item));
  }
  for (const auto &option : output.options) {
    if (OB_FAIL(ret)) { break; }
    switch (option.kind) {
      case binding::FileSettingKind::Single:
        item.is_single_ = option.integer != 0;
        break;
      case binding::FileSettingKind::MaxSize:
        OZ(lower_file_size(option, item.max_file_size_));
        break;
      case binding::FileSettingKind::BufferSize:
        OZ(lower_file_size(option, item.buffer_size_));
        break;
    }
  }
  return ret;
}

int ObSelectResolver::lower_bound_csv(const rust::Vec<binding::CsvSettingBinding> &settings,
                                    ObSelectIntoItem &item)
{
  using Kind = binding::CsvSettingKind;
  int ret = OB_SUCCESS;
  ObExternalFileFormat format;
  auto &csv = format.csv_format_;
  auto &origin = format.origin_file_format_str_;
  ObCollationType collation = ObCharset::get_system_collation();
  for (const auto &setting : settings) {
    if (OB_FAIL(ret)) { break; }
    const auto bytes = rust::Slice<const uint8_t>(setting.text.data(), setting.text.size());
    const ObString text = syntax_text(bytes);
    switch (setting.kind) {
      case Kind::Encoding: {
        const ObCharsetType charset = ObCharset::charset_type(text);
        if (charset == CHARSET_INVALID) {
          ret = OB_ERR_UNSUPPORTED_CHARACTER_SET;
          LOG_USER_ERROR(OB_ERR_UNSUPPORTED_CHARACTER_SET);
        } else {
          collation = ObCharset::get_default_collation(charset);
        }
        break;
      }
      case Kind::Defaults:
        format.format_type_ = ObExternalFileFormat::CSV_FORMAT;
        OZ(csv.init_format(ObDataInFileStruct(), 0, collation));
        break;
      case Kind::FieldTerminator:
        CK(OB_NOT_NULL(setting.expression), OB_NOT_NULL(setting.origin));
        OZ(resolve_output_format_string(*setting.expression, csv.cs_type_, csv.field_term_str_));
        if (OB_SUCC(ret) && csv.field_term_str_.empty()) {
          ret = OB_INVALID_ARGUMENT;
        }
        OX(origin.origin_field_term_str_ = params_.syntax_->source(*setting.origin));
        break;
      case Kind::LineTerminator:
        CK(OB_NOT_NULL(setting.expression), OB_NOT_NULL(setting.origin));
        OZ(resolve_output_format_string(*setting.expression, csv.cs_type_, csv.line_term_str_));
        OX(origin.origin_line_term_str_ = params_.syntax_->source(*setting.origin));
        break;
      case Kind::Escape:
      case Kind::Enclosure: {
        ObString value;
        const bool escape = setting.kind == Kind::Escape;
        CK(OB_NOT_NULL(setting.expression), OB_NOT_NULL(setting.origin));
        OZ(resolve_output_format_string(*setting.expression, csv.cs_type_, value));
        if (OB_SUCC(ret) && value.length() > 1) {
          if (escape) {
            ret = OB_ERR_INVALID_ESCAPE_CHAR_LENGTH;
            LOG_USER_ERROR(OB_ERR_INVALID_ESCAPE_CHAR_LENGTH);
          } else {
            ret = OB_WRONG_FIELD_TERMINATORS;
            LOG_USER_ERROR(OB_WRONG_FIELD_TERMINATORS);
          }
        } else if (OB_SUCC(ret)) {
          const int64_t character = value.empty() ? INT64_MAX : value.ptr()[0];
          if (escape) {
            csv.field_escaped_char_ = character;
            origin.origin_field_escaped_str_ = params_.syntax_->source(*setting.origin);
          } else {
            csv.field_enclosed_char_ = character;
            csv.is_optional_ = setting.integer != 0;
            origin.origin_field_enclosed_str_ = params_.syntax_->source(*setting.origin);
          }
        }
        break;
      }
      case Kind::NullIf:
        CK(OB_NOT_NULL(setting.origin));
        OZ(csv.null_if_.allocate_array(*allocator_, setting.values.size()));
        for (size_t i = 0; OB_SUCC(ret) && i < setting.values.size(); ++i) {
          const auto *expression = setting.values[i].expression;
          CK(OB_NOT_NULL(expression));
          OZ(resolve_output_format_string(*expression, csv.cs_type_, csv.null_if_.at(i)));
        }
        OX(origin.origin_null_if_str_ = params_.syntax_->source(*setting.origin));
        break;
      case Kind::SkipHeader:
        csv.skip_header_lines_ = setting.integer;
        break;
      case Kind::ParseHeader:
        csv.parse_header_ = setting.integer != 0;
        break;
      case Kind::SkipBlankLines:
        csv.skip_blank_lines_ = setting.integer != 0;
        break;
      case Kind::TrimSpace:
        csv.trim_space_ = setting.integer != 0;
        break;
      case Kind::EmptyFieldAsNull:
        csv.empty_field_as_null_ = setting.integer != 0;
        break;
      case Kind::IgnoreLastEmptyColumn:
        csv.ignore_last_empty_col_ = setting.integer != 0;
        break;
      case Kind::Compression:
        OZ(compression_algorithm_from_string(text.trim(), csv.compression_algorithm_));
        break;
      case Kind::Hex:
        csv.binary_format_ = ObCSVGeneralFormat::ObCSVBinaryFormat::HEX;
        break;
      case Kind::Base64:
        csv.binary_format_ = ObCSVGeneralFormat::ObCSVBinaryFormat::BASE64;
        break;
      case Kind::FileExtension:
        csv.file_extension_ = text;
        break;
      case Kind::UnknownFormat: {
        ObSqlString message;
        message.append_fmt("format '%.*s'", text.length(), text.ptr());
        ret = OB_NOT_SUPPORTED;
        LOG_USER_ERROR(OB_NOT_SUPPORTED, message.ptr());
        break;
      }
      case Kind::MissingFormatType:
        ret = OB_NOT_SUPPORTED;
        LOG_USER_ERROR(OB_NOT_SUPPORTED, "format without type");
        break;
      case Kind::InvalidSkipHeader:
        ret = OB_INVALID_ARGUMENT;
        _LOG_USER_MSG(USER_ERROR, OB_INVALID_ARGUMENT, "%s requires an unsigned integer", "SKIP_HEADER");
        break;
      case Kind::SkipParseHeaderConflict:
        ret = OB_SKIP_PARSE_HEADER_CONFLICT;
        LOG_USER_ERROR(OB_SKIP_PARSE_HEADER_CONFLICT);
        break;
      case Kind::UnknownBinaryFormat: {
        ObSqlString message;
        message.append_fmt("%.*s -> binary_format", text.length(), text.ptr());
        ret = OB_NOT_SUPPORTED;
        LOG_USER_ERROR(OB_NOT_SUPPORTED, message.ptr());
        break;
      }
      case Kind::FileExtensionSeparator:
        ret = OB_INVALID_ARGUMENT;
        LOG_USER_ERROR(OB_INVALID_ARGUMENT, "file_extension can not contain '/'");
        break;
    }
  }
  OZ(format.to_string_with_alloc(item.external_properties_, *allocator_, true));
  return ret;
}

int ObSelectResolver::resolve_output_format_string(const peg::Node &node,
                                                    ObCharsetType format_charset,
                                                    ObString &result_value)
{
  int ret = OB_SUCCESS;
  // 1. resolve expr
  ObRawExpr *expr = NULL;
  ObRawExprFactory *expr_factory = params_.expr_factory_;
  ObSQLSessionInfo *session_info = params_.session_info_;
  ObRawExpr *new_expr = NULL;
  const int64_t max_len = 64;
  ObCastMode cast_mode = CM_NONE;
  ObRawExprResType expr_output_type;
  ObCollationType result_collation_type = ObCharset::get_bin_collation(format_charset);
  ObExprResType cast_dst_type;
  uint32_t res_len = 0;
  char *buf = nullptr;
  int64_t buf_size = 0;
  RowDesc row_desc;
  ObNewRow tmp_row;
  ObObj value_obj;
  ObTempExpr *temp_expr = NULL;
  ObExecContext *exec_ctx = NULL;
  if (OB_ISNULL(expr_factory) || OB_ISNULL(session_info)
      || OB_ISNULL(exec_ctx = session_info->get_cur_exec_ctx()) || OB_ISNULL(exec_ctx->get_sql_ctx())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(ObResolverUtils::resolve_const_expr(params_, node, expr, nullptr))) {
  } else if (OB_ISNULL(expr)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(expr->formalize(session_info))) {
  } else if (!expr->is_static_scalar_const_expr()) {
    ret = OB_NOT_SUPPORTED;
    ObSqlString err_msg;
    err_msg.append_fmt("using '%s' as format value", get_type_name(expr->get_expr_type()));
    LOG_USER_ERROR(OB_NOT_SUPPORTED, err_msg.ptr());
  }

  // 2. Cast non-string constants before evaluation.
  if (OB_SUCC(ret)) {
    expr_output_type = expr->get_result_type();
    cast_dst_type.set_type(ObVarcharType);
    cast_dst_type.set_length(max_len);
    cast_dst_type.set_collation_type(result_collation_type);
    cast_dst_type.set_collation_level(expr->get_collation_level());
    if (!(expr_output_type.is_varchar() ||
          expr_output_type.is_char() ||
          expr_output_type.is_varbinary() ||
          expr_output_type.is_binary())) {
      if (result_collation_type == CS_TYPE_INVALID) {
        ret = OB_ERR_PARAM_INVALID;
      } else if (OB_FAIL(ObSQLUtils::get_default_cast_mode(session_info, cast_mode))) {
      } else if (OB_FAIL(ObRawExprUtils::try_add_cast_expr_above(expr_factory,
                                                                 session_info,
                                                                 *expr,
                                                                 cast_dst_type,
                                                                 cast_mode,
                                                                 new_expr))) {
      } else if (OB_ISNULL(new_expr)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(new_expr->add_flag(IS_OP_OPERAND_IMPLICIT_CAST))) {
      } else {
        expr = new_expr;
      }
    }
  }

  // 3. compute expr result
  if (OB_SUCC(ret)) {
    if (OB_FAIL(ObStaticEngineExprCG::gen_expr_with_row_desc(expr,
                                                            row_desc,
                                                            exec_ctx->get_allocator(),
                                                            exec_ctx->get_my_session(),
                                                            exec_ctx->get_sql_ctx()->schema_guard_,
                                                            temp_expr))) {
    } else if (OB_ISNULL(temp_expr)) {
      ret = OB_INVALID_ARGUMENT;
    } else if (OB_FAIL(temp_expr->eval(*exec_ctx, tmp_row, value_obj))) {
    } else if (value_obj.is_null()) {
      result_value = ObString();
    } else {
      result_value = value_obj.get_string();
    }
    if (OB_SUCC(ret) && result_value.length() > 0
        && format_charset != expr->get_result_type().get_charset_type()
        && CHARSET_BINARY != expr->get_result_type().get_charset_type()) {
      buf_size = result_value.length() * ObCharset::MAX_MB_LEN;
      if (OB_ISNULL(buf = static_cast<char *>(exec_ctx->get_allocator().alloc(buf_size)))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else if (OB_FAIL(ObCharset::charset_convert(expr->get_result_type().get_collation_type(),
                                                    result_value.ptr(), result_value.length(),
                                                    result_collation_type, buf, buf_size, res_len,
                                                    false, false))) {
      } else {
        result_value = ObString(res_len, buf);
      }
    }
  }
  return ret;
}

} // namespace oceanbase::sql
