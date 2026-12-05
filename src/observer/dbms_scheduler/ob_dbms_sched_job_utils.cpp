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

#define USING_LOG_PREFIX SERVER


#include "ob_dbms_sched_job_utils.h"
#include "share/inner_table/ob_load_inner_table_schema.h"
#include "ob_dbms_sched_service.h"
#include "query/scheduler/ob_scheduler_job.h"
#include "observer/dbms_scheduler/ob_dbms_sched_table_operator.h"
#include "observer/ob_server.h"
#include "storage/ob_common_id_utils.h"
#include "sql/session/ob_sql_session_mgr.h"
#include "share/ob_dml_sql_splicer.h"
#include "share/ob_ex_rpc.h"

namespace oceanbase
{

using namespace common;
using namespace share;
using namespace share::schema;
using namespace sqlclient;
using namespace sql;

namespace dbms_scheduler
{
int ObDBMSSchedJobUtils::check_is_valid_name(const ObString &name) 
{
  int ret = OB_SUCCESS;
  if (NULL != name.find('\'') || NULL != name.find('\"') || 
      NULL != name.find(';') || NULL != name.find('`') || NULL != name.find(' ')) {
      ret = OB_ERR_ILLEGAL_NAME;
  }
  return ret;
}

int ObDBMSSchedJobUtils::check_is_valid_job_style(const ObString &str)
{
  int ret = OB_SUCCESS;
  if (0 != str.case_compare("REGULAR")) {
      ret = OB_NOT_SUPPORTED;
  }
  return ret;
}

int ObDBMSSchedJobUtils::check_is_valid_argument_num(const int64_t num) 
{
  int ret = OB_SUCCESS;
  if (0 > num) {
    ret = OB_NOT_SUPPORTED;
  }
  return ret;
}

int ObDBMSSchedJobUtils::check_is_valid_job_type(const ObString &str)
{
  int ret = OB_SUCCESS;
  if (0 != str.case_compare("PLSQL_BLOCK") && 0 != str.case_compare("STORED_PROCEDURE")) {
      ret = OB_NOT_SUPPORTED;
  }
  return ret;
}
/*
IMMEDIATE - Start date and repeat interval are NULL
ONCE - Repeat interval is NULL
PLSQL - PL/SQL expression used as schedule
CALENDAR - Calendaring expression used as schedule
*/

int ObDBMSSchedJobUtils::check_is_valid_state(const ObString &str) 
{
  int ret = OB_SUCCESS;
  if (0 != str.case_compare("STARTED") && 0 != str.case_compare("SUCCEEDED") &&
      0 != str.case_compare("FAILED") && 0 != str.case_compare("BROKEN") &&
      0 != str.case_compare("COMPLETED") && 0 != str.case_compare("STOPPED") &&
      0 != str.case_compare("SCHEDULED") && 0 != str.case_compare("KILLED")) {
      ret = OB_NOT_SUPPORTED;
  }
  return ret;
}

int ObDBMSSchedJobUtils::check_is_valid_end_date(const int64_t start_date, const int64_t end_date) 
{
  int ret = OB_SUCCESS;
  const int64_t now = ObTimeUtility::current_time();
  if (end_date < now || start_date > end_date) {
    ret = OB_NOT_SUPPORTED;
  }
  return ret;
}

int ObDBMSSchedJobUtils::check_is_valid_repeat_interval(const ObString &str, bool is_limit_interval_num) {
  int ret = OB_SUCCESS;
  if (!str.empty() && 0 != str.case_compare("null")) {
    ObString repeat_expr(str);
    ObString freq_str = repeat_expr.split_on('=').trim_space_only();
    ObString repeat_type_str = repeat_expr.split_on(';').trim_space_only();
    ObString interval_str = repeat_expr.split_on('=').trim_space_only();
    ObString repeat_num_str = repeat_expr.trim_space_only();
    const int MAX_REPTAT_NUM_LEN = 16;
    if (!repeat_num_str.is_numeric()) {
      ret = OB_NOT_SUPPORTED;
    } else {
      char repeat_num_buf[MAX_REPTAT_NUM_LEN];
      int64_t pos = repeat_num_str.to_string(repeat_num_buf, MAX_REPTAT_NUM_LEN);
      int64_t repeat_num = atoll(repeat_num_buf);
      if (0 >= repeat_num) {
        ret = OB_NOT_SUPPORTED;
      } else if (pos < repeat_num_str.length() || (is_limit_interval_num && 8000 <= repeat_num)) {
        ret = OB_INVALID_ARGUMENT_NUM;
      } else if (0 != freq_str.case_compare("FREQ") || 0 != interval_str.case_compare("INTERVAL") ||
                (0 != repeat_type_str.case_compare("SECONDLY") && 0 != repeat_type_str.case_compare("MINUTELY") &&
                0 != repeat_type_str.case_compare("HOURLY") && 
                0 != repeat_type_str.case_compare("DAILY") && 0 != repeat_type_str.case_compare("DAYLY") &&
                0 != repeat_type_str.case_compare("WEEKLY") && 0 != repeat_type_str.case_compare("MONTHLY") &&
                0 != repeat_type_str.case_compare("YEARLY"))) {
        ret = OB_NOT_SUPPORTED;
      }
    }
  }
  return ret;
}

int ObDBMSSchedJobUtils::check_is_valid_max_run_duration(const int64_t max_run_duration) 
{
  int ret = OB_SUCCESS;
  if (0 > max_run_duration) {
    ret = OB_NOT_SUPPORTED;
  }
  return ret;
}



int ObDBMSSchedJobUtils::job_class_check_impl(const ObString &job_class_name)
{
  int ret = OB_SUCCESS;
  ObSqlString sql;
  ObMySQLProxy *sql_proxy = GCTX.sql_proxy_;
  int64_t rows = 0;
  if (OB_FAIL(ObDBMSSchedJobUtils::check_is_valid_name(job_class_name))) {
    ret = OB_ERR_WRONG_IDENT_NAME;
    LOG_MYSQL_USER_ERROR(OB_ERR_WRONG_IDENT_NAME);
  } else {
    CK (OB_NOT_NULL(sql_proxy));
    OZ (sql.append_fmt("select count(*) rows from %s where job_class_name = \'%.*s\'",
        OB_ALL_SCHEDULER_JOB_CLASS_TNAME,
        job_class_name.length(), job_class_name.ptr()));

    if (OB_SUCC(ret)) {
      rows = 0;
      SMART_VAR(ObMySQLProxy::MySQLResult, result) {
        if (OB_FAIL(sql_proxy->read(result, sql.ptr()))) {
        } else if (OB_NOT_NULL(result.get_result())) {
          if (OB_SUCCESS == (ret = result.get_result()->next())) {
            EXTRACT_INT_FIELD_MYSQL_SKIP_RET(*(result.get_result()), "rows", rows, uint64_t);
            if (OB_SUCC(ret) && (result.get_result()->next()) != OB_ITER_END) {
              LOG_ERROR("got more than one row for count!", K(ret));
              ret = OB_ERR_UNEXPECTED;
            }
          } else {
          }
        }
      }
      if (OB_SUCC(ret) && rows == 0) {
        ret = OB_ENTRY_NOT_EXIST;
        LOG_USER_ERROR(OB_ENTRY_NOT_EXIST, "job class not exist");
        LOG_WARN("job class not exist", K(job_class_name));
      }
    }
  }
  return ret;
}

int ObDBMSSchedJobUtils::get_max_failures_value(const ObString &src_str, int64_t &value)
{
  int ret = OB_SUCCESS;
  const int64_t MAX_FAILURES_LIMIT = 1000000;

  const int64_t MAX_SRC_STR_LEN = 16;
  char src_str_buf[MAX_SRC_STR_LEN];
  (void)src_str.to_string(src_str_buf, MAX_SRC_STR_LEN);
  value = atoll(src_str_buf);
  if (value < 0 || value > MAX_FAILURES_LIMIT) {
    ret = OB_NOT_SUPPORTED;
    LOG_USER_ERROR(OB_NOT_SUPPORTED,
                  "job associated attr val is not supported");
  }
  return ret;
}

void ObDBMSSchedJobUtils::upgrade_legacy_func_type(
    ObISQLClient &sql_client, ObDBMSSchedJobInfo &job_info)
{
  const ObDBMSSchedFuncType inferred_type = job_info.get_func_type();
  if (ObDBMSSchedFuncType::USER_JOB == job_info.func_type_
      && ObDBMSSchedFuncType::USER_JOB != inferred_type) {
    int ret = OB_SUCCESS;
    ObDMLSqlSplicer dml;
    ObSqlString sql;
    int64_t affected_rows = 0;
    OZ (dml.add_pk_column("job", job_info.job_));
    OZ (dml.add_pk_column("job_name", job_info.job_name_));
    OZ (dml.add_column("func_type", static_cast<uint64_t>(inferred_type)));
    OZ (dml.splice_update_sql(OB_ALL_SCHEDULER_JOB_TNAME, sql));
    OZ (sql_client.write(sql.ptr(), affected_rows));
    if (OB_FAIL(ret)) {
    }
    job_info.func_type_ = inferred_type;
  }
}

int ObDBMSSchedJobUtils::generate_job_id(int64_t &max_job_id)
{
  int ret = OB_SUCCESS;
  ObCommonID raw_id;
  if (OB_FAIL(storage::ObCommonIDUtils::gen_unique_id(raw_id))) {
  } else {
    max_job_id = raw_id.id() + ObDBMSSchedTableOperator::JOB_ID_OFFSET;
  }
  return ret;
}

int ObDBMSSchedJobUtils::remove_dbms_sched_job(
    ObISQLClient &sql_client,
    const ObString &job_name,
    const bool if_exists)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(job_name.empty() || OB_FAIL(check_is_valid_name(job_name)))) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    
    ObDMLSqlSplicer dml;
    if (OB_FAIL(dml.add_pk_column("job_name", job_name))) {
    } else {
      ObDMLExecHelper exec(sql_client);
      int64_t affected_rows = 0;
      if (OB_FAIL(exec.exec_delete(OB_ALL_SCHEDULER_JOB_TNAME, dml, affected_rows))) {
      } else if (is_zero_row(affected_rows) && !if_exists) {
        ret = OB_INVALID_ARGUMENT;
      } else if (!if_exists && !is_double_row(affected_rows)) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        rootserver::ObDBMSSchedService::wakeup_scheduler();
      }
    }
  }
  return ret;
}

