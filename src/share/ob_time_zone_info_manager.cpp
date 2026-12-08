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
#include "lib/utility/ob_fast_convert.h"  // ObFastAtoi, previously hidden behind a transitive include(free within lib)
#include "common/mysqlclient/ob_mysql_proxy.h"
#include "share/ob_sql_client_decorator.h"

using namespace oceanbase::share;
namespace oceanbase
{
namespace common
{

const char *ObTimeZoneInfoManager::FETCH_TZ_INFO_SQL =
    "SELECT * "
    "FROM ("
    "SELECT t1.time_zone_id, t1.name, t3.transition_time, t2.offset, t2.is_dst, "
    "t2.transition_type_id, t2.abbreviation, "
    "row_number() over (partition by t1.name, t3.transition_time order by t2.transition_type_id) as tran_row_number "
    "FROM oceanbase.__all_time_zone_name t1 "
    "JOIN oceanbase.__all_time_zone_transition_type t2 "
    "ON t1.time_zone_id = t2.time_zone_id "
    "LEFT JOIN oceanbase.__all_time_zone_transition t3 "
    "ON t2.time_zone_id = t3.time_zone_id "
    "  AND t2.transition_type_id=t3.transition_type_id "
    ") tz_info WHERE tz_info.tran_row_number = 1 "
    "ORDER BY tz_info.time_zone_id, tz_info.name, tz_info.transition_time ";

static int allocate_timezone_map(ObTZMapWrap &snapshot)
{
  int ret = OB_SUCCESS;
  ObTZInfoMap *map = OB_NEW(ObTZInfoMap, "TZInfoMgrMap");
  if (OB_ISNULL(map)) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    snapshot.set_tz_map(map);
    ret = map->init(ObMemAttr("TZInfoMgrMap"));
  }
  return ret;
}

int ObTimeZoneInfoManager::init()
{
  return allocate_timezone_map(active_);
}

void ObTimeZoneInfoManager::acquire_snapshot(ObTZMapWrap &snapshot)
{
  SpinRLockGuard guard(snapshot_lock_);
  snapshot = active_;
}

// Live reloads retain rules for names omitted from the input, as before.
int ObTimeZoneInfoManager::copy_missing_rules(ObTZInfoMap &previous, ObTZInfoMap &candidate)
{
  int ret = OB_SUCCESS;
  ObTZInfoIDPosMap::Iterator iter(*previous.id_map_);
  ObTimeZoneInfoPos *zone = nullptr;
  while (OB_SUCC(ret) && iter.next(zone) != nullptr) {
    ObTimeZoneInfoPos *existing = nullptr;
    ret = candidate.get_tz_info_by_id(zone->get_tz_id(), existing);
    if (OB_ENTRY_NOT_EXIST == ret) {
      ret = insert_rule(*zone, candidate);
    }
    candidate.revert_tz_info_pos(existing);
    iter.revert(zone);
  }
  return ret;
}

int ObTimeZoneInfoManager::fetch_time_zone_info()
{
  int ret = OB_SUCCESS;
  ObTZMapWrap previous;
  ObTZMapWrap candidate;
  acquire_snapshot(previous);
  if (OB_FAIL(allocate_timezone_map(candidate))) {
  } else {
    // A single SELECT reads all three rule tables at the same committed snapshot.
    SMART_VAR(ObMySQLProxy::MySQLResult, res) {
      sqlclient::ObMySQLResult *result = nullptr;
      if (OB_FAIL(sql_proxy_.read(res, FETCH_TZ_INFO_SQL))) {
      } else if (OB_ISNULL(result = res.get_result())) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(fill_tz_info_map(*result, *previous.get_tz_map(), *candidate.get_tz_map()))) {
      } else if (OB_FAIL(copy_missing_rules(*previous.get_tz_map(), *candidate.get_tz_map()))) {
      } else if (OB_FAIL(calc_tz_info_offsets(*candidate.get_tz_map()))) {
      } else {
        SpinWLockGuard guard(snapshot_lock_);
        active_ = candidate;
      }
    }
  }
  return ret;
}

int ObTimeZoneInfoManager::insert_rule(const ObTimeZoneInfoPos &zone, ObTZInfoMap &map)
{
  int ret = OB_SUCCESS;
  ObTimeZoneInfoPos *entry = nullptr;
  ObTZNameIDInfo *name = nullptr;
  if (OB_ISNULL(entry = op_alloc(ObTimeZoneInfoPos))
      || OB_ISNULL(name = op_alloc(ObTZNameIDInfo))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    entry->set_tz_type_attr(ObMemAttr("TZInfoArray"));
    name->set(zone.get_tz_id(), zone.get_tz_name());
    if (OB_FAIL(entry->assign(zone))) {
    } else if (OB_FAIL(map.id_map_->insert_and_get(zone.get_tz_id(), entry))) {
    } else {
      map.id_map_->revert(entry);
      entry = nullptr;
      if (OB_SUCC(map.name_map_->insert_and_get(zone.get_tz_name(), name))) {
        map.name_map_->revert(name);
        name = nullptr;
      }
    }
  }
  if (entry != nullptr) { op_free(entry); }
  if (name != nullptr) { op_free(name); }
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
  } else if (tz_info_map.id_map_->count() > 0) {
    ObMemAttr attr("TZInfoMgrMap");
    if (tz_info_map.offset_map_buf_.created()) {
      tz_info_map.offset_map_buf_.clear();
    } else if (OB_FAIL(tz_info_map.offset_map_buf_.create(ObTZInfoMap::TZ_OFFSET_BUCKET_NUM, attr))) {
    }
    tz_info_map.offset_map_ = &tz_info_map.offset_map_buf_;
    ObTZInfoIDPosMap::Iterator iter(*tz_info_map.id_map_);
    ObTimeZoneInfoPos *tz_pos = NULL;
    ObTZOffsetValue offset_value;
    // The pair cache is an optimization. Bound it independently of the rule set.
    const int64_t max_cached_zones = 600;
    for (int64_t i = 0; OB_SUCC(ret) && i < max_cached_zones && iter.next(tz_pos) != nullptr; ++i) {
      // Only cache pairs whose reverse lookup has one range for all local times.
      if (tz_pos->get_tz_revt_types().count() == 1) {
        ObTZInfoIDPosMap::Iterator inner_iter(*tz_info_map.id_map_);
        ObTimeZoneInfoPos *destination = nullptr;
        for (int64_t j = 0; OB_SUCC(ret) && j < max_cached_zones && inner_iter.next(destination) != nullptr; ++j) {
          if (tz_pos != destination && destination->get_tz_revt_types().count() == 1) {
            ObTZOffsetKey key(tz_pos->get_tz_id(), destination->get_tz_id());
            offset_value.set(destination->get_default_trans_type().info_.offset_sec_
                             - tz_pos->get_default_trans_type().info_.offset_sec_);
            ret = tz_info_map.offset_map_buf_.set_refactored(key, offset_value);
          }
          inner_iter.revert(destination);
        }
      }
      iter.revert(tz_pos);
    }
  }
  return ret;
}

