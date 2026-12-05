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
#include "ob_time_zone_info_manager.h"
#include "rust/table_access.h"

using namespace oceanbase::share;
namespace oceanbase
{
namespace common
{

int ObTimeZoneInfoManager::init()
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(inited_)) {
    ret = OB_INIT_TWICE;
  } else {
    ObMemAttr attr("TZInfoMgrMap");
    if (OB_FAIL(tz_info_map_.init(attr))) {
    } else {
      inited_ = true;
    }
  }
  return ret;
}


bool ObTimeZoneInfoManager::FillRequestTZInfoResult::operator() (
    ObTZIDKey key, ObTimeZoneInfoPos *tz_info)
{
  int ret = OB_SUCCESS;
  UNUSED(key);
  if (OB_ISNULL(tz_info)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(tz_result_.tz_array_.push_back(*tz_info))) {
  }
  return OB_SUCCESS == ret;
}

void ObTimeZoneInfoManager::TaskProcessThread::handle(void *task)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(task)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    TZInfoTask *tz_info_task = static_cast<TZInfoTask *>(task);
    if (OB_FAIL(tz_info_task->run_task())) {
    }
  }
}

int ObTimeZoneInfoManager::fetch_time_zone_info()
{
  int ret = OB_SUCCESS;
  lib::ObMutexGuard guard(refresh_lock_);
  const int64_t loaded = get_version();
  int64_t current_tz_version = loaded;
  if (!inited_ && OB_FAIL(init())) {
  } else if (OB_FAIL(fill_tz_info_map(current_tz_version))) {
  } else if (current_tz_version < loaded) {
    LOG_ERROR("current timezone version is lower than the loaded version",
      K(current_tz_version), K(loaded));
  } else if (current_tz_version > loaded && OB_FAIL(calc_tz_info_offsets(tz_info_map_))) {
  } else if (current_tz_version > loaded) {
    ATOMIC_STORE_REL(&last_version_, current_tz_version);
    LOG_INFO("successfully refreshed timezone information", K(current_tz_version),
             K(tz_info_map_.id_map_->size()));
  }

  if (OB_SUCC(ret)) {
    ATOMIC_STORE_REL(&is_usable_, true);
  }

  return ret;
}

int ObTimeZoneInfoManager::set_tz_info_map(ObTimeZoneInfoPos *&stored_tz_info,
    ObTimeZoneInfoPos &new_tz_info,
    ObTZInfoMap &tz_info_map)
{
  int ret = OB_SUCCESS;
  ObTimeZoneInfoPos *tz_pos_value = NULL;
  ObTZNameIDInfo *name_id_value = NULL;
  bool is_equal = false;
  lib::ObMemAttr attr1("TZInfoArray");
  if (NULL == stored_tz_info) {
    if (OB_ISNULL(tz_pos_value = op_alloc(ObTimeZoneInfoPos))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
      LOG_ERROR("fail to alloc memory for ObTimeZoneInfoPos ", K(ret));
    } else if (OB_ISNULL(name_id_value = op_alloc(ObTZNameIDInfo))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
      LOG_ERROR("fail to alloc memory for ObTZNameIDInfo ", K(ret));
    } else if (FALSE_IT(tz_pos_value->set_tz_type_attr(attr1))) {
    } else if (OB_FAIL(tz_pos_value->assign(new_tz_info))) {
    } else if (FALSE_IT(name_id_value->set(new_tz_info.get_tz_id(), new_tz_info.get_tz_name()))) {
    } else if (OB_FAIL(tz_info_map.id_map_->insert_and_get(new_tz_info.get_tz_id(), tz_pos_value))) {
    } else if (OB_FAIL(tz_info_map.name_map_->insert_and_get(new_tz_info.get_tz_name(), name_id_value))) {
      tz_info_map.id_map_->revert(tz_pos_value);
      tz_info_map.id_map_->del(new_tz_info.get_tz_id());
      tz_pos_value = NULL;
    } else {
      tz_info_map.id_map_->revert(tz_pos_value);
      tz_info_map.name_map_->revert(name_id_value);
      LOG_INFO("succ to add new time zone info", K(&tz_info_map), K(&(tz_info_map.name_map_)),
               KPC(name_id_value), KPC(tz_pos_value));
      tz_pos_value = NULL;
      name_id_value = NULL;
    }
  } else if (OB_FAIL(stored_tz_info->compare_upgrade(new_tz_info, is_equal))) {
  } else if (is_equal) {
    //do nothing
  } else {
    LOG_INFO("need to upgrade transition time", KPC(stored_tz_info), K(new_tz_info));
    common::ObSArray<ObTZTransitionTypeInfo> &next_tz_tran_types = stored_tz_info->get_next_tz_tran_types();
    common::ObSArray<ObTZRevertTypeInfo> &next_tz_revt_types = stored_tz_info->get_next_tz_revt_types();
    if (OB_FAIL(next_tz_tran_types.assign(new_tz_info.get_tz_tran_types()))) {
    } else if (OB_FAIL(next_tz_revt_types.assign(new_tz_info.get_tz_revt_types()))) {
    } else {
      stored_tz_info->inc_curr_idx();
    }
  }

  if (OB_FAIL(ret)) {
    if (NULL != tz_pos_value) {
      op_free(tz_pos_value);
      tz_pos_value = NULL;
    }
    if (NULL != name_id_value) {
      op_free(name_id_value);
      name_id_value = NULL;
    }
  }
  return ret;
}

