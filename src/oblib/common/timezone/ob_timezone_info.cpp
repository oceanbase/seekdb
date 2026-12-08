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

#define USING_LOG_PREFIX  LIB_TIME

#include "common/timezone/ob_timezone_info.h"

namespace oceanbase
{
namespace common
{

DEF_TO_STRING(ObOTimestampData)
{
  int64_t pos = 0;
  J_OBJ_START();
  J_KV(K_(time_us),
      "tail_nsec", time_ctx_.tail_nsec_,
      "version", time_ctx_.version_,
      "is_null", time_ctx_.is_null_,
       "store_tz_id", time_ctx_.store_tz_id_);
  if (time_ctx_.store_tz_id_ != 0) {
    J_COMMA();
    J_KV("tz_id", time_ctx_.tz_id_,
         "tran_type_id", time_ctx_.tran_type_id_);
  } else {
    J_COMMA();
    J_KV("is_neg_offset", time_ctx_.is_neg_offset_,
         "offset_min", time_ctx_.offset_min_);
  }
  J_OBJ_END();
  return pos;
}

ObTZNameKey::ObTZNameKey(const ObString &tz_key_str)
{
  int64_t len = tz_key_str.length();
  if (OB_UNLIKELY(len + 1 > OB_MAX_TZ_NAME_LEN)) {
    LOG_WARN_RET(OB_INVALID_ARGUMENT, "invalid tz_key_str", K(tz_key_str));
  } else {
    for (int64_t i = 0; i < len; ++i) {
      tz_name_[i] = static_cast<char>(tolower(tz_key_str[i]));
    }
    tz_name_[len] = 0;
  }
}

void ObTZNameKey::reset()
{
  MEMSET(tz_name_, 0, OB_MAX_TZ_NAME_LEN);
}

int ObTZNameKey::assign(const ObTZNameKey &src)
{
  int ret = OB_SUCCESS;
  if (OB_LIKELY(this != &src)) {
    this->reset();
    MEMCPY(tz_name_, src.tz_name_, OB_MAX_TZ_NAME_LEN);
  }
  return ret;
}

void ObTZNameKey::operator=(const ObTZNameKey &key)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(assign(key))) {
  }
}

ObTZNameKey::ObTZNameKey(const ObTZNameKey &key)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(assign(key))) {
  }
}

uint64_t ObTZNameKey::hash() const
{
  uint64_t seed_ret = 0;
  int32_t str_len = static_cast<int32_t>(strlen(tz_name_));
  if (OB_ISNULL(tz_name_) || OB_UNLIKELY(str_len > OB_MAX_TZ_NAME_LEN)) {
    LOG_WARN_RET(OB_INVALID_ARGUMENT, "invalid tz_name", K(str_len));
  } else {
    seed_ret = murmurhash(tz_name_, str_len, 0);
  }
  return seed_ret;
}


void ObTZMapWrap::set_tz_map(const ObTZInfoMap *map)
{
  if (tz_info_map_ != map) {
    ObTZInfoMap *old = tz_info_map_;
    tz_info_map_ = const_cast<ObTZInfoMap *>(map);
    if (tz_info_map_ != nullptr) {
      ATOMIC_INC(&tz_info_map_->ref_count_);
    }
    if (old != nullptr && ATOMIC_SAF(&old->ref_count_, 1) == 0) {
      ob_delete(old);
    }
  }
}

int ObTimeZoneInfo::assign(const ObTimeZoneInfo &src)
{
  int ret = OB_SUCCESS;
  if (OB_LIKELY(this != &src)) {
    this->reset();
    tz_id_ = src.tz_id_;
    offset_ = src.offset_;
    error_on_overlap_time_ = src.error_on_overlap_time_;
  }
  return ret;
}

int ObTimeZoneInfo::get_timezone_offset(int64_t value, int32_t &offset_sec) const
{
  int ret = OB_SUCCESS;
  if (tz_id_ > 0) {
    ret = OB_NOT_SUPPORTED;
  } else {
    offset_sec = offset_;
  }
  UNUSED(value);
  return ret;
}

int ObTimeZoneInfo::get_timezone_sub_offset(int64_t value, const ObString &tz_abbr_str,
    int32_t &offset_sec, int32_t &tz_id, int32_t &tran_type_id) const
{
  int ret = OB_SUCCESS;
  UNUSED(tz_abbr_str);
  if (tz_id_ > 0) {
    ret = OB_NOT_SUPPORTED;
  } else {
    tz_id = OB_INVALID_INDEX;
    tran_type_id = OB_INVALID_INDEX;
    ret = get_timezone_offset(value, offset_sec);
  }
  return ret;
}

int ObTimeZoneInfo::get_timezone_offset(int64_t value, int32_t &offset_sec,
    common::ObString &tz_abbr_str, int32_t &tran_type_id) const
{
  int ret = OB_SUCCESS;
  UNUSED(value);
  offset_sec = offset_;
  tz_abbr_str.reset();
  tran_type_id = common::OB_INVALID_INDEX;
  return ret;
}

