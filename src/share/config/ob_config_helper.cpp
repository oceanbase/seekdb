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
#define USING_LOG_PREFIX SHARE

#include "ob_config_helper.h"
#include "lib/utility/ob_smart_var.h"
#include "rust/config.h"

#include "common/ob_store_format.h"
#include "lib/ob_running_mode.h"
#include "share/cache/ob_kvcache_struct.h"
#include "share/config/ob_server_config.h"

namespace oceanbase
{
using namespace share;
using namespace obcall;

namespace common
{

bool ObConfigEvenIntChecker::check(const char *text) const
{
  bool is_valid = false;
  int64_t value = ObConfigIntParser::get(text, is_valid);
  if (is_valid) {
    is_valid = value % 2 == 0;
  }
  return is_valid;
}

bool ObConfigFreezeTriggerIntChecker::check(const ObAdminSetConfigItem &t)
{
  bool is_valid = false;
  int64_t value = ObConfigIntParser::get(t.value_.ptr(), is_valid);
  int64_t write_throttle_trigger = get_write_throttle_trigger_percentage_();
  if (is_valid) {
    is_valid = value > 0 && value < 100;
  }
  if (is_valid) {
    is_valid = write_throttle_trigger != 0;
  }
  if (is_valid) {
    is_valid = value < write_throttle_trigger;
  }
  return is_valid;
}

int64_t ObConfigFreezeTriggerIntChecker::get_write_throttle_trigger_percentage_()
{
  int64_t percent = 0;

  percent = config::writing_throttling_trigger_percentage();

  return percent;
}

bool ObConfigWriteThrottleTriggerIntChecker::check(const ObAdminSetConfigItem &t)
{
  bool is_valid = false;
  int64_t value = ObConfigIntParser::get(t.value_.ptr(), is_valid);
  int64_t freeze_trigger = get_freeze_trigger_percentage_();
  if (is_valid) {
    is_valid = value > 0 && value <= 100;
  }
  if (is_valid) {
    is_valid = freeze_trigger != 0;
  }
  if (is_valid) {
    is_valid = value > freeze_trigger;
  }
  return is_valid;
}

int64_t ObConfigWriteThrottleTriggerIntChecker::get_freeze_trigger_percentage_()
{
  int64_t percent = 0;

  percent = config::freeze_trigger_percentage();

  return percent;
}

bool ObConfigTabletSizeChecker::check(const char *text) const
{
  bool is_valid = false;
  const int64_t mask = (1 << 21) - 1;
  int64_t value = ObConfigCapacityParser::get(text, is_valid, false);
  if (is_valid) {
    // value has to be a multiple of 2M
    is_valid = (value >= 0) && !(value & mask);
  }
  return is_valid;
}

bool ObConfigStaleTimeChecker::check(const char *text) const
{
  bool is_valid = false;
  int64_t stale_time = ObConfigTimeParser::get(text, is_valid);
  if (is_valid) {
    is_valid = (stale_time >= config::weak_read_version_refresh_interval());
    if (!is_valid) {
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "max_stale_time_for_weak_consistency violate"
          " weak_read_version_refresh_interval,");
    }
  }
  return is_valid;
}

bool ObConfigCompressFuncChecker::check(const char *text) const
{
  bool is_valid = false;
  for (int i = 0; i < ARRAYSIZEOF(common::compress_funcs); ++i) {
    if (0 == ObString::make_string(compress_funcs[i]).case_compare(text)) {
      is_valid = true;
      break;
    }
  }
  return is_valid;
}

bool ObConfigTempStoreFormatChecker::check(const char *text) const
{
  static const char *const FORMAT_OPTIONS[] = {
    "auto",
    "zstd",
    "lz4",
    "none",
  };
  bool is_valid = false;
  for (int i = 0; i < ARRAYSIZEOF(FORMAT_OPTIONS) && !is_valid; ++i) {
    if (0 == ObString::make_string(FORMAT_OPTIONS[i]).case_compare(text)) {
      is_valid = true;
    }
  }
  return is_valid;
}

bool ObConfigRowFormatChecker::check(const char *text) const
{
  bool is_valid = false;
  ObStoreFormatType type = OB_STORE_FORMAT_INVALID;
  if (OB_ISNULL(text) || strlen(text) == 0) {
  } else if (OB_SUCCESS != ObStoreFormat::find_store_format_type_mysql(ObString::make_string(text), type)) {
  } else if (ObStoreFormat::is_store_format_mysql(type)) {
    is_valid = true;
  }
  return is_valid;
}

bool ObConfigMaxSyslogFileCountChecker::check(const char *text) const
{
  bool is_valid = false;
  int64_t max_count = ObConfigIntParser::get(text, is_valid);
  return is_valid && max_count >= 0;
}

bool ObConfigLogLevelChecker::check(const char *text) const
{
  const ObString tmp_str(text);
  return ((0 == tmp_str.case_compare(ObLogger::PERF_LEVEL))
      || OB_SUCCESS == OB_LOGGER.parse_check(tmp_str.ptr(), tmp_str.length()));
}

bool ObConfigWorkAreaPolicyChecker::check(const char *text) const
{
  const ObString tmp_str(text);
  return ((0 == tmp_str.case_compare(MANUAL)) || (0 == tmp_str.case_compare(AUTO)));
}

bool ObDutyDurationUtil::extract_value(const char *ptr, uint64_t len, int32_t &value)
{
  char buffer[16] = {0};
  bool found = false;
  for (uint64_t i = 0; i < len; ++i) {
    if (' ' == ptr[i]) {
    } else if (ptr[i] >= '0' && ptr[i] <= '9') {
      found = true;
      MEMCPY(buffer, ptr + i, MIN(len - i, sizeof(buffer) - 1));
      break;
    }
  }
  value = static_cast<int32_t>(atoi(buffer));
  return found;
}

int ObDutyDurationUtil::parse_time(ObString &input, ObDutyTime &time)
{
  int ret = OB_SUCCESS;
  const char *first_split = input.find(':');
  const char *second_split = input.reverse_find(':');
  if (!input.contains(first_split) || !input.contains(second_split) || first_split >= second_split) {
    ret = OB_INVALID_CONFIG;
  } else if (!extract_value(input.ptr(), first_split - input.ptr(), time.hour_)
             || !extract_value(first_split + 1, second_split - first_split - 1, time.min_)
             || !extract_value(second_split + 1,
                               input.length() + input.ptr() - second_split,
                               time.sec_)) {
    ret = OB_INVALID_CONFIG;
  }
  return ret;
}

int ObDutyDurationUtil::parse(const char *str, ObDutyDuration &duration)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(str) || 0 == strlen(str)) {
    duration.not_set_ = true;
  } else {
    ObString input(str);
    const char *begin = input.find('[');
    const char *split = input.find(',');
    const char *end = input.reverse_find(']');
    if (OB_ISNULL(begin) || OB_ISNULL(split) || OB_ISNULL(end)) {
      ret = OB_INVALID_CONFIG;
    } else {
      ObString begin_time;
      ObString end_time;
      begin_time.assign_ptr(begin + 1, static_cast<ObString::obstr_size_t>(split - begin - 1));
      end_time.assign_ptr(split + 1, static_cast<ObString::obstr_size_t>(end - split - 1));
      if (OB_FAIL(parse_time(begin_time, duration.begin_))
          || OB_FAIL(parse_time(end_time, duration.end_))) {
      } else {
        duration.not_set_ = false;
      }
    }
  }
  return ret;
}

