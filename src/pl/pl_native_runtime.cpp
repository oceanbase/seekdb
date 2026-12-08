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

#define USING_LOG_PREFIX PL

#include "pl_native_program.h"
#include "ob_pl_dependency_util.h"
#include "ob_pl_resolver.h"
#include "ob_pl_stmt.h"
#include "pl_source_location.h"
#include "rust/config.h"
#include "common/timezone/ob_time_convert.h"
#include "common/wide_integer/ob_wide_integer_str_funcs.h"
#include "lib/charset/ob_charset.h"
#include "lib/oblog/ob_warning_buffer.h"
#include "lib/string/ob_sql_string.h"
#include "lib/utility/ob_defer.h"
#include "share/mysql_errno.h"
#include "share/object/ob_decint_scale_util.h"
#include "share/object/ob_obj_cast.h"
#include "share/ob_lob_access_utils.h"
#include "share/rc/ob_server_runtime.h"
#include "share/system_variable/ob_sys_var_meta.h"
#include "sql/engine/dml/ob_trigger_handler.h"
#include "sql/engine/expr/ob_expr_lob_utils.h"
#include "sql/engine/expr/ob_expr_operator_factory.h"
#include "sql/ob_sql_utils.h"
#include "sql/resolver/expr/ob_raw_expr_copier.h"
#include "sql/resolver/expr/ob_raw_expr_util.h"
#include "sql/resolver/ob_schema_checker.h"
#include "sql/resolver/ob_resolver_utils.h"
#include "sql/resolver/ob_stmt.h"
#include "sql/rewrite/ob_transform_pre_process.h"

#include <algorithm>
#include "sql/ob_spi.h"

#include <utility>
#include <variant>
#include <vector>

namespace oceanbase::pl
{
using namespace common;
using namespace sql;

bool runtime::system_variable_exists(rust::Slice<const std::uint8_t> name) noexcept
{
  const ObString spelling(name.size(), reinterpret_cast<const char *>(name.data()));
  return share::SYS_VAR_INVALID != share::ObSysVarMeta::find_sys_var_id_by_name(spelling);
}

runtime::TimeZoneLookup runtime::time_zone_offset(const ObTimeZoneInfo &zone, std::int64_t seconds,
                                                  bool from_utc, std::int32_t &offset) noexcept
{
  int32_t tz_id = OB_INVALID_INDEX;
  int32_t transition_type = OB_INVALID_INDEX;
  const int code = from_utc ? zone.get_timezone_offset(seconds, offset)
      : zone.get_timezone_sub_offset(seconds, ObString(), offset, tz_id, transition_type);
  return code == OB_SUCCESS ? TimeZoneLookup::Found
      : code == OB_ERR_UNEXPECTED_TZ_TRANSITION ? TimeZoneLookup::InvalidLocalTime
                                               : TimeZoneLookup::Unavailable;
}

struct DiagnosticBindings
{
  const std::vector<size_t> &slots_;
  const ParamStore &original_;
  ParamStore &values_;
  ObIAllocator &allocator_;
  const StackedDiagnostic *stacked_;

  int64_t slot_position(size_t index) const
  {
    const auto found = std::find(slots_.begin(), slots_.end(), index);
    return found == slots_.end() ? OB_INVALID_INDEX : found - slots_.begin();
  }
};

bool is_native_trigger_body(const ObPLFunction &function)
{
  return TriggerHandle::is_trigger_body_routine(
      function.get_package_id(), function.get_routine_id(), function.get_proc_type());
}

static runtime::ScalarKind native_byte_kind(const ObObjMeta &meta)
{
  using Kind = runtime::ScalarKind;
  if (meta.is_json()) {
    return Kind::Json;
  }
  if (meta.is_geometry()) {
    return Kind::Geometry;
  }
  if (is_native_binary(meta)) {
    return Kind::Binary;
  }
  if (meta.is_varchar_or_char() || meta.is_text()) {
    const auto kind = native_text_kind(meta.get_collation_type());
    return kind == Kind::Null ? Kind::OtherCollationText : kind;
  }
  return Kind::Null;
}

static bool is_text_kind(runtime::ScalarKind kind)
{
  using Kind = runtime::ScalarKind;
  return kind == Kind::Utf8mb4Bin || kind == Kind::Utf8mb4GeneralCi
      || kind == Kind::Utf8mb4UnicodeCi || kind == Kind::OtherCollationText;
}

static void copy_scalar_bytes(runtime::Scalar &value, runtime::ScalarKind kind, const ObString &bytes,
                              const ObObjMeta &meta)
{
  value.kind = kind;
  if (is_text_kind(kind)) {
    value.text_collation_id = static_cast<uint16_t>(meta.get_collation_type());
    value.text_coercibility = static_cast<uint8_t>(meta.get_collation_level());
  }
  value.bytes.reserve(bytes.length());
  for (int32_t index = 0; index < bytes.length(); ++index) {
    value.bytes.push_back(static_cast<uint8_t>(bytes.ptr()[index]));
  }
}

static bool read_native_temporal(const ObObj &object, runtime::Scalar &value)
{
  using Kind = runtime::ScalarKind;
  value.kind = native_temporal_kind(object.get_type());
  switch (value.kind) {
    case Kind::Date:
      value.signed_value = object.get_date();
      value.zero_date = value.signed_value == ObTimeConverter::ZERO_DATE;
      return true;
    case Kind::DateTime:
    case Kind::Timestamp:
      value.signed_value = object.get_datetime();
      value.zero_date = value.signed_value == ObTimeConverter::ZERO_DATETIME;
      return true;
    case Kind::CalendarDate: {
      const auto date = object.get_mysql_date();
      value.calendar.year = date.year_;
      value.calendar.month = date.month_;
      value.calendar.day = date.day_;
      return true;
    }
    case Kind::CalendarDateTime: {
      const auto datetime = object.get_mysql_datetime();
      value.calendar.year = datetime.year();
      value.calendar.month = datetime.month();
      value.calendar.day = datetime.day_;
      value.calendar.hour = datetime.hour_;
      value.calendar.minute = datetime.minute_;
      value.calendar.second = datetime.second_;
      value.calendar.microsecond = datetime.microseconds_;
      return true;
    }
    case Kind::Time:
      value.signed_value = object.get_time();
      return true;
    case Kind::Year:
      return ObTimeConverter::year_to_int(object.get_year(), value.signed_value) == OB_SUCCESS;
    default:
      return false;
  }
}

bool read_native_scalar(const ObObj &object, runtime::Scalar &value)
{
  if (object.is_null()) {
    value.kind = runtime::ScalarKind::Null;
  } else if (object.is_signed_integer()) {
    value.kind = runtime::ScalarKind::Signed;
    value.signed_value = object.get_int();
  } else if (object.is_unsigned_integer()) {
    value.kind = runtime::ScalarKind::Unsigned;
    value.unsigned_value = object.get_uint64();
  } else if (object.is_bit()) {
    value.kind = runtime::ScalarKind::Bit;
    value.unsigned_value = object.get_bit();
  } else if (object.is_enum()) {
    value.kind = runtime::ScalarKind::Enum;
    value.unsigned_value = object.get_enum();
  } else if (object.is_set()) {
    value.kind = runtime::ScalarKind::Set;
    value.unsigned_value = object.get_set();
  } else if (object.get_meta().is_enumset_inner_type()) {
    ObEnumSetInnerValue inner;
    if (OB_SUCCESS != object.get_enumset_inner_value(inner)) {
      return false;
    }
    const auto kind = object.get_type() == ObEnumInnerType ? runtime::ScalarKind::EnumInner : runtime::ScalarKind::SetInner;
    copy_scalar_bytes(value, kind, inner.string_value_, object.get_meta());
    value.unsigned_value = inner.numberic_value_;
  } else if (ob_is_float_type(object.get_type())) {
    value.kind = runtime::ScalarKind::Float32;
    value.float_value = object.get_float();
  } else if (ob_is_double_type(object.get_type())) {
    value.kind = runtime::ScalarKind::Float64;
    value.float_value = object.get_double();
  } else if (is_native_temporal(object.get_type())) {
    return read_native_temporal(object, value);
  } else if (is_native_decimal(object.get_meta())) {
    char text[128];
    int64_t length = 0;
    const int code = object.is_decimal_int()
        ? wide::to_string(object.get_decimal_int(), object.get_int_bytes(), object.get_scale(), text, sizeof(text), length)
        : object.get_number().format(text, sizeof(text), length, -1);
    if (code != OB_SUCCESS) {
      return false;
    }
    value.kind = runtime::ScalarKind::Decimal;
    value.decimal_display_scale = object.get_scale();
    value.has_decimal_display_scale = true;
    value.bytes.reserve(length);
    for (int64_t index = 0; index < length; ++index) {
      value.bytes.push_back(static_cast<uint8_t>(text[index]));
    }
  } else if (const auto kind = native_byte_kind(object.get_meta());
             kind != runtime::ScalarKind::Null && !object.has_lob_header()) {
    copy_scalar_bytes(value, kind, object.get_string(), object.get_meta());
  } else {
    return false;
  }
  return true;
}

namespace
{
int read_runtime_scalar(ObPLExecCtx &ctx, ObIAllocator &allocator, const ObObj &object, runtime::Scalar &value)
{
  int ret = OB_SUCCESS;
  const auto kind = native_byte_kind(object.get_meta());
  if (object.has_lob_header() && kind != runtime::ScalarKind::Null) {
    ObString data;
    OZ (ObTextStringHelper::read_real_string_data(*ctx.exec_ctx_, &allocator, object, data));
    OX (copy_scalar_bytes(value, kind, data, object.get_meta()));
  } else if (!read_native_scalar(object, value)) {
    ret = OB_NOT_SUPPORTED;
  }
  return ret;
}


using runtime::StatementOp;

struct FrameGuard
{
  runtime::Runtime &runtime_;
  uint64_t frame_;

