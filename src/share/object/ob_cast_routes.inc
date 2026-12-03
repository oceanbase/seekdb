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

// Instantiate the same routing rules against each cast implementation.
// The selected override preserves intentional Object and Datum differences.
#define OB_CAST_ROUTE_ObNullTC(SAME, OVERRIDE) \
  OVERRIDE(cast_identity, cast_eval_arg) \
  OVERRIDE(cast_identity, cast_eval_arg) \
  OVERRIDE(cast_identity, cast_eval_arg) \
  OVERRIDE(cast_identity, cast_eval_arg) \
  OVERRIDE(cast_identity, cast_eval_arg) \
  OVERRIDE(cast_identity, cast_eval_arg) \
  OVERRIDE(cast_identity, cast_eval_arg) \
  OVERRIDE(cast_identity, cast_eval_arg) \
  OVERRIDE(cast_identity, cast_eval_arg) \
  OVERRIDE(cast_identity, cast_eval_arg) \
  OVERRIDE(cast_identity, cast_eval_arg) \
  OVERRIDE(cast_identity, cast_eval_arg) \
  OVERRIDE(cast_identity, cast_eval_arg) \
  OVERRIDE(cast_identity, cast_eval_arg) \
  OVERRIDE(cast_identity, cast_eval_arg) \
  OVERRIDE(cast_identity, cast_eval_arg) \
  OVERRIDE(cast_identity, cast_eval_arg) \
  OVERRIDE(cast_identity, cast_eval_arg) \
  SAME(cast_inconsistent_types) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  OVERRIDE(cast_identity, cast_not_expected) \
  OVERRIDE(cast_identity, cast_eval_arg) \
  OVERRIDE(cast_identity, cast_eval_arg) \
  SAME(cast_not_expected) \
  OVERRIDE(cast_identity, cast_eval_arg) \
  OVERRIDE(cast_identity, cast_eval_arg) \
  OVERRIDE(cast_identity, cast_eval_arg) \
  OVERRIDE(cast_identity, cast_eval_arg)

#define OB_CAST_ROUTE_ObIntTC(SAME, OVERRIDE) \
  SAME(cast_not_support) \
  SAME(int_int) \
  SAME(int_uint) \
  SAME(int_float) \
  SAME(int_double) \
  SAME(int_number) \
  SAME(int_datetime) \
  SAME(int_date) \
  SAME(int_time) \
  SAME(int_year) \
  SAME(int_string) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(int_text) \
  OVERRIDE(int_bit, cast_eval_arg) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_support) \
  SAME(cast_inconsistent_types) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(int_json) \
  SAME(int_geometry) \
  SAME(cast_not_expected) \
  SAME(int_decimalint) \
  SAME(cast_not_support) \
  SAME(int_mdate) \
  SAME(int_mdatetime)

#define OB_CAST_ROUTE_ObUIntTC(SAME, OVERRIDE) \
  SAME(cast_not_support) \
  SAME(uint_int) \
  SAME(uint_uint) \
  SAME(uint_float) \
  SAME(uint_double) \
  SAME(uint_number) \
  SAME(uint_datetime) \
  SAME(uint_date) \
  SAME(uint_time) \
  SAME(uint_year) \
  SAME(uint_string) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(uint_text) \
  OVERRIDE(uint_bit, cast_eval_arg) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_support) \
  SAME(cast_inconsistent_types) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(uint_json) \
  SAME(uint_geometry) \
  SAME(cast_not_expected) \
  SAME(uint_decimalint) \
  SAME(cast_not_support) \
  SAME(uint_mdate) \
  SAME(uint_mdatetime)

#define OB_CAST_ROUTE_ObFloatTC(SAME, OVERRIDE) \
  SAME(cast_not_support) \
  SAME(float_int) \
  SAME(float_uint) \
  SAME(float_float) \
  SAME(float_double) \
  SAME(float_number) \
  SAME(float_datetime) \
  SAME(float_date) \
  SAME(float_time) \
  SAME(cast_not_support) \
  SAME(float_string) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(float_text) \
  SAME(float_bit) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_support) \
  SAME(cast_inconsistent_types) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(float_json) \
  SAME(float_geometry) \
  SAME(cast_not_expected) \
  SAME(float_decimalint) \
  SAME(cast_not_support) \
  SAME(float_mdate) \
  SAME(float_mdatetime)