bool ObDutyDurationUtil::current_in_duration(const ObDutyDuration &duration)
{
  bool in_duration = false;
  if (!duration.not_set_) {
    time_t now;
    time(&now);
    struct tm local_time;
#ifdef _WIN32
    localtime_s(&local_time, &now);
#else
    localtime_r(&now, &local_time);
#endif
    const uint32_t begin = duration.begin_.sec_ + 60 * (duration.begin_.min_ + 60 * duration.begin_.hour_);
    const uint32_t end = duration.end_.sec_ + 60 * (duration.end_.min_ + 60 * duration.end_.hour_);
    const uint32_t current = local_time.tm_sec + 60 * (local_time.tm_min + 60 * local_time.tm_hour);
    in_duration = begin <= current && current <= end;
  }
  return in_duration;
}

bool ObVecIndexOptDutyTimeChecker::check(const char *text) const
{
  common::ObDutyDuration duty_duration;
  return OB_SUCCESS == common::ObDutyDurationUtil::parse(text, duty_duration)
      && duty_duration.is_valid();
}

bool MemoryBudgetConfigChecker::check(const char *text) const
{
  bool is_valid = false;
  int64_t value = ObConfigCapacityParser::get(text, is_valid, false);
  if (is_valid) {
    is_valid = 0 == value || value >= lib::DEFAULT_MEMORY_BUDGET;
  }
  return is_valid;
}

