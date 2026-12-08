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

#define USING_LOG_PREFIX COMMON

#include "rootserver/ddl_task/ob_drop_vec_index_task.h"
#include "share/rc/ob_server_runtime.h"
#include "rootserver/ddl_task/ob_ddl_task_util.h"
#include "share/ob_local_ddl_serial_call.h"
#include "sql/engine/cmd/ob_ddl_executor_util.h"

using namespace oceanbase::share;

namespace oceanbase
{
namespace rootserver
{

ObDropVecIndexTask::ObDropVecIndexTask()
  : ObDDLTask(DDL_DROP_VEC_INDEX),
    local_management_service_(nullptr),
    rowkey_vid_(),
    vid_rowkey_(),
    domain_index_(), // delta_buffer_table
    vec_index_id_(),
    vec_index_snapshot_data_(),
    hybrid_embedded_vec_(),
    drop_index_arg_(),
    wait_trans_ctx_()
{
}

ObDropVecIndexTask::~ObDropVecIndexTask()
{
}

int ObDropVecIndexTask::init(
    const int64_t task_id,
    const uint64_t data_table_id,
    const ObDDLType ddl_type,
    const ObVecIndexDDLChildTaskInfo &rowkey_vid,
    const ObVecIndexDDLChildTaskInfo &vid_rowkey,
    const ObVecIndexDDLChildTaskInfo &domain_index,  // delta_buffer_table
    const ObVecIndexDDLChildTaskInfo &vec_delta_buffer,
    const ObVecIndexDDLChildTaskInfo &vec_index_snapshot_data,
    const ObVecIndexDDLChildTaskInfo &hybrid_embedded_vec,
    const int64_t schema_version,
    const uint64_t data_format_version,
    const obcall::ObDropIndexArg &drop_index_arg)
{
  int ret = OB_SUCCESS;

  if (OB_UNLIKELY(task_id <= 0
               || OB_INVALID_ID == data_table_id
               || schema_version <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(DATA_CURRENT_VERSION != data_format_version)) {
    ret = OB_VERSION_NOT_MATCH;
  } else if (OB_ISNULL(local_management_service_ = ::oceanbase::share::server_service<::oceanbase::rootserver::ObLocalManagementService>())) {
    ret = OB_ERR_SYS;
  } else if (OB_FAIL(deep_copy_ddl_arg(allocator_, drop_index_arg, drop_index_arg_))) {
  } else if (OB_FAIL(rowkey_vid_.deep_copy_from_other(rowkey_vid, allocator_))) {
  } else if (OB_FAIL(vid_rowkey_.deep_copy_from_other(vid_rowkey, allocator_))) {
  } else if (OB_FAIL(domain_index_.deep_copy_from_other(domain_index, allocator_))) {
  } else if (OB_FAIL(vec_index_id_.deep_copy_from_other(vec_delta_buffer, allocator_))) {
  } else if (OB_FAIL(vec_index_snapshot_data_.deep_copy_from_other(vec_index_snapshot_data, allocator_))) {
  } else if (OB_FAIL(hybrid_embedded_vec_.deep_copy_from_other(hybrid_embedded_vec, allocator_))) {
  } else {
    // get valid object id, target_object_id_ // not use this id
    if (domain_index_.is_valid()) {
      target_object_id_ = domain_index_.table_id_;
    } else if (rowkey_vid_.is_valid()) {
      target_object_id_ = rowkey_vid_.table_id_;
    } else if (vec_index_id_.is_valid()) {
      target_object_id_ = vec_index_id_.table_id_;
    } else if (vid_rowkey_.is_valid()) {
      target_object_id_ = vid_rowkey_.table_id_;
    } else if (vec_index_snapshot_data_.is_valid()) {
      target_object_id_ = vec_index_snapshot_data_.table_id_;
    } else if (hybrid_embedded_vec_.is_valid()) {
      target_object_id_ = hybrid_embedded_vec_.table_id_;
    } else {
      ret = OB_INVALID_ARGUMENT;
    }
    if (OB_FAIL(ret)) {
    } else {
      task_type_ = DDL_DROP_VEC_INDEX;
      set_gmt_create(ObTimeUtility::current_time());
      
      object_id_ = data_table_id;
      schema_version_ = schema_version;
      task_id_ = task_id;
      parent_task_id_ = 0; // no parent task
      task_version_ = OB_DROP_VEC_INDEX_TASK_VERSION;
      
      dst_schema_version_ = schema_version;
      is_inited_ = true;
      data_format_version_ = data_format_version;
      execution_id_ = 1L;
    }
  }
  return ret;
}

int ObDropVecIndexTask::init(const ObDDLTaskRecord &task_record)
{
  int ret = OB_SUCCESS;
  int64_t pos = 0;
  if (OB_UNLIKELY(!task_record.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_ISNULL(local_management_service_ = ::oceanbase::share::server_service<::oceanbase::rootserver::ObLocalManagementService>())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    task_type_ = task_record.ddl_type_;
    
    object_id_ = task_record.object_id_;
    target_object_id_ = task_record.target_object_id_;
    schema_version_ = task_record.schema_version_;
    task_id_ = task_record.task_id_;
    parent_task_id_ = task_record.parent_task_id_;
    task_version_ = task_record.task_version_;
    ret_code_ = task_record.ret_code_;
    
    dst_schema_version_ = schema_version_;
    execution_id_ = task_record.execution_id_;
    snapshot_version_ = task_record.snapshot_version_;
    pos = 0;
    if (OB_ISNULL(task_record.message_.ptr())) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(deserialize_params_from_message(task_record.message_.ptr(),
            task_record.message_.length(), pos))) {
    } else if (OB_UNLIKELY(DATA_CURRENT_VERSION != data_format_version_)) {
      ret = OB_VERSION_NOT_MATCH;
      LOG_WARN("persisted drop vector index task has a non-current data format", K(ret),
               K_(data_format_version), LITERAL_K(DATA_CURRENT_VERSION));
    } else {
      is_inited_ = true;
    }
  }
  return ret;
}

int ObDropVecIndexTask::wait_trans_end(ObDDLTaskStatus next_task_status)
{
  int ret = OB_SUCCESS;
  bool state_finished = false;
  ObDDLTaskStatus old_status = task_status_;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (ObDDLTaskStatus::WAIT_TRANS_END != task_status_) {
    ret = OB_STATE_NOT_MATCH;
  } else if (OB_FAIL(ObDDLTask::wait_trans_end(wait_trans_ctx_, next_task_status))) {
  } else {
    state_finished = true;
  }
  if (state_finished && OB_SUCC(ret)) {
    LOG_INFO("success to wait trans end", K(ret));
  } else if (next_task_status == task_status_) {  // resume old task status and retry
    if (OB_FAIL(switch_status(old_status, true, ret))) {
    } else {
      LOG_INFO("resume wait_trans_end old status success", K(ret), K(old_status), K(task_status_), K(task_id_));
    }
  }
  return ret;
}

int ObDropVecIndexTask::process()
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (!need_retry()) {
    // task is done
  } else if (OB_FAIL(check_switch_succ())) {
  } else {
    const ObDDLTaskStatus status = static_cast<ObDDLTaskStatus>(task_status_);
    switch (status) {
      case ObDDLTaskStatus::PREPARE:
        if (OB_FAIL(prepare(ObDDLTaskStatus::WAIT_TRANS_END))) {
        }
        break;
      case ObDDLTaskStatus::WAIT_TRANS_END:
        if (OB_FAIL(wait_trans_end(ObDDLTaskStatus::DROP_AUX_INDEX_TABLE))) {
        }
        break;
      case ObDDLTaskStatus::DROP_AUX_INDEX_TABLE:
        if (OB_FAIL(drop_aux_index_table(WAIT_CHILD_TASK_FINISH))) {
        }
        break;
      case ObDDLTaskStatus::WAIT_CHILD_TASK_FINISH:
        if (OB_FAIL(check_and_wait_finish(SUCCESS))) {
        }
        break;
      case ObDDLTaskStatus::SUCCESS:
        if (OB_FAIL(cleanup())) {
        }
        break;
      case ObDDLTaskStatus::FAIL:
        if (OB_FAIL(cleanup())) {
        }
        break;
      default:
        ret = OB_ERR_UNEXPECTED;
    }
  }
  return ret;
}

int ObDropVecIndexTask::serialize_params_to_message(char *buf, const int64_t buf_size, int64_t &pos) const
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(nullptr == buf || buf_size <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ObDDLTask::serialize_params_to_message(buf, buf_size, pos))) {
  } else if (OB_FAIL(rowkey_vid_.serialize(buf, buf_size, pos))) {
  } else if (OB_FAIL(vid_rowkey_.serialize(buf, buf_size, pos))) {
  } else if (OB_FAIL(domain_index_.serialize(buf, buf_size, pos))) {
  } else if (OB_FAIL(vec_index_id_.serialize(buf, buf_size, pos))) {
  } else if (OB_FAIL(vec_index_snapshot_data_.serialize(buf, buf_size, pos))) {
  } else if (OB_FAIL(drop_index_arg_.serialize(buf, buf_size, pos))) {
  } else if (OB_FAIL(hybrid_embedded_vec_.serialize(buf, buf_size, pos))) {
  }
  return ret;
}

