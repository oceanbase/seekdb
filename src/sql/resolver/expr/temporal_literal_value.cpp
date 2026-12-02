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

#include "sql/resolver/expr/temporal_literal_value.h"
#include "common/object/ob_object.h"
#include "common/timezone/ob_time_convert.h"
#include "rust/sql_binding.h"

namespace oceanbase::sql {

using namespace common;

int decode_temporal_value(common::ObObjType type, const common::ObString &text,
                                 ObSQLMode sql_mode, int64_t &value, int16_t &scale)
{
  scale = 0;
  ObDateSqlMode date_mode;
  date_mode.init(sql_mode);
  switch (type) {
    case ObDateType: {
      int32_t date = 0;
      const int ret = ObTimeConverter::str_to_date(text, date, date_mode);
      value = date;
      return ret;
    }
    case ObMySQLDateType: {
      ObMySQLDate date;
      const int ret = ObTimeConverter::str_to_mdate(text, date, date_mode);
      value = date.date_;
      return ret;
    }
    case ObTimeType:
      return ObTimeConverter::str_to_time(text, value, &scale);
    case ObDateTimeType:
    case ObMySQLDateTimeType: {
      // These literals are wall-clock DATETIME values. TIMESTAMP storage conversion happens later.
      const ObTimeConvertCtx context(nullptr, false);
      date_mode.allow_invalid_dates_ = false;
      if (type == ObDateTimeType) {
        return ObTimeConverter::str_to_datetime(text, context, value, &scale, date_mode);
      } else {
        ObMySQLDateTime datetime;
        const int ret = ObTimeConverter::str_to_mdatetime(text, context, datetime, &scale, date_mode);
        value = datetime.datetime_;
        return ret;
      }
    }
    default:
      return OB_ERR_UNEXPECTED;
  }
}

void set_temporal_value(common::ObObj &obj, common::ObObjType type, int64_t value)
{
  switch (type) {
    case ObDateType: obj.set_date(static_cast<int32_t>(value)); break;
    case ObMySQLDateType: obj.set_mysql_date(static_cast<int32_t>(value)); break;
    case ObTimeType: obj.set_time(value); break;
    case ObDateTimeType: obj.set_datetime(value); break;
    case ObMySQLDateTimeType: obj.set_mysql_datetime(value); break;
    default: break;
  }
}

ObObjType binding::temporal_value_type(TemporalLiteralKind kind)
{
  using Kind = binding::TemporalLiteralKind;
  switch (kind) {
    case Kind::Date: return ObDateType;
    case Kind::Time: return ObTimeType;
    case Kind::DateTime: return ObDateTimeType;
    case Kind::MysqlDate: return ObMySQLDateType;
    case Kind::MysqlDateTime: return ObMySQLDateTimeType;
  }
  return ObMaxType;
}

binding::TemporalConversion binding::convert_temporal_literal(
    TemporalLiteralKind kind, rust::Slice<const uint8_t> text, uint64_t sql_mode)
{
  using Status = TemporalConversionStatus;
  if (text.size() > INT32_MAX) {
    return {Status::Error, 0, 0, OB_SIZE_OVERFLOW};
  }
  int16_t scale = 0;
  int64_t value = 0;
  const ObString spelling(static_cast<int32_t>(text.size()), reinterpret_cast<const char *>(text.data()));
  const int ret = decode_temporal_value(temporal_value_type(kind), spelling, sql_mode, value, scale);
  switch (ret) {
    case OB_SUCCESS:
      return {Status::Value, value, scale, OB_SUCCESS};
    case OB_INVALID_DATE_FORMAT:
    case OB_INVALID_DATE_VALUE:
    case OB_ERR_TRUNCATED_WRONG_VALUE:
    case OB_DATETIME_FUNCTION_OVERFLOW:
    case OB_DATA_OUT_OF_RANGE:
    case OB_OPERATE_OVERFLOW:
    case OB_ERR_UNEXPECTED_TZ_TRANSITION:
    case OB_ERR_DATE_NOT_VALID_FOR_MONTH_SPECIFIED:
      return {Status::InvalidValue, 0, 0, ret};
    default:
      return {Status::Error, 0, 0, ret};
  }
}

} // namespace oceanbase::sql