#define OB_CAST_ROUTE_ObDoubleTC(SAME, OVERRIDE) \
  SAME(cast_not_support) \
  SAME(double_int) \
  SAME(double_uint) \
  SAME(double_float) \
  SAME(double_double) \
  SAME(double_number) \
  SAME(double_datetime) \
  SAME(double_date) \
  SAME(double_time) \
  SAME(double_year) \
  SAME(double_string) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(double_text) \
  SAME(double_bit) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_support) \
  SAME(cast_inconsistent_types) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(double_json) \
  SAME(double_geometry) \
  SAME(cast_not_expected) \
  SAME(double_decimalint) \
  SAME(cast_not_support) \
  SAME(double_mdate) \
  SAME(double_mdatetime)

#define OB_CAST_ROUTE_ObNumberTC(SAME, OVERRIDE) \
  SAME(cast_not_support) \
  SAME(number_int) \
  SAME(number_uint) \
  SAME(number_float) \
  SAME(number_double) \
  SAME(number_number) \
  SAME(number_datetime) \
  SAME(number_date) \
  SAME(number_time) \
  SAME(number_year) \
  SAME(number_string) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(number_text) \
  SAME(number_bit) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_support) \
  SAME(cast_inconsistent_types) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(number_json) \
  SAME(number_geometry) \
  SAME(cast_not_expected) \
  SAME(number_decimalint) \
  SAME(cast_not_support) \
  SAME(number_mdate) \
  SAME(number_mdatetime)

#define OB_CAST_ROUTE_ObDateTimeTC(SAME, OVERRIDE) \
  SAME(cast_not_support) \
  SAME(datetime_int) \
  SAME(datetime_uint) \
  SAME(datetime_float) \
  SAME(datetime_double) \
  SAME(datetime_number) \
  SAME(datetime_datetime) \
  SAME(datetime_date) \
  SAME(datetime_time) \
  SAME(datetime_year) \
  SAME(datetime_string) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(datetime_text) \
  SAME(datetime_bit) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  OVERRIDE(cast_not_support, datetime_otimestamp) \
  SAME(cast_inconsistent_types) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(datetime_json) \
  SAME(datetime_geometry) \
  SAME(cast_not_expected) \
  SAME(datetime_decimalint) \
  SAME(cast_not_support) \
  SAME(datetime_mdate) \
  SAME(datetime_mdatetime)

#define OB_CAST_ROUTE_ObDateTC(SAME, OVERRIDE) \
  SAME(cast_not_support) \
  SAME(date_int) \
  SAME(date_uint) \
  SAME(date_float) \
  SAME(date_double) \
  SAME(date_number) \
  SAME(date_datetime) \
  OVERRIDE(cast_identity, cast_eval_arg) \
  SAME(date_time) \
  SAME(date_year) \
  SAME(date_string) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(date_text) \
  SAME(date_bit) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_support) \
  SAME(cast_inconsistent_types) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(date_json) \
  SAME(date_geometry) \
  SAME(cast_not_expected) \
  SAME(date_decimalint) \
  SAME(cast_not_support) \
  SAME(date_mdate) \
  SAME(date_mdatetime)

#define OB_CAST_ROUTE_ObTimeTC(SAME, OVERRIDE) \
  SAME(cast_not_support) \
  SAME(time_int) \
  SAME(time_uint) \
  SAME(time_float) \
  SAME(time_double) \
  SAME(time_number) \
  SAME(time_datetime) \
  SAME(time_date) \
  OVERRIDE(cast_identity, cast_eval_arg) \
  SAME(time_year) \
  SAME(time_string) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(time_text) \
  SAME(time_bit) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_support) \
  SAME(cast_inconsistent_types) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(time_json) \
  SAME(time_geometry) \
  SAME(cast_not_expected) \
  SAME(time_decimalint) \
  SAME(cast_not_support) \
  SAME(time_mdate) \
  SAME(time_mdatetime)

#define OB_CAST_ROUTE_ObYearTC(SAME, OVERRIDE) \
  SAME(cast_not_support) \
  SAME(year_int) \
  SAME(year_uint) \
  SAME(year_float) \
  SAME(year_double) \
  SAME(year_number) \
  SAME(year_datetime) \
  SAME(year_date) \
  SAME(year_time) \
  OVERRIDE(cast_identity, cast_eval_arg) \
  SAME(year_string) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(year_text) \
  SAME(year_bit) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_support) \
  SAME(cast_inconsistent_types) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(year_json) \
  SAME(year_geometry) \
  SAME(cast_not_expected) \
  SAME(year_decimalint) \
  SAME(cast_not_support) \
  SAME(year_mdate) \
  SAME(year_mdatetime)