int ObTimeZoneInfoManager::fill_tz_info_map(sqlclient::ObMySQLResult &result,
    ObTZInfoMap &previous, ObTZInfoMap &candidate)
{
  int ret = OB_SUCCESS;
  ObString tz_name_str;
  ObString tz_abbr_str;
  int64_t next_id = previous.id_map_->count() + 1;
  ObTZTransitionTypeInfo tz_tran_type;
  ObTimeZoneInfoPos tz_info;
  ObArray<ObTZTransitionTypeInfo> types_with_null;
  auto finish_zone = [&]() -> int {
    int ret = OB_SUCCESS;
    ObTimeZoneInfoPos *stored = nullptr;
    bool identical = false;
    if (types_with_null.count() == 0) {
      // No rows have been accumulated yet.
    } else {
      ret = previous.get_tz_info_by_name(tz_info.get_tz_name(), stored);
      if (ret == OB_ERR_UNKNOWN_TIME_ZONE) {
        if (!ObOTimestampData::is_valid_tz_id(next_id)) {
          ret = OB_SIZE_OVERFLOW;
        } else {
          tz_info.set_tz_id(next_id++);
          ret = OB_SUCCESS;
        }
      } else if (OB_SUCC(ret)) {
        tz_info.set_tz_id(stored->get_tz_id());
      }
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(prepare_tz_info(types_with_null, tz_info))) {
      } else if (stored != nullptr && OB_FAIL(stored->compare_upgrade(tz_info, identical))) {
      } else {
        ret = insert_rule(tz_info, candidate);
      }
      previous.revert_tz_info_pos(stored);
    }
    return ret;
  };
  bool is_tran_time_null = false;
  while(OB_SUCC(ret) && OB_SUCC(result.next())) {
    tz_tran_type.reset();
    is_tran_time_null = false;
    tz_name_str.reset();
    tz_abbr_str.reset();
    EXTRACT_VARCHAR_FIELD_MYSQL(result, "name", tz_name_str)
    EXTRACT_INT_FIELD_MYSQL(result, "transition_type_id", tz_tran_type.info_.tran_type_id_, int32_t);
    EXTRACT_VARCHAR_FIELD_MYSQL(result, "abbreviation", tz_abbr_str)
    EXTRACT_INT_FIELD_MYSQL(result, "offset", tz_tran_type.info_.offset_sec_, int32_t);
    EXTRACT_BOOL_FIELD_MYSQL(result, "is_dst", tz_tran_type.info_.is_dst_);

    if (OB_SUCC(ret)) {
      int64_t int_value = 0;
      if (OB_FAIL(result.get_int("transition_time", int_value))) {
        //is NULL transition time
        if (OB_ERR_NULL_VALUE == ret) {
          ret = OB_SUCCESS;
          is_tran_time_null = true;
        } else {
        }
      } else {
        tz_tran_type.lower_time_ = int_value;
      }
    }

    if (OB_SUCC(ret)) {
      if (tz_name_str.empty() || tz_name_str.length() >= OB_MAX_TZ_NAME_LEN) {
        ret = OB_SIZE_OVERFLOW;
      } else if (tz_abbr_str.empty() || tz_abbr_str.length() >= OB_MAX_TZ_ABBR_LEN) {
        ret = OB_SIZE_OVERFLOW;
      } else {
        tz_tran_type.set_tz_abbr(tz_abbr_str);
      }
    }


    //set tz_info_map and create new tz_info
    if (OB_FAIL(ret)) {
    } else if (!ObOTimestampData::is_valid_tran_type_id(tz_tran_type.info_.tran_type_id_)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (tz_name_str != tz_info.get_tz_name()) {
      if (OB_FAIL(finish_zone())) {
      } else {
        tz_info.reset();
        types_with_null.reset();
        ret = tz_info.set_tz_name(tz_name_str.ptr(), tz_name_str.length());
      }
    }

    //add transition_type to tz_info
    if (OB_SUCC(ret)) {
      if (OB_FAIL(types_with_null.push_back(tz_tran_type))) {
      } else if (!is_tran_time_null && OB_FAIL(tz_info.add_tran_type_info(tz_tran_type))) {
      } else {
      }
    }
  }//while
  if (OB_ITER_END == ret) {
    ret = finish_zone();
  }
  return ret;
}

}//common
}//oceanbase