int ObDropVecIndexTask::deserialize_params_from_message(
    const char *buf,
    const int64_t buf_size,
    int64_t &pos)
{
  int ret = OB_SUCCESS;
  obcall::ObDropIndexArg tmp_drop_index_arg;
  ObVecIndexDDLChildTaskInfo tmp_info;
  if (OB_UNLIKELY(nullptr == buf || buf_size <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ObDDLTask::deserialize_params_from_message(buf, buf_size, pos))) {
  } else if (OB_FAIL(tmp_info.deserialize(buf, buf_size, pos))) {
  } else if (OB_FAIL(rowkey_vid_.deep_copy_from_other(tmp_info, allocator_))) {
  } else if (OB_FAIL(tmp_info.deserialize(buf, buf_size, pos))) {
  } else if (OB_FAIL(vid_rowkey_.deep_copy_from_other(tmp_info, allocator_))) {
  } else if (OB_FAIL(tmp_info.deserialize(buf, buf_size, pos))) {
  } else if (OB_FAIL(domain_index_.deep_copy_from_other(tmp_info, allocator_))) {
  } else if (OB_FAIL(tmp_info.deserialize(buf, buf_size, pos))) {
  } else if (OB_FAIL(vec_index_id_.deep_copy_from_other(tmp_info, allocator_))) {
  } else if (OB_FAIL(tmp_info.deserialize(buf, buf_size, pos))) {
  } else if (OB_FAIL(vec_index_snapshot_data_.deep_copy_from_other(tmp_info, allocator_))) {
  } else if (OB_FAIL(tmp_drop_index_arg.deserialize(buf, buf_size, pos))) {
  } else if (OB_FAIL(deep_copy_ddl_arg(allocator_, tmp_drop_index_arg, drop_index_arg_))) {
  } else if (OB_FAIL(tmp_info.deserialize(buf, buf_size, pos))) {
  } else if (OB_FAIL(hybrid_embedded_vec_.deep_copy_from_other(tmp_info, allocator_))) {
  }
  return ret;
}