static int validate_scheduler_job(const ObDBMSSchedJobInfo &job_info)
{
  int ret = OB_SUCCESS;
  if ((job_info.func_type_ >= ObDBMSSchedFuncType::FUNCTION_TYPE_MAXNUM)) {
    ret = OB_INVALID_ARGUMENT;
  //chcek job name
  } else if (job_info.job_name_.empty() || OB_FAIL(ObDBMSSchedJobUtils::check_is_valid_name(job_info.job_name_)) || 0 == (job_info.job_name_.case_compare("__dummy_guard"))) {
    ret = OB_INVALID_ARGUMENT;
  //check job style
  } else if (job_info.job_style_.empty() || OB_FAIL(ObDBMSSchedJobUtils::check_is_valid_job_style(job_info.job_style_))) {
    ret = OB_INVALID_ARGUMENT;
  //check job type
  } else if (job_info.job_type_.empty() || OB_FAIL(ObDBMSSchedJobUtils::check_is_valid_job_type(job_info.job_type_))) {
    ret = OB_INVALID_ARGUMENT;
  //check job owner
  } else if (job_info.powner_.empty() || job_info.lowner_.empty() || job_info.cowner_.empty()) {
    ret = OB_INVALID_ARGUMENT;
  //check job class
  } else if (job_info.job_class_.empty() || OB_FAIL(ObDBMSSchedJobUtils::check_is_valid_name(job_info.job_class_))) {
    ret = OB_INVALID_ARGUMENT;
  //check program job
  } else if (0 == job_info.job_type_.case_compare("STORED_PROCEDURE") && OB_FAIL(ObDBMSSchedJobUtils::check_is_valid_name(job_info.program_name_))) {
    ret = OB_INVALID_ARGUMENT;
  //check repeat_interval
  } else if (!job_info.repeat_interval_.empty() && OB_FAIL(ObDBMSSchedJobUtils::check_is_valid_repeat_interval(job_info.repeat_interval_))) {
    ret = OB_INVALID_ARGUMENT;
  //check argument
  } else if (OB_FAIL(ObDBMSSchedJobUtils::check_is_valid_argument_num(job_info.number_of_argument_))) {
    ret = OB_INVALID_ARGUMENT;
  
  //check database_id/user_id
  // } else if (OB_INVALID_ID == job_info.database_id_ || OB_INVALID_ID == job_info.user_id_) {
  //   ret = OB_INVALID_ARGUMENT;

  //check end_date
  } else if (OB_FAIL(ObDBMSSchedJobUtils::check_is_valid_end_date(job_info.start_date_, job_info.end_date_))) {
    ret = OB_INVALID_ARGUMENT;
  //check max_run_duration
  } else if (OB_FAIL(ObDBMSSchedJobUtils::check_is_valid_max_run_duration(job_info.max_run_duration_))) {
    ret = OB_INVALID_ARGUMENT;
  //check destination/credetial need null
  } else if (!job_info.destination_name_.empty() || !job_info.credential_name_.empty()) {
    ret = OB_INVALID_ARGUMENT;
  }

  return ret;
}