int ObTimeZoneInfo::timezone_to_str(char *buf, const int64_t buf_len, int64_t &pos) const
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(buf) || OB_UNLIKELY(buf_len < 0) || OB_UNLIKELY(buf_len < pos)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    int32_t offset_min = static_cast<int32_t>(SEC_TO_MIN(offset_));
    const char *fmt_str = (offset_min < 0 ? "-%02d:%02d" : "+%02d:%02d");
    ret = databuff_printf(buf, buf_len, pos, fmt_str,
                          abs(offset_min) / 60, abs(offset_min) % 60);
  }
  return ret;
}

OB_SERIALIZE_MEMBER(ObTimeZoneInfo, tz_id_, offset_, error_on_overlap_time_);

void ObTZTransitionTypeInfo::reset()
{
  lower_time_ = OB_INVALID_TZ_TRAN_TIME;
  info_.reset();
}

int ObTZTransitionTypeInfo::assign(const ObTZTransitionTypeInfo &src)
{
  int ret = OB_SUCCESS;
  if (OB_LIKELY(this != &src)) {
    this->reset();
    lower_time_ = src.lower_time_;
    ret = info_.assign(src.info_);
  }
  return ret;
}

int ObTZTransitionTypeInfo::get_offset_according_abbr(const ObString &tz_abbr_str,
    int32_t &offset_sec, int32_t &tran_type_id) const
{
  int ret = OB_SUCCESS;
  if (0 == tz_abbr_str.case_compare(info_.abbr_)) {
    offset_sec = info_.offset_sec_;
    tran_type_id = info_.tran_type_id_;
  } else {
    ret = OB_ERR_UNEXPECTED_TZ_TRANSITION;
  }
  return ret;
}

OB_DEF_SERIALIZE(ObTZTransitionTypeInfo)
{
  int ret = OB_SUCCESS;
  ObString abbr_str(static_cast<ObString::obstr_size_t>(strlen(info_.abbr_)), info_.abbr_);
  LST_DO_CODE(OB_UNIS_ENCODE, lower_time_, info_.offset_sec_, info_.is_dst_, abbr_str, info_.tran_type_id_);
  return ret;
}

OB_DEF_DESERIALIZE(ObTZTransitionTypeInfo)
{
  int ret = OB_SUCCESS;
  ObString abbr_str;
  LST_DO_CODE(OB_UNIS_DECODE, lower_time_, info_.offset_sec_, info_.is_dst_, abbr_str, info_.tran_type_id_);
  if(OB_FAIL(ret)) {
  } else if (OB_UNLIKELY(abbr_str.length() + 1 > OB_MAX_TZ_ABBR_LEN)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    MEMCPY(info_.abbr_, abbr_str.ptr(), abbr_str.length());
    info_.abbr_[abbr_str.length()] = '\0';
  }
  return ret;
}

OB_DEF_SERIALIZE_SIZE(ObTZTransitionTypeInfo)
{
  int64_t len = 0;
  ObString abbr_str(static_cast<ObString::obstr_size_t>(strlen(info_.abbr_)), info_.abbr_);
  LST_DO_CODE(OB_UNIS_ADD_LEN, lower_time_, info_.offset_sec_, info_.is_dst_, abbr_str, info_.tran_type_id_);
  return len;
}

void ObTZRevertTypeInfo::reset()
{
  ObTZTransitionTypeInfo::reset();
  type_class_ = NONE;
  extra_info_.reset();
}

int ObTZRevertTypeInfo::assign_normal(const ObTZTransitionTypeInfo &src)
{
  int ret = OB_SUCCESS;
  if (OB_LIKELY(this != &src)) {
    ret = info_.assign(src.info_);
  }
  return ret;
}

int ObTZRevertTypeInfo::assign_extra(const ObTZTransitionTypeInfo &src)
{
  int ret = OB_SUCCESS;
  if (OB_LIKELY(this != &src)) {
    ret = extra_info_.assign(src.info_);
  }
  return ret;
}

int ObTZRevertTypeInfo::assign(const ObTZRevertTypeInfo &src)
{
  int ret = OB_SUCCESS;
  if (OB_LIKELY(this != &src)) {
    this->reset();
    if (OB_FAIL(ObTZTransitionTypeInfo::assign(src))) {
    } else if (OB_FAIL(extra_info_.assign(src.extra_info_))) {
    } else {
      type_class_ = src.type_class_;
    }
  }
  return ret;
}

int ObTZRevertTypeInfo::get_offset_according_abbr(const ObString &tz_abbr_str,
    int32_t &offset_sec, int32_t &tran_type_id) const
{
  int ret = OB_SUCCESS;
  if (0 == tz_abbr_str.case_compare(info_.abbr_)) {
    offset_sec = info_.offset_sec_;
    tran_type_id = info_.tran_type_id_;
  } else if (0 == tz_abbr_str.case_compare(extra_info_.abbr_)) {
    offset_sec = extra_info_.offset_sec_;
    tran_type_id = extra_info_.tran_type_id_;
  } else {
    ret = OB_ERR_UNEXPECTED_TZ_TRANSITION;
  }
  return ret;
}

OB_DEF_SERIALIZE(ObTZRevertTypeInfo)
{
  int ret = ObTZTransitionTypeInfo::serialize(buf, buf_len, pos);
  ObString abbr_str(static_cast<ObString::obstr_size_t>(strlen(extra_info_.abbr_)), extra_info_.abbr_);
  LST_DO_CODE(OB_UNIS_ENCODE, type_class_, extra_info_.offset_sec_, extra_info_.is_dst_, abbr_str, extra_info_.tran_type_id_);
  return ret;
}

