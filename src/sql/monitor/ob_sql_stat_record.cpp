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

#define USING_LOG_PREFIX SQL

#include "sql/monitor/ob_sql_stat_record.h"
#include "sql/engine/ob_physical_plan.h"
#include "sql/session/ob_sql_session_info.h"
#include "lib/atomic/ob_atomic.h"
#include "sql/ob_sql_context.h"
#include "lib/allocator/page_arena.h"   // ObArenaAllocator
#include "lib/time/ob_tsc_timestamp.h"
#include "query/runtime/ob_query_runtime_environment.h"
#include "query/plan_cache/ob_plan_cache_access_service.h"
#include "share/ob_server_struct.h"

using namespace oceanbase::common;

namespace oceanbase
{
namespace sql
{
int ObSqlStatRecordKey::deep_copy(common::ObIAllocator &allocator, const ObILibCacheKey &other)
{
  UNUSED(allocator);
  int ret = OB_SUCCESS;
  if (OB_FAIL(deep_copy(other))) {
  }
  return ret;
}

int ObSqlStatRecordKey::deep_copy(const ObILibCacheKey &other)
{
  int ret = OB_SUCCESS;
  const ObSqlStatRecordKey &sql_stat_key = static_cast<const ObSqlStatRecordKey&>(other);
  MEMCPY(sql_id_, sql_stat_key.sql_id_, common::OB_MAX_SQL_ID_LENGTH);
  plan_hash_  = sql_stat_key.plan_hash_;
  namespace_ = sql_stat_key.namespace_;
  source_addr_ = sql_stat_key.source_addr_;
  return ret;
}

uint64_t ObSqlStatRecordKey::hash() const
{
  uint64_t hash_val = 0;
  hash_val = source_addr_.hash();
  hash_val = murmurhash(&plan_hash_, sizeof(plan_hash_), hash_val);
  hash_val = common::murmurhash(&sql_id_, common::OB_MAX_SQL_ID_LENGTH, hash_val);
  return hash_val;
}

int ObSqlStatRecordKey::hash(uint64_t &hash_val) const
{
  hash_val = hash();
  return OB_SUCCESS;
}

bool ObSqlStatRecordKey::is_equal(const ObILibCacheKey &other) const
{
  const ObSqlStatRecordKey &sql_stat_key = static_cast<const ObSqlStatRecordKey&>(other);
  bool cmp_ret = (0 == MEMCMP(sql_id_, sql_stat_key.sql_id_, common::OB_MAX_SQL_ID_LENGTH))
                    && (sql_stat_key.plan_hash_  == plan_hash_)
                    && (sql_stat_key.source_addr_  == source_addr_);
  return cmp_ret;
}

void SqlStatParsingInfo::capture(const ObSQLSessionInfo &session)
{
  sql_type_ = session.get_stmt_type();
  collation_ = session.get_local_collation_connection();
  db_id_ = session.get_database_id();
  user_id_ = session.get_user_id();
  const ObString db_name = session.get_database_name();
  const int64_t length = std::min<int64_t>(db_name.length(), OB_MAX_DATABASE_NAME_LENGTH);
  if (length > 0) {
    MEMCPY(db_name_, db_name.ptr(), length);
  }
  db_name_[length] = '\0';
}

int ObSqlStatInfo::init(const ObSqlStatRecordKey &key, const ObSQLSessionInfo &session_info,
                      const ObString &sql)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(key_.deep_copy(key))) {
  } else {
    parsing_info_.capture(session_info);
    write_query_sql(sql);
  }
  return ret;
}

void ObSqlStatInfo::init_from_plan(const ObPhysicalPlan &plan, const char *sql_id,
                                   const SqlStatParsingInfo &parsing_info)
{
  key_.reset();
  MEMCPY(key_.sql_id_, sql_id, common::OB_MAX_SQL_ID_LENGTH);
  key_.set_plan_hash(plan.get_plan_hash_value());
  plan_id_ = plan.get_plan_id();
  plan_type_ = plan.get_plan_type();
  first_load_time_ = plan.stat_.gen_time_;
  parsing_info_ = parsing_info;
  write_query_sql(plan.need_param() ? plan.stat_.stmt_ : plan.stat_.raw_sql_);
}