bool KVCacheMemoryLimitConfigChecker::check(const char *text) const
{
  bool is_valid = false;
  const int64_t value = ObConfigCapacityParser::get(text, is_valid, false);
  if (is_valid) {
    const int64_t initialized_capacity = GMEMCONF.get_kvcache_memory_capacity();
    const int64_t maximum_value = initialized_capacity > 0
        ? initialized_capacity
        : MAX_KVCACHE_MEMORY_SIZE;
    is_valid = 0 == value || (value > 0 && value <= maximum_value);
  }
  return is_valid;
}

bool ObConfigEnableDefensiveChecker::check(const char *text) const
{
  bool is_valid = false;
  int64_t value = ObConfigIntParser::get(text, is_valid);
  if (is_valid) {
    if (value > 2 || value < 0) {
      is_valid = false;
    }
  }
  return is_valid;
}

int64_t ObConfigIntParser::get(const char *str, bool &valid)
{
  char *p_end = NULL;
  int64_t value = 0;

  if (OB_ISNULL(str) || '\0' == str[0]) {
    valid = false;
  } else {
    valid = true;
    value = strtoll(str, &p_end, 0);
    if ('\0' == *p_end) {
      valid = true;
    } else {
      valid = false;
      OB_LOG_RET(WARN, OB_ERR_UNEXPECTED, "set int error", K(str), K(valid));
    }
  }
  return value;
}

int64_t ObConfigCapacityParser::get(const char *str, bool &valid,
                                    bool check_unit /* = true */,
                                    bool use_byte /* = false*/)
{
  return parse_config_capacity(str, valid, check_unit, use_byte);
}

int64_t ObConfigTimeParser::get(const char *str, bool &valid)
{
  char *p_unit = NULL;
  int64_t value = 0;

  if (OB_ISNULL(str) || '\0' == str[0]) {
    valid = false;
  } else {
    valid = true;
    value = strtoll(str, &p_unit, 0);

    if (OB_ISNULL(p_unit)) {
      valid = false;
    } else if (value < 0) {
      valid = false;
    } else if (0 == STRCASECMP("us", p_unit)) {
      value = value * TIME_MICROSECOND;
    } else if (0 == STRCASECMP("ms", p_unit)) {
      value = value * TIME_MILLISECOND;
    } else if ('\0' == *p_unit || 0 == STRCASECMP("s", p_unit)) {
      value = value * TIME_SECOND;
    } else if (0 == STRCASECMP("m", p_unit)) {
      value = value * TIME_MINUTE;
    } else if (0 == STRCASECMP("h", p_unit)) {
      value = value * TIME_HOUR;
    } else if (0 == STRCASECMP("d", p_unit)) {
      value = value * TIME_DAY;
    } else {
      valid = false;
      OB_LOG_RET(WARN, OB_ERR_UNEXPECTED, "set time error", K(str), K(p_unit));
    }
  }

  return value;
}