OB_DEF_DESERIALIZE(ObTZRevertTypeInfo)
{
  int ret = ObTZTransitionTypeInfo::deserialize(buf, data_len, pos);
  ObString abbr_str;
  LST_DO_CODE(OB_UNIS_DECODE, type_class_, extra_info_.offset_sec_, extra_info_.is_dst_, abbr_str, extra_info_.tran_type_id_);
  if(OB_FAIL(ret)) {
  } else if (OB_UNLIKELY(abbr_str.length() + 1 > OB_MAX_TZ_ABBR_LEN)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    MEMCPY(extra_info_.abbr_, abbr_str.ptr(), abbr_str.length());
    extra_info_.abbr_[abbr_str.length()] = '\0';
  }
  return ret;
}

OB_DEF_SERIALIZE_SIZE(ObTZRevertTypeInfo)
{
  int64_t len = ObTZTransitionTypeInfo::get_serialize_size();
  ObString abbr_str(static_cast<ObString::obstr_size_t>(strlen(extra_info_.abbr_)), extra_info_.abbr_);
  LST_DO_CODE(OB_UNIS_ADD_LEN, type_class_, extra_info_.offset_sec_, extra_info_.is_dst_, abbr_str, extra_info_.tran_type_id_);
  return len;
}

void ObTimeZoneInfoPos::reset()
{
  tz_id_ = OB_INVALID_TZ_ID;
  default_type_.reset();
  curr_idx_ = 0;
  tz_tran_types_[0].reset();
  tz_tran_types_[1].reset();
  tz_revt_types_[0].reset();
  tz_revt_types_[1].reset();
  MEMSET(tz_name_, 0, common::OB_MAX_TZ_NAME_LEN);
}

int ObTimeZoneInfoPos::assign(const ObTimeZoneInfoPos &src)
{
  int ret = OB_SUCCESS;
  if (OB_LIKELY(this != &src)) {
    this->reset();
    tz_id_ = src.tz_id_;
    curr_idx_ = src.get_curr_idx();
    if (OB_FAIL(default_type_.assign(src.default_type_))) {
    } else if (OB_FAIL(tz_tran_types_[get_curr_idx() % 2].assign(src.get_tz_tran_types()))) {
    } else if (OB_FAIL(tz_revt_types_[get_curr_idx() % 2].assign(src.get_tz_revt_types()))) {
    } else {
      MEMCPY(tz_name_, src.tz_name_, OB_MAX_TZ_NAME_LEN);
    }
  }
  return ret;
}

int ObTimeZoneInfoPos::add_tran_type_info(const ObTZTransitionTypeInfo &type_info)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(tz_tran_types_[get_curr_idx() % 2].push_back(type_info))) {
  }
  return ret;
}

int ObTimeZoneInfoPos::set_default_tran_type(const ObTZTransitionTypeInfo &tran_type)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(default_type_.assign(tran_type))) {
  }
  return ret;
}

int ObTimeZoneInfoPos::get_tz_name(ObString &tz_name) const
{
  int ret = OB_SUCCESS;
  int64_t str_length = strlen(tz_name_);
  if (OB_UNLIKELY(false == is_valid())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_UNLIKELY(str_length + 1 > OB_MAX_TZ_NAME_LEN)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    tz_name.assign_ptr(tz_name_, static_cast<ObString::obstr_size_t>(str_length));
  }
  return ret;
}

int ObTimeZoneInfoPos::set_tz_name(const char *name, int64_t name_len)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(name)
      || OB_ISNULL(tz_name_)
      || OB_UNLIKELY(name_len < 0 || name_len + 1  > OB_MAX_TZ_NAME_LEN)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    MEMCPY(tz_name_, name, name_len);
    tz_name_[name_len] = 0;
  }
  return ret;
}

int ObTimeZoneInfoPos::compare_upgrade(const ObTimeZoneInfoPos &other, bool &is_equal) const
{
  int ret = OB_SUCCESS;
  is_equal = false;
  const common::ObSArray<ObTZTransitionTypeInfo> &other_type = other.get_tz_tran_types();
  const common::ObSArray<ObTZTransitionTypeInfo> &tz_tran_types = get_tz_tran_types();

  if (OB_UNLIKELY(tz_id_ != other.get_tz_id())
      || OB_UNLIKELY(0 != other.get_tz_name().compare(tz_name_))
      || OB_UNLIKELY(default_type_ != other.get_default_trans_type())
      || OB_UNLIKELY(tz_tran_types.count() > other_type.count())) {
    ret = OB_ERR_UNEXPECTED;
    LOG_ERROR("time zone reload changed the zone identity or default rule, or removed transitions",
              "zone", get_tz_name(), K_(tz_id), "requested_id", other.get_tz_id(),
              K_(default_type), "requested_default", other.get_default_trans_type(),
              "active_count", tz_tran_types.count(), "requested_count", other_type.count(), KR(ret));
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < tz_tran_types.count(); i++) {
      if (OB_UNLIKELY(other_type[i] != tz_tran_types[i])) {
        ret = OB_ERR_UNEXPECTED;
        LOG_ERROR("time zone reload changed an existing transition", "zone", get_tz_name(),
                  "active", tz_tran_types[i], "requested", other_type[i], KR(ret));
      }
    }

    if (OB_SUCC(ret)
        && tz_tran_types.count() == other.get_tz_tran_types().count()) {
      is_equal = true;
    }
  }
  return ret;
}