void ObSqlStatInfo::write_query_sql(const ObString &sql)
{
  if (nullptr != query_sql_) {
    query_sql_[0] = '\0';
    if (!sql.empty()) {
      sql.to_string(query_sql_, OB_MAX_SQL_STAT_QUERY_SQL_LEN);
    }
  }
}

void ObSqlStatInfo::reset()
{
  key_.reset();
  plan_id_ = 0;
  plan_type_ = 0;
  parsing_info_ = SqlStatParsingInfo{};
  if (nullptr != query_sql_) {
    query_sql_[0] = '\0';
  }
  first_load_time_ = 0;
}

int ObSqlStatInfo::assign(const ObSqlStatInfo &other)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(key_.deep_copy(other.get_key()))) {
  } else {
    plan_id_ = other.plan_id_;
    plan_type_ = other.plan_type_;
    parsing_info_ = other.parsing_info_;
    if (nullptr != query_sql_) {
      MEMCPY(query_sql_, other.get_query_sql(), STRLEN(other.get_query_sql()) + 1);
    }
    first_load_time_ = other.first_load_time_;
  }
  return ret;
}

ObExecutingSqlStatRecord::ObExecutingSqlStatRecord()
{
  reset();
}

#define RECORD_ITEM(se, di, runtime_environment)                                                   \
  do {                                                                                             \
    elapsed_time_##se##_ = rdtsc() * 1000 /                                                        \
        query::query_cpu_frequency_khz(runtime_environment);                                       \
  } while (0);

void ObExecutingSqlStatRecord::reset()
{
  is_in_retry_ = false;
  is_plan_cache_hit_ = false;
#define DEF_SQL_STAT_ITEM_INIT(def_name)           \
  def_name##_start_ = 0;                             \
  def_name##_end_ = 0;
  DEF_SQL_STAT_ITEM_INIT(elapsed_time);
  DEF_SQL_STAT_ITEM_INIT(rows_processed);
  DEF_SQL_STAT_ITEM_INIT(fetches);
  DEF_SQL_STAT_ITEM_INIT(partition);
#undef DEF_SQL_STAT_ITEM_INIT
}

int ObExecutingSqlStatRecord::assign(const ObExecutingSqlStatRecord& other)
{
  is_in_retry_ = other.get_is_in_retry();
  is_plan_cache_hit_ = other.is_plan_cache_hit();
#define DEF_SQL_STAT_ITEM_COPY(def_name)           \
  def_name##_start_ = other.def_name##_start_;     \
  def_name##_end_ = other.def_name##_end_;  
  DEF_SQL_STAT_ITEM_COPY(elapsed_time);
  DEF_SQL_STAT_ITEM_COPY(rows_processed);
  DEF_SQL_STAT_ITEM_COPY(fetches);
  DEF_SQL_STAT_ITEM_COPY(partition);
#undef DEF_SQL_STAT_ITEM_COPY
  return OB_SUCCESS;
}

int ObExecutingSqlStatRecord::record_sqlstat_start_value(
    query::ObIQueryRuntimeEnvironment &runtime_environment)
{

  RECORD_ITEM(start, nullptr, runtime_environment);
  return OB_SUCCESS;
}

int ObExecutingSqlStatRecord::record_sqlstat_end_value(
    query::ObIQueryRuntimeEnvironment &runtime_environment,
    ObDiagnoseSessionInfo* di /*= nullptr*/)
{
  if (OB_NOT_NULL(di)) {
    RECORD_ITEM(end, di, runtime_environment);
  } else {
    RECORD_ITEM(end, nullptr, runtime_environment);
  }
  return OB_SUCCESS;
}

#undef RECORD_ITEM