#define OB_CAST_ROUTE_ObStringTC(SAME, OVERRIDE) \
  SAME(cast_not_support) \
  SAME(string_int) \
  SAME(string_uint) \
  SAME(string_float) \
  SAME(string_double) \
  SAME(string_number) \
  SAME(string_datetime) \
  SAME(string_date) \
  SAME(string_time) \
  SAME(string_year) \
  SAME(string_string) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(string_text) \
  SAME(string_bit) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  OVERRIDE(cast_not_support, string_otimestamp) \
  SAME(cast_inconsistent_types) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(string_json) \
  SAME(string_geometry) \
  SAME(cast_not_expected) \
  SAME(string_decimalint) \
  OVERRIDE(ob_objcast_string_collection, string_collection) \
  SAME(string_mdate) \
  SAME(string_mdatetime)

#define OB_CAST_ROUTE_ObExtendTC(SAME, OVERRIDE) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  OVERRIDE(cast_identity, cast_eval_arg) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(cast_inconsistent_types) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  OVERRIDE(cast_not_support, cast_not_expected) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  OVERRIDE(pl_extend_sql_udt, cast_not_expected) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  OVERRIDE(cast_not_support, cast_not_expected) \
  OVERRIDE(cast_not_support, cast_not_expected)

#define OB_CAST_ROUTE_ObUnknownTC(SAME, OVERRIDE) \
  SAME(unknown_other) \
  SAME(unknown_other) \
  SAME(unknown_other) \
  SAME(unknown_other) \
  SAME(unknown_other) \
  SAME(unknown_other) \
  SAME(unknown_other) \
  SAME(unknown_other) \
  SAME(unknown_other) \
  SAME(unknown_other) \
  SAME(unknown_other) \
  SAME(unknown_other) \
  OVERRIDE(cast_identity, cast_eval_arg) \
  SAME(cast_not_support) \
  SAME(unknown_other) \
  SAME(unknown_other) \
  SAME(unknown_other) \
  SAME(unknown_other) \
  SAME(cast_inconsistent_types) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  OVERRIDE(cast_not_support, cast_not_expected) \
  OVERRIDE(cast_not_support, cast_not_expected) \
  OVERRIDE(cast_not_support, cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(unknown_other) \
  OVERRIDE(cast_not_support, cast_not_expected) \
  SAME(unknown_other) \
  SAME(unknown_other)

#define OB_CAST_ROUTE_ObTextTC(SAME, OVERRIDE) \
  SAME(cast_not_support) \
  SAME(text_int) \
  SAME(text_uint) \
  SAME(text_float) \
  SAME(text_double) \
  SAME(text_number) \
  SAME(text_datetime) \
  SAME(text_date) \
  SAME(text_time) \
  SAME(text_year) \
  SAME(text_string) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(text_text) \
  SAME(text_bit) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  OVERRIDE(cast_not_support, text_otimestamp) \
  SAME(cast_inconsistent_types) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  OVERRIDE(text_json, string_json) \
  SAME(string_geometry) \
  SAME(cast_not_expected) \
  SAME(text_decimalint) \
  OVERRIDE(ob_objcast_string_collection, string_collection) \
  SAME(text_mdate) \
  SAME(text_mdatetime)

#define OB_CAST_ROUTE_ObBitTC(SAME, OVERRIDE) \
  SAME(cast_not_support) \
  SAME(bit_int) \
  SAME(bit_uint) \
  SAME(bit_float) \
  SAME(bit_double) \
  SAME(bit_number) \
  SAME(bit_datetime) \
  SAME(bit_date) \
  SAME(bit_time) \
  SAME(bit_year) \
  SAME(bit_string) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(bit_text) \
  OVERRIDE(bit_bit, cast_eval_arg) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_support) \
  SAME(cast_inconsistent_types) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(bit_json) \
  SAME(bit_geometry) \
  SAME(cast_not_expected) \
  SAME(bit_decimalint) \
  SAME(cast_not_support) \
  SAME(bit_mdate) \
  SAME(bit_mdatetime)