int ObTimeZoneInfoPos::find_time_range(int64_t value,
    const common::ObIArray<ObTZTransitionTypeInfo> &tz_tran_types, int64_t &type_idx) const
{
  int ret = OB_SUCCESS;
  int64_t higher_bound = tz_tran_types.count();
  int64_t lower_bound = 0;
  int64_t i = 0;
  while (higher_bound - lower_bound > 1) {
    i = (lower_bound + higher_bound) >> 1;
    if (tz_tran_types.at(i).lower_time_ <= value) {
      lower_bound = i;
    } else {
      higher_bound = i;
    }
  }
  type_idx = lower_bound;
  return ret;
}

int ObTimeZoneInfoPos::find_revt_time_range(int64_t value,
    const common::ObIArray<ObTZRevertTypeInfo> &tz_revt_types, int64_t &type_idx) const
{
  int ret = OB_SUCCESS;
  int64_t higher_bound = tz_revt_types.count();
  int64_t lower_bound = 0;
  int64_t i = 0;
  while (higher_bound - lower_bound > 1) {
    i = (lower_bound + higher_bound) >> 1;
    if (tz_revt_types.at(i).lower_time_ <= value) {
      lower_bound = i;
    } else {
      higher_bound = i;
    }
  }
  type_idx = lower_bound;
  return ret;
}