int64_t ObDropVecIndexTask::get_serialize_param_size() const
{
  return ObDDLTask::get_serialize_param_size()
       + rowkey_vid_.get_serialize_size()
       + vid_rowkey_.get_serialize_size()
       + domain_index_.get_serialize_size()  // delta_buffer_table
       + vec_index_id_.get_serialize_size()
       + vec_index_snapshot_data_.get_serialize_size()
       + drop_index_arg_.get_serialize_size()
       + hybrid_embedded_vec_.get_serialize_size();
}

int ObDropVecIndexTask::update_task_message()
{
  return persist_task_message("ObVecReBuild", nullptr);
}

int ObDropVecIndexTask::check_switch_succ()
{
  int ret = OB_SUCCESS;
  ObSchemaGetterGuard schema_guard;
  bool is_domain_index_exist = false; // delta_buffer_table
  bool is_vid_rowkey_exist = false;
  bool is_rowkey_vid_exist = false;
  bool is_index_id_exist = false;
  bool is_snapshot_data_exist = false;
  bool is_embedded_vec_exist = false;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(GCTX.schema_service_)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(refresh_schema_version())) {
  } else if (OB_FAIL(GCTX.schema_service_->get_runtime_schema_guard(schema_guard))) {
  } else if (domain_index_.is_valid() 
          && OB_FAIL(schema_guard.check_table_exist(domain_index_.table_id_, is_domain_index_exist))) {
  } else if (vid_rowkey_.is_valid()
          && OB_FAIL(schema_guard.check_table_exist(vid_rowkey_.table_id_, is_vid_rowkey_exist))) {
  } else if (rowkey_vid_.is_valid() 
          && OB_FAIL(schema_guard.check_table_exist(rowkey_vid_.table_id_, is_rowkey_vid_exist))) {
  } else if (vec_index_id_.is_valid() 
          && OB_FAIL(schema_guard.check_table_exist(vec_index_id_.table_id_, is_index_id_exist))) {
  } else if (vec_index_snapshot_data_.is_valid()
          && OB_FAIL(schema_guard.check_table_exist(vec_index_snapshot_data_.table_id_, is_snapshot_data_exist))) {
  } else if (hybrid_embedded_vec_.is_valid()
          && OB_FAIL(schema_guard.check_table_exist(hybrid_embedded_vec_.table_id_, is_embedded_vec_exist))) {
  } else {
    is_domain_index_exist = domain_index_.is_valid() ? is_domain_index_exist : false;
    is_rowkey_vid_exist = rowkey_vid_.is_valid() ? is_rowkey_vid_exist : false;
    is_vid_rowkey_exist = vid_rowkey_.is_valid() ? is_vid_rowkey_exist : false;
    is_index_id_exist = vec_index_id_.is_valid() ? is_index_id_exist : false;
    is_snapshot_data_exist = vec_index_snapshot_data_.is_valid() ? is_snapshot_data_exist : false;
    is_embedded_vec_exist = hybrid_embedded_vec_.is_valid() ? is_embedded_vec_exist : false;

    if (!is_domain_index_exist && 
        !is_rowkey_vid_exist && 
        !is_vid_rowkey_exist && 
        !is_index_id_exist &&
        !is_snapshot_data_exist &&
        !is_embedded_vec_exist) {
      task_status_ = ObDDLTaskStatus::SUCCESS;
    }
  }
  return ret;
}