template <typename Fields>
static int write_scheduler_job_fields(Fields &dml, int64_t job_id, const ObDBMSSchedJobInfo &job_info,
    int64_t now, const char *interval_column)
{
  int ret = OB_SUCCESS;
  OZ (dml.add_gmt_create(now));
  OZ (dml.add_gmt_modified(now));
  OZ (dml.add_column("user_id", job_info.user_id_));
  OZ (dml.add_column("database_id", job_info.database_id_));
  OZ (dml.add_pk_column("job", job_id));
  OZ (dml.add_column("lowner", ObHexEscapeSqlStr(job_info.lowner_)));
  OZ (dml.add_column("powner", ObHexEscapeSqlStr(job_info.powner_)));
  OZ (dml.add_column("cowner", ObHexEscapeSqlStr(job_info.cowner_)));
  OZ (dml.add_raw_time_column("next_date", job_info.start_date_));
  OZ (dml.add_column("total", 0));
  if (job_info.repeat_interval_.empty()) {
    OZ (dml.add_column(interval_column, ObHexEscapeSqlStr(ObString("null"))));
  } else {
    OZ (dml.add_column(interval_column, ObHexEscapeSqlStr(job_info.repeat_interval_)));
  }
  OZ (dml.add_column("flag", 0));
  OZ (dml.add_column("job_name", ObHexEscapeSqlStr(job_info.job_name_)));
  OZ (dml.add_column("job_style", ObHexEscapeSqlStr(job_info.job_style_)));
  OZ (dml.add_column("job_type", ObHexEscapeSqlStr(job_info.job_type_)));
  OZ (dml.add_column("job_class", ObHexEscapeSqlStr(job_info.job_class_)));
  OZ (dml.add_column("job_action", ObHexEscapeSqlStr(job_info.job_action_)));
  OZ (dml.add_column("what", ObHexEscapeSqlStr(job_info.job_action_)));
  OZ (dml.add_raw_time_column("start_date", job_info.start_date_));
  OZ (dml.add_raw_time_column("end_date", job_info.end_date_));
  OZ (dml.add_column("repeat_interval", ObHexEscapeSqlStr(job_info.repeat_interval_)));
  OZ (dml.add_column("enabled", job_info.enabled_));
  OZ (dml.add_column("auto_drop", job_info.auto_drop_));
  OZ (dml.add_column("max_run_duration", job_info.max_run_duration_));
  OZ (dml.add_column("interval_ts", 0));
  OZ (dml.add_column("scheduler_flags", job_info.scheduler_flags_));
  OZ (dml.add_column("exec_env", job_info.exec_env_));
  OZ (dml.add_column("comments", ObHexEscapeSqlStr(job_info.comments_)));
  OZ (dml.add_column("program_name", ObHexEscapeSqlStr(job_info.program_name_)));
  OZ (dml.add_column("max_failures", job_info.max_failures_));
  OZ (dml.add_column("func_type", static_cast<uint64_t>(job_info.func_type_)));
  return ret;
}