int ObTimeZoneInfoPos::get_timezone_offset(int64_t value, int32_t &offset_sec,
    common::ObString &tz_abbr_str, int32_t &tran_type_id) const
{
  int ret = OB_SUCCESS;
  const common::ObSArray<ObTZTransitionTypeInfo> &tz_tran_types = get_tz_tran_types();
  int64_t type_cnt = tz_tran_types.count();
  int64_t type_idx = 0;
  if (OB_UNLIKELY(false == is_valid())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (0 == type_cnt
      || value < tz_tran_types.at(0).lower_time_) {
    offset_sec = default_type_.info_.offset_sec_;
    tz_abbr_str.assign_ptr(default_type_.info_.abbr_, static_cast<int32_t>(strlen(default_type_.info_.abbr_)));
    tran_type_id = default_type_.info_.tran_type_id_;
  } else if (OB_FAIL(find_time_range(value, tz_tran_types, type_idx))) {
  } else if (OB_UNLIKELY(type_idx < 0 || type_idx >= tz_tran_types.count())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    const ObTZTransitionStruct &info = tz_tran_types.at(type_idx).info_;
    offset_sec = info.offset_sec_;
    tz_abbr_str.assign_ptr(info.abbr_, static_cast<int32_t>(strlen(info.abbr_)));
    tran_type_id = info.tran_type_id_;
  }
  return ret;
}

int ObTimeZoneInfoPos::get_timezone_offset(int64_t value, int32_t &offset_sec) const
{
  common::ObString tz_abbr_str;
  int32_t tran_type_id = OB_INVALID_INDEX;
  return get_timezone_offset(value, offset_sec, tz_abbr_str, tran_type_id);
}

int ObTimeZoneInfoPos::find_offset_range(const int32_t tran_type_id,
    const common::ObIArray<ObTZTransitionTypeInfo> &tz_tran_types, int64_t &type_idx) const
{
  int ret = OB_SUCCESS;
  int64_t count = tz_tran_types.count();
  bool found = false;
  type_idx = OB_INVALID_INDEX;
  for (int64_t i = 0; !found && i < count; ++i) {
    if (tz_tran_types.at(i).info_.tran_type_id_ == tran_type_id) {
      found = true;
      type_idx = i;
    }
  }

  return ret;
}

int ObTimeZoneInfoPos::get_timezone_offset(const int32_t tran_type_id,
    common::ObString &tz_abbr_str, int32_t &offset_sec) const
{
  int ret = OB_SUCCESS;
  const common::ObSArray<ObTZTransitionTypeInfo> &tz_tran_types = get_tz_tran_types();
  int64_t type_idx = 0;
  if (OB_UNLIKELY(false == is_valid())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (tran_type_id == default_type_.info_.tran_type_id_) {
    offset_sec = default_type_.info_.offset_sec_;
    tz_abbr_str.assign_ptr(default_type_.info_.abbr_, static_cast<int32_t>(strlen(default_type_.info_.abbr_)));
  } else if (OB_FAIL(find_offset_range(tran_type_id, tz_tran_types, type_idx))) {
  } else if (OB_UNLIKELY(type_idx < 0 || type_idx >= tz_tran_types.count())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    const ObTZTransitionStruct &info = tz_tran_types.at(type_idx).info_;
    offset_sec = info.offset_sec_;
    tz_abbr_str.assign_ptr(info.abbr_, static_cast<int32_t>(strlen(info.abbr_)));
  }

  return ret;
}

int ObTimeZoneInfoPos::get_timezone_sub_offset(int64_t value, const ObString &tz_abbr_str,
    int32_t &offset_sec, int32_t &tz_id, int32_t &tran_type_id) const
{
  int ret = OB_SUCCESS;
  const common::ObSArray<ObTZRevertTypeInfo> &tz_revt_types = get_tz_revt_types();
  tz_id = static_cast<int32_t>(tz_id_);
  int64_t type_idx = 0;
  if (OB_UNLIKELY(!is_valid())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(find_revt_time_range(value, tz_revt_types, type_idx))) {
  } else if (OB_UNLIKELY(type_idx < 0 || type_idx >= tz_revt_types.count())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    const ObTZRevertTypeInfo &revt_type_info = tz_revt_types.at(type_idx);
    if (OB_UNLIKELY(revt_type_info.is_gap())) {//gap
      ret = OB_ERR_UNEXPECTED_TZ_TRANSITION;
    } else if (OB_UNLIKELY(revt_type_info.is_overlap())) {//overlap
      if (OB_LIKELY(tz_abbr_str.empty())) {
        if (error_on_overlap_time_) {
          ret = OB_ERR_UNEXPECTED_TZ_TRANSITION;
        } else {//if error_on_overlap_time_ == false,
        // Use standard offset here; the abbreviation path selects offset by abbreviation.
          offset_sec = revt_type_info.info_.offset_sec_;
          tran_type_id = revt_type_info.info_.tran_type_id_;
        }
      } else if (OB_FAIL(revt_type_info.get_offset_according_abbr(tz_abbr_str, offset_sec, tran_type_id))) {
        ret = OB_ERR_UNEXPECTED_TZ_TRANSITION;
      }
    } else if (revt_type_info.is_normal()) {//normal
      if (OB_LIKELY(tz_abbr_str.empty())) {
        offset_sec = revt_type_info.info_.offset_sec_;
        tran_type_id = revt_type_info.info_.tran_type_id_;
      } else if (OB_FAIL(revt_type_info.get_offset_according_abbr(tz_abbr_str, offset_sec, tran_type_id))) {
        ret = OB_ERR_UNEXPECTED_TZ_TRANSITION;
      }
    } else {
      ret = OB_ERR_UNEXPECTED;
    }
  }
  return ret;
}


int ObTimeZoneInfoPos::calc_revt_types()
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(false == is_valid())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    common::ObSArray<ObTZRevertTypeInfo> &tz_revt_types =  tz_revt_types_[get_curr_idx() % 2];
    tz_revt_types.reset();
    ObTZRevertTypeInfo revt_type_info;
    const common::ObSArray<ObTZTransitionTypeInfo> &tz_tran_types = get_tz_tran_types();

    //add first revert type, type info is from default type
    revt_type_info.type_class_ = ObTZRevertTypeInfo::NORMAL;
    revt_type_info.lower_time_ = DATETIME_MIN_VAL;
    if (OB_FAIL(revt_type_info.assign_normal(default_type_))) {
    } else if (OB_FAIL(tz_revt_types.push_back(revt_type_info))) {
    }

    for (int64_t i = 0; OB_SUCC(ret) && i < tz_tran_types.count(); ++i) {
      const ObTZTransitionTypeInfo &cur_tran_type_info = tz_tran_types.at(i);
      int64_t last_high_time = (cur_tran_type_info.lower_time_ - 1) + revt_type_info.info_.offset_sec_;
      int64_t cur_lower_time = cur_tran_type_info.lower_time_ + cur_tran_type_info.info_.offset_sec_;
      if (last_high_time + 1 > cur_lower_time) {//add overlap revert_type_info
        revt_type_info.type_class_ = ObTZRevertTypeInfo::OVERLAP;//no need reset revt_type_info, reuse the normal_type_info
        revt_type_info.lower_time_ = cur_lower_time;
        if (OB_FAIL(revt_type_info.assign_extra(cur_tran_type_info))) {
        } else if (OB_FAIL(tz_revt_types.push_back(revt_type_info))) {
        }
      } else if (last_high_time + 1 < cur_lower_time) {//add gap revert_type_info
        revt_type_info.reset();// type_info should be empty
        revt_type_info.type_class_ = ObTZRevertTypeInfo::GAP;
        revt_type_info.lower_time_ = last_high_time + 1;
        if (OB_FAIL(tz_revt_types.push_back(revt_type_info))) {
        }
      } else {/*do nothing*/}

      if (OB_SUCC(ret)) {
        //add normal revert_type_info
        bool is_overlap = ObTZRevertTypeInfo::OVERLAP == revt_type_info.type_class_;
        revt_type_info.reset();
        revt_type_info.type_class_ = ObTZRevertTypeInfo::NORMAL;
        revt_type_info.lower_time_ = is_overlap ? last_high_time + 1 : cur_lower_time;
        if (OB_FAIL(revt_type_info.assign_normal(cur_tran_type_info))) {
        } else if (OB_FAIL(tz_revt_types.push_back(revt_type_info))) {
        }
      }
    }//for
  }
  return ret;
}