/*
  create drop none share vector index table task and wait task 
*/
int ObDropVecIndexTask::prepare(const share::ObDDLTaskStatus &new_status)
{
  return prepare_drop_vec_index(new_status);
}

int ObDropVecIndexTask::drop_aux_index_table(const share::ObDDLTaskStatus &new_status)
{
  int ret = OB_SUCCESS;
  bool has_finished = false;
  ObSchemaGetterGuard schema_guard;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(GCTX.schema_service_)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(GCTX.schema_service_->get_runtime_schema_guard(schema_guard))) {
  } else if (0 == domain_index_.task_id_ && domain_index_.is_valid()
      && OB_FAIL(create_drop_index_task(schema_guard, domain_index_.table_id_, domain_index_.index_name_, domain_index_.task_id_, true/* is_domain_index */))) {
  } else if (0 == vec_index_id_.task_id_  && vec_index_id_.is_valid()
      && OB_FAIL(create_drop_index_task(schema_guard, vec_index_id_.table_id_, vec_index_id_.index_name_, vec_index_id_.task_id_))) {
  } else if (0 == vec_index_snapshot_data_.task_id_ && vec_index_snapshot_data_.is_valid()
      && OB_FAIL(create_drop_index_task(schema_guard, vec_index_snapshot_data_.table_id_, vec_index_snapshot_data_.index_name_, vec_index_snapshot_data_.task_id_))) {
  } else if (0 == hybrid_embedded_vec_.task_id_ && hybrid_embedded_vec_.is_valid()
      && OB_FAIL(create_drop_index_task(schema_guard, hybrid_embedded_vec_.table_id_, hybrid_embedded_vec_.index_name_, hybrid_embedded_vec_.task_id_))) {
  } else if (OB_FAIL(update_task_message())) {
  } else if (OB_FAIL(wait_none_share_index_child_task_finish(has_finished))) {
  }
  if (has_finished) {
    // overwrite return code
    if (OB_FAIL(switch_status(new_status, true/*enable_flt*/, ret))) {
    } else {
      vec_index_snapshot_data_.table_id_ = OB_INVALID_ID;
      LOG_INFO("drop_aux_index_table success", K(ret));
    }
  }
  return ret;
}