  ~FrameGuard() { runtime::cancel(runtime_, frame_); }
};

ObPLRecord *trigger_row(ObPLExecCtx &ctx, const NativeRowField &field)
{
  const auto &argument = ctx.params_->at(field.parameter_);
  return argument.is_ext() ? reinterpret_cast<ObPLRecord *>(argument.get_ext()) : nullptr;
}

int write_native_temporal(const runtime::Scalar &value, const ObObjMeta &meta, ObObj &target)
{
  using Kind = runtime::ScalarKind;
  int ret = OB_SUCCESS;
  const auto offset = value.signed_value;
  const auto usecs = value.zero_date ? ObTimeConverter::ZERO_DATETIME : offset;
  switch (value.kind) {
    case Kind::Date:
      CK (offset >= INT32_MIN && offset <= INT32_MAX);
      OX (target.set_date(value.zero_date ? ObTimeConverter::ZERO_DATE : static_cast<int32_t>(offset)));
      break;
    case Kind::DateTime:
      target.set_datetime(usecs);
      break;
    case Kind::CalendarDate: {
      ObMySQLDate date;
      date.year_ = value.calendar.year;
      date.month_ = value.calendar.month;
      date.day_ = value.calendar.day;
      target.set_mysql_date(date);
      break;
    }
    case Kind::CalendarDateTime: {
      ObMySQLDateTime datetime;
      datetime.year_month_ = ObMySQLDateTime::year_month(value.calendar.year, value.calendar.month);
      datetime.day_ = value.calendar.day;
      datetime.hour_ = value.calendar.hour;
      datetime.minute_ = value.calendar.minute;
      datetime.second_ = value.calendar.second;
      datetime.microseconds_ = value.calendar.microsecond;
      target.set_mysql_datetime(datetime);
      break;
    }
    case Kind::Timestamp:
      target.set_timestamp(usecs);
      break;
    case Kind::Time:
      target.set_time(offset);
      break;
    case Kind::Year: {
      uint8_t year = 0;
      OZ (ObTimeConverter::int_to_year(offset, year));
      OX (target.set_year(year));
      break;
    }
    default:
      ret = OB_ERR_UNEXPECTED;
      break;
  }
  OX (target.set_meta_type(meta));
  return ret;
}

ObObjMeta sql_boundary_meta(ObObjMeta meta)
{
  if (meta.is_lob_storage()) {
    meta.set_has_lob_header();
  }
  return meta;
}

int write_decimal_int(const runtime::Scalar &value, const ObAccuracy &accuracy, ObIAllocator &allocator, ObObj &target)
{
  int ret = OB_SUCCESS;
  ObScale scale = 0;
  ObPrecision precision = 0;
  int32_t bytes = 0;
  ObDecimalInt *decimal = nullptr;
  OZ (wide::from_string(reinterpret_cast<const char *>(value.bytes.data()), value.bytes.size(), allocator,
                        scale, precision, bytes, decimal));
  if (OB_SUCC(ret) && accuracy.get_precision() > 0 && accuracy.get_scale() >= 0
      && decint_scale::need_scale(scale, bytes, accuracy.get_scale(),
                                  wide::ObDecimalIntConstValue::get_int_bytes_by_precision(accuracy.get_precision()))) {
    ObDecimalIntBuilder adjusted;
    OZ (decint_scale::scale_const_decimalint_expr(
        decimal, bytes, scale, accuracy.get_scale(), accuracy.get_precision(), CM_NONE, adjusted));
    ObObj temporary;
    OX (temporary.set_decimal_int(adjusted.get_int_bytes(), accuracy.get_scale(),
                                   const_cast<ObDecimalInt *>(adjusted.get_decimal_int())));
    OZ (ob_write_obj(allocator, temporary, target));
  } else {
    OX (target.set_decimal_int(bytes, scale, decimal));
  }
  return ret;
}

int write_scalar(const runtime::Scalar &value, const ObObjMeta &meta, const ObAccuracy &accuracy,
                 ObIAllocator &allocator, ObObj &target)
{
  int ret = OB_SUCCESS;
  const auto byte_kind = native_byte_kind(meta);
  if (value.kind == runtime::ScalarKind::Signed && meta.is_signed_integer()) {
    target.set_int(meta.get_type(), value.signed_value);
  } else if (value.kind == runtime::ScalarKind::Unsigned && meta.is_unsigned_integer()) {
    target.set_uint(meta.get_type(), value.unsigned_value);
  } else if (value.kind == runtime::ScalarKind::Float32 && ob_is_float_type(meta.get_type())) {
    target.set_float(meta.get_type(), static_cast<float>(value.float_value));
  } else if (value.kind == runtime::ScalarKind::Float64 && ob_is_double_type(meta.get_type())) {
    target.set_double(meta.get_type(), value.float_value);
  } else if (value.kind == runtime::ScalarKind::Decimal && meta.is_decimal_int()) {
    ret = write_decimal_int(value, accuracy, allocator, target);
  } else if (value.kind == runtime::ScalarKind::Decimal && is_native_decimal(meta)) {
    number::ObNumber number;
    OZ (number.from(reinterpret_cast<const char *>(value.bytes.data()), value.bytes.size(), allocator));
    OX (target.set_number(number));
    OX (target.set_meta_type(meta));
    if (OB_SUCC(ret) && value.has_decimal_display_scale) {
      target.set_scale(value.decimal_display_scale);
    }
  } else if (value.kind == runtime::ScalarKind::Null) {
    target.set_null();
  } else if (meta.is_bit() && value.kind == runtime::ScalarKind::Bit) {
    target.set_bit(value.unsigned_value);
    target.set_meta_type(meta);
  } else if (meta.is_enum() && value.kind == runtime::ScalarKind::Enum) {
    target.set_enum(value.unsigned_value);
    target.set_meta_type(meta);
  } else if (meta.is_set() && value.kind == runtime::ScalarKind::Set) {
    target.set_set(value.unsigned_value);
    target.set_meta_type(meta);
  } else if ((meta.get_type() == ObEnumInnerType && value.kind == runtime::ScalarKind::EnumInner)
             || (meta.get_type() == ObSetInnerType && value.kind == runtime::ScalarKind::SetInner)) {
    CK (value.bytes.size() <= INT32_MAX);
    ObString label(static_cast<int32_t>(value.bytes.size()), reinterpret_cast<const char *>(value.bytes.data()));
    ObEnumSetInnerValue inner(value.unsigned_value, label);
    int64_t length = inner.get_serialize_size();
    int64_t position = 0;
    CK (length <= INT32_MAX);
    auto *bytes = static_cast<char *>(OB_SUCC(ret) ? allocator.alloc(length) : nullptr);
    if (OB_SUCC(ret) && bytes == nullptr) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    }
    OZ (inner.serialize(bytes, length, position));
    OX (target.set_string(meta.get_type(), ObString(static_cast<int32_t>(position), bytes)));
    OX (target.set_meta_type(meta));
  } else if (value.kind == native_temporal_kind(meta.get_type())) {
    ret = write_native_temporal(value, meta, target);
  } else if (value.kind == byte_kind || (is_text_kind(value.kind) && is_text_kind(byte_kind))) {
    CK (value.bytes.size() <= INT32_MAX);
    const ObString view(static_cast<int32_t>(value.bytes.size()),
        reinterpret_cast<const char *>(value.bytes.data()));
    ObString owned;
    if (meta.has_lob_header()) {
      ObTextStringResult lob(meta.get_type(), true, &allocator);
      OZ (lob.init(view.length()));
      OZ (lob.append(view));
      OX (lob.get_result_buffer(owned));
    } else {
      OZ (ob_write_string(allocator, view, owned));
    }
    OX (target.set_string(meta.get_type(), owned));
    OX (target.set_meta_type(meta));
    if (OB_SUCC(ret) && is_text_kind(value.kind)) {
      const auto collation = value.kind == runtime::ScalarKind::Utf8mb4Bin ? CS_TYPE_UTF8MB4_BIN
          : value.kind == runtime::ScalarKind::Utf8mb4GeneralCi ? CS_TYPE_UTF8MB4_GENERAL_CI
          : value.kind == runtime::ScalarKind::Utf8mb4UnicodeCi ? CS_TYPE_UTF8MB4_UNICODE_CI
          : static_cast<ObCollationType>(value.text_collation_id);
      target.set_collation_type(collation);
      target.set_collation_level(static_cast<ObCollationLevel>(value.text_coercibility));
    }
  } else {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

int normalize_local_binding(ObSQLSessionInfo &session, ObIAllocator &allocator, ObObjParam &binding)
{
  int ret = OB_SUCCESS;
  if (binding.get_type() != ObCharType) {
    return ret;
  }
  const auto &accuracy = binding.get_accuracy();
  if (binding.is_binary()) {
    ret = ObSPIService::spi_pad_binary(&session, accuracy, &allocator, &binding);
  } else if (is_pad_char_to_full_length(session.get_sql_mode())) {
    ret = ObSPIService::spi_pad_char_or_varchar(&session, ObCharType, accuracy, &allocator, &binding);
  } else {
    ObString bytes = binding.get_string();
    OZ (ObCharsetUtils::remove_char_endspace(bytes, ObCharset::get_charset(binding.get_collation_type())));
    OX (binding.val_len_ = bytes.length());
  }
  return ret;
}

static const ObObjParam *forward_integer_output(const NativeCall::TypedOutput &output,
                                               const ObObjParam &value, ObObjParam &converted)
{
  if (output.integer_source_ == ObMaxType) {
    return nullptr;
  }
  if (value.is_null()) {
    return &value;
  }
  if (value.get_type() != output.integer_source_) {
    return nullptr;
  }
  const auto &target = output.type_.get_meta_type();
  const bool source_signed = value.is_signed_integer();
  const bool target_signed = target.is_signed_integer();
  const auto width = output.checked_integer_width_;
  const bool fits = width == 0
      || (source_signed ? runtime::signed_call_output_fits(width, target_signed, value.get_int())
                        : runtime::unsigned_call_output_fits(width, target_signed, value.get_uint64()));
  if (!fits) {
    return nullptr;
  }
  if (source_signed == target_signed) {
    return &value;
  }
  // The range check permits this change of scalar representation without changing the value.
  if (target_signed) {
    converted.set_int(target.get_type(), static_cast<int64_t>(value.get_uint64()));
  } else {
    converted.set_uint(target.get_type(), static_cast<uint64_t>(value.get_int()));
  }
  return &converted;
}

int call_with_arguments(ObPLExecCtx &ctx, const NativeCall &routine, ParamStore &args,
                        ObIAllocator &allocator, ParamStore &outputs)
{
  int ret = OB_SUCCESS;
  ObSEArray<ObObjParam *, 4> argv;
  for (const auto &record : routine.record_inputs_) {
    CK (record.argument_ < static_cast<size_t>(args.count()));
    CK (record.parameter_ < static_cast<size_t>(ctx.params_->count()));
    if (OB_SUCC(ret)) {
      const auto &input = ctx.params_->at(record.parameter_);
      CK (input.is_ext());
      OX (args.at(record.argument_) = input);
    }
  }
  for (const auto &output : routine.outputs_) {
    auto *row = std::get_if<NativeCall::RowOutput>(&output.target_);
    auto &value = args.at(output.argument_);
    if (OB_SUCC(ret) && row != nullptr && row->has_input_ && value.is_enum()
        && row->type_info_id_ != OB_INVALID_ID) {
      // A trigger column and an INOUT parameter may have different ENUM indexes.
      ObIArray<ObString> *labels = nullptr;
      OZ (ctx.func_->get_enum_set_ctx().get_enum_type_info(row->type_info_id_, labels));
      CK (OB_NOT_NULL(labels));
      const uint64_t index = value.get_enum();
      ObString text;
      if (OB_SUCC(ret) && index > 0 && index <= static_cast<uint64_t>(labels->count())) {
        OZ (ob_write_string(allocator, labels->at(index - 1), text));
      }
      const auto collation = value.get_collation_type();
      OX (value.set_varchar(text));
      OX (value.set_collation_type(collation));
      OX (value.set_collation_level(CS_LEVEL_IMPLICIT));
      OX (value.set_param_meta());
    }
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < args.count(); ++i) {
    OZ (argv.push_back(&args.at(i)));
  }
  for (const size_t argument : routine.host_defaults_) {
    CK (argument < static_cast<size_t>(args.count()));
    OX (args.at(argument).set_is_pl_mock_default_param(true));
  }
  OZ (SMART_CALL(ObPL::execute_proc(ctx, routine.package_id_, routine.routine_id_, nullptr, 0, 0,
      argv.count(), argv.empty() ? nullptr : &argv.at(0))));
  for (const auto &output : routine.outputs_) {
    auto &value = args.at(output.argument_);
    if (const auto *local = std::get_if<NativeCall::LocalOutput>(&output.target_); local != nullptr) {
      ObObjParam param;
      OZ (ObSPIService::spi_convert_objparam(&ctx, &value, local->slot_, &param, false));
      OZ (outputs.push_back(param));
    } else if (const auto *local = std::get_if<NativeCall::TypedOutput>(&output.target_); local != nullptr) {
      ObObjParam param;
      if (const auto *forwarded = forward_integer_output(*local, value, param); forwarded != nullptr) {
        OZ (outputs.push_back(*forwarded));
      } else {
        ObExprResType type;
        type.set_meta(local->type_.get_meta_type());
        type.set_accuracy(local->type_.get_accuracy());
        auto &exec = *ctx.exec_ctx_;
        OZ (ObSPIService::spi_convert(exec.get_my_session(), &allocator, value, type, param,
            exec.get_srs_provider(), exec.get_lob_read_service(), local->enum_labels_));
        OZ (outputs.push_back(param));
      }
    } else if (const auto *session = std::get_if<NativeCall::SessionOutput>(&output.target_); session != nullptr) {
      OZ (ObSPIService::spi_set_variable_to_expr(&ctx, session->expression_, &value));
    } else {
      const auto &row = std::get<NativeCall::RowOutput>(output.target_);
      ObObjParam param;
      ObDataType type = row.type_;
      OZ (ObSPIService::spi_copy_datum(&ctx, &allocator, &value, &param, &type, OB_INVALID_ID, row.type_info_id_));
      OZ (outputs.push_back(param));
    }
  }
  return ret;
}

int invoke_interface(ObPLExecCtx &ctx, const NativeInterface &operation, ParamStore &arguments,
                     ObIAllocator &request_allocator, ParamStore &outputs)
{
  int ret = OB_SUCCESS;
  ObSqlString entry;
  ObObjParam result;
  ObPLExecCtx interface_ctx(&request_allocator, ctx.exec_ctx_, &arguments, &result,
      ctx.status_, ctx.func_, ctx.in_function_, ctx.guard_, ctx.ai_endpoint_admin_, ctx.resource_limit_calculator_);
  OZ (entry.assign(operation.entry_));
  OZ (ObSPIService::spi_interface_impl(&interface_ctx, entry.ptr()));
  for (const auto index : operation.outputs_) {
    OZ (outputs.push_back(arguments.at(index)));
  }
  if (operation.returns_value_) {
    OZ (outputs.push_back(result));
  }
  return ret;
}

class ScalarBindings
{
public:
  ScalarBindings(ObPLExecCtx &ctx, const NativeRoutine &routine, const std::vector<size_t> &slots,
                 size_t local_slot_count = 0)
    : ctx_(ctx), params_(*ctx.params_), routine_(routine), slots_(slots),
      declared_slots_(std::max(static_cast<size_t>(ctx.func_->get_variables().count()), local_slot_count)),
      initial_count_(params_.count())
  {}

  ~ScalarBindings()
  {
    for (const auto &field : original_fields_) {
      *field.first = field.second;
    }
    for (const auto &slot : original_locals_) {
      params_.at(slot.first) = slot.second;
    }
    while (params_.count() > initial_count_) {
      params_.pop_back();
    }
  }

  int install(const ParamStore &values)
  {
    int ret = OB_SUCCESS;
    CK (slots_.size() == static_cast<size_t>(values.count()));
    int64_t count = initial_count_;
    for (const size_t slot : slots_) {
      if (slot < declared_slots_) {
        count = std::max(count, static_cast<int64_t>(slot) + 1);
      }
    }
    if (OB_SUCC(ret) && count > initial_count_) {
      // The SQL evaluator indexes local bindings by their bound slot number.
      OZ (params_.reserve(count));
      for (int64_t index = params_.count(); OB_SUCC(ret) && index < count; ++index) {
        OZ (params_.push_back(ObObjParam{}));
      }
    }
    for (size_t index = 0; OB_SUCC(ret) && index < slots_.size(); ++index) {
      const auto slot = slots_[index];
      if (slot < declared_slots_) {
        OZ (original_locals_.push_back({slot, params_.at(slot)}));
        OX (params_.at(slot) = values.at(index));
      } else {
        // Compiled SQL refers to NEW and OLD through the trigger's record arguments.
        const size_t field_index = slot - declared_slots_ - TRIGGER_TEMPORARIES;
        CK (field_index < routine_.row_fields_.size());
        if (OB_SUCC(ret)) {
          const auto &field = routine_.row_fields_[field_index];
          auto *row = trigger_row(ctx_, field);
          ObObj *target = nullptr;
          CK (OB_NOT_NULL(row));
          OZ (row->get_element(field.member_, target));
          CK (OB_NOT_NULL(target));
          OZ (original_fields_.push_back({target, *target}));
          OX (*target = values.at(index));
        }
      }
    }
    return ret;
  }

private:
  ObPLExecCtx &ctx_;
  ParamStore &params_;
  const NativeRoutine &routine_;
  const std::vector<size_t> &slots_;
  const size_t declared_slots_;
  const int64_t initial_count_;
  ObSEArray<std::pair<size_t, ObObjParam>, 4> original_locals_;
  ObSEArray<std::pair<ObObj *, ObObj>, 4> original_fields_;
};

int invoke_routine(ObPLExecCtx &ctx, const NativeRoutine &caller, const NativeCall &routine, ParamStore &bindings,
                   ObIAllocator &allocator, ParamStore &outputs)
{
  if (routine.deferred_error_ != OB_SUCCESS) {
    return routine.deferred_error_;
  }
  ob_reset_tsi_warning_buffer();
  int ret = OB_SUCCESS;
  if (routine.sql_arguments_.empty()) {
    for (const auto &input : routine.host_inputs_) {
      OZ (ObSPIService::spi_calc_expr_at_idx(&ctx, input.expression_, OB_INVALID_INDEX, &bindings.at(input.argument_)));
    }
    OZ (call_with_arguments(ctx, routine, bindings, allocator, outputs));
    return ret;
  }
  ParamStore arguments{ObWrapperAllocator(allocator)};
  {
    ScalarBindings inputs(ctx, caller, routine.sql_input_slots_);
    OZ (inputs.install(bindings));
    for (const auto &argument : routine.sql_arguments_) {
      ObObjParam value;
      if (argument.row_slot_ != SIZE_MAX) {
        const size_t row_start = ctx.func_->get_variables().count() + TRIGGER_TEMPORARIES;
        const size_t field_index = argument.row_slot_ - row_start;
        CK (field_index < caller.row_fields_.size());
        if (OB_SUCC(ret)) {
          const auto &field = caller.row_fields_[field_index];
          const auto *row = trigger_row(ctx, field);
          ObObj item;
          CK (OB_NOT_NULL(row));
          OZ (row->get_element(field.member_, item));
          OX (value = item);
          OX (value.set_param_meta());
        }
      } else if (argument.expression_ != OB_INVALID_INDEX) {
        OZ (ObSPIService::spi_calc_expr_at_idx(&ctx, argument.expression_, OB_INVALID_INDEX, &value));
      }
      OZ (arguments.push_back(value));
    }
  }
  OZ (call_with_arguments(ctx, routine, arguments, allocator, outputs));
  return ret;
}

int evaluate_sql_scalar(ObPLExecCtx &ctx, const NativeRoutine &routine, const NativeSqlScalar &request, const ParamStore &bindings,
                        ObObjParam &value)
{
  int ret = OB_SUCCESS;
  ScalarBindings inputs(ctx, routine, request.input_slots_, request.local_slot_count_);
  OZ (inputs.install(bindings));
  OZ (ObSPIService::spi_calc_expr_at_idx(&ctx, request.expression_, OB_INVALID_INDEX, &value));
  return ret;
}

int assign_session_variable(ObPLExecCtx &ctx, const NativeRoutine &routine, const NativeSessionAssignment &request,
                            const ParamStore &bindings)
{
  int ret = OB_SUCCESS;
  ObObjParam value;
  if (request.sql_value_.has_value()) {
    OZ (evaluate_sql_scalar(ctx, routine, *request.sql_value_, bindings, value));
  } else if (request.is_default_ && bindings.empty()) {
    value.set_null();
  } else {
    CK (bindings.count() == 1);
    OX (value = bindings.at(0));
  }
  if (OB_SUCC(ret)) {
    if (const auto *target = std::get_if<NativeVariableTarget>(&request.target_); target != nullptr) {
      ret = ObSPIService::spi_set_named_variable(&ctx, target->scope_, target->name_, value, request.is_default_);
    } else {
      ret = ObSPIService::spi_set_variable_to_expr(
          &ctx, std::get<int64_t>(request.target_), &value, request.is_default_);
    }
  }
  return ret;
}

int convert_signal_inputs(ObPLExecCtx &ctx, const NativeRoutine &routine, const NativeSignalInputs &request,
                           const ParamStore &bindings, ParamStore &outputs)
{
  int ret = OB_SUCCESS;
  ScalarBindings inputs(ctx, routine, request.input_slots_, request.local_slot_count_);
  OZ (inputs.install(bindings));
  auto convert = [&](int64_t expression, ObObjType type, ObObjParam &result) {
    int ret = OB_SUCCESS;
    ObObjParam value;
    OZ (ObSPIService::spi_calc_expr_at_idx(&ctx, expression, OB_INVALID_INDEX, &value));
    ObExprResType expected;
    OX (expected.set_type(type));
    OX (expected.set_collation_type(value.get_collation_type()));
    OZ (ObSPIService::spi_convert(ctx.exec_ctx_->get_my_session(), ctx.get_top_expr_allocator(), value, expected,
        result, ctx.exec_ctx_->get_srs_provider(), ctx.exec_ctx_->get_lob_read_service()));
    return ret;
  };
  if (request.errno_expression_ != OB_INVALID_INDEX) {
    ObObjParam value;
    OZ (convert(request.errno_expression_, ObInt32Type, value));
    if (OB_SUCC(ret) && (value.is_null() || value.get_int32() <= 0 || value.get_int32() > UINT16_MAX)) {
      char error[20] = "NULL";
      if (!value.is_null()) {
        snprintf(error, sizeof(error), "%d", value.get_int32());
      }
      ret = OB_ERR_WRONG_VALUE_FOR_VAR;
      LOG_USER_ERROR(OB_ERR_WRONG_VALUE_FOR_VAR, 11, "MYSQL_ERRNO", static_cast<int32_t>(STRLEN(error)), error);
    }
    OZ (outputs.push_back(value));
  }
  if (request.message_expression_ != OB_INVALID_INDEX) {
    ObObjParam value;
    OZ (convert(request.message_expression_, ObVarcharType, value));
    if (OB_SUCC(ret) && value.is_null()) {
      ret = OB_ERR_WRONG_VALUE_FOR_VAR;
      LOG_USER_ERROR(OB_ERR_WRONG_VALUE_FOR_VAR, 12, "MESSAGE_TEXT", 4, "NULL");
    }
    OZ (outputs.push_back(value));
  }
  return ret;
}

int convert_assignment(ObPLExecCtx &ctx, const NativeRoutine &routine, const NativeTypedAssignment &request,
                       const ParamStore &bindings, ObIAllocator &allocator, ParamStore &outputs,
                       std::optional<int> &diagnostic_code)
{
  int ret = OB_SUCCESS;
  ObObjParam source;
  if (request.sql_value_.has_value()) {
    OZ (evaluate_sql_scalar(ctx, routine, *request.sql_value_, bindings, source));
  } else {
    CK (bindings.count() == 1);
    OX (source = bindings.at(0));
  }
  if (OB_SUCC(ret)) {
    ObObjParam converted;
    ObDataType type = request.type_;
    if (request.not_null_ && source.is_null()) {
      ret = OB_ERR_NUMERIC_OR_VALUE_ERROR;
    } else if (request.sql_value_is_converted_) {
      OX (converted = source);
    } else {
      OZ (ObSPIService::spi_copy_datum(&ctx, &allocator, &source, &converted, &type));
    }
    OZ (outputs.push_back(converted));
  }
  if (OB_FAIL(ret) && request.uses_trigger_diagnostics_) {
    if (const auto *warnings = ob_get_tsi_warning_buffer(); warnings != nullptr) {
      diagnostic_code = warnings->get_err_code();
    }
  }
  return ret;
}

int execute_dynamic_sql(ObPLExecCtx &ctx, const NativeDynamicSql &request, ParamStore &bindings)
{
  int ret = OB_SUCCESS;
  ObSEArray<ObObjParam *, 4> argv;
  for (int64_t index = 0; OB_SUCC(ret) && index < bindings.count(); ++index) {
    OZ (argv.push_back(&bindings.at(index)));
  }
  OZ (ObSPIService::spi_execute_immediate(&ctx, request.sql_expression_,
      argv.empty() ? nullptr : &argv.at(0), argv.count(), &request.target_expression_, 1,
      &request.target_type_, 1, &request.not_null_, &request.integer_range_, false));
  return ret;
}

class CursorResources
{
public:
  CursorResources(ObPLExecCtx &ctx, size_t slots) : ctx_(ctx), cursors_(slots, nullptr)
  {}

  ~CursorResources()
  {
    for (auto *cursor : cursors_) {
      if (cursor != nullptr) {
        if (cursor->isopen()) {
          cursor->close(*ctx_.exec_ctx_->get_my_session(), false);
        }
        cursor->~ObPLCursorInfo();
      }
    }
  }

  int execute(const NativeCursor &request, const ParamStore &bindings, ParamStore &outputs)
  {
    if (request.package_id_.has_value()) {
      return execute_package(request, outputs);
    }
    ObPLCursorInfo *&cursor = cursors_[request.slot_];
    if (request.action_ == StatementOp::CursorOpen) {
      if (cursor == nullptr) {
        auto *allocator = ctx_.get_top_expr_allocator();
        cursor = OB_NEWx(ObPLCursorInfo, allocator, allocator);
        if (cursor == nullptr) {
          return OB_ALLOCATE_MEMORY_FAILED;
        }
      }
      return ObSPIService::open_bound_cursor(ctx_, *cursor, request.sql_, request.prepared_sql_, bindings,
          request.for_update_, request.hidden_rowid_);
    }
    if (cursor == nullptr || !cursor->isopen()) {
      return OB_ERR_UNEXPECTED;
    }
    if (request.action_ == StatementOp::CursorFetch) {
      return fetch(request, *cursor, false, outputs);
    }
    return cursor->close(*ctx_.exec_ctx_->get_my_session(), false);
  }

private:
  int fetch(const NativeCursor &request, ObPLCursorInfo &cursor, bool session_cursor, ParamStore &outputs)
  {
    return ObSPIService::fetch_bound_cursor(ctx_, cursor, session_cursor, request.outputs_.types_.data(),
        static_cast<int64_t>(request.outputs_.types_.size()), request.outputs_.enum_labels_.data(),
        request.session_outputs_.empty() ? nullptr : request.session_outputs_.data(), outputs);
  }

  int execute_package(const NativeCursor &request, ParamStore &outputs)
  {
    const uint64_t package = *request.package_id_;
    if (package == OB_INVALID_ID) {
      return OB_ERR_UNEXPECTED;
    }
    if (request.action_ == StatementOp::CursorOpen) {
      const auto &parameters = request.package_sql_parameters_;
      return ObSPIService::spi_cursor_open_with_param_idx(&ctx_,
          parameters.empty() ? request.sql_ : ObString(), request.prepared_sql_, stmt::T_SELECT,
          request.for_update_, request.hidden_rowid_, parameters.data(), parameters.size(),
          package, OB_INVALID_ID, request.slot_, nullptr, nullptr, 0, false);
    }
    if (request.action_ == StatementOp::CursorClose) {
      return ObSPIService::spi_cursor_close(&ctx_, package, OB_INVALID_ID, request.slot_, false);
    }
    int ret = OB_SUCCESS;
    ObPLCursorInfo *cursor = nullptr;
    ObObjParam stored;
    OZ (ObSPIService::spi_get_package_cursor_info(&ctx_, package, OB_INVALID_ID,
        request.slot_, cursor, stored));
    if (OB_SUCC(ret) && cursor == nullptr) {
      ret = OB_ERR_INVALID_CURSOR;
    }
    OZ (fetch(request, *cursor, true, outputs));
    return ret;
  }

  ObPLExecCtx &ctx_;
  std::vector<ObPLCursorInfo *> cursors_;
};

runtime::ConditionSpec condition(int code, runtime::ConditionSeverity severity,
    const char *state, const char *message, int mysql_errno)
{
  runtime::ConditionSpec result{};
  result.error_code = code;
  result.severity = severity;
  result.mysql_errno = mysql_errno > 0 ? static_cast<uint32_t>(mysql_errno) : 0;
  result.internal = code == OB_TRY_LOCK_ROW_CONFLICT || code == OB_ERR_UNEXPECTED
      || code == OB_EAGAIN || code == OB_NOT_MASTER || code == OB_SNAPSHOT_DISCARDED;
  if (state != nullptr && state[0] != '\0') {
    MEMCPY(result.sqlstate.data(), state, result.sqlstate.size());
  }
  if (message != nullptr) {
    for (const char *byte = message; *byte != '\0'; ++byte) {
      result.message.push_back(static_cast<uint8_t>(*byte));
    }
  }
  return result;
}

runtime::ConditionSpec sql_error(int code)
{
  const auto *warnings = ob_get_tsi_warning_buffer();
  if (code == OB_ERR_SIGNAL_EXCEPTION && warnings != nullptr) {
    return condition(code, runtime::ConditionSeverity::Error, warnings->get_sql_state(),
        warnings->get_err_msg(), warnings->get_err_code());
  }
  const int mysql_errno = ob_mysql_errno(code);
  const bool has_detail = warnings != nullptr && warnings->get_err_msg()[0] != '\0'
      && (warnings->get_err_code() == code || warnings->get_err_code() == mysql_errno);
  return condition(code, runtime::ConditionSeverity::Error, ob_sqlstate(code),
      has_detail ? warnings->get_err_msg() : ob_strerror(code), mysql_errno);
}

void publish_signal(ObSQLSessionInfo &session, const runtime::ConditionSpec &condition, bool warning)
{
  char state[6]{};
  MEMCPY(state, condition.sqlstate.data(), condition.sqlstate.size());
  char message[ObWarningBuffer::WarningItem::STR_LEN]{};
  if (!condition.message.empty()) {
    MEMCPY(message, condition.message.data(), MIN(sizeof(message) - 1, condition.message.size()));
  }
  const int mysql_errno = static_cast<int>(condition.mysql_errno);
  if (auto *buffer = ob_get_tsi_warning_buffer(); buffer != nullptr) {
    if (warning) {
      if (mysql_errno == ER_SIGNAL_WARN && 0 == MEMCMP(state, "01000", 5)) {
        buffer->append_warning(message, OB_ERR_SIGNAL_WARN);
      } else {
        buffer->append_warning(message, mysql_errno, state);
      }
      buffer->reset_err();
    } else {
      const int code = condition.error_code == OB_ERR_WRONG_VALUE_FOR_VAR
          ? condition.error_code : mysql_errno;
      buffer->set_error(message, code);
      buffer->set_sql_state(state);
    }
  }
  if (auto *sqlcode = session.get_pl_sqlcode_info(); sqlcode != nullptr) {
    sqlcode->set_sqlcode(warning ? OB_SUCCESS : mysql_errno);
  }
}

bool sql_completion(const runtime::ConditionSpec &condition)
{
  return condition.sqlstate[0] == '0'
      && (condition.sqlstate[1] == '1' || condition.sqlstate[1] == '2');
}

runtime::WarningWindow warning_window(bool reset = false)
{
  const auto *buffer = ob_get_tsi_warning_buffer();
  const uint32_t total = buffer == nullptr ? 0 : buffer->get_total_warning_count();
  const uint32_t count = buffer == nullptr ? 0 : buffer->get_readable_warning_count();
  return {total - count, total, reset};
}

void consume_warning()
{
  if (auto *buffer = ob_get_tsi_warning_buffer(); buffer != nullptr) {
    buffer->reset_warning();
  }
}

void publish_caught_condition(ObWarningBuffer &buffer, const runtime::ConditionSpec &condition)
{
  char state[6]{};
  MEMCPY(state, condition.sqlstate.data(), condition.sqlstate.size());
  char message[ObWarningBuffer::WarningItem::STR_LEN]{};
  if (!condition.message.empty()) {
    MEMCPY(message, condition.message.data(), MIN(sizeof(message) - 1, condition.message.size()));
  }
  const int code = condition.has_diagnostic_code ? condition.diagnostic_code
      : condition.mysql_errno == 0 ? condition.error_code : static_cast<int>(condition.mysql_errno);
  buffer.set_error(message, code);
  buffer.set_sql_state(state);
  buffer.reset_warning();
}

struct WarningSnapshot
{
  const ObWarningBuffer *buffer_ = nullptr;
  uint32_t total_ = 0;
  uint64_t generation_ = 0;

  explicit WarningSnapshot(bool enabled)
  {
    if (enabled) {
      buffer_ = ob_get_tsi_warning_buffer();
      if (buffer_ != nullptr) {
        total_ = buffer_->get_total_warning_count();
        generation_ = buffer_->get_warning_reset_generation();
      }
    }
  }

  bool was_reset() const
  {
    const auto *buffer = ob_get_tsi_warning_buffer();
    return buffer != buffer_ || (buffer != nullptr
        && (buffer->get_warning_reset_generation() != generation_ || buffer->get_total_warning_count() < total_));
  }

  rust::Vec<runtime::ConditionSpec> changes() const
  {
    rust::Vec<runtime::ConditionSpec> warnings;
    const auto *buffer = ob_get_tsi_warning_buffer();
    if (buffer != nullptr) {
      const bool reset = was_reset();
      const uint32_t count = buffer->get_readable_warning_count();
      const uint32_t total = buffer->get_total_warning_count();
      if (reset || total > total_) {
        const uint32_t added = reset ? count : total - total_;
        const uint32_t first = count > added ? count - added : 0;
        for (uint32_t i = first; i < count; ++i) {
          if (const auto *item = buffer->get_warning_item(i); item != nullptr) {
            const int code = item->get_code();
            const auto severity = item->log_level_ == USER_WARN
                ? runtime::ConditionSeverity::Warning : runtime::ConditionSeverity::Note;
            const char *state = item->get_sql_state();
            warnings.push_back(condition(code, severity,
                state == nullptr || state[0] == '\0' ? ob_sqlstate(code) : state,
                item->get(), code < 0 ? ob_mysql_errno(code) : code));
          }
        }
      }
    }
    return warnings;
  }
};

} // namespace

ObPLFunction::~ObPLFunction()
{
  if (native_routine_ != nullptr) {
    native_routine_->~NativeRoutine();
  }
}

ObPLFunctionAST::~ObPLFunctionAST()
{
  if (native_body_ != nullptr) {
    native_body_->~NativeRoutine();
  }
}

NativeRoutine *ObPLFunctionAST::take_native_body()
{
  auto *body = native_body_;
  native_body_ = nullptr;
  return body;
}

namespace
{
using RoutineTypeKind = runtime::RoutineTypeKind;

constexpr struct {
  uint8_t width;
  ObObjType signed_type;
  ObObjType unsigned_type;
} integer_types[] = {
  {8, ObTinyIntType, ObUTinyIntType},
  {16, ObSmallIntType, ObUSmallIntType},
  {24, ObMediumIntType, ObUMediumIntType},
  {32, ObInt32Type, ObUInt32Type},
  {64, ObIntType, ObUInt64Type},
};

constexpr struct {
  ObObjType obj_type;
  RoutineTypeKind kind;
  bool has_fractional_seconds;
} temporal_types[] = {
  {ObDateType, RoutineTypeKind::Date, false},
  {ObMySQLDateType, RoutineTypeKind::CalendarDate, false},
  {ObDateTimeType, RoutineTypeKind::DateTime, true},
  {ObMySQLDateTimeType, RoutineTypeKind::CalendarDateTime, true},
  {ObTimeType, RoutineTypeKind::Time, true},
  {ObTimestampType, RoutineTypeKind::Timestamp, true},
  {ObYearType, RoutineTypeKind::Year, false},
};

constexpr struct {
  ObObjType obj_type;
  RoutineTypeKind kind;
} lob_types[] = {
  {ObTinyTextType, RoutineTypeKind::TinyLob},
  {ObTextType, RoutineTypeKind::RegularLob},
  {ObMediumTextType, RoutineTypeKind::MediumLob},
  {ObLongTextType, RoutineTypeKind::LongLob},
};

runtime::RoutineType to_routine_type(const ObDataType &type)
{
  using runtime::ScalarKind;
  const auto &meta = type.get_meta_type();
  if (meta.is_json()) {
    return {RoutineTypeKind::Json, 0, 0, 0, 0, ScalarKind::Null};
  }
  if (meta.is_geometry()) {
    return {RoutineTypeKind::Geometry, 0, 0, 0, 0, ScalarKind::Null};
  }
  if (type.get_length() >= 0) {
    const auto length = static_cast<uint32_t>(type.get_length());
    if (meta.is_varbinary_or_binary()) {
      const auto kind = meta.is_binary() ? RoutineTypeKind::Binary : RoutineTypeKind::Varbinary;
      return {kind, 0, 0, 0, length, ScalarKind::Null};
    }
    // MySQL routine declarations record the width without a length qualifier.
    // PL character casts count characters for non-binary strings.
    const auto collation = native_text_kind(type.get_collation_type());
    if (meta.is_varchar_or_char() && collation != ScalarKind::Null) {
      const auto kind = meta.is_char() ? RoutineTypeKind::Char : RoutineTypeKind::Varchar;
      return {kind, 0, 0, 0, length, collation};
    }
    const auto lob_collation = meta.is_blob() ? ScalarKind::Binary : collation;
    if (lob_collation != ScalarKind::Null) {
      for (const auto &entry : lob_types) {
        if (meta.get_type() == entry.obj_type
            && type.get_length() == ObAccuracy::DDL_DEFAULT_ACCURACY[entry.obj_type].get_length() - 1) {
          return {entry.kind, 0, 0, 0, length, lob_collation};
        }
      }
    }
  }
  if (!type.is_zero_fill()) {
    const auto obj_type = type.get_obj_type();
    const auto scale = type.get_scale();
    for (const auto &entry : temporal_types) {
      if (obj_type == entry.obj_type
          && (!entry.has_fractional_seconds || (scale >= 0 && scale <= OB_MAX_DATETIME_PRECISION))) {
        return {entry.kind, 0, 0, static_cast<uint8_t>(entry.has_fractional_seconds ? scale : 0),
                0, ScalarKind::Null};
      }
    }
    if (obj_type == ObBitType && type.get_precision() > 0 && type.get_precision() <= UINT8_MAX) {
      return {RoutineTypeKind::Bit, static_cast<uint8_t>(type.get_precision()), 0, 0, 0, ScalarKind::Null};
    }
    if (ob_is_real_type(obj_type)) {
      const auto kind = obj_type == ObFloatType ? RoutineTypeKind::Float
          : obj_type == ObUFloatType ? RoutineTypeKind::UnsignedFloat
          : obj_type == ObUDoubleType ? RoutineTypeKind::UnsignedDouble : RoutineTypeKind::Double;
      const auto precision = type.get_precision();
      if (scale < 0 || scale >= OB_NOT_FIXED_SCALE) {
        return {kind, 0, 0, UINT8_MAX, 0, ScalarKind::Null};
      } else if (precision > 0 && precision <= UINT8_MAX && scale <= precision) {
        return {kind, 0, static_cast<uint8_t>(precision), static_cast<uint8_t>(scale), 0, ScalarKind::Null};
      }
    }
    for (const auto &entry : integer_types) {
      if (type.get_obj_type() == entry.signed_type) {
        return {RoutineTypeKind::Signed, entry.width, 0, 0, 0, ScalarKind::Null};
      }
      if (type.get_obj_type() == entry.unsigned_type) {
        return {RoutineTypeKind::Unsigned, entry.width, 0, 0, 0, ScalarKind::Null};
      }
    }
    if (is_native_decimal(type.get_meta_type())
        && type.get_precision() > 0 && type.get_precision() <= UINT8_MAX
        && type.get_scale() >= 0 && type.get_scale() <= UINT8_MAX) {
      return {RoutineTypeKind::Decimal, 0, static_cast<uint8_t>(type.get_precision()),
              static_cast<uint8_t>(type.get_scale()), 0, ScalarKind::Null};
    }
  }
  return {RoutineTypeKind::Absent, 0, 0, 0, 0, ScalarKind::Null};
}

ObDataType from_routine_type(const runtime::RoutineType &spec)
{
  ObDataType type;
  ObObjMeta meta;
  if (spec.kind == RoutineTypeKind::Json || spec.kind == RoutineTypeKind::Geometry) {
    const bool json = spec.kind == RoutineTypeKind::Json;
    const auto obj_type = json ? ObJsonType : ObGeometryType;
    meta.set_type(obj_type);
    meta.set_collation_type(json ? CS_TYPE_UTF8MB4_BIN : CS_TYPE_BINARY);
    meta.set_collation_level(CS_LEVEL_IMPLICIT);
    meta.set_has_lob_header();
    type.set_accuracy(ObAccuracy::DDL_DEFAULT_ACCURACY[obj_type]);
    type.set_charset_type(json ? CHARSET_UTF8MB4 : CHARSET_BINARY);
    type.set_meta_type(meta);
    return type;
  }
  const auto collation = spec.text_collation == runtime::ScalarKind::Utf8mb4Bin ? CS_TYPE_UTF8MB4_BIN
      : spec.text_collation == runtime::ScalarKind::Utf8mb4GeneralCi ? CS_TYPE_UTF8MB4_GENERAL_CI
      : CS_TYPE_UTF8MB4_UNICODE_CI;
  if (spec.kind == RoutineTypeKind::EnumInner || spec.kind == RoutineTypeKind::SetInner) {
    meta.set_type(spec.kind == RoutineTypeKind::EnumInner ? ObEnumInnerType : ObSetInnerType);
    meta.set_collation_type(collation);
    meta.set_collation_level(CS_LEVEL_IMPLICIT);
    type.set_charset_type(CHARSET_UTF8MB4);
    type.set_meta_type(meta);
    return type;
  }
  for (const auto &entry : lob_types) {
    if (spec.kind == entry.kind) {
      const auto lob_collation = spec.text_collation == runtime::ScalarKind::Binary ? CS_TYPE_BINARY : collation;
      meta.set_type(entry.obj_type);
      meta.set_collation_type(lob_collation);
      meta.set_collation_level(CS_LEVEL_IMPLICIT);
      meta.set_has_lob_header();
      type.set_accuracy(ObAccuracy::DDL_DEFAULT_ACCURACY[entry.obj_type]);
      type.set_length(spec.max_length);
      type.set_charset_type(ObCharset::charset_type_by_coll(lob_collation));
      type.set_meta_type(meta);
      return type;
    }
  }
  for (const auto &entry : temporal_types) {
    if (spec.kind == entry.kind) {
      const auto &accuracy = ObAccuracy::DDL_DEFAULT_ACCURACY[entry.obj_type];
      type.set_accuracy(accuracy);
      if (entry.has_fractional_seconds) {
        type.set_precision(accuracy.get_precision() + spec.scale);
        type.set_scale(spec.scale);
      }
      meta.set_type(entry.obj_type);
      meta.set_scale(type.get_scale());
      type.set_meta_type(meta);
      return type;
    }
  }
  if (spec.kind == RoutineTypeKind::Bit) {
    meta.set_type(ObBitType);
    meta.set_scale(spec.width);
    type.set_accuracy(ObAccuracy::DDL_DEFAULT_ACCURACY[ObBitType]);
    type.set_precision(spec.width);
  } else if (spec.kind == RoutineTypeKind::Decimal) {
    meta.set_number();
    meta.set_scale(spec.scale);
    type.set_precision(spec.precision);
    type.set_scale(spec.scale);
  } else if (spec.kind == RoutineTypeKind::Float || spec.kind == RoutineTypeKind::Double
      || spec.kind == RoutineTypeKind::UnsignedFloat || spec.kind == RoutineTypeKind::UnsignedDouble) {
    const auto obj_type = spec.kind == RoutineTypeKind::Float ? ObFloatType
        : spec.kind == RoutineTypeKind::UnsignedFloat ? ObUFloatType
        : spec.kind == RoutineTypeKind::UnsignedDouble ? ObUDoubleType : ObDoubleType;
    meta.set_type(obj_type);
    type.set_accuracy(ObAccuracy::DDL_DEFAULT_ACCURACY[obj_type]);
    if (spec.scale != UINT8_MAX) {
      type.set_precision(spec.precision);
      type.set_scale(spec.scale);
    }
  } else if (spec.kind == RoutineTypeKind::Varchar || spec.kind == RoutineTypeKind::Char) {
    meta.set_type(spec.kind == RoutineTypeKind::Char ? ObCharType : ObVarcharType);
    meta.set_collation_type(collation);
    meta.set_collation_level(CS_LEVEL_IMPLICIT);
    type.set_length_semantics(LS_CHAR);
    type.set_length(spec.max_length);
  } else if (spec.kind == RoutineTypeKind::Varbinary || spec.kind == RoutineTypeKind::Binary) {
    meta.set_type(spec.kind == RoutineTypeKind::Binary ? ObCharType : ObVarcharType);
    meta.set_collation_type(CS_TYPE_BINARY);
    meta.set_collation_level(CS_LEVEL_IMPLICIT);
    type.set_charset_type(CHARSET_BINARY);
    type.set_length_semantics(LS_BYTE);
    type.set_length(spec.max_length);
  } else {
    for (const auto &entry : integer_types) {
      if (entry.width == spec.width) {
        meta.set_type(spec.kind == RoutineTypeKind::Signed ? entry.signed_type : entry.unsigned_type);
        // SQL may promote an integer operand to DECIMAL_INT, which requires a known precision and scale.
        type.set_accuracy(ObAccuracy::DDL_DEFAULT_ACCURACY[meta.get_type()]);
        break;
      }
    }
  }
  type.set_meta_type(meta);
  return type;
}
} // namespace

bool runtime::overload_cast_supported(const RoutineType &source, const RoutineType &target,
                                      bool source_decimal_int) noexcept
{
  const auto target_type = from_routine_type(target);
  if (source_decimal_int) {
    return cast_supported(ObDecimalIntType, CS_TYPE_BINARY,
                          target_type.get_obj_type(), target_type.get_collation_type());
  }
  const auto source_type = from_routine_type(source);
  return cast_supported(source_type.get_obj_type(), source_type.get_collation_type(),
                        target_type.get_obj_type(), target_type.get_collation_type());
}

static ObSetVar::SetScopeType system_argument_scope(runtime::VariableArgumentScope scope)
{
  using Scope = runtime::VariableArgumentScope;
  return scope == Scope::GlobalSystem ? ObSetVar::SET_SCOPE_GLOBAL
      : scope == Scope::SessionSystem ? ObSetVar::SET_SCOPE_SESSION : ObSetVar::SET_SCOPE_NEXT_TRANS;
}

runtime::SqlArgumentType runtime::session_argument_type(const NativeSqlPrepareContext &context,
                                                         rust::Slice<const std::uint8_t> bytes,
                                                         VariableArgumentScope scope) noexcept
{
  ObArenaAllocator allocator("PLCallArgType");
  ObRawExprFactory factory(allocator);
  const ObString name(bytes.size(), reinterpret_cast<const char *>(bytes.data()));
  ObRawExpr *expression = nullptr;
  const int ret = scope == VariableArgumentScope::User
      ? ObRawExprUtils::build_get_user_var(factory, name, expression, &context.session_)
      : ObRawExprUtils::build_get_sys_var(factory, name, system_argument_scope(scope), expression, &context.session_);
  ObDataType type;
  if (ret != OB_SUCCESS || expression == nullptr
      || ObRawExprUtils::extract_real_result_type(*expression, context.session_, type) != OB_SUCCESS) {
    return {{RoutineTypeKind::Absent, 0, 0, 0, 0, ScalarKind::Null}, false, UINT8_MAX, false};
  }
  return {to_routine_type(type), false, UINT8_MAX, type.get_meta_type().is_decimal_int()};
}

static rust::Vec<uint8_t> copy_identifier(const ObString &name)
{
  rust::Vec<uint8_t> result;
  result.reserve(name.length());
  const auto *bytes = reinterpret_cast<const uint8_t *>(name.ptr());
  for (int32_t offset = 0; offset < name.length(); ++offset) {
    result.push_back(bytes[offset]);
  }
  return result;
}

static uint64_t package_record_parameter_table(const ObPLRoutineParam &parameter)
{
  const auto &type = parameter.get_type();
  return type.is_record_type() && type.is_rowtype_type() && parameter.is_in_param()
         && type.get_user_type_id() != OB_INVALID_ID ? type.get_user_type_id() : 0;
}

static runtime::RoutineType to_call_parameter_type(const ObDataType &type, bool has_labels)
{
  if (type.get_meta_type().is_enum_or_set() && has_labels
      && is_native_text_collation(type.get_collation_type())) {
    return {RoutineTypeKind::EnumSetParameter, 0, 0, 0, 0, runtime::ScalarKind::Null};
  }
  return to_routine_type(type);
}

static std::optional<runtime::ProcedureSignatures> lookup_package_procedure(const NativeSqlPrepareContext &context,
                                                                            const ObString &name)
{
  runtime::ProcedureSignatures result{};
  result.state = runtime::CallState::None;
  std::vector<const ObPLRoutineInfo *> candidates;
  for (const auto *scope : {context.package_body_, context.package_spec_}) {
    if (scope == nullptr) {
      continue;
    }
    for (int64_t idx = 0; idx < scope->get_routines().count(); ++idx) {
      const ObPLRoutineInfo *member = nullptr;
      if (scope->get_routine_info(scope->get_routines().at(idx), member) != OB_SUCCESS) {
        return result;
      }
      if (member != nullptr && member->is_procedure()
          && ObCharset::case_insensitive_equal(name, member->get_name())) {
        // For a member declared in the spec, bind the published parameter names.
        const auto found = std::find_if(candidates.begin(), candidates.end(),
            [&](const auto *candidate) { return candidate->get_routine_id() == member->get_routine_id(); });
        if (found == candidates.end()) {
          candidates.push_back(member);
        } else {
          *found = member;
        }
      }
    }
  }
  if (candidates.empty()) {
    return std::nullopt;
  }
  const bool has_overloads = candidates.size() > 1;
  for (const auto *candidate : candidates) {
    runtime::ProcedureSignature signature{};
    if (has_overloads) {
      signature.name = copy_identifier(candidate->get_name());
    }
    const auto &parameters = candidate->get_params();
    signature.parameters.reserve(parameters.count());
    for (int64_t idx = 0; idx < parameters.count(); ++idx) {
      const auto *parameter = parameters.at(idx);
      if (parameter == nullptr || parameter->get_type().is_pl_integer_type() || parameter->get_type().is_not_null()) {
        return result;
      }
      const uint64_t record_table_id = package_record_parameter_table(*parameter);
      const auto *data_type = parameter->get_type().get_data_type();
      if (record_table_id == 0 && data_type == nullptr) {
        return result;
      }
      ObIArray<ObString> *labels = nullptr;
      if (record_table_id == 0 && data_type->get_meta_type().is_enum_or_set()
          && parameter->get_type().get_type_info(labels) != OB_SUCCESS) {
        return result;
      }
      const auto type = record_table_id != 0
          ? runtime::RoutineType{RoutineTypeKind::Absent, 0, 0, 0, 0, runtime::ScalarKind::Null}
          : to_call_parameter_type(*data_type, labels != nullptr && !labels->empty());
      if ((record_table_id == 0 && type.kind == RoutineTypeKind::Absent)
          || (has_overloads && type.kind == RoutineTypeKind::Decimal && data_type->get_obj_type() != ObNumberType)) {
        return result;
      }
      using Mode = runtime::ProcedureMode;
      const auto mode = parameter->is_inout_param() ? Mode::InOut : parameter->is_out_param() ? Mode::Out : Mode::In;
      const bool defaulted = !parameter->get_default_value().empty();
      if (defaulted && (mode != Mode::In || record_table_id != 0)) {
        return result;
      }
      using Default = runtime::ParameterDefault;
      const auto default_argument = !defaulted ? Default::None
          : parameter->is_default_cast() ? Default::RequiresCast : Default::Exact;
      signature.parameters.push_back({copy_identifier(parameter->get_name()), mode, type, default_argument,
                                      false, false, record_table_id});
    }
    signature.id = candidate->get_routine_id();
    signature.target = runtime::CallTarget::CurrentPackage;
    result.candidates.push_back(std::move(signature));
  }
  result.state = runtime::CallState::Resolved;
  return result;
}

static int build_call_record_type(const NativeSqlPrepareContext &context, ObIAllocator &allocator,
                                  ObPLEnumSetCtx &enum_set_ctx, const ObTableSchema &table, ObRecordType *&record)
{
  ObPLPackageGuard package_guard{};
  ObMySQLProxy sql_proxy;
  ObPLResolveCtx resolve_ctx(allocator, context.session_, context.schema_guard_, package_guard, sql_proxy, false);
  resolve_ctx.enum_set_ctx_ = &enum_set_ctx;
  return ObPLResolver::build_record_type_by_schema(resolve_ctx, &table, record);
}

bool runtime::record_types_compatible(const NativeSqlPrepareContext &context, std::uint64_t source,
                                      std::uint64_t target) noexcept
{
  const ObTableSchema *source_table = nullptr;
  const ObTableSchema *target_table = nullptr;
  if (context.schema_guard_.get_table_schema(source, source_table) != OB_SUCCESS || source_table == nullptr
      || context.schema_guard_.get_table_schema(target, target_table) != OB_SUCCESS || target_table == nullptr) {
    return false;
  }
  ObArenaAllocator allocator("PlCallRowtype");
  ObPLEnumSetCtx enum_set_ctx(allocator);
  ObRecordType *actual = nullptr;
  ObRecordType *formal = nullptr;
  DEFER(if (actual != nullptr) { actual->~ObRecordType(); });
  DEFER(if (formal != nullptr) { formal->~ObRecordType(); });
  bool compatible = false;
  return build_call_record_type(context, allocator, enum_set_ctx, *source_table, actual) == OB_SUCCESS
      && actual != nullptr
      && build_call_record_type(context, allocator, enum_set_ctx, *target_table, formal) == OB_SUCCESS
      && formal != nullptr
      && actual->is_compatble(*formal, compatible) == OB_SUCCESS && compatible;
}

static bool compatible_trigger_records(const NativeSqlPrepareContext &context, const ObTableSchema &table,
                                       bool &accepts_old, bool &accepts_new)
{
  const auto &rows = context.trigger_rows_;
  const auto same_table = [&](const ObRecordType *row) {
    return row != nullptr && row->get_user_type_id() == table.get_table_id();
  };
  accepts_old = same_table(rows[0]);
  accepts_new = same_table(rows[1]);
  if ((rows[0] == nullptr || accepts_old) && (rows[1] == nullptr || accepts_new)) {
    return accepts_old || accepts_new;
  }

  ObArenaAllocator allocator("PlCallRowtype");
  ObPLEnumSetCtx enum_set_ctx(allocator);
  ObRecordType *formal = nullptr;
  const int code = build_call_record_type(context, allocator, enum_set_ctx, table, formal);
  DEFER(if (formal != nullptr) { formal->~ObRecordType(); });
  if (code != OB_SUCCESS || formal == nullptr) {
    return false;
  }
  const auto check_row = [&](const ObRecordType *row, bool &matched) {
    return matched || row == nullptr || row->is_compatble(*formal, matched) == OB_SUCCESS;
  };
  return check_row(rows[0], accepts_old) && check_row(rows[1], accepts_new) && (accepts_old || accepts_new);
}

static runtime::ProcedureSignatures catalog_procedure_signature(const NativeSqlPrepareContext &context,
                                                                 const share::schema::ObRoutineInfo &routine,
                                                                 const share::schema::ObPackageInfo *package)
{
  runtime::ProcedureSignatures result{};
  result.state = runtime::CallState::None;
  runtime::ProcedureSignature signature{};
  const auto &parameters = routine.get_routine_params();
  signature.parameters.reserve(parameters.count());
  for (int64_t index = 0; index < parameters.count(); ++index) {
    const auto *parameter = parameters.at(index);
    if (parameter == nullptr || (package != nullptr && parameter->is_pl_integer_type())) {
      return result;
    }
    using Mode = runtime::ProcedureMode;
    const auto mode = parameter->is_inout_sp_param() ? Mode::InOut : parameter->is_out_sp_param() ? Mode::Out : Mode::In;
    const auto type = to_call_parameter_type(parameter->get_param_type(), !parameter->get_extended_type_info().empty());
    const bool defaulted = !parameter->get_default_value().empty();
    if (defaulted && (package == nullptr || mode != Mode::In || type.kind == RoutineTypeKind::Absent)) {
      return result;
    }
    bool accepts_old = false;
    bool accepts_new = false;
    uint64_t record_table_id = 0;
    if (type.kind == runtime::RoutineTypeKind::Absent) {
      const ObTableSchema *table = nullptr;
      const bool trigger_rows = context.trigger_rows_[0] != nullptr || context.trigger_rows_[1] != nullptr;
      if (package == nullptr || mode != Mode::In || !parameter->is_table_row_type()
          || (!trigger_rows && context.package_body_ == nullptr)
          || context.schema_guard_.get_table_schema(parameter->get_type_owner(), parameter->get_type_name(),
                                                    false, table) != OB_SUCCESS
          || table == nullptr || (trigger_rows && !compatible_trigger_records(context, *table, accepts_old, accepts_new))) {
        return result;
      }
      record_table_id = table->get_table_id();
    }
    using Default = runtime::ParameterDefault;
    const auto default_argument = !defaulted ? Default::None
        : (parameter->get_flag() & SP_PARAM_DEFAULT_CAST) != 0 ? Default::RequiresCast : Default::Exact;
    signature.parameters.push_back({copy_identifier(parameter->get_param_name()), mode, type,
                                    default_argument, accepts_old, accepts_new, record_table_id});
  }
  result.state = runtime::CallState::Resolved;
  if (package != nullptr) {
    signature.target = runtime::CallTarget::CatalogPackage;
    signature.package_id = package->get_package_id();
    signature.id = routine.get_subprogram_id();
    signature.version = package->get_schema_version();
  } else {
    signature.target = runtime::CallTarget::Standalone;
    signature.id = routine.get_routine_id();
    signature.version = routine.get_schema_version();
  }
  result.candidates.push_back(std::move(signature));
  return result;
}

runtime::ProcedureSignatures runtime::lookup_procedure(const NativeSqlPrepareContext &context,
                                                        const peg::Node &call) noexcept
{
  ProcedureSignatures result{};
  result.state = CallState::None;
  const auto names = peg::routine_call_names(call);
  if (names.empty() || names.size() > 3) {
    return result;
  }
  const auto name = syntax_text(names[names.size() - 1].text());
  if (context.package_body_ != nullptr && names.size() == 1) {
    if (auto local = lookup_package_procedure(context, name); local.has_value()) {
      return std::move(*local);
    }
  }
  ObSchemaChecker checker;
  uint64_t database = OB_INVALID_ID;
  if (checker.init(context.schema_guard_, context.session_.get_server_sid()) != OB_SUCCESS
      || checker.get_database_id(names.size() == 3 ? syntax_text(names[0].text())
                                                   : context.session_.get_database_name(), database) != OB_SUCCESS) {
    return result;
  }
  if (names.size() > 1) {
    const auto qualifier = syntax_text(names[names.size() - 2].text());
    uint64_t package = OB_INVALID_ID;
    const int code = checker.get_package_id(database, qualifier, package);
    if (code == OB_SUCCESS) {
      if (context.package_spec_ != nullptr && context.package_spec_->get_package_id() == package) {
        if (auto local = lookup_package_procedure(context, name); local.has_value()) {
          return std::move(*local);
        }
        return result;
      }
      using namespace share::schema;
      ObSEArray<const ObIRoutineInfo *, 2> routines;
      const ObPackageInfo *spec = nullptr;
      if (database == OB_SYS_DATABASE_ID
          || context.schema_guard_.get_package_info(package, spec) != OB_SUCCESS
          || spec == nullptr || spec->has_accessible_by_clause()
          || checker.get_package_routine_infos(package, database, name, ROUTINE_PROCEDURE_TYPE, routines) != OB_SUCCESS
          || routines.count() != 1 || routines.at(0) == nullptr
          || routines.at(0)->has_accessible_by_clause()) {
        return result;
      }
      return catalog_procedure_signature(context, static_cast<const ObRoutineInfo &>(*routines.at(0)), spec);
    }
    if (names.size() == 3 || code != OB_ERR_PACKAGE_DOSE_NOT_EXIST
        || checker.get_database_id(qualifier, database) != OB_SUCCESS) {
      return result;
    }
  }
  const share::schema::ObRoutineInfo *routine = nullptr;
  const int ret = checker.get_standalone_procedure_info(database, name, routine);
  if (routine == nullptr && (ret == OB_SUCCESS || ret == OB_ERR_SP_DOES_NOT_EXIST)) {
    if (context.package_body_ != nullptr) {
      return result;
    }
    const int function_ret = checker.get_standalone_function_info(database, name, routine);
    if (routine == nullptr && (function_ret == OB_SUCCESS || function_ret == OB_ERR_SP_DOES_NOT_EXIST)) {
      result.state = CallState::Missing;
    }
    return result;
  }
  if (ret != OB_SUCCESS || routine == nullptr
      || (context.package_body_ != nullptr && routine->has_accessible_by_clause())) {
    return result;
  }
  return catalog_procedure_signature(context, *routine, nullptr);
}

static bool package_has_name(const NativeSqlPrepareContext &context, const ObString &spelling)
{
  for (const auto *scope : {context.package_body_, context.package_spec_}) {
    if (scope == nullptr) {
      continue;
    }
    if (ObCharset::case_insensitive_equal(spelling, scope->get_package_name())) {
      return true;
    }
    const auto *symbols = scope->get_symbol_table();
    for (int64_t i = 0; i < scope->get_symbols().count(); ++i) {
      const auto *variable = symbols->get_symbol(scope->get_symbols().at(i));
      if (variable != nullptr && ObCharset::case_insensitive_equal(spelling, variable->get_name())) {
        return true;
      }
    }
    for (int64_t i = 0; i < scope->get_routines().count(); ++i) {
      const ObPLRoutineInfo *routine = nullptr;
      if (scope->get_routine_info(scope->get_routines().at(i), routine) != OB_SUCCESS
          || (routine != nullptr && ObCharset::case_insensitive_equal(spelling, routine->get_name()))) {
        return true;
      }
    }
  }
  return false;
}

bool runtime::package_name_exists(const NativeSqlPrepareContext &context, rust::Slice<const std::uint8_t> name) noexcept
{
  return package_has_name(context, ObString(name.size(), reinterpret_cast<const char *>(name.data())));
}

static bool supports_package_cursor_argument(const ObRawExpr &expression)
{
  if (expression.get_result_type().is_ext()) {
    return false;
  }
  if (expression.is_obj_access_expr()) {
    const auto &accesses = static_cast<const ObObjAccessRawExpr &>(expression).get_access_idxs();
    for (int64_t i = 0; i < accesses.count(); ++i) {
      if (!accesses.at(i).elem_type_.is_obj_type() || accesses.at(i).get_sysfunc_ != nullptr) {
        return false;
      }
    }
  }
  for (int64_t i = 0; i < expression.get_param_count(); ++i) {
    const auto *parameter = expression.get_param_expr(i);
    if (parameter == nullptr || !supports_package_cursor_argument(*parameter)) {
      return false;
    }
  }
  return true;
}

static int64_t package_cursor_index(const ObPLBlockNS &scope, const ObString &name)
{
  const auto &cursors = scope.get_cursors();
  for (int64_t i = 0; i < cursors.count(); ++i) {
    const auto index = cursors.at(i);
    const auto *cursor = scope.get_cursor_table()->get_cursor(index);
    if (cursor != nullptr && cursor->get_package_id() == scope.get_package_id()
        && cursor->get_routine_id() == scope.get_routine_id()) {
      const auto *variable = scope.get_symbol_table()->get_symbol(cursor->get_index());
      if (variable != nullptr && name.case_compare(variable->get_name()) == 0) {
        return index;
      }
    }
  }
  return OB_INVALID_INDEX;
}

bool runtime::package_cursor_declared(const ObPLBlockNS &scope, rust::Slice<const std::uint8_t> name) noexcept
{
  const ObString spelling(name.size(), reinterpret_cast<const char *>(name.data()));
  const auto *external = scope.get_external_ns();
  const auto *spec = external != nullptr ? external->get_parent_ns() : nullptr;
  return package_cursor_index(scope, spelling) != OB_INVALID_INDEX
      || (spec != nullptr && package_cursor_index(*spec, spelling) != OB_INVALID_INDEX);
}

runtime::PackageCursor runtime::lookup_package_cursor(const NativeSqlPrepareContext &context,
                                                      rust::Slice<const std::uint8_t> name) noexcept
{
  const ObString spelling(name.size(), reinterpret_cast<const char *>(name.data()));
  for (const auto *scope : {context.package_body_, context.package_spec_}) {
    if (scope == nullptr) {
      continue;
    }
    const auto index = package_cursor_index(*scope, spelling);
    if (index != OB_INVALID_INDEX) {
      const auto *cursor = scope->get_cursor_table()->get_cursor(index);
      // CREATE PACKAGE BODY analyzes a provisional package without a catalog ID.
      if (cursor->is_routine_cursor() || cursor->get_stmt_type() != stmt::T_SELECT) {
        return {CursorScope::Unsupported, 0};
      }
      const auto *expressions = scope->get_exprs();
      const auto &arguments = cursor->get_sql_params();
      for (int64_t j = 0; j < arguments.count(); ++j) {
        const auto argument = arguments.at(j);
        const auto *expression = expressions != nullptr && argument >= 0 && argument < expressions->count()
            ? expressions->at(argument) : nullptr;
        if (expression == nullptr || !supports_package_cursor_argument(*expression)) {
          return {CursorScope::Unsupported, 0};
        }
      }
      return {scope == context.package_body_ ? CursorScope::Body : CursorScope::Specification,
              static_cast<size_t>(index)};
    }
  }
  return {CursorScope::Local, 0};
}

runtime::PackageVariable runtime::lookup_package_variable(const NativeSqlPrepareContext &context,
                                                          rust::Slice<const std::uint8_t> name) noexcept
{
  PackageVariable result{};
  result.ty.kind = RoutineTypeKind::Absent;
  const ObString spelling(name.size(), reinterpret_cast<const char *>(name.data()));
  for (const auto *scope : {context.package_body_, context.package_spec_}) {
    if (scope == nullptr) {
      continue;
    }
    const auto *symbols = scope->get_symbol_table();
    for (int64_t i = 0; i < scope->get_symbols().count(); ++i) {
      const int64_t slot = scope->get_symbols().at(i);
      const auto *variable = symbols->get_symbol(slot);
      if (variable != nullptr && ObCharset::case_insensitive_equal(spelling, variable->get_name())) {
        const auto &type = variable->get_type();
        if (type.get_data_type() != nullptr && !type.is_pl_integer_type() && !variable->is_dup_declare()) {
          result.slot = slot;
          result.in_body = scope == context.package_body_;
          result.writable = !variable->is_readonly() && !variable->is_not_null() && !type.is_not_null();
          result.decimal_int = type.get_data_type()->get_meta_type().is_decimal_int();
          result.ty = to_routine_type(*type.get_data_type());
        }
        return result;
      }
    }
    // A type or routine in the body can hide a variable from the spec.
    for (int64_t i = 0; i < scope->get_types().count(); ++i) {
      const auto *type = scope->get_type_table()->get_type(scope->get_types().at(i));
      if (type != nullptr && ObCharset::case_insensitive_equal(spelling, type->get_name())) {
        return result;
      }
    }
    for (int64_t i = 0; i < scope->get_routines().count(); ++i) {
      const ObPLRoutineInfo *routine = nullptr;
      if (scope->get_routine_info(scope->get_routines().at(i), routine) != OB_SUCCESS
          || (routine != nullptr && ObCharset::case_insensitive_equal(spelling, routine->get_routine_name()))) {
        return result;
      }
    }
  }
  return result;
}

bool native_division_by_zero_is_error(const ObSQLSessionInfo &session)
{
  const auto mode = session.get_sql_mode();
  const auto statement = session.get_stmt_type();
  return is_error_for_division_by_zero(mode) && is_strict_mode(mode) && !session.is_ignore_stmt()
      && (statement == stmt::T_INSERT || statement == stmt::T_REPLACE || statement == stmt::T_UPDATE);
}

runtime::EnumSetDefinition to_enum_set_definition(const ObObjMeta &meta, const ObIArray<ObString> &labels)
{
  const auto collation = native_text_kind(meta.get_collation_type());
  runtime::EnumSetDefinition result{runtime::ScalarKind::Null, collation, {}};
  if (collation != runtime::ScalarKind::Null && !labels.empty()) {
    result.kind = meta.is_enum() ? runtime::ScalarKind::Enum : runtime::ScalarKind::Set;
    result.labels.reserve(labels.count());
    for (int64_t i = 0; i < labels.count(); ++i) {
      result.labels.push_back({copy_identifier(labels.at(i))});
    }
  }
  return result;
}

runtime::RoutineValueType to_routine_value_type(const ObDataType &type, const ObIArray<ObString> *labels = nullptr)
{
  runtime::RoutineValueType result{to_routine_type(type), {runtime::ScalarKind::Null, runtime::ScalarKind::Null, {}}};
  if (type.get_meta_type().is_enum_or_set() && labels != nullptr) {
    result.enum_set = to_enum_set_definition(type.get_meta_type(), *labels);
  }
  return result;
}

bool has_routine_value_type(const runtime::RoutineValueType &type)
{
  return type.scalar.kind != RoutineTypeKind::Absent || type.enum_set.kind != runtime::ScalarKind::Null;
}

static int compile_body(const peg::Node &syntax, const NativeSqlPrepareContext &context,
                        rust::Slice<const runtime::RoutineParameter> parameters,
                        const runtime::RoutineValueType &result_type, bool anonymous,
                        std::optional<runtime::BodyCompilation> &result,
                        rust::Slice<const runtime::TriggerField> trigger_fields = {},
                        size_t trigger_row_start = 0);

int compile_routine_body(const share::schema::ObRoutineInfo &routine, const ParsedSql &syntax,
                         const NativeSqlPrepareContext &context, std::optional<runtime::BodyCompilation> &result)
{
  using share::schema::ROUTINE_FUNCTION_TYPE;
  using share::schema::ROUTINE_PROCEDURE_TYPE;
  using share::schema::TG_TIMING_EVENT_INVALID;
  const bool is_function = routine.get_routine_type() == ROUTINE_FUNCTION_TYPE;
  if ((!is_function && routine.get_routine_type() != ROUTINE_PROCEDURE_TYPE)
      || routine.get_tg_timing_event() != TG_TIMING_EVENT_INVALID) {
    return OB_SUCCESS;
  }
  std::vector<runtime::RoutineParameter> parameters;
  runtime::RoutineValueType result_type = to_routine_value_type(ObDataType{});
  const auto &routine_parameters = routine.get_routine_params();
  parameters.reserve(routine_parameters.count());
  for (int64_t index = 0; index < routine_parameters.count(); ++index) {
    const auto *param = routine_parameters.at(index);
    if (param == nullptr) {
      return OB_ERR_UNEXPECTED;
    }
    auto type = to_routine_value_type(param->get_param_type(), &param->get_extended_type_info());
    if (!has_routine_value_type(type) || !param->get_default_value().empty()) {
      return OB_SUCCESS;
    }
    if (param->is_ret_param()) {
      result_type = std::move(type);
      continue;
    }
    parameters.push_back({copy_identifier(param->get_param_name()), std::move(type),
                          param->is_out_sp_param() || param->is_inout_sp_param(), 0});
  }
  if (is_function != has_routine_value_type(result_type)) {
    return OB_ERR_UNEXPECTED;
  }
  return compile_body(*syntax.statement(), context, {parameters.data(), parameters.size()}, result_type, false, result);
}

static int compile_body(const peg::Node &syntax, const NativeSqlPrepareContext &context,
                        rust::Slice<const runtime::RoutineParameter> parameters,
                        const runtime::RoutineValueType &result_type, bool anonymous,
                        std::optional<runtime::BodyCompilation> &result,
                        rust::Slice<const runtime::TriggerField> trigger_fields,
                        size_t trigger_row_start)
{
  using runtime::BodyStatus;
  const auto &session = context.session_;
  const auto source = context.source_;
  const auto mode = session.get_sql_mode();
  int64_t div_precision_increment = -1;
  if (session.get_div_precision_increment(div_precision_increment) != OB_SUCCESS) {
    div_precision_increment = -1;
  }
  bool calendar_dates = false;
  const int date_mode_ret = ObSQLUtils::check_enable_mysql_compatible_dates(&session, false, calendar_dates);
  if (date_mode_ret != OB_SUCCESS) {
    return date_mode_ret;
  }
  const auto deferred_condition = [](int code) {
    return condition(code, runtime::ConditionSeverity::Error, ob_sqlstate(code),
                     ob_strerror(code), ob_errpkt_errno(code));
  };
  runtime::BodyOptions options{
      is_strict_mode(mode),
      is_no_unsigned_subtraction(mode),
      native_division_by_zero_is_error(session),
      div_precision_increment,
      OB_ERR_WRONG_VALUE_FOR_VAR,
      deferred_condition(OB_ERR_RESIGNAL_WITHOUT_ACTIVE_HANDLER),
      deferred_condition(OB_ERR_GET_STACKED_DIAGNOSTICS),
      native_text_kind(session.get_local_collation_connection()),
      is_pad_char_to_full_length(mode),
      is_time_truncate_fractional(mode),
      calendar_dates,
      config::_enable_convert_real_to_decimal(),
      session.is_for_trigger_package(),
      anonymous,
      trigger_row_start,
      context.package_body_ != nullptr};
  auto compilation = runtime::compile_body(syntax,
                                           {reinterpret_cast<const uint8_t *>(source.ptr()), static_cast<size_t>(source.length())},
                                           parameters,
                                           trigger_fields,
                                           result_type, std::move(options), context);
  if (compilation.status == BodyStatus::Unsupported
      || (context.package_body_ != nullptr && compilation.status != BodyStatus::Compiled
          && compilation.status != BodyStatus::AmbiguousPackageCall)) {
    return OB_SUCCESS;
  }
  const ObString name(compilation.name.size(), reinterpret_cast<const char *>(compilation.name.data()));
  result.emplace(std::move(compilation));
  ObCStringHelper identifier_text;
  switch (result->status) {
    case BodyStatus::Compiled:
      if (result->references_package_state) {
        context.ast_.set_rps();
      }
      if (result->references_session_state) {
        context.ast_.set_external_state();
      }
      if (result->has_deferred_error) {
        context.ast_.set_has_incomplete_rt_dep_error(true);
      }
      return OB_SUCCESS;
    case BodyStatus::PrecisionTooLarge: {
      const auto precision = static_cast<int16_t>(std::min<uint64_t>(result->precision, INT16_MAX));
      LOG_USER_ERROR(OB_ERR_TOO_BIG_PRECISION, precision, identifier_text.convert(name), OB_MAX_DECIMAL_PRECISION);
      return OB_ERR_TOO_BIG_PRECISION;
    }
    case BodyStatus::TemporalPrecisionTooLarge: {
      const auto precision = static_cast<int16_t>(std::min<uint64_t>(result->precision, INT16_MAX));
      LOG_USER_ERROR(OB_ERR_TOO_BIG_PRECISION, precision, identifier_text.convert(name), OB_MAX_DATETIME_PRECISION);
      return OB_ERR_TOO_BIG_PRECISION;
    }
    case BodyStatus::ScaleTooLarge: {
      const auto scale = static_cast<int16_t>(std::min<uint64_t>(result->scale, INT16_MAX));
      LOG_USER_ERROR(OB_ERR_TOO_BIG_SCALE, scale, identifier_text.convert(name), OB_MAX_DECIMAL_SCALE);
      return OB_ERR_TOO_BIG_SCALE;
    }
    case BodyStatus::ScaleExceedsPrecision:
      LOG_USER_ERROR(OB_ERR_M_BIGGER_THAN_D, identifier_text.convert(name));
      return OB_ERR_M_BIGGER_THAN_D;
    case BodyStatus::DisplayWidthTooLarge:
      LOG_USER_ERROR(OB_ERR_TOO_BIG_DISPLAYWIDTH, identifier_text.convert(name), static_cast<int64_t>(result->precision));
      return OB_ERR_TOO_BIG_DISPLAYWIDTH;
    case BodyStatus::InvalidFloatingPrecision:
      LOG_USER_ERROR(OB_ERR_COLUMN_SPEC, name.length(), name.ptr());
      return OB_ERR_COLUMN_SPEC;
    case BodyStatus::FloatingScaleTooLarge: {
      const auto scale = static_cast<int16_t>(std::min<uint64_t>(result->scale, INT16_MAX));
      LOG_USER_ERROR(OB_ERR_TOO_BIG_SCALE, scale, identifier_text.convert(name), OB_MAX_DOUBLE_FLOAT_SCALE);
      return OB_ERR_TOO_BIG_SCALE;
    }
    case BodyStatus::StringWidthTooLarge:
      LOG_USER_ERROR(OB_ERR_TOO_LONG_COLUMN_LENGTH,
          identifier_text.convert(name), static_cast<int>(result->precision));
      return OB_ERR_TOO_LONG_COLUMN_LENGTH;
    case BodyStatus::InvalidIntegerParameter:
      _LOG_USER_MSG(USER_ERROR, OB_INVALID_ARGUMENT, "Type parameter '%.*s' is outside the unsigned integer range",
          static_cast<int>(name.length()), name.ptr());
      return OB_INVALID_ARGUMENT;
    case BodyStatus::DuplicateVariable:
      LOG_USER_ERROR(OB_ERR_SP_DUP_VAR, name.length(), name.ptr());
      return OB_ERR_SP_DUP_VAR;
    case BodyStatus::LabelMismatch:
      LOG_USER_ERROR(OB_ERR_SP_LILABEL_MISMATCH, name.length(), name.ptr());
      return OB_ERR_SP_LILABEL_MISMATCH;
    case BodyStatus::DuplicateLabel:
      return OB_ERR_REDEFINE_LABEL;
    case BodyStatus::UnknownTarget:
    case BodyStatus::UnknownSource:
      LOG_USER_ERROR(OB_ERR_SP_UNDECLARED_VAR, name.length(), name.ptr());
      return OB_ERR_SP_UNDECLARED_VAR;
    case BodyStatus::UnknownSystemVariable:
      LOG_USER_ERROR(OB_ERR_SYS_VARIABLE_UNKNOWN, name.length(), name.ptr());
      record_pl_error_location(context.session_, pl_source_location(source, result->error_offset),
                               context.ast_.get_db_name(), context.ast_.get_package_name(), context.ast_.get_name());
      return OB_ERR_SYS_VARIABLE_UNKNOWN;
    case BodyStatus::AmbiguousPackageCall:
      LOG_USER_ERROR(OB_ERR_FUNC_DUP, name.length(), name.ptr());
      LOG_TRACE("rejected ambiguous package PL CALL in Rust", "caller", context.ast_.get_name(), "callee", name);
      record_pl_error_location(context.session_, pl_source_location(source, result->error_offset),
                               context.ast_.get_db_name(), context.ast_.get_package_name(), context.ast_.get_name());
      return OB_ERR_FUNC_DUP;
    case BodyStatus::PositionalAfterNamed:
      record_pl_error_location(context.session_, pl_source_location(source, result->error_offset),
                               context.ast_.get_db_name(), context.ast_.get_package_name(), context.ast_.get_name());
      return OB_ERR_POSITIONAL_FOLLOW_NAME;
    case BodyStatus::RestrictedAutocommit:
      LOG_USER_ERROR(OB_ER_SP_CANT_SET_AUTOCOMMIT);
      return OB_ER_SP_CANT_SET_AUTOCOMMIT;
    case BodyStatus::ReturnOutsideFunction:
      LOG_USER_ERROR(OB_ER_SP_BADRETURN);
      return OB_ER_SP_BADRETURN;
    case BodyStatus::NestedRoutineDefinition:
      LOG_USER_ERROR(OB_ER_SP_NO_RECURSIVE_CREATE);
      return OB_ER_SP_NO_RECURSIVE_CREATE;
    case BodyStatus::DuplicateCursor:
      LOG_USER_ERROR(OB_ERR_SP_DUP_CURSOR, name.length(), name.ptr());
      return OB_ERR_SP_DUP_CURSOR;
    case BodyStatus::UnknownCursor:
      LOG_USER_ERROR(OB_ERR_SP_CURSOR_MISMATCH, name.length(), name.ptr());
      return OB_ERR_SP_CURSOR_MISMATCH;
    case BodyStatus::DuplicateCondition:
      LOG_USER_ERROR(OB_ERR_SP_DUP_CONDITION, name.length(), name.ptr());
      return OB_ERR_SP_DUP_CONDITION;
    case BodyStatus::UnknownCondition:
      LOG_USER_ERROR(OB_ERR_SP_COND_MISMATCH, name.length(), name.ptr());
      return OB_ERR_SP_COND_MISMATCH;
    case BodyStatus::BadSqlState:
      LOG_USER_ERROR(OB_ER_SP_BAD_SQLSTATE, name.length(), name.ptr());
      return OB_ER_SP_BAD_SQLSTATE;
    case BodyStatus::InvalidSignalCondition:
      return OB_ERR_SP_BAD_CONDITION_TYPE;
    case BodyStatus::DuplicateSignalItem:
      LOG_USER_ERROR(OB_ERR_DUP_SIGNAL_SET, identifier_text.convert(name));
      return OB_ERR_DUP_SIGNAL_SET;
    case BodyStatus::DuplicateHandler:
      LOG_USER_ERROR(OB_ERR_SP_DUP_HANDLER);
      return OB_ERR_SP_DUP_HANDLER;
    case BodyStatus::DeclarationAfterHandler:
      LOG_USER_ERROR(OB_ER_SP_VARCOND_AFTER_CURSHNDLR);
      return OB_ER_SP_VARCOND_AFTER_CURSHNDLR;
    default:
      return OB_ERR_UNEXPECTED;
  }
}

static int lookup_local_functions(const NativeSqlPrepareContext &context, const ObString &name,
                                  ObIArray<const share::schema::ObIRoutineInfo *> &candidates)
{
  int ret = OB_SUCCESS;
  for (const auto *scope : {context.package_body_, context.package_spec_}) {
    if (scope == nullptr) {
      continue;
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < scope->get_routines().count(); ++i) {
      const ObPLRoutineInfo *routine = nullptr;
      OZ (scope->get_routine_info(scope->get_routines().at(i), routine));
      if (OB_SUCC(ret) && routine != nullptr && routine->is_function()
          && ObCharset::case_insensitive_equal(name, routine->get_name())) {
        bool present = false;
        for (int64_t j = 0; !present && j < candidates.count(); ++j) {
          present = candidates.at(j)->get_routine_id() == routine->get_routine_id();
        }
        if (!present) {
          OZ (candidates.push_back(routine));
        }
      }
    }
  }
  return ret;
}

static int resolve_function_database(NativeSqlPrepareContext &context, ObSchemaChecker &checker,
                                     const ObString &spelling, ObString &name, uint64_t &database)
{
  int ret = OB_SUCCESS;
  ObNameCaseMode case_mode = OB_ORIGIN_AND_INSENSITIVE;
  OZ (context.session_.get_name_case_mode(case_mode));
  OZ (ob_write_string(context.allocator_, spelling, name));
  OZ (ObSQLUtils::check_and_convert_db_name(
      CS_TYPE_UTF8MB4_GENERAL_CI, case_mode != OB_LOWERCASE_AND_INSENSITIVE, name));
  OZ (checker.get_database_id(name, database));
  return ret;
}

static int lookup_published_functions(NativeSqlPrepareContext &context, ObSchemaChecker &checker,
                                     uint64_t database, uint64_t package_id, const ObString &name,
                                     const share::schema::ObPackageInfo *&package,
                                     ObIArray<const share::schema::ObIRoutineInfo *> &candidates)
{
  using namespace share::schema;
  int ret = OB_SUCCESS;
  // Standalone PL callers use a different package visibility path.
  OV (context.package_body_ != nullptr && database != OB_SYS_DATABASE_ID, OB_NOT_SUPPORTED);
  OZ (context.schema_guard_.get_package_info(package_id, package));
  OV (package != nullptr && !package->has_accessible_by_clause(), OB_NOT_SUPPORTED);
  OZ (checker.get_package_routine_infos(package_id, database, name, ROUTINE_FUNCTION_TYPE, candidates));
  // The current catalog PL path requires a single published signature.
  OV (candidates.count() == 1 && candidates.at(0) != nullptr, OB_NOT_SUPPORTED);
  return ret;
}

static bool supports_function_scalar(const share::schema::ObIRoutineParam *param)
{
  using share::schema::ObRoutineParam;
  if (param == nullptr) {
    return false;
  }
  if (param->is_schema_routine_param()) {
    return to_routine_type(static_cast<const ObRoutineParam *>(param)->get_param_type()).kind != RoutineTypeKind::Absent;
  }
  const auto &type = static_cast<const ObPLRoutineParam *>(param)->get_type();
  return type.get_data_type() != nullptr && !type.is_pl_integer_type() && !type.is_not_null()
      && to_routine_type(*type.get_data_type()).kind != RoutineTypeKind::Absent;
}

static int check_scalar_function(const share::schema::ObIRoutineInfo *routine)
{
  int ret = OB_SUCCESS;
  OV (routine != nullptr && !routine->has_accessible_by_clause()
      && supports_function_scalar(routine->get_ret_info()), OB_NOT_SUPPORTED);
  for (int64_t index = 0; OB_SUCC(ret) && index < routine->get_param_count(); ++index) {
    share::schema::ObIRoutineParam *parameter = nullptr;
    OZ (routine->get_routine_param(index, parameter));
    OV (supports_function_scalar(parameter) && !parameter->is_out_param() && !parameter->is_inout_param(), OB_NOT_SUPPORTED);
  }
  return ret;
}

static int pick_package_function(NativeSqlPrepareContext &context, const ParamStore &parameters,
                                 ObMySQLProxy &sql_proxy, ObUDFInfo &udf,
                                 const ObIArray<const share::schema::ObIRoutineInfo *> &candidates,
                                 const share::schema::ObIRoutineInfo *&routine)
{
  int ret = OB_SUCCESS;
  // An unsupported competitor can affect which overload wins.
  for (int64_t i = 0; OB_SUCC(ret) && i < candidates.count(); ++i) {
    OZ (check_scalar_function(candidates.at(i)));
  }
  ObSEArray<ObRawExpr *, 4> arguments;
  OZ (ObRawExprUtils::rebuild_expr_params(udf, &context.ast_.get_expr_factory(), arguments));
  ObPLPackageGuard package_guard;
  ObPLResolveCtx resolve_ctx(context.allocator_, context.session_, context.schema_guard_, package_guard,
                             sql_proxy, false, false, false, &parameters);
  OZ (ObResolverUtils::pick_routine(resolve_ctx, arguments, candidates, routine));
  return ret;
}

static int bind_pl_function(NativeSqlPrepareContext &context, ObSchemaChecker &checker,
                            ObIArray<ObQualifiedName> &names, const ObIArray<ObRawExpr *> &bound,
                            const ParamStore &parameters, bool external_default, ObRawExpr *&expression)
{
  using namespace share::schema;
  int ret = OB_SUCCESS;
  auto &name = names.at(bound.count());
  const auto parts = name.access_idents_.count();
  OV (parts >= 1 && parts <= 3 && name.access_idents_.at(parts - 1).is_pl_udf(), OB_NOT_SUPPORTED);
  if (OB_SUCC(ret)) {
    auto &udf = name.access_idents_.at(parts - 1).udf_info_;
    const auto &caller_db = context.ast_.get_db_name();
    uint64_t database = OB_INVALID_ID;
    ObString function_db;
    const ObPackageInfo *package = nullptr;
    ObSEArray<const ObIRoutineInfo *, 2> candidates;
    const auto *scope = context.package_body_;
    const bool own_package = scope != nullptr && (parts == 1 || (parts == 2
        && ObCharset::case_insensitive_equal(name.access_idents_.at(0).access_name_, scope->get_package_name())));
    if (own_package) {
      OZ (lookup_local_functions(context, udf.udf_name_, candidates));
      OV (!candidates.empty() || (parts == 1 && !package_has_name(context, udf.udf_name_)), OB_NOT_SUPPORTED);
    }
    if (OB_SUCC(ret) && candidates.empty()) {
      OZ (checker.get_database_id(caller_db.empty() ? context.session_.get_database_name() : caller_db, database));
    }
    const uint64_t caller_database = database;
    if (OB_SUCC(ret) && parts == 3) {
      const auto &qualifier = name.access_idents_.at(0).access_name_;
      OV (!package_has_name(context, qualifier), OB_NOT_SUPPORTED);
      bool package_exists = false;
      OZ (context.schema_guard_.check_package_exist(database, qualifier, share::schema::PACKAGE_TYPE, package_exists));
      if (OB_SUCC(ret) && !package_exists && database != OB_SYS_DATABASE_ID) {
        OZ (context.schema_guard_.check_package_exist(
            OB_SYS_DATABASE_ID, qualifier, share::schema::PACKAGE_TYPE, package_exists));
      }
      OV (!package_exists, OB_NOT_SUPPORTED);
      OZ (resolve_function_database(context, checker, qualifier, function_db, database));
    }
    if (OB_SUCC(ret) && candidates.empty() && parts > 1) {
      // PL checks the caller's package namespaces before treating a qualifier as a database.
      const auto &qualifier = name.access_idents_.at(parts - 2).access_name_;
      OV (parts == 3 || !package_has_name(context, qualifier), OB_NOT_SUPPORTED);
      // CREATE cannot resolve the package body through its own published signature.
      OV (!external_default || scope == nullptr || database != caller_database
          || !ObCharset::case_insensitive_equal(qualifier, scope->get_package_name()), OB_NOT_SUPPORTED);
      if (OB_SUCC(ret)) {
        uint64_t package_id = OB_INVALID_ID;
        const int package_status = checker.get_package_id(database, qualifier, package_id);
        if (package_status == OB_SUCCESS) {
          OZ (lookup_published_functions(context, checker, database, package_id, udf.udf_name_, package, candidates));
        } else if (parts == 2 && package_status == OB_ERR_PACKAGE_DOSE_NOT_EXIST) {
          bool system_package = false;
          if (database != OB_SYS_DATABASE_ID) {
            OZ (context.schema_guard_.check_package_exist(
                OB_SYS_DATABASE_ID, qualifier, share::schema::PACKAGE_TYPE, system_package));
          }
          OV (!system_package, OB_NOT_SUPPORTED);
          OZ (resolve_function_database(context, checker, qualifier, function_db, database));
        } else {
          ret = package_status;
        }
      }
    }
    OV (udf.param_names_.empty(), OB_NOT_SUPPORTED);
    auto *sql_proxy = GCTX.sql_proxy_;
    CK (OB_NOT_NULL(sql_proxy));
    auto &enum_set = context.ast_.get_enum_set_ctx();
    ObResolverParams params;
    params.allocator_ = &context.allocator_;
    params.session_info_ = &context.session_;
    params.schema_checker_ = &checker;
    params.expr_factory_ = &context.ast_.get_expr_factory();
    params.sql_proxy_ = sql_proxy;
    // The SQL resolver reports child references before their parents.
    expression = udf.ref_expr_;
    for (int64_t i = 0; OB_SUCC(ret) && i < bound.count(); ++i) {
      OZ (ObRawExprUtils::replace_ref_column(expression, names.at(i).ref_expr_, bound.at(i)));
    }
    const ObIRoutineInfo *routine = nullptr;
    const ObRoutineInfo *catalog = nullptr;
    const bool local = !candidates.empty() && package == nullptr;
    OV (!external_default || !local, OB_NOT_SUPPORTED);
    if (OB_SUCC(ret) && candidates.empty()) {
      OZ (checker.get_standalone_function_info(database, udf.udf_name_, catalog));
      OX (routine = catalog);
    } else if (OB_SUCC(ret) && candidates.count() == 1 && candidates.at(0) != nullptr
               && udf.udf_param_num_ == candidates.at(0)->get_param_count()) {
      OX (routine = candidates.at(0));
    } else if (OB_SUCC(ret)) {
      // Even a single package signature needs matching when an argument is omitted.
      OZ (pick_package_function(context, parameters, *sql_proxy, udf, candidates, routine));
    }
    OZ (check_scalar_function(routine));
    if (OB_SUCC(ret) && !local) {
      OX (catalog = static_cast<const ObRoutineInfo *>(routine));
      OV (!catalog->is_aggregate(), OB_NOT_SUPPORTED);
    }
    OV (!candidates.empty() || udf.udf_param_num_ == routine->get_param_count(), OB_NOT_SUPPORTED);
    const auto *member = local ? static_cast<const ObPLRoutineInfo *>(routine) : nullptr;
    if (OB_SUCC(ret) && member != nullptr) {
      OZ (ObRawExprUtils::resolve_udf_common_info(function_db, scope->get_package_name(), member->get_routine_id(),
          member->get_package_id(), member->get_subprogram_path(), OB_INVALID_VERSION, scope->get_package_version(),
          member->is_deterministic(), true, false, OB_INVALID_ID, udf));
    } else if (OB_SUCC(ret) && package != nullptr) {
      OZ (ObRawExprUtils::resolve_udf_common_info(function_db, package->get_package_name(), catalog->get_subprogram_id(),
          package->get_package_id(), ObSEArray<int64_t, 1>{}, OB_INVALID_VERSION, package->get_schema_version(),
          catalog->is_deterministic(), false, false, catalog->get_type_id(), udf));
    } else if (OB_SUCC(ret)) {
      OZ (ObRawExprUtils::resolve_udf_common_info(function_db, udf.udf_package_, catalog->get_routine_id(),
          OB_INVALID_ID, ObSEArray<int64_t, 1>{}, catalog->get_schema_version(), OB_INVALID_VERSION,
          catalog->is_deterministic(), false, false, catalog->get_type_id(), udf));
    }
    OZ (ObRawExprUtils::resolve_udf_param_types(routine, context.schema_guard_, context.session_,
        context.allocator_, *sql_proxy, udf, enum_set));
    OZ (ObRawExprUtils::resolve_udf_param_exprs(params, routine, udf, enum_set));
    if (OB_SUCC(ret) && package != nullptr) {
      OZ (ObPLDependencyUtil::add_dependency_object_impl(context.ast_.get_dependency_table(),
          ObSchemaObjVersion(package->get_package_id(), package->get_schema_version(), DEPENDENCY_PACKAGE)));
    } else if (OB_SUCC(ret) && catalog != nullptr) {
      OZ (ObPLDependencyUtil::add_dependency_object_impl(context.ast_.get_dependency_table(),
          ObSchemaObjVersion(catalog->get_routine_id(), catalog->get_schema_version(), DEPENDENCY_FUNCTION)));
    }
  }
  return ret;
}

enum class StoredFunctions { Disallowed, Allowed, Required, ExternalDefault };

// Resolve the host scalar with the types of the Rust-bound local operands.
static int prepare_sql_scalar(NativeSqlPrepareContext &context, const ParsedSql &parsed,
                               const std::vector<NativeBinding> &bindings, size_t start,
                               size_t count, size_t offset, bool control_cast_warnings, ObRawExpr *&expression,
                               const ObDataType *assignment_type, bool report_location,
                               StoredFunctions functions_mode, bool predicate, size_t expected_external_functions = 0)
{
  int ret = OB_SUCCESS;
  CK (OB_NOT_NULL(parsed.statement()));
  if (OB_SUCC(ret) && functions_mode != StoredFunctions::Disallowed && context.package_body_ != nullptr) {
    for (const auto &reference : peg::embedded_sql_references(*parsed.statement())) {
      if (reference.kind == peg::SqlReferenceKind::Function && peg::call_qualifiers(reference.node).empty()) {
        const auto spelling = syntax_text(peg::call_name(reference.node));
        const bool builtin = IS_FUN_SYS_TYPE(ObExprOperatorFactory::get_type_by_name(spelling))
            || spelling.case_compare("SQLERRM") == 0 || spelling.case_compare("SQLCODE") == 0;
        OV (!builtin || !package_has_name(context, spelling), OB_NOT_SUPPORTED);
      }
    }
  }
  ParamStore parameters{ObWrapperAllocator(context.allocator_)};
  std::vector<size_t> enum_set_operands;
  for (size_t slot = 0; OB_SUCC(ret) && slot < count; ++slot) {
    const auto &binding = bindings.at(start + slot);
    if (binding.meta_.is_enumset_inner_type()) {
      enum_set_operands.push_back(slot);
    }
    ObObjParam parameter;
    parameter.set_null();
    parameter.set_param_meta(sql_boundary_meta(binding.meta_));
    parameter.set_accuracy(binding.accuracy_);
    OZ (parameters.push_back(parameter));
  }

  ObSchemaChecker checker;
  OZ (checker.init(context.schema_guard_, context.session_.get_server_sid()));
  ObSEArray<ObQualifiedName, 2> columns;
  ObSEArray<ObVarInfo, 2> variables;
  ObSEArray<ObAggFunRawExpr *, 1> aggregates;
  ObSEArray<ObWinFunRawExpr *, 1> windows;
  ObSEArray<ObSubQueryInfo, 1> subqueries;
  ObSEArray<ObUDFInfo, 1> functions;
  ObSEArray<ObOpRawExpr *, 2> operators;
  auto &factory = context.ast_.get_expr_factory();
  // The bound-parameter resolver restores ENUM/SET from the inner SQL type.
  // Typed NULL probes have no labels, so only direct arithmetic can use this path.
  const bool restore_enum_set = OB_SUCC(ret) && !enum_set_operands.empty()
      && peg::uses_arithmetic_parameters(*parsed.statement(), {enum_set_operands.data(), enum_set_operands.size()});
  OZ (ObRawExprUtils::build_raw_expr(factory, context.session_, &checker, nullptr, T_PL_SCOPE,
      nullptr, &parameters, nullptr, *parsed.statement(), parsed.source(), expression, columns,
      variables, aggregates, windows, subqueries, functions, operators, restore_enum_set));
  CK (OB_NOT_NULL(expression));
  CK ((functions_mode != StoredFunctions::Disallowed || columns.empty())
      && aggregates.empty() && windows.empty() && subqueries.empty() && functions.empty());
  OV (functions_mode != StoredFunctions::Required || !columns.empty(), OB_NOT_SUPPORTED);
  // A name outside the builtin whitelist can still be a SQL builtin. In that
  // case the raw expression builder emits no catalog function for that name.
  OV (functions_mode != StoredFunctions::ExternalDefault
      || (expected_external_functions != 0
          && static_cast<size_t>(columns.count()) == expected_external_functions), OB_NOT_SUPPORTED);
  ObSEArray<ObRawExpr *, 2> bound;
  for (int64_t i = 0; OB_SUCC(ret) && i < columns.count(); ++i) {
    ObRawExpr *function = nullptr;
    OZ (bind_pl_function(context, checker, columns, bound, parameters,
                         functions_mode == StoredFunctions::ExternalDefault, function));
    OZ (ObRawExprUtils::replace_ref_column(expression, columns.at(i).ref_expr_, function));
    OZ (bound.push_back(function));
  }
  OZ (ObRawExprUtils::resolve_op_exprs_for_comparison_implicit_cast(factory, &context.session_, operators));
  if (OB_SUCC(ret) && predicate) {
    ObRawExpr *boolean = nullptr;
    OZ (ObRawExprUtils::try_create_bool_expr(expression, boolean, factory));
    OX (expression = boolean);
  }
  OZ (ObRawExprUtils::set_call_in_pl(expression));
  const auto previous = context.session_.get_stmt_type();
  const auto formalize = [&]() {
    context.session_.set_stmt_type(stmt::T_NONE);
    const int code = expression->formalize(&context.session_);
    context.session_.set_stmt_type(previous);
    return code;
  };
  OZ (formalize());
  if (OB_SUCC(ret) && assignment_type != nullptr) {
    OZ (ObRawExprUtils::build_column_conv_expr(&context.session_, factory,
        assignment_type->get_obj_type(), assignment_type->get_collation_type(),
        assignment_type->get_accuracy_value(), true, nullptr, nullptr, expression, true /* is_in_pl */));
  }
  bool transformed = false;
  OZ (ObTransformPreProcess::transform_expr(factory, context.session_, expression, transformed));
  // The rewriter types replacement nodes. Re-deducing their already-typed
  // siblings would change the result scale of operations such as division.
  OZ (expression->formalize(&context.session_, false, false));
  OZ (ObRawExprUtils::set_call_in_pl(expression));
  if (OB_SUCC(ret) && control_cast_warnings) {
    OZ (ObRawExprUtils::set_control_cast_warnings(expression));
  }
  if (OB_FAIL(ret) && report_location) {
    record_pl_error_location(context.session_, pl_source_location(context.source_, offset),
                             context.ast_.get_db_name(), context.ast_.get_package_name(), context.ast_.get_name());
  }
  return ret;
}

static int prepare_sql_scalar(NativeSqlPrepareContext &context, const ObString &text,
                               const std::vector<NativeBinding> &bindings, size_t start,
                               size_t count, size_t offset, bool control_cast_warnings, ObRawExpr *&expression,
                               const ObDataType *assignment_type = nullptr, bool report_location = true,
                               StoredFunctions functions_mode = StoredFunctions::Disallowed,
                               bool predicate = false)
{
  int ret = OB_SUCCESS;
  ObParser parser(context.allocator_, context.session_.get_sql_mode());
  ParsedSql parsed;
  OZ (parser.parse_pl_expression(text, parsed));
  if (OB_FAIL(ret) && report_location) {
    record_pl_error_location(context.session_, pl_source_location(context.source_, offset),
                             context.ast_.get_db_name(), context.ast_.get_package_name(), context.ast_.get_name());
  }
  OZ (prepare_sql_scalar(context, parsed, bindings, start, count, offset, control_cast_warnings,
                         expression, assignment_type, report_location, functions_mode, predicate));
  return ret;
}

static int scalar_query_result_type(const ObSQLSessionInfo &session, const ObDataType *expected_type,
                                    ObRawExprResType &type)
{
  int ret = OB_SUCCESS;
  if (expected_type == nullptr) {
    type.set_type(ObVarcharType);
  } else {
    type.set_meta(expected_type->get_meta_type());
    type.set_accuracy(expected_type->get_accuracy());
  }
  if (expected_type == nullptr || type.get_collation_type() == CS_TYPE_INVALID) {
    ObCollationType collation = CS_TYPE_INVALID;
    OZ (session.get_collation_connection(collation));
    type.set_collation_type(collation);
    type.set_collation_level(CS_LEVEL_IMPLICIT);
  }
  return ret;
}

static std::vector<NativeBinding> make_native_bindings(rust::Slice<const runtime::RoutineType> inputs)
{
  std::vector<NativeBinding> bindings;
  bindings.reserve(inputs.size());
  for (const auto &input : inputs) {
    const auto type = from_routine_type(input);
    bindings.push_back({type.get_meta_type(), type.get_accuracy(), type.get_obj_type() == ObCharType});
  }
  return bindings;
}

runtime::EnumSetDefinition runtime::local_enum_set(const NativeSqlPrepareContext &context,
                                                   const sql::peg::Node &syntax,
                                                   rust::Slice<const std::uint8_t> name) noexcept
{
  EnumSetDefinition result{ScalarKind::Null, ScalarKind::Null, {}};
  ObWarningBufferIgnoreScope discard_probe_diagnostics;
  ObPLEnumSetCtx domains(context.allocator_);
  ObPLDataType type;
  type.set_enum_set_ctx(&domains);
  const ObString ident_name(name.size(), reinterpret_cast<const char *>(name.data()));
  ObIArray<ObString> *labels = nullptr;
  if (ObPLResolver::resolve_sp_scalar_type(context.allocator_, &syntax, ident_name, context.session_, type) == OB_SUCCESS
      && ob_get_tsi_warning_buffer()->get_readable_warning_count() == 0
      && type.get_data_type() != nullptr && type.get_data_type()->get_meta_type().is_enum_or_set()
      && type.get_type_info(labels) == OB_SUCCESS && labels != nullptr) {
    result = to_enum_set_definition(type.get_data_type()->get_meta_type(), *labels);
  }
  return result;
}

runtime::SqlArgumentType runtime::sql_argument_type(const NativeSqlPrepareContext &context,
                                                    rust::Slice<const std::uint8_t> sql,
                                                    rust::Slice<const RoutineType> inputs,
                                                    SqlOperandContext operand) noexcept
{
  const RoutineType absent{RoutineTypeKind::Absent, 0, 0, 0, 0, ScalarKind::Null};
  if (operand == SqlOperandContext::Query) {
    // A CALL subquery is exposed to PL as text regardless of its projection type.
    ObRawExprResType result;
    if (scalar_query_result_type(context.session_, nullptr, result) != OB_SUCCESS) {
      return {absent, false, UINT8_MAX, false};
    }
    ObDataType type;
    type.set_meta_type(result.get_obj_meta());
    type.set_length(0);
    return {to_routine_type(type), false, UINT8_MAX, false};
  }

  ObArenaAllocator allocator("PLExprType");
  ObPLFunctionAST ast(allocator);
  ast.set_db_name(context.ast_.get_db_name());
  NativeSqlPrepareContext probe{allocator, context.session_, context.schema_guard_, context.runtime_, ast, {},
                                context.package_body_, context.package_spec_};
  const auto bindings = make_native_bindings(inputs);
  const ObString text(sql.size(), reinterpret_cast<const char *>(sql.data()));
  ObRawExpr *expression = nullptr;
  ObObjType match_type = ObMaxType;
  std::uint64_t type_id = OB_INVALID_ID;
  ObDataType type;
  // The selected compiler reports diagnostics when it binds the expression.
  ObWarningBufferIgnoreScope discard_type_diagnostics;
  const bool stored_function = operand == SqlOperandContext::StoredFunction;
  const bool case_value = operand == SqlOperandContext::CaseValue;
  const bool scalar_function = operand == SqlOperandContext::ScalarFunction;
  const auto functions = stored_function ? StoredFunctions::Required : StoredFunctions::Allowed;
  if (prepare_sql_scalar(probe, text, bindings, 0, bindings.size(), 0, false,
                         expression, nullptr, false, functions) != OB_SUCCESS) {
    return {absent, false, UINT8_MAX, false};
  }
  if (stored_function || scalar_function) {
    // The body uses the SQL host's conversion for the expression's destination.
    return {absent, true, UINT8_MAX, false};
  }
  if (ObRawExprUtils::extract_real_result_type(*expression, context.session_, type) != OB_SUCCESS) {
    return {absent, false, UINT8_MAX, false};
  }
  if (case_value) {
    // The comparison also uses the producer's SQL metadata when it is bound.
    return {to_routine_type(type), false, static_cast<uint8_t>(type.get_meta_type().get_collation_level()), false};
  }
  if (ObResolverUtils::get_type_and_type_id(expression, match_type, type_id) != OB_SUCCESS) {
    return {absent, false, UINT8_MAX, false};
  }
  if (ob_is_clob(match_type, type.get_collation_type())) {
    // A uniquely bound CALL forwards the SQL value to the host parameter converter.
    return {absent, true, UINT8_MAX, false};
  }
  auto meta = type.get_meta_type();
  meta.set_type(match_type);
  type.set_meta_type(meta);
  return {to_routine_type(type), false, UINT8_MAX, match_type == ObDecimalIntType};
}

static int prepare_bound_scalar_query(NativeSqlPrepareContext &context, const ObString &text,
                                      ObString &sql, ObString &prepared)
{
  int ret = OB_SUCCESS;
  OZ (ob_write_string(context.allocator_, text, sql));
  stmt::StmtType kind = stmt::T_NONE;
  bool for_update = false;
  OZ (ObSPIService::prepare_bound_sql(context.allocator_, context.session_, *context.runtime_,
                                     sql, prepared, kind, for_update));
  CK (kind == stmt::T_SELECT);
  ObParser parser(context.allocator_, context.session_.get_sql_mode());
  ParsedSql parsed;
  OZ (parser.parse_pl_sql(sql, parsed));
  CK (OB_NOT_NULL(parsed.statement()));
  ObSEArray<share::schema::ObSchemaObjVersion, 4> dependencies;
  OZ (ObSPIService::collect_bound_sql_dependencies(*parsed.statement(), context.allocator_,
        context.session_, context.schema_guard_, dependencies));
  OZ (ObPLDependencyUtil::add_dependency_objects(&context.ast_.get_dependency_table(), dependencies));
  if (OB_SUCC(ret)) {
    if (!context.ast_.is_modifies_sql_data()) {
      context.ast_.set_reads_sql_data();
    }
    context.ast_.set_external_state();
  }
  return ret;
}

static int prepare_scalar_query(NativeSqlPrepareContext &context, const ObString &text,
                                const std::vector<NativeBinding> &bindings, size_t start,
                                size_t input_count, const ObDataType *expected_type, bool ignore_failure,
                                ObRawExpr *&output)
{
  int ret = OB_SUCCESS;
  ObString sql;
  ObString prepared;
  OZ (prepare_bound_scalar_query(context, text, sql, prepared));
  auto &factory = context.ast_.get_expr_factory();
  ObPlQueryRefRawExpr *expression = nullptr;
  OZ (factory.create_raw_expr(T_FUN_SUBQUERY, expression));
  CK (OB_NOT_NULL(expression));
  OX (expression->set_route_sql(sql));
  OX (expression->set_ps_sql(prepared));
  OX (expression->set_stmt_type(stmt::T_SELECT));
  OX (expression->set_is_called_in_sql(false));
  ObRawExprResType type;
  OZ (scalar_query_result_type(context.session_, expected_type, type));
  OX (expression->set_subquery_result_type(type));
  if (OB_SUCC(ret) && ignore_failure) {
    expression->set_ignore_fail();
  }
  for (size_t slot = 0; OB_SUCC(ret) && slot < input_count; ++slot) {
    const auto &binding = bindings.at(start + slot);
    ObConstRawExpr *parameter = nullptr;
    OZ (factory.create_raw_expr(T_QUESTIONMARK, parameter));
    CK (OB_NOT_NULL(parameter));
    ObObj value;
    value.set_unknown(static_cast<int64_t>(slot));
    ObRawExprResType param_type;
    param_type.set_meta(sql_boundary_meta(binding.meta_));
    param_type.set_accuracy(binding.accuracy_);
    OX (parameter->set_value(value));
    OX (parameter->set_result_type(param_type));
    OZ (parameter->add_flag(IS_DYNAMIC_PARAM));
    OZ (parameter->extract_info());
    OZ (expression->add_param_expr(parameter));
  }
  OZ (expression->formalize(&context.session_));
  OX (output = expression);
  return ret;
}

static int prepare_user_variable_query(NativeSqlPrepareContext &context, const ObString &text,
                                       const ObString &name, NativeDynamicSql &request)
{
  int ret = OB_SUCCESS;
  ObString sql;
  ObString prepared;
  OZ (prepare_bound_scalar_query(context, text, sql, prepared));
  auto &factory = context.ast_.get_expr_factory();
  ObCollationType collation = CS_TYPE_INVALID;
  OZ (context.session_.get_collation_connection(collation));
  ObConstRawExpr *sql_expr = nullptr;
  OZ (ObRawExprUtils::build_const_string_expr(factory, ObCharType, prepared, collation, sql_expr));
  OX (request.sql_expression_ = context.ast_.get_expr_count());
  OZ (context.ast_.add_expr(sql_expr));
  ObRawExpr *target = nullptr;
  OZ (ObRawExprUtils::build_get_user_var(factory, name, target, &context.session_));
  OZ (ObRawExprUtils::extract_real_result_type(*target, context.session_, request.target_type_));
  OX (request.target_expression_ = context.ast_.get_expr_count());
  OZ (context.ast_.add_expr(target));
  OX (request.integer_range_ = ObPLIntegerRange().range_);
  return ret;
}

static int prepare_package_variable(NativeSqlPrepareContext &context, size_t slot, bool in_body)
{
  int ret = OB_SUCCESS;
  const auto *scope = in_body ? context.package_body_ : context.package_spec_;
  CK (scope != nullptr);
  const auto *variable = OB_SUCC(ret) ? scope->get_symbol_table()->get_symbol(slot) : nullptr;
  CK (variable != nullptr);
  const auto *type = OB_SUCC(ret) ? variable->get_type().get_data_type() : nullptr;
  CK (type != nullptr);
  ObRawExprResType *result_type = nullptr;
  OX (result_type = OB_NEWx(ObRawExprResType, (&context.allocator_)));
  OV (result_type != nullptr, OB_ALLOCATE_MEMORY_FAILED);
  OX (result_type->set_meta(type->get_meta_type()));
  OX (result_type->set_accuracy(type->get_accuracy()));
  ObRawExpr *expression = nullptr;
  OZ (ObRawExprUtils::build_get_package_var(context.ast_.get_expr_factory(), context.schema_guard_,
      scope->get_package_id(), slot, variable->get_name(), result_type, expression, &context.session_));
  OZ (context.ast_.add_expr(expression));
  OX (const_cast<ObPLVar *>(variable)->set_is_referenced(true));
  return ret;
}

static int prepare_resolved_call(NativeSqlPrepareContext &context, const runtime::ProcedureCall &procedure,
                                 const NativeOutputs &outputs, const std::vector<NativeBinding> &bindings,
                                 const std::vector<NativeRowField> &row_fields, NativeCall &call)
{
  int ret = OB_SUCCESS;
  size_t argument_count = bindings.size();
  for (const auto &query : procedure.expression_arguments) {
    CK (query.input_count <= argument_count);
    OX (argument_count -= query.input_count);
  }
  call.expression_input_start_ = argument_count;
  for (const auto &record : procedure.record_arguments) {
    CK (record.index < argument_count);
    CK (record.parameter < static_cast<size_t>(context.ast_.get_arg_count()));
    OX (call.record_inputs_.push_back({record.index, record.parameter}));
  }
  for (size_t index = 0; OB_SUCC(ret) && index < outputs.types_.size(); ++index) {
    const auto &argument = procedure.output_arguments[index];
    CK (argument.index < argument_count);
    const auto position = static_cast<int64_t>(argument.index);
    if (argument.trigger_field == SIZE_MAX) {
      const auto &source = argument.integer_source;
      const auto source_type = source.kind == RoutineTypeKind::Absent
          ? ObMaxType : from_routine_type(source).get_obj_type();
      OX (call.outputs_.push_back({position, NativeCall::TypedOutput{
          outputs.types_[index], outputs.enum_labels_[index], source_type, argument.checked_integer_width}}));
    } else {
      CK (argument.trigger_field < row_fields.size());
      // These Rust-bound fields have scalar types without ENUM or SET labels.
      OX (call.outputs_.push_back({position,
          NativeCall::RowOutput{row_fields[argument.trigger_field].type_, OB_INVALID_ID, false}}));
    }
  }
  for (const auto &variable : procedure.variable_arguments) {
    const ObString name(variable.name.size(), reinterpret_cast<const char *>(variable.name.data()));
    const int64_t expression = context.ast_.get_expr_count();
    ObRawExpr *value = nullptr;
    CK (variable.index < argument_count);
    using Scope = runtime::VariableArgumentScope;
    auto &factory = context.ast_.get_expr_factory();
    if (variable.scope == Scope::User) {
      OZ (ObRawExprUtils::build_get_user_var(factory, name, value, &context.session_));
    } else {
      ObString owned_name;
      const auto scope = system_argument_scope(variable.scope);
      CK (!variable.write_back);
      OZ (ob_write_string(factory.get_allocator(), name, owned_name));
      OZ (ObRawExprUtils::build_get_sys_var(factory, owned_name, scope, value, &context.session_));
    }
    OZ (context.ast_.add_expr(value));
    if (OB_SUCC(ret)) {
      const auto argument = static_cast<int64_t>(variable.index);
      // The SQL call path evaluates external OUT operands as well as IN and INOUT operands.
      call.host_inputs_.push_back({argument, expression});
      if (variable.write_back) {
        call.outputs_.push_back({argument, NativeCall::SessionOutput{expression}});
      }
      context.ast_.set_external_state();
    }
  }
  if (OB_SUCC(ret) && !procedure.variable_arguments.empty()) {
    std::sort(call.outputs_.begin(), call.outputs_.end(),
              [](const NativeCall::Output &a, const NativeCall::Output &b) { return a.argument_ < b.argument_; });
  }
  for (const auto &argument : procedure.package_arguments) {
    const int64_t expression = context.ast_.get_expr_count();
    CK (argument.index < argument_count);
    OZ (prepare_package_variable(context, argument.slot, argument.in_body));
    OX (call.host_inputs_.push_back({static_cast<int64_t>(argument.index), expression}));
    OX (context.ast_.set_rps());
  }
  for (const size_t argument : procedure.host_defaults) {
    CK (argument < argument_count);
    OX (call.host_defaults_.push_back(argument));
  }
  size_t expression_input = argument_count;
  for (const auto &argument : procedure.expression_arguments) {
    if (OB_FAIL(ret)) {
      break;
    }
    const ObString text(argument.sql.size(), reinterpret_cast<const char *>(argument.sql.data()));
    NativeCall::ExpressionInput input{argument.index, expression_input, context.ast_.get_expr_count(), {}};
    CK (argument.index < argument_count);
    ObRawExpr *expression = nullptr;
    if (argument.is_query) {
      OZ (prepare_scalar_query(context, text, bindings, expression_input, argument.input_count,
                               nullptr, false, expression));
    } else {
      OZ (prepare_sql_scalar(context, text, bindings, expression_input, argument.input_count,
                              argument.offset, false, expression, nullptr, true, StoredFunctions::Allowed));
    }
    OZ (context.ast_.add_expr(expression));
    if (OB_SUCC(ret)) {
      for (size_t slot = 0; slot < argument.input_count; ++slot) {
        input.slots_.push_back(slot);
      }
      context.ast_.set_external_state();
      call.expression_inputs_.push_back(std::move(input));
      expression_input += argument.input_count;
    }
  }
  return ret;
}

static int prepare_package_cursor(NativeSqlPrepareContext &context, const runtime::BoundSql &command,
                                  NativeCursor &request, ObString &routing_query, size_t &route_position)
{
  int ret = OB_SUCCESS;
  using Op = runtime::StatementOp;
  const auto *scope = command.cursor_scope == runtime::CursorScope::Body
      ? context.package_body_ : context.package_spec_;
  const auto *cursor = scope != nullptr ? scope->get_cursor_table()->get_cursor(command.cursor) : nullptr;
  CK (cursor != nullptr && !cursor->is_routine_cursor());
  if (OB_SUCC(ret)) {
    request.package_id_ = cursor->get_package_id();
    request.slot_ = cursor->get_index();
    request.for_update_ = cursor->is_for_update();
    request.hidden_rowid_ = cursor->has_hidden_rowid();
    if (cursor->is_for_update()) {
      context.ast_.set_modifies_sql_data();
    } else if (command.op != Op::CursorOpen && !context.ast_.is_modifies_sql_data()) {
      context.ast_.set_reads_sql_data();
    }
  }
  if (OB_SUCC(ret) && command.op == Op::CursorOpen) {
    OZ (ob_write_string(context.allocator_, cursor->get_sql(), request.sql_));
    OZ (ob_write_string(context.allocator_, cursor->get_ps_sql(), request.prepared_sql_));
    if (command.route_position < route_position) {
      const auto &references = cursor->get_ref_objects();
      for (int64_t i = 0; i < references.count(); ++i) {
        if (references.at(i).is_base_table()) {
          routing_query = request.sql_;
          route_position = command.route_position;
          break;
        }
      }
    }
    const auto &arguments = cursor->get_sql_params();
    for (int64_t i = 0; OB_SUCC(ret) && i < arguments.count(); ++i) {
      ObRawExpr *expression = nullptr;
      OZ (ObPLExprCopier::copy_expr(context.ast_.get_expr_factory(),
                                   scope->get_exprs()->at(arguments.at(i)), expression));
      CK (expression != nullptr);
      OX (request.package_sql_parameters_.push_back(context.ast_.get_expr_count()));
      OZ (context.ast_.add_expr(expression));
      if (OB_SUCC(ret) && expression->is_obj_access_expr()) {
        OZ (context.ast_.add_obj_access_expr(expression));
      }
    }
  }
  return ret;
}

int prepare_enum_output(NativeSqlPrepareContext &context, const runtime::EnumSetDefinition &definition,
                        ObDataType &output, const ObIArray<ObString> *&output_labels)
{
  int ret = OB_SUCCESS;
  using Kind = runtime::ScalarKind;
  const auto kind = definition.kind == Kind::Enum ? ObEnumType : ObSetType;
  const auto collation = definition.collation == Kind::Utf8mb4Bin ? CS_TYPE_UTF8MB4_BIN
      : definition.collation == Kind::Utf8mb4GeneralCi ? CS_TYPE_UTF8MB4_GENERAL_CI
      : definition.collation == Kind::Utf8mb4UnicodeCi ? CS_TYPE_UTF8MB4_UNICODE_CI : CS_TYPE_INVALID;
  CK ((definition.kind == Kind::Enum || definition.kind == Kind::Set) && collation != CS_TYPE_INVALID);
  CK (!definition.labels.empty());
  ObSEArray<ObString, 8> labels;
  for (const auto &label : definition.labels) {
    OZ (labels.push_back(ObString(label.bytes.size(), reinterpret_cast<const char *>(label.bytes.data()))));
  }
  ObPLDataType domain(kind);
  domain.set_enum_set_ctx(&context.ast_.get_enum_set_ctx());
  ObIArray<ObString> *stored_labels = nullptr;
  int32_t length = 0;
  OZ (domain.set_type_info(labels));
  OZ (domain.get_type_info(stored_labels));
  CK (OB_NOT_NULL(stored_labels));
  OZ (ObResolverUtils::enum_set_display_length(labels, collation, kind == ObSetType, length));
  if (OB_SUCC(ret)) {
    ObObjMeta meta;
    meta.set_type(kind);
    meta.set_collation_type(collation);
    meta.set_collation_level(CS_LEVEL_IMPLICIT);
    output.set_accuracy(ObAccuracy::DDL_DEFAULT_ACCURACY[kind]);
    output.set_charset_type(ObCharset::charset_type_by_coll(collation));
    output.set_length(length);
    meta.set_scale(output.get_scale());
    output.set_meta_type(meta);
    output_labels = stored_labels;
  }
  return ret;
}

int prepare_routine_sql(NativeSqlPrepareContext &context,
                            const rust::Vec<runtime::BoundSql> &sql_commands,
                            std::vector<NativeCommand> &commands,
                            ObString *route_sql,
                            const std::vector<NativeRowField> &row_fields)
{
  int ret = OB_SUCCESS;
  if (sql_commands.empty()) {
    return ret;
  }
  CK (OB_NOT_NULL(context.runtime_));
  ObParser parser(context.allocator_, context.session_.get_sql_mode());
  ObString routing_query;
  size_t route_position = SIZE_MAX;
  for (const auto &command : sql_commands) {
    if (OB_FAIL(ret)) {
      break;
    }
    using Op = runtime::StatementOp;
    NativeOutputs outputs;
    for (const auto &output : command.outputs) {
      outputs.types_.push_back(from_routine_type(output));
      outputs.enum_labels_.push_back(nullptr);
    }
    for (const auto &output : command.enum_outputs) {
      CK (output.column < outputs.types_.size());
      OZ (prepare_enum_output(context, output.definition, outputs.types_[output.column],
                              outputs.enum_labels_[output.column]));
    }
    if (OB_FAIL(ret)) {
      break;
    }
    if (command.cursor_scope != runtime::CursorScope::Local) {
      NativeCursor cursor{0, command.op, {}, {}, false, false, std::move(outputs)};
      OZ (prepare_package_cursor(context, command, cursor, routing_query, route_position));
      OX (commands.push_back({std::move(cursor), {}}));
      continue;
    }
    if (command.op == Op::CursorFetch || command.op == Op::CursorClose) {
      commands.push_back({NativeCursor{command.cursor, command.op, {}, {}, false, false, std::move(outputs)}, {}});
      continue;
    }
    auto bindings = make_native_bindings({command.inputs.data(), command.inputs.size()});
    if (command.op == Op::ConvertAssignment) {
      CK (outputs.types_.size() == 1);
      std::optional<NativeSqlScalar> scalar;
      if (command.sql.empty()) {
        CK (bindings.size() == 1);
      }
      // Column conversion preserves PL assignment diagnostics and temporal truncation.
      if (OB_SUCC(ret) && (!command.sql.empty() || outputs.types_.front().get_meta_type().is_json()
          || outputs.types_.front().get_meta_type().is_geometry()
          || is_time_truncate_fractional(context.session_.get_sql_mode()))) {
        const ObString text = command.sql.empty() ? ObString::make_string("?")
            : ObString(command.sql.size(), reinterpret_cast<const char *>(command.sql.data()));
        ObRawExpr *expression = nullptr;
        OZ (prepare_sql_scalar(context, text, bindings, 0, bindings.size(), command.source_offset,
                                false, expression, &outputs.types_.front()));
        scalar.emplace(NativeSqlScalar{context.ast_.get_expr_count(), {}, true, bindings.size()});
        OZ (context.ast_.add_expr(expression));
        for (size_t slot = 0; slot < bindings.size(); ++slot) {
          scalar->input_slots_.push_back(slot);
        }
      }
      const bool converted = scalar.has_value();
      OX (commands.push_back({NativeTypedAssignment{outputs.types_.front(), false, std::move(scalar),
                                command.assignment_to_trigger_field, converted}, std::move(bindings)}));
      continue;
    }
    if (command.signal_value != runtime::SignalValueKind::None) {
      CK (outputs.types_.size() == 1);
      const int64_t index = context.ast_.get_expr_count();
      if (command.package_access == runtime::PackageAccess::Read) {
        CK (bindings.empty());
        OZ (prepare_package_variable(context, command.package_slot, command.package_body));
        OX (context.ast_.set_rps());
      } else {
        const ObString text(command.sql.size(), reinterpret_cast<const char *>(command.sql.data()));
        ObRawExpr *expression = nullptr;
        const bool uses_function = command.op == Op::FunctionScalar;
        OZ (prepare_sql_scalar(context, text, bindings, 0, bindings.size(),
                                command.source_offset, false, expression, nullptr, true,
                                uses_function ? StoredFunctions::Required : StoredFunctions::Disallowed));
        if (OB_SUCC(ret) && (uses_function || expression->get_expr_type() == T_OP_GET_USER_VAR
                            || expression->get_expr_type() == T_OP_GET_SYS_VAR)) {
          context.ast_.set_external_state();
        }
        OZ (context.ast_.add_expr(expression));
      }
      if (OB_SUCC(ret)) {
        const bool errno_value = command.signal_value == runtime::SignalValueKind::ErrorNumber;
        NativeSignalInputs request{errno_value ? index : OB_INVALID_INDEX,
                                   errno_value ? OB_INVALID_INDEX : index, {}, bindings.size()};
        for (size_t slot = 0; slot < bindings.size(); ++slot) {
          request.input_slots_.push_back(slot);
        }
        commands.push_back({std::move(request), std::move(bindings)});
      }
      continue;
    }
    if (command.package_access != runtime::PackageAccess::None) {
      const bool write = command.package_access == runtime::PackageAccess::Write;
      CK (command.op == Op::Sql);
      CK (bindings.size() == (write ? 1 : 0) && outputs.types_.size() == (write ? 0 : 1));
      const auto expression_index = context.ast_.get_expr_count();
      OZ (prepare_package_variable(context, command.package_slot, command.package_body));
      if (OB_SUCC(ret)) {
        if (write) {
          context.ast_.set_wps();
          commands.push_back({NativeSessionAssignment{expression_index, false, std::nullopt}, std::move(bindings)});
        } else {
          context.ast_.set_rps();
          commands.push_back({NativeSqlScalar{expression_index, {}, true, 0}, {}});
        }
      }
      continue;
    }
    if (command.op == Op::ScalarQuery || command.op == Op::ScopedScalar
        || command.op == Op::FunctionScalar || command.op == Op::CaseCompare) {
      using Mode = runtime::ScalarQueryMode;
      const auto mode = command.query_mode;
      const bool control_cast_warnings = mode == Mode::Predicate || mode == Mode::CaseOperand;
      const bool returns_value = !outputs.types_.empty();
      CK (outputs.types_.size() <= 1);
      const ObString text(command.sql.size(), reinterpret_cast<const char *>(command.sql.data()));
      NativeSqlScalar scalar{context.ast_.get_expr_count(), {}, returns_value, bindings.size()};
      ObRawExpr *expression = nullptr;
      if (command.op == Op::CaseCompare) {
        CK (bindings.size() == 2 && returns_value);
        for (size_t i = 0; OB_SUCC(ret) && i < bindings.size(); ++i) {
          auto &binding = bindings[i];
          const auto source = command.case_host_results[i];
          if (source != SIZE_MAX) {
            CK (source < commands.size());
            const auto *scalar = OB_SUCC(ret) ? std::get_if<NativeSqlScalar>(&commands[source].operation_) : nullptr;
            CK (scalar != nullptr && scalar->returns_value_);
            const auto *source_expr = OB_SUCC(ret) ? context.ast_.get_expr(scalar->expression_) : nullptr;
            CK (source_expr != nullptr);
            if (OB_SUCC(ret)) {
              const auto &type = source_expr->get_result_type();
              const auto &meta = type.get_obj_meta();
              // The routine type bridge normalizes SQL binary types before
              // comparison. Character results retain their SQL metadata.
              if (!meta.is_varbinary_or_binary()) {
                binding = {meta, type.get_accuracy(), false};
              }
            }
          } else if (command.case_text_levels[i] != UINT8_MAX) {
            binding.meta_.set_collation_level(static_cast<ObCollationLevel>(command.case_text_levels[i]));
          }
        }
        OZ (prepare_sql_scalar(context, ObString::make_string("? = ?"), bindings, 0, bindings.size(),
                                command.source_offset, true, expression));
      } else if (command.op == Op::ScopedScalar || command.op == Op::FunctionScalar) {
        const bool uses_function = command.op == Op::FunctionScalar;
        CK (returns_value || uses_function);
        const auto *assignment_type = returns_value && mode == Mode::Declared ? &outputs.types_.front() : nullptr;
        const auto functions = uses_function ? StoredFunctions::Allowed : StoredFunctions::Disallowed;
        OZ (prepare_sql_scalar(context, text, bindings, 0, bindings.size(),
                                command.source_offset, control_cast_warnings, expression, assignment_type,
                                true, functions, uses_function && mode == Mode::Predicate));
        if (OB_SUCC(ret) && (assignment_type != nullptr || uses_function)) {
          context.ast_.set_external_state();
        }
      } else {
        const auto *expected_type = !returns_value || mode == Mode::CaseSelector || mode == Mode::CaseOperand
            ? nullptr : &outputs.types_.front();
        OZ (prepare_scalar_query(context, text, bindings, 0, bindings.size(), expected_type,
                                 control_cast_warnings, expression));
      }
      OZ (context.ast_.add_expr(expression));
      if (OB_SUCC(ret)) {
        for (size_t slot = 0; slot < bindings.size(); ++slot) {
          scalar.input_slots_.push_back(slot);
        }
        commands.push_back({std::move(scalar), std::move(bindings)});
      } else {
        record_pl_error_location(context.session_, pl_source_location(context.source_, command.source_offset),
                                 context.ast_.get_db_name(), context.ast_.get_package_name(), context.ast_.get_name());
      }
      continue;
    }
    if (command.procedure.state != runtime::CallState::None) {
      const auto &procedure = command.procedure;
      using Target = runtime::CallTarget;
      const auto package_id = procedure.target == Target::CurrentPackage ? context.ast_.get_package_id()
          : procedure.target == Target::CatalogPackage ? procedure.package_id : OB_INVALID_ID;
      NativeCall call{package_id, procedure.id, {}, {}, {}};
      CK (command.op == Op::Sql && procedure.output_arguments.size() == outputs.types_.size());
      using namespace share::schema;
      if (procedure.target == Target::CatalogPackage) {
        OZ (ObPLDependencyUtil::add_dependency_object_impl(context.ast_.get_dependency_table(),
            ObSchemaObjVersion(package_id, procedure.version, DEPENDENCY_PACKAGE)));
      } else if (procedure.target == Target::Standalone && procedure.state != runtime::CallState::Missing) {
        OZ (ObPLDependencyUtil::add_dependency_object_impl(context.ast_.get_dependency_table(),
            ObSchemaObjVersion(procedure.id, procedure.version, DEPENDENCY_PROCEDURE)));
      }
      if (procedure.state == runtime::CallState::Resolved) {
        OZ (prepare_resolved_call(context, procedure, outputs, bindings, row_fields, call));
      } else {
        CK (bindings.empty() && outputs.types_.empty());
        call.deferred_error_ = procedure.state == runtime::CallState::Missing
            ? OB_ERR_SP_DOES_NOT_EXIST : OB_ERR_SP_WRONG_ARG_NUM;
        context.ast_.set_has_incomplete_rt_dep_error(true);
        if (!context.ast_.is_reads_sql_data() && !context.ast_.is_modifies_sql_data()) {
          context.ast_.set_contains_sql();
        }
      }
      OX (commands.push_back({std::move(call), std::move(bindings)}));
      continue;
    }
    if (command.setting.scope != runtime::SettingScope::None) {
      const auto &setting = command.setting;
      const ObString name(setting.name.size(), reinterpret_cast<const char *>(setting.name.data()));
      const bool user = setting.scope == runtime::SettingScope::User;
      if (command.op == Op::SetUserVariableFromQuery) {
        CK (user && !name.empty() && !setting.is_default && command.outputs.empty());
        const ObString text(command.sql.size(), reinterpret_cast<const char *>(command.sql.data()));
        NativeDynamicSql request{};
        OZ (prepare_user_variable_query(context, text, name, request));
        OX (commands.push_back({std::move(request), std::move(bindings)}));
        if (OB_FAIL(ret)) {
          record_pl_error_location(context.session_, pl_source_location(context.source_, command.source_offset),
                                   context.ast_.get_db_name(), context.ast_.get_package_name(), context.ast_.get_name());
        }
        continue;
      }
      const auto scope = user ? ObSetVar::SET_SCOPE_NEXT_TRANS
          : setting.scope == runtime::SettingScope::Global ? ObSetVar::SET_SCOPE_GLOBAL : ObSetVar::SET_SCOPE_SESSION;
      const bool query = command.op == Op::SetSystemVariableFromQuery;
      const bool scalar_expression = command.op == Op::SetVariableFromScalar;
      CK (!name.empty() && command.outputs.empty());
      CK (!query || !user);
      CK (query || scalar_expression ? !setting.is_default
                                     : command.op == Op::Sql && command.inputs.size() == (setting.is_default ? 0 : 1));
      if (OB_SUCC(ret) && !user && 0 == name.case_compare("autocommit")) {
        context.ast_.set_has_set_autocommit_stmt();
      }
      NativeVariableTarget target{{}, scope};
      OZ (ob_write_string(context.allocator_, name, target.name_));
      std::optional<NativeSqlScalar> scalar;
      if (OB_SUCC(ret) && (query || scalar_expression)) {
        const ObString text(command.sql.size(), reinterpret_cast<const char *>(command.sql.data()));
        ObRawExpr *expression = nullptr;
        if (query) {
          // SET lets SPI convert the value. PL's untyped query result is VARCHAR.
          OZ (prepare_scalar_query(context, text, bindings, 0, bindings.size(),
                                   nullptr, false, expression));
          if (OB_FAIL(ret)) {
            record_pl_error_location(context.session_, pl_source_location(context.source_, command.source_offset),
                                     context.ast_.get_db_name(), context.ast_.get_package_name(), context.ast_.get_name());
          }
        } else {
          OZ (prepare_sql_scalar(context, text, bindings, 0, bindings.size(), command.source_offset,
                                false, expression, nullptr, true, StoredFunctions::Allowed));
        }
        if (OB_SUCC(ret)) {
          scalar.emplace(NativeSqlScalar{context.ast_.get_expr_count(), {}, true, bindings.size()});
          for (size_t slot = 0; slot < bindings.size(); ++slot) {
            scalar->input_slots_.push_back(slot);
          }
          OX (context.ast_.set_external_state());
          OZ (context.ast_.add_expr(expression));
        }
      }
      if (OB_SUCC(ret)) {
        commands.push_back({NativeSessionAssignment{target, setting.is_default, std::move(scalar),
                                                    setting.decimal_arithmetic}, std::move(bindings)});
      }
      continue;
    }
    const bool opens_cursor = command.op == Op::CursorOpen;
    const ObString text(command.sql.size(), reinterpret_cast<const char *>(command.sql.data()));
    NativeSql sql{{}, {}, stmt::T_NONE, false, std::move(outputs), {}, {}, false};
    OZ (ob_write_string(context.allocator_, text, sql.text_));
    OZ (ObSPIService::prepare_bound_sql(context.allocator_, context.session_, *context.runtime_,
                                       sql.text_, sql.prepared_text_, sql.kind_, sql.for_update_));
    if (!command.user_outputs.empty()) {
      CK (!opens_cursor && sql.kind_ == stmt::T_SELECT);
      OX (sql.session_outputs_.resize(sql.outputs_.types_.size() + command.user_outputs.size()));
      for (const auto &target : command.user_outputs) {
        if (OB_FAIL(ret)) {
          break;
        }
        const ObString name(target.name.size(), reinterpret_cast<const char *>(target.name.data()));
        CK (!name.empty() && target.column <= sql.outputs_.types_.size());
        ObRawExpr *expression = nullptr;
        const int64_t expression_index = context.ast_.get_expr_count();
        OZ (ObRawExprUtils::build_get_user_var(context.ast_.get_expr_factory(), name, expression, &context.session_));
        ObDataType type;
        OZ (ObRawExprUtils::extract_real_result_type(*expression, context.session_, type));
        OZ (context.ast_.add_expr(expression));
        if (OB_SUCC(ret)) {
          sql.outputs_.types_.insert(sql.outputs_.types_.begin() + target.column, type);
          sql.outputs_.enum_labels_.insert(sql.outputs_.enum_labels_.begin() + target.column, nullptr);
          sql.session_outputs_[target.column] = {expression_index, false, ObPLIntegerRange().range_};
        }
      }
      OX (context.ast_.set_external_state());
    }
    const bool controls_transaction = ObStmt::is_tcl_stmt(sql.kind_);
    const bool modifies_data = ObStmt::is_dml_write_stmt(sql.kind_)
        || controls_transaction || ObStmt::is_savepoint_stmt(sql.kind_);
    const bool uses_prepared_statement =
        sql.kind_ == stmt::T_PREPARE || sql.kind_ == stmt::T_EXECUTE || sql.kind_ == stmt::T_DEALLOCATE;
    if (OB_SUCC(ret) && uses_prepared_statement) {
      if (context.ast_.is_function() || context.session_.is_for_trigger_package()) {
        ret = OB_ER_STMT_NOT_ALLOWED_IN_SF_OR_TRG;
        LOG_USER_ERROR(OB_ER_STMT_NOT_ALLOWED_IN_SF_OR_TRG, "Dynamic SQL");
      } else {
        context.ast_.set_contain_dynamic_sql();
      }
    }
    const bool returns_result_set = sql.kind_ == stmt::T_SELECT
        || sql.kind_ == stmt::T_EXPLAIN || ObStmt::is_show_stmt(sql.kind_);
    if (OB_SUCC(ret) && returns_result_set && sql.outputs_.types_.empty() && !opens_cursor) {
      const bool in_trigger = context.session_.is_for_trigger_package();
      if (context.ast_.is_function() || in_trigger) {
        ret = OB_ER_SP_NO_RETSET;
        LOG_USER_ERROR(OB_ER_SP_NO_RETSET, in_trigger ? "trigger" : "function");
      } else {
        context.ast_.set_multi_results();
      }
    }
    if (OB_SUCC(ret) && sql.kind_ == stmt::T_DIAGNOSTICS) {
      CK (!opens_cursor && command.outputs.empty() && command.diagnostic_slots.size() == command.inputs.size());
      if (OB_SUCC(ret)) {
        sql.diagnostic_slots_.assign(command.diagnostic_slots.begin(), command.diagnostic_slots.end());
        sql.stacked_diagnostics_ = command.stacked_diagnostics;
      }
    } else {
      CK (sql.kind_ == stmt::T_SELECT
          || (!opens_cursor && sql.outputs_.types_.empty()
              && (modifies_data || uses_prepared_statement || returns_result_set)));
    }
    if (OB_SUCC(ret) && controls_transaction) {
      if (context.ast_.is_function() || context.session_.is_for_trigger_package()) {
        ret = OB_ER_COMMIT_NOT_ALLOWED_IN_SF_OR_TRG;
        LOG_USER_ERROR(OB_ER_COMMIT_NOT_ALLOWED_IN_SF_OR_TRG);
      } else {
        context.ast_.set_has_commit_or_rollback();
      }
    }
    ParsedSql parsed;
    OZ (parser.parse_pl_sql(sql.text_, parsed));
    CK (OB_NOT_NULL(parsed.statement()));
    ObSEArray<share::schema::ObSchemaObjVersion, 4> dependencies;
    OZ (ObSPIService::collect_bound_sql_dependencies(*parsed.statement(), context.allocator_,
          context.session_, context.schema_guard_, dependencies));
    bool has_table = false;
    for (int64_t i = 0; OB_SUCC(ret) && i < dependencies.count(); ++i) {
      const auto &dependency = dependencies.at(i);
      if (dependency.is_base_table()) {
        has_table = true;
      } else {
        OZ (ObPLDependencyUtil::add_dependency_object_impl(context.ast_.get_dependency_table(), dependency));
      }
    }
    if (OB_SUCC(ret)) {
      if (route_sql != nullptr && has_table && command.route_position < route_position) {
        if (command.route_sql.empty()) {
          routing_query = sql.text_;
        } else {
          const ObString catalog_text(command.route_sql.size(),
              reinterpret_cast<const char *>(command.route_sql.data()));
          OZ (ob_write_string(context.allocator_, catalog_text, routing_query));
        }
        OX (route_position = command.route_position);
      }
      if (modifies_data || sql.for_update_) {
        context.ast_.set_modifies_sql_data();
      } else if (!context.ast_.is_modifies_sql_data()) {
        if (has_table || opens_cursor) {
          context.ast_.set_reads_sql_data();
        } else if (!context.ast_.is_reads_sql_data()) {
          context.ast_.set_contains_sql();
        }
      }
      if (opens_cursor) {
        commands.push_back({NativeCursor{command.cursor, Op::CursorOpen, sql.text_, sql.prepared_text_,
                            sql.for_update_, false, {}}, std::move(bindings)});
      } else {
        commands.push_back({std::move(sql), std::move(bindings)});
      }
    }
  }
  if (OB_SUCC(ret) && route_sql != nullptr && route_sql->empty()) {
    *route_sql = routing_query;
  }
  return ret;
}

static int compile_anonymous_body(const ParsedSql &syntax, const NativeSqlPrepareContext &context,
                                  std::optional<runtime::BodyCompilation> &compilation)
{
  std::vector<runtime::RoutineParameter> parameters;
  const auto &ast = context.ast_;
  parameters.reserve(ast.get_arg_count());
  for (int64_t i = 0; i < ast.get_arg_count(); ++i) {
    const auto *symbol = ast.get_symbol_table().get_symbol(i);
    const auto *data_type = symbol == nullptr ? nullptr : symbol->get_type().get_data_type();
    if (data_type == nullptr || symbol->get_type().is_pl_integer_type()) {
      return OB_SUCCESS;
    }
    ObDataType input_type = *data_type;
    if (input_type.get_meta_type().is_varchar() && input_type.get_length() < 0) {
      // Anonymous VARCHAR parameters do not have a declared character limit.
      input_type.set_length(0);
    }
    auto type = to_routine_value_type(input_type);
    if (!has_routine_value_type(type)) {
      return OB_SUCCESS;
    }
    parameters.push_back({{}, std::move(type), false, 0});
  }
  const auto no_result = to_routine_value_type(ObDataType{});
  return compile_body(*syntax.statement(), context, {parameters.data(), parameters.size()}, no_result, true, compilation);
}

static int install_compiled_body(NativeSqlPrepareContext &context, runtime::BodyCompilation &compilation,
                                 ObString &route_sql, std::vector<NativeRowField> row_fields)
{
  int ret = OB_SUCCESS;
  std::vector<NativeCommand> commands;
  OZ (prepare_routine_sql(context, compilation.sql_commands, commands, &route_sql, row_fields));
  if (OB_SUCC(ret)) {
    auto *native = OB_NEWx(NativeRoutine, (&context.allocator_), std::move(compilation.program),
        std::move(compilation.outputs), std::move(commands), std::move(row_fields),
        compilation.has_handlers, context.ast_.get_expr_count() != 0, compilation.cursor_slots);
    CK (OB_NOT_NULL(native));
    OX (context.ast_.set_native_body(native));
    OX (context.ast_.set_is_all_sql_stmt(false));
    if (compilation.has_return) {
      context.ast_.set_return();
    }
    if (compilation.has_signal && !context.ast_.is_reads_sql_data() && !context.ast_.is_modifies_sql_data()) {
      context.ast_.set_contains_sql();
    }
  }
  return ret;
}

struct NativeParameterDefault
{
  ObPLRoutineParam *parameter_;
  ObString inherited_;
  ObRawExpr *expression_;
  int64_t slot_;
};

static int parse_package_default(ObIAllocator &allocator, const ObDataTypeCastParams &dtc_params,
                                 ObString text, ParsedSql &parsed)
{
  int ret = OB_SUCCESS;
  OZ (ObSQLUtils::convert_sql_text_from_schema_for_resolve(allocator, dtc_params, text));
  OZ (ObRawExprUtils::parse_default_expr_from_str(text, allocator, parsed));
  CK (OB_NOT_NULL(parsed.statement()));
  return ret;
}

static bool can_prepare_function_default(const NativeSqlPrepareContext &context, const ParsedSql &parsed,
                                         const ObDataType &assignment_type, size_t expected_external_functions,
                                         bool repeated_default)
{
  ObArenaAllocator allocator("PLDefaultType");
  ObPLFunctionAST ast(allocator);
  ast.set_db_name(context.ast_.get_db_name());
  NativeSqlPrepareContext probe{allocator, context.session_, context.schema_guard_, context.runtime_, ast, {},
                                context.package_body_, context.package_spec_};
  ObRawExpr *expression = nullptr;
  ObWarningBufferIgnoreScope discard_probe_diagnostics;
  int ret = prepare_sql_scalar(probe, parsed, {}, 0, 0, 0, false, expression, &assignment_type,
                               false, StoredFunctions::ExternalDefault, false, expected_external_functions);
  if (OB_SUCC(ret) && repeated_default) {
    ObRawExpr *duplicate = nullptr;
    OZ (prepare_sql_scalar(probe, parsed, {}, 0, 0, 0, false, duplicate, &assignment_type,
                           false, StoredFunctions::ExternalDefault, false, expected_external_functions));
    ObExprEqualCheckContext equality;
    equality.need_check_deterministic_ = false;
    OV (expression->same_as(*duplicate, &equality), OB_NOT_SUPPORTED);
  }
  return OB_SUCC(ret);
}

static int prepare_package_defaults(NativeSqlPrepareContext &context, const ObPLRoutineInfo &routine,
                                    const ObPLRoutineInfo *header, std::vector<NativeParameterDefault> &defaults,
                                    bool &supported)
{
  int ret = OB_SUCCESS;
  const auto &params = routine.get_params();
  supported = header == nullptr || header->get_params().count() == params.count();
  for (int64_t slot = 0; OB_SUCC(ret) && supported && slot < params.count(); ++slot) {
    auto *parameter = params.at(slot);
    const auto *declaration = header == nullptr ? nullptr : header->get_params().at(slot);
    CK (OB_NOT_NULL(parameter));
    CK (header == nullptr || OB_NOT_NULL(declaration));
    if (OB_FAIL(ret)) {
      break;
    }
    const auto &body_default = parameter->get_default_value();
    const auto &effective = declaration == nullptr ? body_default : declaration->get_default_value();
    if (effective.empty()) {
      supported = body_default.empty();
    } else {
      const auto *type = parameter->get_type().get_data_type();
      supported = type != nullptr && parameter->is_in_param() && !parameter->get_type().is_not_null();
      if (supported) {
        ParsedSql parsed;
        const auto dtc_params = context.session_.get_dtc_params();
        ObIArray<ObString> *labels = nullptr;
        OZ (parameter->get_type().get_type_info(labels));
        const auto target = to_routine_value_type(*type, labels);
        OZ (parse_package_default(context.allocator_, dtc_params, effective, parsed));
        if (OB_SUCC(ret)) {
          auto compiled = runtime::compile_parameter_default(
              *parsed.statement(), target, native_text_kind(dtc_params.connection_collation_), context);
          using Kind = runtime::ParameterDefaultKind;
          const bool stored_function = compiled.kind == Kind::StoredFunctionExpression;
          const bool repeated_default = declaration != nullptr && !body_default.empty();
          // Distinct function spellings and variable reads require the legacy
          // comparison of the individually resolved declarations.
          supported = compiled.kind != Kind::Unsupported
              && (!repeated_default || (!compiled.reads_variables && (!stored_function || body_default == effective)));
          if (supported && !body_default.empty() && body_default != effective) {
            ParsedSql body;
            OZ (parse_package_default(context.allocator_, dtc_params, body_default, body));
            OX (supported = runtime::equivalent_parameter_defaults(
                *parsed.statement(), *body.statement(), target, native_text_kind(dtc_params.connection_collation_)));
          }
          ObRawExpr *raw_expression = nullptr;
          if (supported && stored_function) {
            supported = can_prepare_function_default(context, parsed, *type, compiled.stored_function_count,
                                                     repeated_default);
          }
          if (supported && compiled.kind != Kind::Constant) {
            const auto functions = stored_function ? StoredFunctions::ExternalDefault : StoredFunctions::Disallowed;
            OZ (prepare_sql_scalar(context, parsed, {}, 0, 0, 0, false, raw_expression,
                                   type, false, functions, false, compiled.stored_function_count));
          } else if (supported && compiled.kind == Kind::Constant) {
            ObObj value;
            ObConstRawExpr *expression = nullptr;
            OZ (write_scalar(compiled.value, type->get_meta_type(), type->get_accuracy(), context.allocator_, value));
            const auto kind = compiled.value.kind;
            if (kind == runtime::ScalarKind::DateTime || kind == runtime::ScalarKind::CalendarDateTime
                || kind == runtime::ScalarKind::Time) {
              OX (value.set_scale(type->get_scale()));
            }
            OZ (context.ast_.get_expr_factory().create_raw_expr(
                static_cast<ObItemType>(value.get_meta().get_type()), expression));
            CK (OB_NOT_NULL(expression));
            OX (expression->set_value(value));
            const auto statement = context.session_.get_stmt_type();
            context.session_.set_stmt_type(stmt::T_NONE);
            OZ (expression->formalize(&context.session_));
            context.session_.set_stmt_type(statement);
            raw_expression = expression;
            OZ (ObRawExprUtils::set_call_in_pl(raw_expression));
          }
          if (supported) {
            OX (defaults.push_back({parameter, body_default.empty() ? effective : ObString(), raw_expression, slot}));
          }
        }
      }
    }
  }
  return ret;
}

int compile_package_routine_body(const peg::Node &syntax, NativeSqlPrepareContext &context,
                                 const ObPLRoutineInfo &routine, ObString &route_sql,
                                 const ObPLRoutineInfo *header, bool *tried_before_resolver)
{
  std::vector<runtime::RoutineParameter> parameters;
  parameters.reserve(routine.get_params().count());
  for (int64_t index = 0; index < routine.get_params().count(); ++index) {
    const auto *parameter = routine.get_params().at(index);
    if (parameter == nullptr || parameter->get_type().is_pl_integer_type() || parameter->get_type().is_not_null()) {
      return OB_SUCCESS;
    }
    const uint64_t record_table_id = package_record_parameter_table(*parameter);
    const auto *data_type = parameter->get_type().get_data_type();
    if (record_table_id == 0 && data_type == nullptr) {
      return OB_SUCCESS;
    }
    ObIArray<ObString> *labels = nullptr;
    if (record_table_id == 0 && data_type->get_meta_type().is_enum_or_set()) {
      if (const int status = parameter->get_type().get_type_info(labels); status != OB_SUCCESS) {
        return status;
      }
    }
    auto type = record_table_id != 0 ? to_routine_value_type(ObDataType{})
                                   : to_routine_value_type(*data_type, labels);
    if (record_table_id == 0 && !has_routine_value_type(type)) {
      return OB_SUCCESS;
    }
    parameters.push_back({copy_identifier(parameter->get_name()), std::move(type),
                          !parameter->is_in_param(), record_table_id});
  }
  auto result_type = to_routine_value_type(ObDataType{});
  if (routine.is_function()) {
    const auto &result = context.ast_.get_ret_type();
    const auto *data_type = result.get_data_type();
    if (data_type == nullptr || result.is_pl_integer_type() || result.is_not_null()) {
      return OB_SUCCESS;
    }
    ObIArray<ObString> *labels = nullptr;
    if (data_type->get_meta_type().is_enum_or_set()) {
      if (const int status = result.get_type_info(labels); status != OB_SUCCESS) {
        return status;
      }
    }
    result_type = to_routine_value_type(*data_type, labels);
    if (!has_routine_value_type(result_type)) {
      return OB_SUCCESS;
    }
  }
  int ret = OB_SUCCESS;
  std::vector<NativeParameterDefault> defaults;
  if (tried_before_resolver != nullptr) {
    OZ (prepare_package_defaults(context, routine, header, defaults, *tried_before_resolver));
    if (OB_SUCC(ret) && !*tried_before_resolver) {
      return OB_SUCCESS;
    }
  }
  // Local signature lookup must see inherited defaults during body binding.
  for (auto &entry : defaults) {
    if (OB_SUCC(ret) && !entry.inherited_.empty()) {
      entry.parameter_->set_default_value(entry.inherited_);
    }
  }
  std::optional<runtime::BodyCompilation> compilation;
  OZ (compile_body(syntax, context, {parameters.data(), parameters.size()}, result_type, false, compilation));
  if (OB_SUCC(ret) && compilation.has_value()
      && compilation->first_use_error == runtime::FirstUseError::None
      && (!routine.is_function() || compilation->has_return)) {
    for (const auto &entry : defaults) {
      const auto *variable = context.ast_.get_symbol_table().get_symbol(entry.slot_);
      CK (OB_NOT_NULL(variable));
      OZ (context.ast_.add_expr(entry.expression_));
      OX (const_cast<ObPLVar *>(variable)->set_default(context.ast_.get_expr_count() - 1));
    }
    OZ (install_compiled_body(context, *compilation, route_sql, {}));
  }
  if (!context.ast_.has_native_body()) {
    for (auto &entry : defaults) {
      if (!entry.inherited_.empty()) {
        entry.parameter_->get_default_value().reset();
      }
    }
  }
  return ret;
}

int compile_trigger_body(const peg::Node &syntax, NativeSqlPrepareContext &context,
                         const ObRecordType *old_row, const ObRecordType *new_row,
                         bool writable_new, ObString &route_sql)
{
  int ret = OB_SUCCESS;
  std::vector<runtime::TriggerField> declarations;
  std::vector<NativeRowField> fields;
  context.trigger_rows_[0] = old_row;
  context.trigger_rows_[1] = new_row;
  const auto &rows = context.trigger_rows_;
  for (int64_t row = 0; row < 2; ++row) {
    if (rows[row] == nullptr) {
      continue;
    }
    const auto &record = *rows[row];
    for (int64_t member = 0; member < record.get_record_member_count(); ++member) {
      const auto *name = record.get_record_member_name(member);
      const auto *field = record.get_record_member_type(member);
      const auto *data_type = field == nullptr ? nullptr : field->get_data_type();
      if (name == nullptr || data_type == nullptr || field->is_pl_integer_type()) {
        continue;
      }
      const auto type = to_routine_type(*data_type);
      if (type.kind != RoutineTypeKind::Absent) {
        const bool writable = row == 1 && writable_new && !field->is_not_null()
            && !data_type->get_meta_type().is_lob() && !data_type->get_meta_type().is_lob_storage();
        const auto kind = row == 0 ? runtime::TriggerRow::Old : runtime::TriggerRow::New;
        declarations.push_back({kind, copy_identifier(*name), type, writable});
        fields.push_back({row, member, *data_type, false});
      }
    }
  }
  std::optional<runtime::BodyCompilation> compilation;
  const auto no_result = to_routine_value_type(ObDataType{});
  const size_t row_start = context.ast_.get_arg_count() + TRIGGER_TEMPORARIES;
  OZ (compile_body(syntax, context, {}, no_result, false, compilation,
                   {declarations.data(), declarations.size()}, row_start));
  if (OB_SUCC(ret) && compilation.has_value()
      && compilation->first_use_error == runtime::FirstUseError::None) {
    std::vector<NativeRowField> bound_fields;
    for (const auto &field : compilation->trigger_fields) {
      auto bound = fields.at(field.field);
      bound.written_ = field.written;
      bound_fields.push_back(bound);
    }
    OZ (install_compiled_body(context, *compilation, route_sql, std::move(bound_fields)));
  }
  return ret;
}

int ObPLFunction::compile_native_body(const share::schema::ObRoutineInfo *routine, const ParsedSql &syntax,
                                      NativeSqlPrepareContext &context, bool &handled, int &first_use_error)
{
  std::optional<runtime::BodyCompilation> compilation;
  const int result = routine == nullptr
      ? compile_anonymous_body(syntax, context, compilation)
      : compile_routine_body(*routine, syntax, context, compilation);
  handled = compilation.has_value();
  if (result != OB_SUCCESS || !handled) {
    return result;
  }
  if (native_routine_ != nullptr) {
    return OB_INIT_TWICE;
  }
  std::vector<NativeCommand> commands;
  if (const int error = prepare_routine_sql(context, compilation->sql_commands, commands); error != OB_SUCCESS) {
    return error;
  }
  if (compilation->first_use_error == runtime::FirstUseError::UnsupportedStatement) {
    first_use_error = OB_NOT_SUPPORTED;
    return OB_SUCCESS;
  }
  native_routine_ = OB_NEWx(NativeRoutine, (&get_allocator()), std::move(compilation->program),
      std::move(compilation->outputs), std::move(commands), std::vector<NativeRowField>(),
      compilation->has_handlers, context.ast_.get_expr_count() != 0, compilation->cursor_slots);
  return native_routine_ == nullptr ? OB_ALLOCATE_MEMORY_FAILED : OB_SUCCESS;
}

int ObPLFunction::prepare_routine(ObPLFunctionAST &ast, const ObSQLSessionInfo &session)
{
  if (native_routine_ != nullptr) {
    return OB_INIT_TWICE;
  }
  native_routine_ = ast.has_native_body() ? ast.take_native_body()
      : prepare_native_routine(*this, ast.get_body(), session);
  LOG_TRACE("prepared native PL routine", "routine", get_function_name(), "proc_type", get_proc_type(),
      "prepared", native_routine_ != nullptr);
  return native_routine_ == nullptr ? OB_NOT_SUPPORTED : OB_SUCCESS;
}

bool ObPLFunction::needs_sql_expression_context() const
{
  return native_routine_ == nullptr || native_routine_->uses_sql_expressions_;
}

ObObjParam *ObPLExecState::variable_slot(int64_t index)
{
  if (index < 0) {
    return nullptr;
  }
  if (diagnostic_bindings_ != nullptr) {
    const int64_t position = diagnostic_bindings_->slot_position(static_cast<size_t>(index));
    return position == OB_INVALID_INDEX ? nullptr : &diagnostic_bindings_->values_.at(position);
  }
  return ctx_.params_ == nullptr || index >= ctx_.params_->count() ? nullptr : &ctx_.params_->at(index);
}

const ObObjMeta *ObPLExecState::diagnostic_variable_meta(int64_t index) const
{
  if (index < 0) {
    return nullptr;
  }
  if (diagnostic_bindings_ != nullptr) {
    const int64_t position = diagnostic_bindings_->slot_position(static_cast<size_t>(index));
    return position == OB_INVALID_INDEX ? nullptr : &diagnostic_bindings_->original_.at(position).get_param_meta();
  }
  const auto &variables = func_.get_variables();
  const auto *type = index < variables.count() ? variables.at(index).get_data_type() : nullptr;
  return type == nullptr ? nullptr : &type->get_meta_type();
}

ObIAllocator *ObPLExecState::variable_allocator()
{
  return diagnostic_bindings_ == nullptr ? get_allocator() : &diagnostic_bindings_->allocator_;
}

const StackedDiagnostic *ObPLExecState::stacked_diagnostic() const
{
  return diagnostic_bindings_ == nullptr ? nullptr : diagnostic_bindings_->stacked_;
}

int ObPLExecState::execute_native_sql(const NativeSql &sql, const ParamStore &bindings,
                                      ObIAllocator &request_allocator, ParamStore &outputs,
                                      const StackedDiagnostic *stacked)
{
  auto execute = [&]() {
    return ObSPIService::execute_bound_sql(ctx_, sql.text_, sql.prepared_text_, sql.kind_,
        sql.for_update_, bindings, sql.outputs_.types_.data(), static_cast<int64_t>(sql.outputs_.types_.size()),
        sql.outputs_.enum_labels_.data(), sql.session_outputs_.empty() ? nullptr : sql.session_outputs_.data(), outputs);
  };
  if (sql.diagnostic_slots_.empty() && stacked == nullptr) {
    return execute();
  }
  int ret = OB_SUCCESS;
  ParamStore projected{ObWrapperAllocator(request_allocator)};
  CK (sql.diagnostic_slots_.size() == static_cast<size_t>(bindings.count()));
  // A diagnostic assignment can update a slot that is also a prepared SQL bind.
  for (int64_t index = 0; OB_SUCC(ret) && index < bindings.count(); ++index) {
    ObObjParam value;
    OZ (deep_copy_objparam(request_allocator, bindings.at(index), value));
    if (OB_SUCC(ret) && value.is_null() && value.get_param_meta().is_number()) {
      // The diagnostics executor copies the destination's display scale.
      value.ObObj::set_scale(value.get_accuracy().get_scale());
    }
    OZ (projected.push_back(value));
  }
  if (OB_SUCC(ret)) {
    DiagnosticBindings view{sql.diagnostic_slots_, bindings, projected, request_allocator, stacked};
    auto *previous = diagnostic_bindings_;
    diagnostic_bindings_ = &view;
    DEFER(diagnostic_bindings_ = previous);
    ret = execute();
    for (int64_t index = 0; OB_SUCC(ret) && index < projected.count(); ++index) {
      // Every occurrence of a local refers to its first projected cell.
      const int64_t position = view.slot_position(sql.diagnostic_slots_[index]);
      OZ (outputs.push_back(projected.at(position)));
    }
  }
  return ret;
}

runtime::Runtime &ObPLContext::native_runtime()
{
  if (native_runtime_ == nullptr) {
    native_runtime_ = runtime::new_runtime().into_raw();
  }
  return *native_runtime_;
}

int ObPLContext::inc_and_check_depth(int64_t package_id, int64_t routine_id, bool is_function)
{
  int ret = OB_SUCCESS;
  auto *root = is_top_stack() ? this : get_stack_pl_ctx();
  CK (OB_NOT_NULL(root));
  if (OB_SUCC(ret)) {
    const int64_t limit = is_function ? 0 : root->max_recursion_depth_;
    if (runtime::admit_call(root->native_runtime(), package_id, routine_id, limit)) {
      inc_recursion_depth_ = true;
    } else if (is_function) {
      ret = OB_ER_SP_NO_RECURSION;
      LOG_USER_ERROR(OB_ER_SP_NO_RECURSION);
    } else {
      ret = OB_ER_SP_RECURSION_LIMIT;
      LOG_USER_ERROR(OB_ER_SP_RECURSION_LIMIT, limit);
    }
  }
  return ret;
}

void ObPLContext::dec_and_check_depth(int64_t package_id, int64_t routine_id, int &ret)
{
  if (inc_recursion_depth_) {
    auto *root = is_top_stack() ? this : get_stack_pl_ctx();
    if (root == nullptr || !runtime::release_call(root->native_runtime(), package_id, routine_id)) {
      LOG_WARN("failed to release the routine admission", K(package_id), K(routine_id));
      ret = COVER_SUCC(OB_ERR_UNEXPECTED);
    }
    inc_recursion_depth_ = false;
  }
}

void ObPLContext::reset_native_runtime()
{
  auto owner = rust::Box<runtime::Runtime>::from_raw(native_runtime_);
  native_runtime_ = nullptr;
}

int ObPLExecState::execute()
{
  int ret = OB_SUCCESS;
  const NativeRoutine *routine = get_function().get_native_routine();
  ObPLExecCtx &ctx = get_exec_ctx();
  const int64_t declared_slots = get_function().get_variables().count();
  if (routine == nullptr || ctx.params_ == nullptr
      || ctx.params_->count() < get_function().get_arg_count()
      || ctx.params_->count() > declared_slots) {
    return OB_ERR_UNEXPECTED;
  }

  rust::Vec<runtime::Scalar> inputs;
  ObArenaAllocator lob_inputs("PlLobInput", OB_MALLOC_NORMAL_BLOCK_SIZE);
  for (int64_t slot = 0; slot < ctx.params_->count(); ++slot) {
    runtime::Scalar value{};
    if (is_host_record_argument(get_function(), slot)) {
      value.kind = runtime::ScalarKind::Null;
    } else {
      const int code = read_runtime_scalar(ctx, lob_inputs, ctx.params_->at(slot), value);
      if (code != OB_SUCCESS) {
        return code;
      }
    }
    inputs.push_back(std::move(value));
  }
  rust::Vec<runtime::Scalar> row_fields;
  for (const auto &field : routine->row_fields_) {
    const auto *record = trigger_row(ctx, field);
    ObObj object;
    runtime::Scalar value{};
    if (record == nullptr || record->get_element(field.member_, object) != OB_SUCCESS) {
      return OB_ERR_UNEXPECTED;
    }
    const int code = read_runtime_scalar(ctx, lob_inputs, object, value);
    if (code != OB_SUCCESS) {
      return code;
    }
    row_fields.push_back(std::move(value));
  }
  lob_inputs.reset();

  ObPLContext *session_pl = ctx.exec_ctx_->get_my_session()->get_pl_context();
  if (session_pl == nullptr) {
    return OB_ERR_UNEXPECTED;
  }
  auto &executor = session_pl->native_runtime();
  const uint64_t frame = runtime::enter(executor, *routine->program_, std::move(inputs),
      static_cast<size_t>(declared_slots) + TRIGGER_TEMPORARIES, std::move(row_fields));
  if (frame == 0) {
    return OB_ERR_UNEXPECTED;
  }
  const FrameGuard frame_guard{executor, frame};
  CursorResources cursors(ctx, routine->cursor_slots_);
  ObSEArray<ObObjMeta, 4> interface_outputs;

  using Kind = runtime::StepKind;
  constexpr size_t STEP_BUDGET = 10000;
  const auto step = [&] {
    const auto *zone = ctx.exec_ctx_->get_my_session()->get_timezone_info();
    const auto *plan = ctx.exec_ctx_->get_physical_plan_ctx();
    const int64_t statement_timestamp = plan == nullptr ? 0 : plan->get_cur_time().get_datetime();
    return zone == nullptr
        ? runtime::step(executor, frame, STEP_BUDGET, statement_timestamp)
        : runtime::step_with_time_zone(executor, frame, STEP_BUDGET, statement_timestamp, *zone);
  };
  ret = ObSPIService::spi_check_early_exit(&ctx);
  auto result = ret == OB_SUCCESS ? step()
                                  : runtime::cancel(executor, frame);
  size_t sql_requests = 0;
  size_t session_reads = 0;
  while (ret == OB_SUCCESS && (result.kind == Kind::CheckStatus || result.kind == Kind::Sql
      || result.kind == Kind::OrderedCall
      || result.kind == Kind::HandlerBoundary || result.kind == Kind::HandlerExited
      || result.kind == Kind::Warning || result.kind == Kind::ClearDiagnostics
      || result.kind == Kind::WarningConsumed)) {
    if (result.kind == Kind::HandlerBoundary) {
      auto *buffer = ob_get_tsi_warning_buffer();
      const uint32_t count = buffer == nullptr ? 0 : buffer->get_readable_warning_count();
      const auto caught = runtime::capture_handler_warning_count(executor, frame, count);
      if (caught.count == 0) {
        ret = OB_ERR_UNEXPECTED;
        break;
      }
      if (buffer != nullptr) {
        publish_caught_condition(*buffer, caught.condition);
      }
      result = step();
    } else if (result.kind == Kind::HandlerExited) {
      ctx.exec_ctx_->get_my_session()->set_show_warnings_buf(OB_SUCCESS);
      result = step();
    } else if (result.kind == Kind::ClearDiagnostics) {
      ob_reset_tsi_warning_buffer();
      result = step();
    } else if (result.kind == Kind::WarningConsumed) {
      consume_warning();
      ctx.exec_ctx_->get_my_session()->set_show_warnings_buf(OB_SUCCESS);
      result = step();
    } else if (result.kind == Kind::Warning) {
      publish_signal(*ctx.exec_ctx_->get_my_session(), result.condition, true);
      if (routine->has_handlers_) {
        runtime::prune_warnings(executor, frame, warning_window());
      }
      result = step();
    } else if (result.kind == Kind::CheckStatus) {
      ret = ObSPIService::spi_check_early_exit(&ctx);
      result = ret == OB_SUCCESS ? step()
                                 : runtime::cancel(executor, frame);
    } else if (result.command >= routine->commands_.size()) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      const NativeCommand &command = routine->commands_[result.command];
      const bool ordered = result.kind == Kind::OrderedCall;
      const auto *call = std::get_if<NativeCall>(&command.operation_);
      if ((ordered && (call == nullptr || (call->host_inputs_.empty() && call->expression_inputs_.empty())))
          || (!ordered && result.values.size() != command.bind_types_.size())) {
        ret = OB_ERR_UNEXPECTED;
        break;
      }
      ObArenaAllocator bind_allocator("PlSqlBind", OB_MALLOC_NORMAL_BLOCK_SIZE);
      ParamStore bindings{ObWrapperAllocator(bind_allocator)};
      const auto *setting = std::get_if<NativeSessionAssignment>(&command.operation_);
      const WarningSnapshot ordered_warnings(ordered && routine->has_handlers_);
      size_t next_host_input = 0;
      size_t next_expression_input = 0;
      int binding_error = OB_SUCCESS;
      const auto evaluate_argument = [&](size_t index) {
        const auto *zone = ctx.exec_ctx_->get_my_session()->get_timezone_info();
        const auto *plan = ctx.exec_ctx_->get_physical_plan_ctx();
        const int64_t timestamp = plan == nullptr ? 0 : plan->get_cur_time().get_datetime();
        return zone == nullptr
            ? runtime::evaluate_call_argument(executor, frame, result.ordinal, index, timestamp)
            : runtime::evaluate_call_argument_with_time_zone(executor, frame, result.ordinal, index, timestamp, *zone);
      };
      const auto marshal_argument = [&](size_t index, const runtime::Scalar &value, ObObjParam &binding) {
        int ret = OB_SUCCESS;
        const auto meta = sql_boundary_meta(command.bind_types_[index].meta_);
        OZ (write_scalar(value, meta, command.bind_types_[index].accuracy_, bind_allocator, binding));
        OX (binding.set_param_meta(is_text_kind(value.kind) ? binding.get_meta() : meta));
        OX (binding.set_accuracy(command.bind_types_[index].accuracy_));
        if (OB_SUCC(ret) && setting != nullptr && std::holds_alternative<NativeVariableTarget>(setting->target_)
            && value.kind == runtime::ScalarKind::Decimal && !value.has_decimal_display_scale) {
          if (setting->decimal_arithmetic_) {
            // The PL evaluator sends computed Numbers to SET with 32 decimal
            // places. Their calculation scale remains in the binding accuracy.
            constexpr ObScale decimal_display_scale = 32;
            binding.ObObj::set_scale(decimal_display_scale);
          } else {
            binding.set_scale(binding.get_accuracy().get_scale());
          }
        }
        if (command.bind_types_[index].read_local_) {
          OZ (normalize_local_binding(*ctx.exec_ctx_->get_my_session(), bind_allocator, binding));
        }
        OX (binding.set_need_to_check_type(true));
        return ret;
      };
      const size_t argument_count = ordered && !call->expression_inputs_.empty()
          ? call->expression_input_start_ : command.bind_types_.size();
      for (size_t index = 0; OB_SUCC(ret) && index < argument_count; ++index) {
        ObObjParam binding;
        if (!ordered) {
          OZ (marshal_argument(index, result.values[index], binding));
        } else if (next_host_input < call->host_inputs_.size()
                   && call->host_inputs_[next_host_input].argument_ == static_cast<int64_t>(index)) {
          binding_error = ObSPIService::spi_calc_expr_at_idx(
              &ctx, call->host_inputs_[next_host_input++].expression_, OB_INVALID_INDEX, &binding);
        } else if (next_expression_input < call->expression_inputs_.size()
                   && call->expression_inputs_[next_expression_input].argument_ == index) {
          const auto &operand = call->expression_inputs_[next_expression_input++];
          ParamStore operand_params{ObWrapperAllocator(bind_allocator)};
          for (size_t offset = 0; OB_SUCC(ret) && offset < operand.slots_.size(); ++offset) {
            const size_t input = operand.input_start_ + offset;
            auto argument = evaluate_argument(input);
            if (argument.kind != Kind::CallArgument) {
              result = std::move(argument);
              break;
            }
            ObObjParam parameter;
            OZ (marshal_argument(input, argument.returned, parameter));
            OZ (operand_params.push_back(parameter));
          }
          if (result.kind != Kind::OrderedCall) {
            break;
          }
          ScalarBindings inputs(ctx, *routine, operand.slots_, operand.slots_.size());
          OZ (inputs.install(operand_params));
          if (OB_SUCC(ret)) {
            binding_error = ObSPIService::spi_calc_expr_at_idx(&ctx, operand.expression_, OB_INVALID_INDEX, &binding);
          }
        } else {
          auto argument = evaluate_argument(index);
          if (argument.kind != Kind::CallArgument) {
            result = std::move(argument);
            break;
          }
          OZ (marshal_argument(index, argument.returned, binding));
        }
        if (binding_error != OB_SUCCESS) {
          break;
        }
        OZ (bindings.push_back(binding));
      }
      if (ordered && result.kind != Kind::OrderedCall) {
        continue;
      }
      if (OB_SUCC(ret)) {
        if (std::holds_alternative<NativeSessionRead>(command.operation_)) {
          ++session_reads;
        } else {
          ++sql_requests;
        }
        runtime::SqlFailure failure{};
        ParamStore values{ObWrapperAllocator(bind_allocator)};
        const WarningSnapshot warnings = ordered ? ordered_warnings : WarningSnapshot(routine->has_handlers_);
        int code = OB_SUCCESS;
        if (ordered) {
          code = binding_error == OB_SUCCESS
              ? call_with_arguments(ctx, *call, bindings, bind_allocator, values) : binding_error;
          if (code != OB_SUCCESS) {
            failure.condition = sql_error(code);
          }
        } else if (const auto *sql = std::get_if<NativeSql>(&command.operation_); sql != nullptr) {
          if (sql->stacked_diagnostics_) {
            const auto caught = runtime::stacked_diagnostics(executor, frame, result.ordinal);
            const auto &condition = caught.condition;
            const StackedDiagnostic snapshot{
                condition.has_diagnostic_code ? condition.diagnostic_code
                    : condition.mysql_errno == 0 ? static_cast<int64_t>(condition.error_code) : condition.mysql_errno,
                ObString(static_cast<int32_t>(condition.message.size()),
                    reinterpret_cast<const char *>(condition.message.data())),
                ObString(static_cast<int32_t>(condition.sqlstate.size()),
                    reinterpret_cast<const char *>(condition.sqlstate.data())), caught.count};
            code = caught.count == 0 ? OB_ERR_GET_STACKED_DIAGNOSTICS
                : execute_native_sql(*sql, bindings, bind_allocator, values, &snapshot);
          } else {
            code = execute_native_sql(*sql, bindings, bind_allocator, values, nullptr);
          }
          if (code != OB_SUCCESS) {
            failure.condition = sql_error(code);
            failure.leave_outputs_unchanged = sql_completion(failure.condition);
          }
        } else {
          std::optional<int> diagnostic_code;
          if (call != nullptr) {
            code = invoke_routine(ctx, *routine, *call, bindings, bind_allocator, values);
          } else if (const auto *interface = std::get_if<NativeInterface>(&command.operation_); interface != nullptr) {
            code = invoke_interface(ctx, *interface, bindings, bind_allocator, values);
          } else if (const auto *assignment = std::get_if<NativeSessionAssignment>(&command.operation_);
                     assignment != nullptr) {
            code = assign_session_variable(ctx, *routine, *assignment, bindings);
          } else if (const auto *assignment = std::get_if<NativeTypedAssignment>(&command.operation_);
                     assignment != nullptr) {
            code = convert_assignment(ctx, *routine, *assignment, bindings, bind_allocator, values, diagnostic_code);
          } else if (const auto *signal = std::get_if<NativeSignalInputs>(&command.operation_); signal != nullptr) {
            code = convert_signal_inputs(ctx, *routine, *signal, bindings, values);
          } else if (const auto *read = std::get_if<NativeSessionRead>(&command.operation_); read != nullptr) {
            ObObjParam value;
            const auto *variable = ctx.exec_ctx_->get_my_session()->get_user_variable(read->variable_);
            if (variable != nullptr && variable->meta_.is_signed_integer() && variable->value_.is_signed_integer()) {
              value.set_int(variable->value_.get_int());
            } else {
              value.set_null();
            }
            code = values.push_back(value);
          } else if (const auto *cursor = std::get_if<NativeCursor>(&command.operation_); cursor != nullptr) {
            code = cursors.execute(*cursor, bindings, values);
          } else if (const auto *scalar = std::get_if<NativeSqlScalar>(&command.operation_); scalar != nullptr) {
            ObObjParam value;
            code = evaluate_sql_scalar(ctx, *routine, *scalar, bindings, value);
            if (code == OB_SUCCESS && scalar->returns_value_) {
              code = values.push_back(value);
            }
          } else if (const auto *dynamic = std::get_if<NativeDynamicSql>(&command.operation_); dynamic != nullptr) {
            code = execute_dynamic_sql(ctx, *dynamic, bindings);
          } else {
            code = OB_ERR_UNEXPECTED;
          }
          if (code != OB_SUCCESS) {
            failure.condition = sql_error(code);
            if (diagnostic_code.has_value()) {
              failure.condition.diagnostic_code = *diagnostic_code;
              failure.condition.has_diagnostic_code = true;
            }
          }
        }
        rust::Vec<runtime::Scalar> outputs;
        const bool preserve_applied_outputs = std::holds_alternative<NativeSql>(command.operation_)
            || std::holds_alternative<NativeCursor>(command.operation_)
            || std::holds_alternative<NativeCall>(command.operation_);
        for (int64_t index = 0; (code == OB_SUCCESS || preserve_applied_outputs)
            && OB_SUCC(ret) && index < values.count(); ++index) {
          runtime::Scalar value{};
          ret = read_runtime_scalar(ctx, bind_allocator, values.at(index), value);
          if (OB_SUCC(ret)) {
            outputs.push_back(std::move(value));
            // A package callback can return a scalar whose SQL type differs from its declaration.
            if (std::holds_alternative<NativeInterface>(command.operation_)) {
              OZ (interface_outputs.push_back(values.at(index).get_meta()));
            }
          } else if (ret == OB_NOT_SUPPORTED) {
            ret = OB_ERR_UNEXPECTED;
          }
        }
        if (OB_SUCC(ret)) {
          result = runtime::resume(executor, frame, result.ordinal,
              std::move(outputs), std::move(failure),
              code == OB_SUCCESS && routine->has_handlers_ ? warnings.changes()
                  : rust::Vec<runtime::ConditionSpec>{},
              routine->has_handlers_ ? warning_window(warnings.was_reset()) : runtime::WarningWindow{});
        }
      }
    }
  }