int ObTimeZoneInfoManager::prepare_tz_info(const ObIArray<ObTZTransitionTypeInfo> &types_with_null,
                                           ObTimeZoneInfoPos &type_info)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(calc_default_tran_type(types_with_null, type_info))) {
  } else if (OB_FAIL(type_info.calc_revt_types())) {
  }
  return ret;
}

int ObTimeZoneInfoManager::calc_default_tran_type(const ObIArray<ObTZTransitionTypeInfo> &types_with_null,
                                                  ObTimeZoneInfoPos &type_info)
{
  int ret = OB_SUCCESS;
  int64_t type_count = types_with_null.count();
  int64_t i = 0;
  if (OB_UNLIKELY(type_count <= 0)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    for (; i <type_count && types_with_null.at(i).is_dst(); ++i) { /*do nothing*/ }
    i = (type_count == i ? 0 : i);
    if (OB_FAIL(type_info.set_default_tran_type(types_with_null.at(i)))) {
    }
  }
  return ret;
}

int ObTimeZoneInfoManager::calc_tz_info_offsets(ObTZInfoMap &tz_info_map)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(tz_info_map.id_map_)) {
    ret = OB_NOT_INIT;
  } else {
    ObMemAttr attr("TZInfoMgrMap");
    if (tz_info_map.offset_map_buf_.created()) {
      tz_info_map.offset_map_buf_.clear();
    } else if (OB_FAIL(tz_info_map.offset_map_buf_.create(ObTZInfoMap::TZ_OFFSET_BUCKET_NUM, attr))) {
    }
    tz_info_map.offset_map_ = &tz_info_map.offset_map_buf_;
    ObTZInfoIDPosMap::Iterator iter(*tz_info_map.id_map_);
    ObTimeZoneInfoPos *tz_pos = NULL;
    const int max_loop_cnt = 600;
    int outer_cnt = 0;
    ObTZOffsetValue offset_value;
    common::ObSArray<ObTZRevertTypeInfo> *tz_revt_ptr = NULL;
    while (OB_SUCC(ret) && (tz_pos = iter.next(tz_pos)) != NULL && (outer_cnt++ < max_loop_cnt)) {
      ObTZInfoIDPosMap::Iterator inner_iter(*tz_info_map.id_map_);
      ObTimeZoneInfoPos *inner_tz_pos = NULL;
      int inner_cnt = 0;
      int32_t id_invalid = OB_INVALID_INDEX;
      int64_t tmp_time = 1726765200; // a random timestamp
      while (OB_SUCC(ret) && (inner_tz_pos = inner_iter.next(inner_tz_pos)) != NULL && (inner_cnt++ < max_loop_cnt)) {
        // only calculate offset between two time zones with one transtion type
        if (tz_pos->get_tz_tran_types().size() > 1 || inner_tz_pos->get_tz_revt_types().size() > 1) {
          continue;
        }
        if (tz_pos->get_tz_id() != inner_tz_pos->get_tz_id()) {
          int32_t off_diff_s = 0;
          int32_t off_diff_d = 0;
          if (OB_FAIL(inner_tz_pos->get_timezone_sub_offset(tmp_time, ObString(), off_diff_d, id_invalid, id_invalid))) {
          } else if (OB_FAIL(tz_pos->get_timezone_sub_offset(tmp_time, ObString(), off_diff_s, id_invalid, id_invalid))) {
          }
          ObTZOffsetKey offset_key(tz_pos->get_tz_id(), inner_tz_pos->get_tz_id());
          offset_value.set(off_diff_d-off_diff_s);
          if (OB_FAIL(ret)) {
          } else if (OB_FAIL(tz_info_map.offset_map_buf_.set_refactored(offset_key, offset_value))) {
          }
        }
        if (NULL != inner_tz_pos) {
          inner_iter.revert(inner_tz_pos);
        }
      }
      iter.revert(tz_pos);
    }
  }
  return ret;
}