int ObDBMSSchedJobUtils::gen_bootstrap_job_fields(int64_t job_id, const ObDBMSSchedJobInfo &job,
    int64_t now, share::BootstrapCatalogFields &fields)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(validate_scheduler_job(job))) {
  } else if (OB_FAIL(write_scheduler_job_fields(fields, job_id, job, now, "interval#"))) {
  }
  return ret;
}

int ObDBMSSchedJobUtils::create_dbms_sched_job(common::ObISQLClient &sql_client, int64_t job_id,
    const ObDBMSSchedJobInfo &job_info)
{
  int ret = OB_SUCCESS;
  ObDMLSqlSplicer dml;
  ObSqlString sql;
  int64_t affected_rows = 0;
  const int64_t now = ObTimeUtility::current_time();
  if (OB_FAIL(validate_scheduler_job(job_info))) {
  } else if (OB_FAIL(write_scheduler_job_fields(dml, 0, job_info, now, "`interval#`"))) {
  } else if (OB_FAIL(dml.finish_row())) {
  } else if (OB_FAIL(write_scheduler_job_fields(dml, job_id, job_info, now, "`interval#`"))) {
  } else if (OB_FAIL(dml.finish_row())) {
  } else if (OB_FAIL(dml.splice_batch_insert_sql(OB_ALL_SCHEDULER_JOB_TNAME, sql))) {
  } else if (OB_FAIL(sql_client.write(sql.ptr(), affected_rows))) {
  } else if (!is_double_row(affected_rows)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    rootserver::ObDBMSSchedService::wakeup_scheduler();
  }
  return ret;
}