int ObExecutingSqlStatRecord::move_to_sqlstat_cache(
  ObSQLSessionInfo &session_info,
  ObPlanCache &plan_cache,
  query::ObIPlanCacheAccessService &access_service,
  ObString &cur_sql,
  const ObPhysicalPlan *plan /*= nullptr*/)
{
  int ret = OB_SUCCESS;
  // 1. init key
  ObSqlStatRecordKey key;
  session_info.get_cur_sql_id(key.sql_id_, sizeof(key.sql_id_));
  key.set_plan_hash(plan== nullptr? session_info.get_current_plan_hash(): plan->get_plan_hash_value());

  if (key.is_valid()) {
    if (OB_ISNULL(plan)) {
      ObCacheObjGuard guard;
      bool is_use_cache = true;
      if (OB_FAIL(ObSqlStatRecordUtil::get_cache_obj(
          plan_cache, access_service, key, guard))) {
        if (ret == OB_SQL_PC_NOT_EXIST) {
          // not found, need create 
          ret =OB_SUCCESS;
          is_use_cache = false;
          if (OB_FAIL(ObSqlStatRecordUtil::create_cache_obj(
              plan_cache, access_service, key, guard))) {
          }
        } else {
        }
      }
      
      if (OB_SUCC(ret)) {
        if (OB_ISNULL(guard.get_cache_obj())) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          ObSqlStatRecordObj *cache_obj = static_cast<ObSqlStatRecordObj *>(guard.get_cache_obj());
          ObExecutedSqlStatRecord *sql_stat_value = cache_obj->get_record_value();
          if (!is_use_cache) {
            if (OB_FAIL(sql_stat_value->get_sql_stat_info().init(key, session_info, cur_sql))) {
            } 
          }

          if (OB_SUCC(ret)) {
            if (OB_FAIL(sql_stat_value->sum_stat_value(*this))) {
            }
          }
        }
      }
    } else {
      ret = plan->record_sql_stat(key.sql_id_, session_info, *this);
    }
  } else {
  }
  return ret;
}


int SqlStatCounters::sum_stat_value(ObExecutingSqlStatRecord &executing_record)
{
  int ret = OB_SUCCESS;
  (void)ATOMIC_AAF(&executions_total_, executing_record.get_is_in_retry()? 0:1 );
  (void)ATOMIC_AAF(&retry_total_, executing_record.get_is_in_retry()? 1:0 );
  
  (void)ATOMIC_AAF(&elapsed_time_total_, executing_record.get_elapsed_time_delta());
  (void)ATOMIC_AAF(&rows_processed_total_, executing_record.get_rows_processed_delta());
  (void)ATOMIC_AAF(&fetches_total_, executing_record.get_fetches_delta());
  (void)ATOMIC_AAF(&partition_total_, executing_record.get_partition_delta());
  (void)ATOMIC_AAF(&plan_cache_hit_total_, executing_record.is_plan_cache_hit());
  return OB_SUCCESS;
}

int SqlStatCounters::sum_stat_value(const SqlStatCounters &executed_record)
{
  int ret = OB_SUCCESS;
  (void)ATOMIC_AAF(&executions_total_, executed_record.get_executions_total() );
  (void)ATOMIC_AAF(&retry_total_, executed_record.get_retry_total() );
  
  (void)ATOMIC_AAF(&elapsed_time_total_, executed_record.get_elapsed_time_total());
  (void)ATOMIC_AAF(&rows_processed_total_, executed_record.get_rows_processed_total());
  (void)ATOMIC_AAF(&fetches_total_, executed_record.get_fetches_total());
  (void)ATOMIC_AAF(&partition_total_, executed_record.get_partition_total());
  return OB_SUCCESS;
}
void SqlStatCounters::assign_counters(const SqlStatCounters &other)
{
#define DEF_ASSIGN_FUNC(def_name) def_name##_total_ = other.get_##def_name##_total()
  DEF_ASSIGN_FUNC(executions);
  DEF_ASSIGN_FUNC(elapsed_time);
  DEF_ASSIGN_FUNC(rows_processed);
  DEF_ASSIGN_FUNC(fetches);
  DEF_ASSIGN_FUNC(retry);
  DEF_ASSIGN_FUNC(partition);
  DEF_ASSIGN_FUNC(plan_cache_hit);
#undef DEF_ASSIGN_FUNC
}

void SqlStatCounters::reset_counters()
{
  assign_counters(SqlStatCounters{});
}

int ObExecutedSqlStatRecord::assign(const ObExecutedSqlStatRecord &other)
{
  int ret = sql_stat_info_.assign(other.sql_stat_info_);
  if (OB_SUCC(ret)) {
    assign_counters(other);
  }
  return ret;
}

int ObExecutedSqlStatRecord::reset()
{
  sql_stat_info_.reset();
  reset_counters();
  return OB_SUCCESS;
}