int ObTimeZoneInfoPos::timezone_to_str(char *buf, const int64_t buf_len, int64_t &pos) const
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(buf) || OB_UNLIKELY(buf_len < 0) || OB_UNLIKELY(buf_len < pos)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    const size_t tz_len = strlen(tz_name_);
    if (OB_UNLIKELY((pos + tz_len + 1) > buf_len)) {
      ret = OB_BUF_NOT_ENOUGH;
    } else {
      memcpy(buf + pos, tz_name_, tz_len);
      pos += tz_len;
      buf[tz_len] = '\0';
    }
  }
  return ret;
}

void ObTimeZoneInfoPos::set_tz_type_attr(const lib::ObMemAttr &attr)
{
  tz_tran_types_[0].set_attr(attr);
  tz_tran_types_[1].set_attr(attr);
  tz_revt_types_[0].set_attr(attr);
  tz_revt_types_[1].set_attr(attr);
}

bool ObTimeZoneInfoPos::operator==(const ObTimeZoneInfoPos &other) const
{
  bool same = (tz_id_ == other.tz_id_
              && default_type_ == other.default_type_)
              && curr_idx_ == other.curr_idx_
              && (0 == curr_idx_ || 1 == curr_idx_)
              && 0 == STRCASECMP(tz_name_, other.tz_name_);
  if (same) {
    same = tz_tran_types_[curr_idx_].count() == other.tz_tran_types_[curr_idx_].count()
           && tz_revt_types_[curr_idx_].count() == other.tz_revt_types_[curr_idx_].count();
  }
  if (same) {
    for (int64_t i = 0; i < tz_tran_types_[curr_idx_].count() && same; i++) {
      same = tz_tran_types_[curr_idx_].at(i) == other.tz_tran_types_[curr_idx_].at(i);
    }
  }
  if (same) {
    for (int64_t i = 0; i < tz_revt_types_[curr_idx_].count() && same; i++) {
      same = tz_revt_types_[curr_idx_].at(i) == other.tz_revt_types_[curr_idx_].at(i);
    }
  }
  return same;
}

OB_DEF_SERIALIZE(ObTimeZoneInfoPos)
{
  int ret = OB_SUCCESS;
  ObString tz_name_str(static_cast<ObString::obstr_size_t>(strlen(tz_name_)), tz_name_);
  const common::ObSArray<ObTZTransitionTypeInfo> &tz_tran_types = get_tz_tran_types();
  const common::ObSArray<ObTZRevertTypeInfo> &tz_revt_types = get_tz_revt_types();
  LST_DO_CODE(OB_UNIS_ENCODE, tz_id_, default_type_, tz_tran_types, tz_revt_types, tz_name_str);
  return ret;
}

OB_DEF_DESERIALIZE(ObTimeZoneInfoPos)
{
  int ret = OB_SUCCESS;
  ObString tz_name_str;
  curr_idx_ = 0;
  common::ObSArray<ObTZTransitionTypeInfo> &tz_tran_types = tz_tran_types_[0];
  common::ObSArray<ObTZRevertTypeInfo> &tz_revt_types = tz_revt_types_[0];
  LST_DO_CODE(OB_UNIS_DECODE, tz_id_, default_type_, tz_tran_types,
              tz_revt_types, tz_name_str);
  if(OB_FAIL(ret)) {
  } else if (OB_UNLIKELY(tz_name_str.length() + 1 > OB_MAX_TZ_NAME_LEN)) {
    ret = OB_ERR_UNEXPECTED;
    LOG_WARN("invalid tz_name_str", K(tz_name_str));
  } else {
    MEMCPY(tz_name_, tz_name_str.ptr(), tz_name_str.length());
    tz_name_[tz_name_str.length()] = 0;
  }
  return ret;
}

OB_DEF_SERIALIZE_SIZE(ObTimeZoneInfoPos)
{
  int64_t len = 0;
  ObString tz_name_str(static_cast<ObString::obstr_size_t>(strlen(tz_name_)), tz_name_);
  LST_DO_CODE(OB_UNIS_ADD_LEN, tz_id_, default_type_, get_tz_tran_types(), get_tz_revt_types(), tz_name_str);
  return len;
}


void ObTZIDPosAlloc::free_value(ObTimeZoneInfoPos *tz_info)
{
  op_free(tz_info);
  tz_info = NULL;
}

ObTZIDHashNode* ObTZIDPosAlloc::alloc_node(ObTimeZoneInfoPos *value)
{
  UNUSED(value);
  return op_alloc(ObTZIDHashNode);
}

void ObTZIDPosAlloc::free_node(ObTZIDHashNode *node)
{
  op_free(node);
}


void ObTZNameIDAlloc::free_value(ObTZNameIDInfo *info)
{
  op_free(info);
  info = NULL;
}

ObTZNameHashNode* ObTZNameIDAlloc::alloc_node(ObTZNameIDInfo *value)
{
  UNUSED(value);
  return op_alloc(ObTZNameHashNode);
}

void ObTZNameIDAlloc::free_node(ObTZNameHashNode *node)
{
  op_free(node);
}

int ObTZInfoMap::init(const lib::ObMemAttr &attr)
{
  // offset_map will be init in ObTimeZoneInfoManager when necessary
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(inited_)) {
    ret = OB_INIT_TWICE;
  } else if (OB_FAIL(id_map_buf_.init(attr))) {
  } else if (OB_FAIL(name_map_buf_.init(attr))) {
  } else {
    inited_ = true;
  }
  return ret;
}