int64_t ObConfigRuntimeFilterChecker::get_runtime_filter_type(const char *str, int64_t len)
{
  int64_t rf_type = -1;
  int64_t l = 0, r = len;
  if (0 == len) {
    rf_type = 0;
  } else {
    int64_t l = 0, r = len;
    bool is_valid = true;
    int flag[3] = {0, 0, 0};
    auto fill_flag = [&] (ObString &p_str) {
      bool valid = true;
      ObString trim_str = p_str.trim();
      if (0 == trim_str.case_compare("bloom_filter")) {
        flag[0]++;
      } else if (0 == trim_str.case_compare("range")) {
        flag[1]++;
      } else if (0 == trim_str.case_compare("in")) {
        flag[2]++;
      } else {
        valid = false;
      }
      if (valid) {
        if (flag[0] > 1 || flag[1] > 1 || flag[2] > 1) {
          valid = false;
        }
      }
      return valid;
    };
    for (int i = 0; i < len && is_valid; ++i) {
      if (str[i] == ',') {
        r = i;
        ObString p_str(r - l, str + l);
        is_valid = fill_flag(p_str);
        l = i + 1;
        continue;
      }
    }
    if (is_valid) {
      ObString p_str(len - l, str + l);
      is_valid = fill_flag(p_str);
    }
    if (is_valid) {
      rf_type = flag[0] << 1 |
                flag[1] << 2 |
                flag[2] << 3;
    } else {
      rf_type = -1;
    }

  }
  return rf_type;
}

bool ObConfigRuntimeFilterChecker::check(const char *text) const
{
  int64_t len = strlen(text);
  const char *p = text;
  int64_t rf_type = get_runtime_filter_type(text, len);
  return rf_type >= 0;
}

bool ObConfigSQLTlsVersionChecker::check(const char *text) const
{
  const ObString tmp_str(text);
  return 0 == tmp_str.case_compare("NONE")    ||
         0 == tmp_str.case_compare("TLSV1.2") ||
         0 == tmp_str.case_compare("TLSV1.3");
}

bool ObConfigSQLSpillCompressionCodecChecker::check(const char *text) const
{
  bool is_valid = false;
  for (int i = 0; i < ARRAYSIZEOF(common::sql_temp_store_compress_funcs) && !is_valid; ++i) {
    if (0 == ObString::make_string(sql_temp_store_compress_funcs[i]).case_compare(text)) {
      is_valid = true;
    }
  }
  return is_valid;
}

bool ObConfigDefaultTableOrganizationChecker::check(const obcall::ObAdminSetConfigItem &t)
{
  const ObString tmp_str(t.value_.size(), t.value_.ptr());
  return 0 == tmp_str.case_compare("INDEX")
      || 0 == tmp_str.case_compare("HEAP");
}


bool ObConfigEnableHashRollupChecker::check(const char *text) const
{
  int bret = false;
  common::ObString tmp_str(text);
  bret = (0 == tmp_str.case_compare("auto")
          || 0 == tmp_str.case_compare("forced")
          || 0 == tmp_str.case_compare("disabled"));
  return bret;
}

bool ObConfigNonStdCmpLevelChecker::check(const char *text) const
{
  int bret = false;
  common::ObString tmp_str(text);
  bret = (0 == tmp_str.case_compare("none")
          || 0 == tmp_str.case_compare("equal")
          || 0 == tmp_str.case_compare("range"));
  return bret;
}

bool ObHNSWIterFilterScanNumChecker::check(const char *text) const
{
  bool is_valid = false;
  int64_t iter_max_scan_num = ObConfigIntParser::get(text, is_valid);
  if (is_valid) {
    is_valid = (iter_max_scan_num >= MIN_HNSW_ITER_SCAN_NUMS &&
                iter_max_scan_num <= MAX_HNSW_ITER_SCAN_NUMS);
  }
  return is_valid;
}

} // end of namepace common

} // end of namespace oceanbase