#define OB_CAST_ROUTE_ObEnumSetTC(SAME, OVERRIDE) \
  SAME(cast_not_support) \
  SAME(enumset_int) \
  SAME(enumset_uint) \
  SAME(enumset_float) \
  SAME(enumset_double) \
  SAME(enumset_number) \
  SAME(enumset_datetime) \
  SAME(enumset_date) \
  SAME(enumset_time) \
  SAME(enumset_year) \
  SAME(enumset_string) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(enumset_text) \
  SAME(enumset_bit) \
  OVERRIDE(cast_not_expected, enumset_enumset) \
  SAME(cast_not_expected) \
  SAME(cast_not_support) \
  SAME(cast_inconsistent_types) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  OVERRIDE(cast_not_expected, enumset_lob) \
  SAME(enumset_json) \
  SAME(cast_not_support) \
  SAME(cast_not_expected) \
  SAME(enumset_decimalint) \
  OVERRIDE(cast_not_support, cast_not_expected) \
  SAME(enumset_mdate) \
  SAME(enumset_mdatetime)

#define OB_CAST_ROUTE_ObEnumSetInnerTC(SAME, OVERRIDE) \
  SAME(cast_not_support) \
  SAME(enumset_inner_int) \
  SAME(enumset_inner_uint) \
  SAME(enumset_inner_float) \
  SAME(enumset_inner_double) \
  SAME(enumset_inner_number) \
  SAME(enumset_inner_datetime) \
  SAME(enumset_inner_date) \
  SAME(enumset_inner_time) \
  SAME(enumset_inner_year) \
  SAME(enumset_inner_string) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(enumset_inner_bit) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_inconsistent_types) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  OVERRIDE(cast_not_support, cast_not_expected) \
  OVERRIDE(cast_not_support, cast_not_expected) \
  OVERRIDE(cast_not_support, cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(enumset_inner_decimalint) \
  OVERRIDE(cast_not_support, cast_not_expected) \
  SAME(enumset_inner_mdate) \
  OVERRIDE(enumset_inner_datetime, enumset_inner_mdatetime)

#define OB_CAST_ROUTE_ObOTimestampTC(SAME, OVERRIDE) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  OVERRIDE(cast_not_expected, otimestamp_otimestamp) \
  SAME(cast_inconsistent_types) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected)

#define OB_CAST_ROUTE_ObRawTC(SAME, OVERRIDE) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected)