void ObTZInfoMap::destroy()
{
  id_map_ = NULL;
  name_map_ = NULL;
  offset_map_ = NULL;
  id_map_buf_.destroy();
  name_map_buf_.destroy();
  offset_map_buf_.destroy();
}



int ObTZInfoMap::get_tz_info_by_id(const int64_t tz_id, ObTimeZoneInfoPos &tz_info_by_id)
{
  int ret = OB_SUCCESS;
  ObTimeZoneInfoPos *tmp_tz_info = NULL;
  if (OB_FAIL(id_map_->get(tz_id, tmp_tz_info))) {
  } else if (OB_FAIL(tz_info_by_id.assign(*tmp_tz_info))) {
  } else {
  }
  if (NULL != tmp_tz_info) {
    id_map_->revert(tmp_tz_info);
  }
  return ret;
}

int ObTZInfoMap::get_tz_info_by_name(const ObString &tz_name, ObTimeZoneInfoPos &tz_info_by_name)
{
  int ret = OB_SUCCESS;
  ObTZNameIDInfo *name_id_info = NULL;
  if (OB_FAIL(name_map_->get(ObTZNameKey(tz_name), name_id_info))) {
  } else if (OB_FAIL(get_tz_info_by_id(name_id_info->tz_id_, tz_info_by_name))) {
  } else {
  }

  if (OB_ENTRY_NOT_EXIST == ret) {
    ret = OB_ERR_UNKNOWN_TIME_ZONE;
  }

  if (NULL != name_id_info) {
    name_map_->revert(name_id_info);
    name_id_info = NULL;
  }

  return ret;
}

// get value pointer of id_map_, only used for updating ObTimeZoneInfoPos by ObTimeZoneInfoManager.
int ObTZInfoMap::get_tz_info_by_id(const int64_t tz_id, ObTimeZoneInfoPos *&tz_info_by_id)
{
  int ret = OB_SUCCESS;
  if (OB_NOT_NULL(tz_info_by_id)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(id_map_->get(tz_id, tz_info_by_id))) {
  }
  return ret;
}

int ObTZInfoMap::get_tz_info_by_name(const ObString &tz_name, ObTimeZoneInfoPos *&tz_info_by_name)
{
  int ret = OB_SUCCESS;
  ObTZNameIDInfo *name_id_info = NULL;
  if (OB_NOT_NULL(tz_info_by_name)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(name_map_->get(ObTZNameKey(tz_name), name_id_info))) {
  } else if (OB_FAIL(get_tz_info_by_id(name_id_info->tz_id_, tz_info_by_name))) {
  }
  if (OB_ENTRY_NOT_EXIST == ret) {
    ret = OB_ERR_UNKNOWN_TIME_ZONE;
  }
  if (NULL != name_id_info) {
    name_map_->revert(name_id_info);
    name_id_info = NULL;
  }

  return ret;
}

int ObTZInfoMap::get_offset_by_couple_tz_name(int64_t timestamp_data, const common::ObString &tz_str_s, const common::ObString &tz_str_d, int32_t &offset)
{
  int ret = OB_SUCCESS;
  ObTZNameIDInfo *name_id_info_s = NULL;
  ObTZNameIDInfo *name_id_info_d = NULL;
  ObTZOffsetValue offset_info;
  if (0 == offset_map_->size()) {
    ret = OB_HASH_NOT_EXIST;
    LOG_DEBUG("offset map is empty", K(ret),K(offset_map_->size()), K(offset_map_), K(&offset_map_buf_), K(tz_str_s), K(tz_str_d), K(offset_info));
  } else if (OB_FAIL(name_map_->get(ObTZNameKey(tz_str_s), name_id_info_s))) {
  } else if (OB_FAIL(name_map_->get(ObTZNameKey(tz_str_d), name_id_info_d))) {
  } else if (OB_FAIL(offset_map_->get_refactored(ObTZOffsetKey(name_id_info_s->tz_id_, name_id_info_d->tz_id_), offset_info))) {
  } else {
    offset = offset_info.offset_;
  }
  if (OB_HASH_NOT_EXIST == ret || OB_ENTRY_NOT_EXIST == ret) {
    ret = OB_ERR_UNKNOWN_TIME_ZONE;
  }
  if (NULL != name_id_info_s) {
    name_map_->revert(name_id_info_s);
    name_id_info_s = NULL;
  }
  if (NULL != name_id_info_d) {
    name_map_->revert(name_id_info_d);
    name_id_info_d = NULL;
  }

  return ret;
}

void ObTZInfoMap::revert_tz_info_pos(ObTimeZoneInfoPos *&tz_info)
{
  if (NULL != tz_info) {
    id_map_->revert(tz_info);
    tz_info = NULL;
  }
}

void ObTimeZoneInfoWrap::set_tz_info_map(const ObTZInfoMap *tz_info_map)
{
  tz_info_pos_.set_tz_info_map(tz_info_map);
  tz_info_offset_.set_tz_info_map(tz_info_map);
}

void ObTimeZoneInfoWrap::reset()
{
  tz_info_pos_.reset();
  tz_info_offset_.reset();
  tz_info_ = NULL;
  class_ = NONE;
  cur_version_ = 0;
  error_on_overlap_time_ = false;
}