int ObDBMSSchedJobUtils::get_dbms_sched_job_info(common::ObISQLClient &sql_client,
                                                 const ObString &job_name,
                                                 common::ObIAllocator &allocator,
                                                 ObDBMSSchedJobInfo &job_info)
{
  int ret = OB_SUCCESS;
  ObSqlString sql;
  if (OB_UNLIKELY(job_name.empty())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    
    if (OB_FAIL(sql.append_fmt("select * from %s where job_name = \'%.*s\' and job > 0",
                                                     OB_ALL_SCHEDULER_JOB_TNAME,
                                                     job_name.length(), job_name.ptr()))) {
    } else {
      SMART_VAR(ObMySQLProxy::MySQLResult, res) {
        if (OB_FAIL(sql_client.read(res, sql.ptr()))) {
        } else {
          if (res.get_result() != NULL && OB_SUCCESS == (ret = res.get_result()->next())) {
            ObDBMSSchedTableOperator table_operator;
            OZ (table_operator.extract_info(*(res.get_result()), allocator, job_info));
            if (OB_SUCC(ret)) {
              upgrade_legacy_func_type(sql_client, job_info);
            }
          }
          if (OB_FAIL(ret)) {
            if (OB_ITER_END == ret) {
              ret = OB_ENTRY_NOT_EXIST;
            } else {
            }
          }
        }
      }
    }
  }
  return ret;  
}