#define OB_CAST_ROUTE_ObLobTC(SAME, OVERRIDE) \
  OVERRIDE(cast_not_support, cast_not_expected) \
  OVERRIDE(cast_not_support, cast_not_expected) \
  OVERRIDE(cast_not_support, cast_not_expected) \
  OVERRIDE(cast_not_support, cast_not_expected) \
  OVERRIDE(cast_not_support, cast_not_expected) \
  OVERRIDE(cast_not_support, cast_not_expected) \
  OVERRIDE(cast_not_support, cast_not_expected) \
  OVERRIDE(cast_not_support, cast_not_expected) \
  OVERRIDE(cast_not_support, cast_not_expected) \
  OVERRIDE(cast_not_support, cast_not_expected) \
  OVERRIDE(cast_not_support, cast_not_expected) \
  OVERRIDE(cast_not_support, cast_not_expected) \
  OVERRIDE(cast_not_support, cast_not_expected) \
  OVERRIDE(cast_not_support, cast_not_expected) \
  OVERRIDE(cast_not_support, cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  OVERRIDE(cast_inconsistent_types, cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  OVERRIDE(cast_not_support, cast_not_expected) \
  SAME(cast_not_expected) \
  OVERRIDE(cast_not_support, cast_not_expected) \
  OVERRIDE(cast_not_support, cast_not_expected) \
  OVERRIDE(cast_not_support, cast_not_expected) \
  OVERRIDE(cast_not_support, cast_not_expected)

#define OB_CAST_ROUTE_ObJsonTC(SAME, OVERRIDE) \
  SAME(cast_not_support) \
  SAME(json_int) \
  SAME(json_uint) \
  SAME(json_float) \
  SAME(json_double) \
  SAME(json_number) \
  SAME(json_datetime) \
  SAME(json_date) \
  SAME(json_time) \
  SAME(json_year) \
  SAME(json_string) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(json_string) \
  SAME(json_bit) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  OVERRIDE(cast_not_expected, json_otimestamp) \
  SAME(cast_inconsistent_types) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(json_json) \
  SAME(json_geometry) \
  SAME(cast_not_expected) \
  SAME(json_decimalint) \
  SAME(cast_not_support) \
  SAME(json_mdate) \
  SAME(json_mdatetime)

#define OB_CAST_ROUTE_ObGeometryTC(SAME, OVERRIDE) \
  SAME(cast_not_support) \
  SAME(geometry_int) \
  SAME(geometry_uint) \
  SAME(geometry_float) \
  SAME(geometry_double) \
  SAME(geometry_number) \
  SAME(geometry_datetime) \
  SAME(geometry_date) \
  SAME(geometry_time) \
  SAME(geometry_year) \
  SAME(geometry_string) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(geometry_string) \
  SAME(geometry_bit) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  OVERRIDE(cast_not_support, geometry_otimestamp) \
  SAME(cast_inconsistent_types) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(geometry_json) \
  SAME(geometry_geometry) \
  SAME(cast_not_expected) \
  SAME(geometry_decimalint) \
  SAME(cast_not_support) \
  SAME(geometry_mdate) \
  SAME(geometry_mdatetime)

#define OB_CAST_ROUTE_ObDecimalIntTC(SAME, OVERRIDE) \
  SAME(cast_not_support) \
  SAME(decimalint_int) \
  SAME(decimalint_uint) \
  SAME(decimalint_float) \
  SAME(decimalint_double) \
  SAME(decimalint_number) \
  SAME(decimalint_datetime) \
  SAME(decimalint_date) \
  SAME(decimalint_time) \
  SAME(decimalint_year) \
  SAME(decimalint_string) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(decimalint_text) \
  SAME(decimalint_bit) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_support) \
  SAME(cast_inconsistent_types) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(decimalint_json) \
  SAME(decimalint_geometry) \
  SAME(cast_not_expected) \
  SAME(decimalint_decimalint) \
  SAME(cast_not_support) \
  SAME(decimalint_mdate) \
  SAME(decimalint_mdatetime)

#define OB_CAST_ROUTE_ObCollectionSQLTC(SAME, OVERRIDE) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_support) \
  SAME(cast_not_support) \
  SAME(cast_not_expected) \
  SAME(cast_not_support) \
  OVERRIDE(cast_not_expected, collection_collection) \
  SAME(cast_not_support) \
  SAME(cast_not_support)

#define OB_CAST_ROUTE_ObMySQLDateTC(SAME, OVERRIDE) \
  SAME(cast_not_expected) \
  SAME(mdate_int) \
  SAME(mdate_uint) \
  SAME(mdate_float) \
  SAME(mdate_double) \
  SAME(mdate_number) \
  SAME(mdate_datetime) \
  SAME(mdate_date) \
  SAME(mdate_time) \
  SAME(mdate_year) \
  SAME(mdate_string) \
  OVERRIDE(cast_not_expected, cast_not_support) \
  OVERRIDE(cast_not_expected, cast_not_support) \
  SAME(mdate_text) \
  SAME(mdate_bit) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  OVERRIDE(cast_not_expected, cast_not_support) \
  SAME(cast_inconsistent_types) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(mdate_json) \
  SAME(mdate_geometry) \
  SAME(cast_not_expected) \
  SAME(mdate_decimalint) \
  OVERRIDE(cast_not_expected, cast_not_support) \
  OVERRIDE(cast_identity, cast_eval_arg) \
  SAME(mdate_mdatetime)

#define OB_CAST_ROUTE_ObMySQLDateTimeTC(SAME, OVERRIDE) \
  SAME(cast_not_expected) \
  SAME(mdatetime_int) \
  SAME(mdatetime_uint) \
  SAME(mdatetime_float) \
  SAME(mdatetime_double) \
  SAME(mdatetime_number) \
  SAME(mdatetime_datetime) \
  SAME(mdatetime_date) \
  SAME(mdatetime_time) \
  SAME(mdatetime_year) \
  SAME(mdatetime_string) \
  OVERRIDE(cast_not_expected, cast_not_support) \
  OVERRIDE(cast_not_expected, cast_not_support) \
  SAME(mdatetime_text) \
  SAME(mdatetime_bit) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  OVERRIDE(cast_not_expected, cast_not_support) \
  SAME(cast_inconsistent_types) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(cast_not_expected) \
  SAME(mdatetime_json) \
  SAME(mdatetime_geometry) \
  SAME(cast_not_expected) \
  SAME(mdatetime_decimalint) \
  OVERRIDE(cast_not_expected, cast_not_support) \
  SAME(mdatetime_mdate) \
  OVERRIDE(cast_identity, cast_eval_arg)

#define OB_CAST_ROUTE_ROWS(SAME, OVERRIDE) \
  { OB_CAST_ROUTE_ObNullTC(SAME, OVERRIDE) }, \
  { OB_CAST_ROUTE_ObIntTC(SAME, OVERRIDE) }, \
  { OB_CAST_ROUTE_ObUIntTC(SAME, OVERRIDE) }, \
  { OB_CAST_ROUTE_ObFloatTC(SAME, OVERRIDE) }, \
  { OB_CAST_ROUTE_ObDoubleTC(SAME, OVERRIDE) }, \
  { OB_CAST_ROUTE_ObNumberTC(SAME, OVERRIDE) }, \
  { OB_CAST_ROUTE_ObDateTimeTC(SAME, OVERRIDE) }, \
  { OB_CAST_ROUTE_ObDateTC(SAME, OVERRIDE) }, \
  { OB_CAST_ROUTE_ObTimeTC(SAME, OVERRIDE) }, \
  { OB_CAST_ROUTE_ObYearTC(SAME, OVERRIDE) }, \
  { OB_CAST_ROUTE_ObStringTC(SAME, OVERRIDE) }, \
  { OB_CAST_ROUTE_ObExtendTC(SAME, OVERRIDE) }, \
  { OB_CAST_ROUTE_ObUnknownTC(SAME, OVERRIDE) }, \
  { OB_CAST_ROUTE_ObTextTC(SAME, OVERRIDE) }, \
  { OB_CAST_ROUTE_ObBitTC(SAME, OVERRIDE) }, \
  { OB_CAST_ROUTE_ObEnumSetTC(SAME, OVERRIDE) }, \
  { OB_CAST_ROUTE_ObEnumSetInnerTC(SAME, OVERRIDE) }, \
  { OB_CAST_ROUTE_ObOTimestampTC(SAME, OVERRIDE) }, \
  { OB_CAST_ROUTE_ObRawTC(SAME, OVERRIDE) }, \
  { OB_CAST_ROUTE_ObRawTC(SAME, OVERRIDE) }, \
  { OB_CAST_ROUTE_ObRawTC(SAME, OVERRIDE) }, \
  { OB_CAST_ROUTE_ObLobTC(SAME, OVERRIDE) }, \
  { OB_CAST_ROUTE_ObJsonTC(SAME, OVERRIDE) }, \
  { OB_CAST_ROUTE_ObGeometryTC(SAME, OVERRIDE) }, \
  { OB_CAST_ROUTE_ObRawTC(SAME, OVERRIDE) }, \
  { OB_CAST_ROUTE_ObDecimalIntTC(SAME, OVERRIDE) }, \
  { OB_CAST_ROUTE_ObCollectionSQLTC(SAME, OVERRIDE) }, \
  { OB_CAST_ROUTE_ObMySQLDateTC(SAME, OVERRIDE) }, \
  { OB_CAST_ROUTE_ObMySQLDateTimeTC(SAME, OVERRIDE) },

OB_CAST_ROUTE_TABLE = {
  OB_CAST_ROUTE_ROWS(OB_CAST_ROUTE_SAME, OB_CAST_ROUTE_OVERRIDE)
};

#undef OB_CAST_ROUTE_ROWS
#undef OB_CAST_ROUTE_ObMySQLDateTimeTC
#undef OB_CAST_ROUTE_ObMySQLDateTC
#undef OB_CAST_ROUTE_ObCollectionSQLTC
#undef OB_CAST_ROUTE_ObDecimalIntTC
#undef OB_CAST_ROUTE_ObGeometryTC
#undef OB_CAST_ROUTE_ObJsonTC
#undef OB_CAST_ROUTE_ObLobTC
#undef OB_CAST_ROUTE_ObRawTC
#undef OB_CAST_ROUTE_ObOTimestampTC
#undef OB_CAST_ROUTE_ObEnumSetInnerTC
#undef OB_CAST_ROUTE_ObEnumSetTC
#undef OB_CAST_ROUTE_ObBitTC
#undef OB_CAST_ROUTE_ObTextTC
#undef OB_CAST_ROUTE_ObUnknownTC
#undef OB_CAST_ROUTE_ObExtendTC
#undef OB_CAST_ROUTE_ObStringTC
#undef OB_CAST_ROUTE_ObYearTC
#undef OB_CAST_ROUTE_ObTimeTC
#undef OB_CAST_ROUTE_ObDateTC
#undef OB_CAST_ROUTE_ObDateTimeTC
#undef OB_CAST_ROUTE_ObNumberTC
#undef OB_CAST_ROUTE_ObDoubleTC
#undef OB_CAST_ROUTE_ObFloatTC
#undef OB_CAST_ROUTE_ObUIntTC
#undef OB_CAST_ROUTE_ObIntTC
#undef OB_CAST_ROUTE_ObNullTC