int ObDropVecIndexTask::check_and_wait_finish(const share::ObDDLTaskStatus &new_status)
{
  int ret = OB_SUCCESS;
  bool has_finished = false;
  if (OB_FAIL(create_drop_share_index_task())) {
  } else if (0 == rowkey_vid_.task_id_ && 0 == vid_rowkey_.task_id_) {
    // If there are other vector indexes, there is no need to drop the rowkey vid auxiliary table. And the task
    // status is set to success and skipped.
    has_finished = true;
  } else if (OB_FAIL(wait_share_index_child_task_finish(has_finished))) {
  }
  if (has_finished) {
    // overwrite return code
    if (OB_FAIL(switch_status(new_status, true/*enable_flt*/, ret))) {
    } else {
      LOG_INFO("check_and_wait_finish success", K(ret));
    }
  }
  return ret;
}

int ObDropVecIndexTask::wait_none_share_index_child_task_finish(bool &has_finished)
{
  int ret = OB_SUCCESS;
  ObSEArray<ObVecIndexDDLChildTaskInfo, 2> vec_child_tasks;
  if (domain_index_.is_valid() &&  OB_FAIL(vec_child_tasks.push_back(domain_index_))) {  // delta_buffer_table, log_table
  } else if (vec_index_id_.is_valid() && OB_FAIL(vec_child_tasks.push_back(vec_index_id_))) {
  } else if (vec_index_snapshot_data_.is_valid() && OB_FAIL(vec_child_tasks.push_back(vec_index_snapshot_data_))) {
  } else if (hybrid_embedded_vec_.is_valid() && OB_FAIL(vec_child_tasks.push_back(hybrid_embedded_vec_))) {
  } else if (OB_FAIL(wait_vec_drop_child_tasks(vec_child_tasks, has_finished))) {
  }
  return ret;
}

int ObDropVecIndexTask::wait_share_index_child_task_finish(bool &has_finished)
{
  int ret = OB_SUCCESS;
  ObSEArray<ObVecIndexDDLChildTaskInfo, 2> vec_child_tasks;
  if (vid_rowkey_.is_valid() && OB_FAIL(vec_child_tasks.push_back(vid_rowkey_))) {
  } else if (rowkey_vid_.is_valid() && OB_FAIL(vec_child_tasks.push_back(rowkey_vid_))) {
  } else if (OB_FAIL(wait_vec_drop_child_tasks(vec_child_tasks, has_finished))) {
  }
  return ret;
}

int ObDropVecIndexTask::create_drop_index_task(
    share::schema::ObSchemaGetterGuard &guard,
    const uint64_t index_tid,
    const common::ObString &index_name,
    int64_t &task_id,
    const bool is_domain_index)
{
  return submit_vector_index_child_drop(
      guard, index_tid, index_name, task_id, is_domain_index, drop_index_arg_, nullptr);
}

int ObDropVecIndexTask::create_drop_share_index_task()
{
  int ret = OB_SUCCESS;
  ObSchemaGetterGuard schema_guard;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(GCTX.schema_service_)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(GCTX.schema_service_->get_runtime_schema_guard(schema_guard))) {
  } else if (0 == rowkey_vid_.task_id_ && rowkey_vid_.is_valid()
      && OB_FAIL(create_drop_index_task(schema_guard, rowkey_vid_.table_id_, rowkey_vid_.index_name_, rowkey_vid_.task_id_))) {
  } else if (0 == vid_rowkey_.task_id_ && vid_rowkey_.is_valid()
      && OB_FAIL(create_drop_index_task(schema_guard, vid_rowkey_.table_id_, vid_rowkey_.index_name_, vid_rowkey_.task_id_))) {
  } else if (OB_FAIL(update_task_message())) {
  }
  return ret;
}


int ObDropVecIndexTask::cleanup_impl()
{
  int ret = OB_SUCCESS;
  ObString unused_str;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(GCTX.sql_proxy_)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(report_error_code(unused_str))) {
  } else {
    ret = delete_task_record_and_stop_retry();
  }
  LOG_INFO("clean task finished", K(ret), K(*this));
  return ret;
}

} // end namespace rootserver
} // end namespace oceanbase