int ObTimeZoneInfoManager::fill_tz_info_map(int64_t &version)
{
  ObTimeZoneInfoPos tz_info;
  ObTimeZoneInfoPos *stored_tz_info = nullptr;
  ObArray<ObTZTransitionTypeInfo> types_with_null;
  table_access::TimeZoneSink sink([&](const table_access::TimeZoneTransition &record) -> int32_t {
    int ret = OB_SUCCESS;
    ObTZTransitionTypeInfo tz_tran_type;
    const int64_t inner_tz_id = static_cast<int64_t>(record.zone);
    const ObString tz_name_str(static_cast<int32_t>(record.name.size()),
                               reinterpret_cast<const char *>(record.name.data()));
    const ObString tz_abbr_str(static_cast<int32_t>(record.abbreviation.size()),
                               reinterpret_cast<const char *>(record.abbreviation.data()));
    tz_tran_type.info_.tran_type_id_ = record.kind;
    tz_tran_type.info_.offset_sec_ = record.offset;
    tz_tran_type.info_.is_dst_ = record.is_dst;
    if (record.timed) {
      tz_tran_type.lower_time_ = record.at;
    }

    if (tz_name_str.empty() || tz_name_str.length() >= OB_MAX_TZ_NAME_LEN ||
        tz_abbr_str.empty() || tz_abbr_str.length() >= OB_MAX_TZ_ABBR_LEN) {
      return OB_SIZE_OVERFLOW;
    }
    tz_tran_type.set_tz_abbr(tz_abbr_str);

    if (OB_UNLIKELY(!ObOTimestampData::is_valid_tz_id(static_cast<int32_t>(inner_tz_id)))
        || OB_UNLIKELY(!ObOTimestampData::is_valid_tran_type_id(tz_tran_type.info_.tran_type_id_))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (inner_tz_id != tz_info.get_tz_id()) {
      if (tz_info.is_valid()) {//not the first record
        if (OB_FAIL(prepare_tz_info(types_with_null, tz_info))) {
        } else if (OB_FAIL(set_tz_info_map(stored_tz_info, tz_info, tz_info_map_))) {
        } else {
          tz_info.reset();
          types_with_null.reset();
          tz_info_map_.id_map_->revert(stored_tz_info);
          stored_tz_info = NULL;
        }
      }
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(tz_info.set_tz_name(tz_name_str.ptr(), tz_name_str.length()))) {
      } else {
        tz_info.set_tz_id(inner_tz_id);
      }

      if (OB_FAIL(ret)) {
      } else if (OB_NOT_NULL(stored_tz_info)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(tz_info_map_.get_tz_info_by_name(tz_name_str, stored_tz_info))) {
        if (OB_ERR_UNKNOWN_TIME_ZONE == ret) {
          ret = OB_SUCCESS;
        } else {
        }
      } else if (OB_UNLIKELY(stored_tz_info->get_tz_id() != inner_tz_id)) {
        ret = OB_ERR_UNEXPECTED;
      }
    }

    //add transition_type to tz_info
    if (OB_SUCC(ret)) {
      if (OB_FAIL(types_with_null.push_back(tz_tran_type))) {
      } else if (record.timed && OB_FAIL(tz_info.add_tran_type_info(tz_tran_type))) {
      } else {
      }
    }
    return ret;
  });
  int ret = table_access::load_timezone_transitions(version, sink, version);
  if (OB_FAIL(ret)) {
  } else if (tz_info.is_valid()) {
    if (OB_FAIL(prepare_tz_info(types_with_null, tz_info))) {
    } else if (OB_FAIL(set_tz_info_map(stored_tz_info, tz_info, tz_info_map_))) {
    }
  }

  tz_info_map_.id_map_->revert(stored_tz_info);
  stored_tz_info = NULL;
  return ret;
}

int ObTimeZoneInfoManager::find_time_zone_info(const common::ObString &tz_name, ObTimeZoneInfoPos &tz_info)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(tz_info_map_.get_tz_info_by_name(tz_name, tz_info))) {
    if (OB_ENTRY_NOT_EXIST == ret) {
      ret = OB_ERR_UNKNOWN_TIME_ZONE;
    }
  }
  return ret;
}

OB_SERIALIZE_MEMBER(ObRequestTZInfoArg, obs_addr_);


OB_SERIALIZE_MEMBER(ObRequestTZInfoResult, last_version_, tz_array_);

}//common
}//oceanbase