int ObTimeZoneInfoWrap::init_time_zone(const ObString &str_val, const int64_t curr_version,
    ObTZInfoMap &tz_info_map)
{
  int ret = OB_SUCCESS;
  int32_t offset = 0;
  set_tz_info_map(&tz_info_map);
  cur_version_ = curr_version;
  int ret_more = OB_SUCCESS;

  if (OB_FAIL(ObTimeConverter::str_to_offset(str_val, offset, ret_more, true))) {
    if (ret != OB_ERR_UNKNOWN_TIME_ZONE) {
    }
  }

  if (OB_SUCC(ret)) {//set offset time zone
    tz_info_offset_.set_offset(offset);
    tz_info_ = &tz_info_offset_;
    tz_info_->set_error_on_overlap_time(error_on_overlap_time_);
    class_ = OFFSET;
  } else if (OB_ERR_UNKNOWN_TIME_ZONE == ret) {
    ObCollationType coll_type = ObCharset::get_default_collation(ObCharset::get_default_charset());
    int32_t no_sp_len = static_cast<int32_t>(ObCharset::strlen_byte_no_sp(coll_type,
                                                                          str_val.ptr(),
                                                                          str_val.length()));
    ObString tz_name(no_sp_len, str_val.ptr());
    tz_name = tz_name.trim();

    if (OB_FAIL(tz_info_map.get_tz_info_by_name(tz_name, tz_info_pos_))) {
    }

    if (OB_ENTRY_NOT_EXIST == ret) {
      ret = OB_ERR_UNKNOWN_TIME_ZONE;
    } else if (OB_SUCC(ret)) {
      tz_info_ = &tz_info_pos_;
      tz_info_->set_error_on_overlap_time(error_on_overlap_time_);
      class_ = POSITION;
    }
  }
  return ret;
}

int ObTimeZoneInfoWrap::set_error_on_overlap_time(bool is_error)
{
  int ret = OB_SUCCESS;
  error_on_overlap_time_ = is_error;
  if (OB_UNLIKELY(tz_info_ != NULL)) {//When the system first loads_system_variable, tz_info may be negative}
    tz_info_->set_error_on_overlap_time(is_error);
  }
  return ret;
}

OB_DEF_SERIALIZE(ObTimeZoneInfoWrap)
{
  int ret = OB_SUCCESS;
  if (class_ == OFFSET) {
    LST_DO_CODE(OB_UNIS_ENCODE, class_, cur_version_, error_on_overlap_time_);
    LST_DO_CODE(OB_UNIS_ENCODE, tz_info_offset_);
  } else if (class_ == POSITION) {
    LST_DO_CODE(OB_UNIS_ENCODE, class_, cur_version_, error_on_overlap_time_);
    LST_DO_CODE(OB_UNIS_ENCODE, tz_info_pos_);
  } else {
    ret = OB_ERR_UNEXPECTED;
  }
  LOG_DEBUG("OB_DEF_SERIALIZE", KPC(this), KCSTRING(lbt()), K(ret));
  return ret;
}

OB_DEF_DESERIALIZE(ObTimeZoneInfoWrap)
{
  int ret = OB_SUCCESS;
  LST_DO_CODE(OB_UNIS_DECODE, class_, cur_version_, error_on_overlap_time_);
  if (POSITION == class_) {
    LST_DO_CODE(OB_UNIS_DECODE, tz_info_pos_);
    tz_info_ = &tz_info_pos_;
  } else if (OFFSET == class_) {
    LST_DO_CODE(OB_UNIS_DECODE, tz_info_offset_);
    tz_info_ = &tz_info_offset_;
  } else {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

OB_DEF_SERIALIZE_SIZE(ObTimeZoneInfoWrap)
{
  int64_t len = 0;
  LST_DO_CODE(OB_UNIS_ADD_LEN, class_, cur_version_, error_on_overlap_time_);
  if (POSITION == class_) {
    LST_DO_CODE(OB_UNIS_ADD_LEN, tz_info_pos_);
  } else if (OFFSET == class_) {
    LST_DO_CODE(OB_UNIS_ADD_LEN, tz_info_offset_);
  }
  return len;
}

int ObTimeZoneInfoWrap::deep_copy(const ObTimeZoneInfoWrap &tz_inf_wrap)
{
  int ret = OB_SUCCESS;
  if (this != &tz_inf_wrap) {
    reset();
    if (OB_FAIL(tz_info_pos_.assign(tz_inf_wrap.tz_info_pos_))) {
    } else if (OB_FAIL(tz_info_offset_.assign(tz_inf_wrap.tz_info_offset_))) {
    } else {
      set_tz_info_map(tz_inf_wrap.tz_info_offset_.get_tz_info_map());
      class_ = tz_inf_wrap.class_;
      cur_version_ = tz_inf_wrap.cur_version_;
      error_on_overlap_time_ = tz_inf_wrap.error_on_overlap_time_;
      if (POSITION == tz_inf_wrap.class_) {
        tz_info_ = &tz_info_pos_;
      } else if (OFFSET == tz_inf_wrap.class_) {
        tz_info_ = &tz_info_offset_;
      } else {
        ret = OB_ERR_UNEXPECTED;
      }
    }
  }
  return ret;
}

} // end of common
} // end of oceanbase