  if (ret == OB_SUCCESS) {
    if (result.consume_warning) {
      consume_warning();
    }
    if (result.restore_diagnostics) {
      ctx.exec_ctx_->get_my_session()->set_show_warnings_buf(OB_SUCCESS);
    }
    switch (result.kind) {
      case Kind::FellThrough:
      case Kind::ReturnVoid:
      case Kind::ReturnValue: {
        const bool returns_value = result.kind == Kind::ReturnValue;
        if (result.values.size() != routine->outputs_.size()) {
          ret = OB_ERR_UNEXPECTED;
        } else if (!interface_outputs.empty()
                   && static_cast<size_t>(interface_outputs.count()) != result.values.size() + returns_value) {
          ret = OB_ERR_UNEXPECTED;
        } else if (!returns_value && get_function().is_function()) {
          ret = OB_ER_SP_NORETURNEND;
        } else {
          if (returns_value && ctx.result_ != nullptr) {
            const auto &type = *get_function().get_ret_type().get_data_type();
            const auto &meta = interface_outputs.empty()
                ? type.get_meta_type()
                : interface_outputs.at(interface_outputs.count() - 1);
            // SQL callers consume LOB results as temporary locators.
            ret = write_scalar(result.returned, sql_boundary_meta(meta), type.get_accuracy(), *ctx.allocator_, *ctx.result_);
          }
          for (size_t i = 0; OB_SUCC(ret) && i < result.values.size(); ++i) {
            const size_t slot = routine->outputs_[i];
            if (slot < static_cast<size_t>(declared_slots)) {
              if (slot >= static_cast<size_t>(ctx.params_->count())) {
                ret = OB_ERR_UNEXPECTED;
                break;
              }
              ObObjParam &target = ctx.params_->at(slot);
              const auto &type = *get_function().get_variables().at(slot).get_data_type();
              const auto &meta = interface_outputs.empty() ? type.get_meta_type() : interface_outputs.at(i);
              OZ (write_scalar(result.values[i], meta, type.get_accuracy(), *ctx.allocator_, target));
              OX (target.set_param_meta());
            } else {
              const auto &field = routine->row_fields_[slot - declared_slots - TRIGGER_TEMPORARIES];
              auto *record = trigger_row(ctx, field);
              ObObj *target = nullptr;
              ObObj updated;
              const auto &meta = field.type_.get_meta_type();
              CK (OB_NOT_NULL(record), OB_NOT_NULL(record->get_allocator()));
              OZ (record->get_element(field.member_, target));
              CK (OB_NOT_NULL(target));
              OZ (write_scalar(result.values[i], sql_boundary_meta(meta), field.type_.get_accuracy(),
                                *record->get_allocator(), updated));
              if (OB_SUCC(ret) && is_text_kind(result.values[i].kind)) {
                OX (updated.set_collation(meta));
              }
              OZ (ObUserDefinedType::destruct_objparam(*record->get_allocator(), *target));
              OX (*target = updated);
            }
          }
        }
        break;
      }
      case Kind::CaseNotFound:
        ret = OB_ER_SP_CASE_NOT_FOUND;
        break;
      case Kind::SqlError:
        ret = result.error_code;
        break;
      case Kind::SignalError:
        publish_signal(*ctx.exec_ctx_->get_my_session(), result.condition, false);
        ret = result.condition.error_code == OB_ERR_WRONG_VALUE_FOR_VAR
            ? OB_ERR_WRONG_VALUE_FOR_VAR : OB_ERR_SIGNAL_EXCEPTION;
        break;
      case Kind::CursorAlreadyOpen:
        ret = OB_ER_SP_CURSOR_ALREADY_OPEN;
        LOG_USER_ERROR(OB_ER_SP_CURSOR_ALREADY_OPEN);
        break;
      case Kind::CursorNotOpen:
        ret = OB_ER_SP_CURSOR_NOT_OPEN;
        LOG_USER_ERROR(OB_ER_SP_CURSOR_NOT_OPEN);
        break;
      case Kind::ValueOutOfRange:
        ret = OB_DATA_OUT_OF_RANGE;
        break;
      case Kind::NumericOverflow:
        ret = OB_NUMERIC_OVERFLOW;
        break;
      case Kind::StringTooLong:
        ret = OB_SIZE_OVERFLOW;
        break;
      case Kind::ValueTooLong:
        ret = OB_ERR_DATA_TOO_LONG;
        break;
      case Kind::DataTruncated:
        ret = OB_ERR_DATA_TRUNCATED;
        break;
      case Kind::ArithmeticOutOfRange:
        ret = OB_OPERATE_OVERFLOW;
        break;
      case Kind::DivisionByZero:
        ret = OB_DIVISION_BY_ZERO;
        break;
      case Kind::InvalidTemporal:
        ret = OB_INVALID_DATE_VALUE;
        break;
      case Kind::UnexpectedTimeZoneTransition:
        ret = OB_ERR_UNEXPECTED_TZ_TRANSITION;
        break;
      case Kind::Overflow: {
        ret = OB_OPERATE_OVERFLOW;
        LOG_USER_ERROR(OB_OPERATE_OVERFLOW, reinterpret_cast<const char *>(result.overflow_type.data()),
            reinterpret_cast<const char *>(result.overflow_expression.data()));
        break;
      }
      default:
        ret = OB_ERR_UNEXPECTED;
        break;
    }
  }
  LOG_TRACE("executed native PL routine", K(ret), K(frame), K(sql_requests), K(session_reads),
      "routine", get_function().get_function_name(), "proc_type", get_function().get_proc_type(),
      "sql_expression_context", sql_expression_context_initialized_,
      "cpp_parameter_slots", ctx.params_->count(), K(declared_slots));
  return ret;
}

} // namespace oceanbase::pl