int ObDBMSSchedJobUtils::calc_dbms_sched_repeat_expr(const ObDBMSSchedJobInfo &job_info, int64_t &next_run_time)
{
  int ret = OB_SUCCESS;
  int64_t repeat_num = 0;
  int64_t freq_num = 0;
  const int64_t now = ObTimeUtility::current_time();
  //Handle old job
  if (job_info.interval_ts_ > 0) {
    int64_t N = (now - job_info.start_date_) / job_info.interval_ts_;
    next_run_time = job_info.start_date_ + (N + 1) * job_info.interval_ts_;
  } else if (job_info.repeat_interval_.empty() || 0 == job_info.repeat_interval_.case_compare("null")) {
    if (now < job_info.start_date_) { // job has not started
      next_run_time = job_info.start_date_;
    } else {
      next_run_time = ObDBMSSchedJobInfo::DEFAULT_MAX_END_DATE;
    }
  } else {
    ObString repeat_expr(job_info.repeat_interval_);
    ObString freq_str = repeat_expr.split_on('=').trim_space_only();
    ObString repeat_type_str = repeat_expr.split_on(';').trim_space_only();
    ObString interval_str = repeat_expr.split_on('=').trim_space_only();
    ObString repeat_num_str = repeat_expr.trim_space_only();

    const int MAX_REPTAT_NUM_LEN = 16;
    if (!repeat_num_str.is_numeric() || MAX_REPTAT_NUM_LEN <= repeat_num_str.length()) {
      next_run_time = ObDBMSSchedJobInfo::DEFAULT_MAX_END_DATE; //non-numeric/number too large
    } else {
      char repeat_num_buf[MAX_REPTAT_NUM_LEN];
      (void)repeat_num_str.to_string(repeat_num_buf, MAX_REPTAT_NUM_LEN);
      repeat_num = atoll(repeat_num_buf);
      if (0 >= repeat_num) { //The job might have this error before parameter checking was added
        next_run_time = ObDBMSSchedJobInfo::DEFAULT_MAX_END_DATE;
      } else {
        if (0 != freq_str.case_compare("FREQ")) {
          ret = OB_NOT_SUPPORTED;
        } else if (0 != interval_str.case_compare("INTERVAL")) {
          ret = OB_NOT_SUPPORTED;
        } else if (0 == repeat_type_str.case_compare("SECONDLY")) {
          freq_num = 1;
        } else if (0 == repeat_type_str.case_compare("MINUTELY")) {
          freq_num = 60;
        } else if (0 == repeat_type_str.case_compare("HOURLY")) {
          freq_num = 60 * 60;
        } else if (0 == repeat_type_str.case_compare("DAILY") || 0 == repeat_type_str.case_compare("DAYLY")) {
          freq_num = 24 * 60 * 60;
        } else if (0 == repeat_type_str.case_compare("WEEKLY")) {
          freq_num = 7 * 24 * 60 * 60;
        } else if (0 == repeat_type_str.case_compare("MONTHLY")) {
          freq_num = 30 * 24 * 60 * 60;
        } else if (0 == repeat_type_str.case_compare("YEARLY")) {
          freq_num = 12 * 30 * 24 * 60 * 60;
        } else {
          ret = OB_NOT_SUPPORTED;
        }

        if (OB_SUCC(ret)) {
          if (INT64_MAX / repeat_num < freq_num * 1000000LL) { // multiplication overflow handling
            next_run_time = ObDBMSSchedJobInfo::DEFAULT_MAX_END_DATE;
          } else {
            int64_t repeat_interval_ts = repeat_num * freq_num * 1000000LL;
            int64_t N = (now - job_info.start_date_) / repeat_interval_ts;
            int64_t increment = (N + 1) * repeat_interval_ts;
            next_run_time = increment + job_info.start_date_;
            if (next_run_time < increment ||  next_run_time < job_info.start_date_) { // overflow handling for addition
              next_run_time = ObDBMSSchedJobInfo::DEFAULT_MAX_END_DATE;
            } else if (ObDBMSSchedJobInfo::DEFAULT_MAX_END_DATE <= next_run_time) {
                next_run_time = ObDBMSSchedJobInfo::DEFAULT_MAX_END_DATE;
            } else {
              //When not yet executed, recalculating the next execution time should still be start_date
              next_run_time = max(next_run_time, job_info.start_date_);
            }
          }
        }
      }
    }
  }
  return ret;
}

int ObDBMSSchedJobUtils::reserve_user_with_minimun_id(ObIArray<const ObUserInfo *> &user_infos)
{
  int ret = OB_SUCCESS;
  if (user_infos.count() > 1) {
    //bug:
    //resver the minimum user id to execute
    const ObUserInfo *minimum_user_info = user_infos.at(0);
    for (int64_t i = 1; OB_SUCC(ret) && i < user_infos.count(); ++i) {
      if (OB_ISNULL(minimum_user_info) || OB_ISNULL(user_infos.at(i))) {
        ret = OB_ERR_UNEXPECTED;
      } else if (minimum_user_info->get_user_id() > user_infos.at(i)->get_user_id()) {
        minimum_user_info = user_infos.at(i);
      } else {/*do nothing*/}
    }
    if (OB_SUCC(ret)) {
      user_infos.reset();
      if (OB_FAIL(user_infos.push_back(minimum_user_info))) {
      }
    }
  }
  return ret;
}

} // end for namespace dbms_scheduler
} // end for namespace oceanbase