int PlanSqlStatRecord::record(const char *sql_id, const ObString &plan_sql_id, ObIAllocator &allocator,
                              const ObSQLSessionInfo &session, ObExecutingSqlStatRecord &execution)
{
  int ret = OB_SUCCESS;
  State expected = EMPTY;
  const bool first = EMPTY == state_.load(std::memory_order_relaxed)
      && state_.compare_exchange_strong(expected, INITIALIZING, std::memory_order_relaxed);
  if (first) {
    constexpr int64_t SQL_ID_LENGTH = common::OB_MAX_SQL_ID_LENGTH;
    if (plan_sql_id.length() != SQL_ID_LENGTH
        || 0 != MEMCMP(sql_id, plan_sql_id.ptr(), SQL_ID_LENGTH)) {
      char *saved_sql_id = static_cast<char *>(allocator.alloc(SQL_ID_LENGTH));
      if (OB_ISNULL(saved_sql_id)) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else {
        MEMCPY(saved_sql_id, sql_id, SQL_ID_LENGTH);
        sql_id_override_ = saved_sql_id;
      }
    }
    if (OB_SUCC(ret)) {
      parsing_info_.capture(session);
    }
  }
  sum_stat_value(execution);
  if (first) {
    state_.store(OB_SUCC(ret) ? READY : EMPTY, std::memory_order_release);
  }
  return ret;
}

bool PlanSqlStatRecord::copy_to(const ObPhysicalPlan &plan, ObExecutedSqlStatRecord &snapshot) const
{
  const bool ready = READY == state_.load(std::memory_order_acquire);
  if (ready) {
    const char *sql_id = nullptr == sql_id_override_ ? plan.get_sql_id() : sql_id_override_;
    snapshot.get_sql_stat_info().init_from_plan(plan, sql_id, parsing_info_);
    snapshot.assign_counters(*this);
  }
  return ready;
}

void PlanSqlStatRecord::reset()
{
  reset_counters();
  sql_id_override_ = nullptr;
  state_.store(EMPTY, std::memory_order_relaxed);
}

/*************************************************************************************************/

int ObSqlStatRecordNode::inner_get_cache_obj(ObILibCacheCtx &ctx,
                                             ObILibCacheKey *key,
                                             ObILibCacheObject *&cache_obj)
{
  UNUSED(ctx);
  UNUSED(key);
  int ret = OB_SUCCESS;
  if (OB_ISNULL(cache_obj_)) {
    ret = OB_SQL_PC_NOT_EXIST;
  } else {
    cache_obj = cache_obj_;
  }
  return ret;
}

int ObSqlStatRecordNode::inner_add_cache_obj(ObILibCacheCtx &ctx,
                                             ObILibCacheKey *key,
                                             ObILibCacheObject *cache_obj)
{
  UNUSED(ctx);
  UNUSED(key);
  int ret = OB_SUCCESS;
  if (OB_ISNULL(cache_obj)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    cache_obj_ = cache_obj;
  }
  return ret;
}

int ObSqlStatRecordUtil::get_cache_obj(
    ObPlanCache &plan_cache,
    query::ObIPlanCacheAccessService &access_service,
    ObSqlStatRecordKey &key,
    ObCacheObjGuard &guard)
{
  int ret = OB_SUCCESS;
  sql::ObILibCacheCtx cache_ctx;
  query::ObPlanCacheAccessGuard req_timeinfo_guard(access_service);
  if (OB_FAIL(plan_cache.get_cache_obj(cache_ctx, &key, guard))) {
    if (ret == OB_SQL_PC_NOT_EXIST) {
      LOG_INFO("sql stat record not found",K(ret), K(key));
    } else {
    }
  }
  return ret;
}

int ObSqlStatRecordUtil::create_cache_obj(
    ObPlanCache &plan_cache,
    query::ObIPlanCacheAccessService &access_service,
    ObSqlStatRecordKey &key,
    ObCacheObjGuard &guard)
{
  int ret = OB_SUCCESS;
  sql::ObILibCacheCtx cache_ctx;
  ObSqlStatRecordObj *cache_obj = nullptr;
  query::ObPlanCacheAccessGuard req_timeinfo_guard(access_service);
  if (OB_FAIL(ObCacheObjectFactory::alloc(
      plan_cache, guard, ObLibCacheNameSpace::NS_SQLSTAT))) {
  } else if (OB_ISNULL(cache_obj = static_cast<ObSqlStatRecordObj *>(guard.get_cache_obj()))) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(plan_cache.add_cache_obj(cache_ctx, &key, cache_obj))) {
  }
  return ret;
}
} // end of namespace sql
} // end of namespace oceanbase
