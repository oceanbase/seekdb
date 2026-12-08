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

#include "rootserver/ddl_task/ob_drop_vec_ivf_index_task.h"
#include "share/rc/ob_server_runtime.h"
#include "share/ob_local_ddl_serial_call.h"
#include "share/schema/ob_multi_version_schema_service.h"
#include "share/ob_ddl_error_message_table_operator.h"
#include "sql/engine/cmd/ob_ddl_executor_util.h"
#include "rootserver/ob_local_management_service.h"
#include "query/vector/ob_vector_index_util.h"

using namespace oceanbase::share;

namespace oceanbase
{
namespace rootserver
{

ObDropVecIVFIndexTask::ObDropVecIVFIndexTask()
  : ObDDLTask(DDL_DROP_VEC_IVFFLAT_INDEX),
    local_management_service_(nullptr),
    centroid_(),
    cid_vector_(),
    rowkey_cid_(), // delta_buffer_table
    sq_meta_(),
    pq_centroid_(),
    pq_code_(),
    drop_index_arg_()
{
}

ObDropVecIVFIndexTask::~ObDropVecIVFIndexTask()
{
}

int ObDropVecIVFIndexTask::init(
    const int64_t task_id,
    const uint64_t data_table_id,
    const ObDDLType task_type,
    const ObVecIndexDDLChildTaskInfo &centroid,       // domain table
    const ObVecIndexDDLChildTaskInfo &cid_vector,
    const ObVecIndexDDLChildTaskInfo &rowkey_cid,
    const ObVecIndexDDLChildTaskInfo &sq_meta,
    const ObVecIndexDDLChildTaskInfo &pq_centroid,
    const ObVecIndexDDLChildTaskInfo &pq_code,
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
  } else if (OB_FAIL(centroid_.deep_copy_from_other(centroid, allocator_))) {
  } else if (OB_FAIL(cid_vector_.deep_copy_from_other(cid_vector, allocator_))) {
  } else if (OB_FAIL(rowkey_cid_.deep_copy_from_other(rowkey_cid, allocator_))) {
  } else if (OB_FAIL(sq_meta_.deep_copy_from_other(sq_meta, allocator_))) {
  } else if (OB_FAIL(pq_centroid_.deep_copy_from_other(pq_centroid, allocator_))) {
  } else if (OB_FAIL(pq_code_.deep_copy_from_other(pq_code, allocator_))) {
  } else {
    // get valid object id, target_object_id_ // not use this id
    if (centroid_.is_valid()) {
      target_object_id_ = centroid_.table_id_;
    } else if (cid_vector_.is_valid()) {
      target_object_id_ = cid_vector_.table_id_;
    } else if (rowkey_cid_.is_valid()) {
      target_object_id_ = rowkey_cid_.table_id_;
    } else if (sq_meta_.is_valid()) {
      target_object_id_ = sq_meta_.table_id_;
    } else if (pq_centroid_.is_valid()) {
      target_object_id_ = pq_centroid_.table_id_;
    } else if (pq_code_.is_valid()) {
      target_object_id_ = pq_code_.table_id_;
    } else {
      ret = OB_INVALID_ARGUMENT;
    }
    if (OB_FAIL(ret)) {
    } else {
      task_type_ = task_type;
      set_gmt_create(ObTimeUtility::current_time());
      
      object_id_ = data_table_id;
      schema_version_ = schema_version;
      task_id_ = task_id;
      parent_task_id_ = 0; // no parent task
      task_version_ = OB_DROP_VEC_IVF_INDEX_TASK_VERSION;
      
      dst_schema_version_ = schema_version;
      is_inited_ = true;
      data_format_version_ = data_format_version;
      execution_id_ = 1L;
    }
  }
  return ret;
}

int ObDropVecIVFIndexTask::init(const ObDDLTaskRecord &task_record)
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
      LOG_WARN("persisted drop IVF vector index task has a non-current data format", K(ret),
               K_(data_format_version), LITERAL_K(DATA_CURRENT_VERSION));
    } else {
      is_inited_ = true;
    }
  }
  return ret;
}

int ObDropVecIVFIndexTask::process()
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
        if (OB_FAIL(prepare(ObDDLTaskStatus::DROP_AUX_INDEX_TABLE))) {
        }
        break;
      case ObDDLTaskStatus::DROP_AUX_INDEX_TABLE:
        if (OB_FAIL(drop_aux_index_table(WAIT_CHILD_TASK_FINISH))) {
        }
        break;
      case ObDDLTaskStatus::WAIT_CHILD_TASK_FINISH:
        if (OB_FAIL(wait_drop_task_finish(SUCCESS))) {
        }
        break;
      case ObDDLTaskStatus::SUCCESS:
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

int ObDropVecIVFIndexTask::serialize_params_to_message(char *buf, const int64_t buf_size, int64_t &pos) const
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(nullptr == buf || buf_size <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ObDDLTask::serialize_params_to_message(buf, buf_size, pos))) {
  } else if (OB_FAIL(centroid_.serialize(buf, buf_size, pos))) {
  } else if (OB_FAIL(cid_vector_.serialize(buf, buf_size, pos))) {
  } else if (OB_FAIL(rowkey_cid_.serialize(buf, buf_size, pos))) {
  } else if (OB_FAIL(sq_meta_.serialize(buf, buf_size, pos))) {
  } else if (OB_FAIL(pq_centroid_.serialize(buf, buf_size, pos))) {
  } else if (OB_FAIL(pq_code_.serialize(buf, buf_size, pos))) {
  } else if (OB_FAIL(drop_index_arg_.serialize(buf, buf_size, pos))) {
  } 
  return ret;
}

int ObDropVecIVFIndexTask::deserialize_params_from_message(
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
  } else if (OB_FAIL(centroid_.deep_copy_from_other(tmp_info, allocator_))) {
  } else if (OB_FAIL(tmp_info.deserialize(buf, buf_size, pos))) {
  } else if (OB_FAIL(cid_vector_.deep_copy_from_other(tmp_info, allocator_))) {
  } else if (OB_FAIL(tmp_info.deserialize(buf, buf_size, pos))) {
  } else if (OB_FAIL(rowkey_cid_.deep_copy_from_other(tmp_info, allocator_))) {
  } else if (OB_FAIL(tmp_info.deserialize(buf, buf_size, pos))) {
  } else if (OB_FAIL(sq_meta_.deep_copy_from_other(tmp_info, allocator_))) {
  } else if (OB_FAIL(tmp_info.deserialize(buf, buf_size, pos))) {
  } else if (OB_FAIL(pq_centroid_.deep_copy_from_other(tmp_info, allocator_))) {
  } else if (OB_FAIL(tmp_info.deserialize(buf, buf_size, pos))) {
  } else if (OB_FAIL(pq_code_.deep_copy_from_other(tmp_info, allocator_))) {
  } else if (OB_FAIL(tmp_drop_index_arg.deserialize(buf, buf_size, pos))) {
  } else if (OB_FAIL(deep_copy_ddl_arg(allocator_, tmp_drop_index_arg, drop_index_arg_))) {
  }
  return ret;
}

int64_t ObDropVecIVFIndexTask::get_serialize_param_size() const
{
  return ObDDLTask::get_serialize_param_size()
       + centroid_.get_serialize_size()       // domain table
       + cid_vector_.get_serialize_size()
       + rowkey_cid_.get_serialize_size()
       + sq_meta_.get_serialize_size()
       + pq_centroid_.get_serialize_size()
       + pq_code_.get_serialize_size()
       + drop_index_arg_.get_serialize_size();
}

// TODO@xiajin : update task_id_ in RS drop_index func
int ObDropVecIVFIndexTask::update_task_message()
{
  return persist_task_message("ObVecReBuild", nullptr);
}

int ObDropVecIVFIndexTask::check_switch_succ()
{
  int ret = OB_SUCCESS;
  ObSchemaGetterGuard schema_guard;
  bool is_centroid_exist = false; // 
  bool is_cid_vector_exist = false;
  bool is_rowkey_cid_exist = false;
  bool is_sq_meta_exist = false;
  bool is_pq_centroid_exist = false;
  bool is_pq_code_exist = false;

  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(local_management_service_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(refresh_schema_version())) {
  } else if (OB_FAIL(local_management_service_->get_schema_service().get_runtime_schema_guard(schema_guard))) {
  } else if (centroid_.is_valid() 
          && OB_FAIL(schema_guard.check_table_exist(centroid_.table_id_, is_centroid_exist))) {
  } else if (cid_vector_.is_valid()
          && OB_FAIL(schema_guard.check_table_exist(cid_vector_.table_id_, is_cid_vector_exist))) {
  } else if (rowkey_cid_.is_valid() 
          && OB_FAIL(schema_guard.check_table_exist(rowkey_cid_.table_id_, is_rowkey_cid_exist))) {
  } else if (sq_meta_.is_valid() 
          && OB_FAIL(schema_guard.check_table_exist(sq_meta_.table_id_, is_sq_meta_exist))) {
  } else if (pq_centroid_.is_valid()
          && OB_FAIL(schema_guard.check_table_exist(pq_centroid_.table_id_, is_pq_centroid_exist))) {
  } else if (pq_code_.is_valid()
          && OB_FAIL(schema_guard.check_table_exist(pq_code_.table_id_, is_pq_code_exist))) {
  } else {
    is_centroid_exist = centroid_.is_valid() ? is_centroid_exist : false;
    is_cid_vector_exist = cid_vector_.is_valid() ? is_cid_vector_exist : false;
    is_rowkey_cid_exist = rowkey_cid_.is_valid() ? is_rowkey_cid_exist : false;
    is_sq_meta_exist = sq_meta_.is_valid() ? is_sq_meta_exist : false;
    is_pq_centroid_exist = pq_centroid_.is_valid() ? is_pq_centroid_exist : false;
    is_pq_code_exist = pq_code_.is_valid() ? is_pq_code_exist : false;

    if (!is_centroid_exist && 
        !is_cid_vector_exist && 
        !is_rowkey_cid_exist && 
        !is_sq_meta_exist &&
        !is_pq_centroid_exist &&
        !is_pq_code_exist) {
      task_status_ = ObDDLTaskStatus::SUCCESS;
    }
  }
  return ret;
}

/*
  create drop share vector index table task and wait task 
*/
int ObDropVecIVFIndexTask::prepare(const share::ObDDLTaskStatus &new_status)
{
  return prepare_drop_vec_index(new_status);
}

int ObDropVecIVFIndexTask::drop_aux_index_table(const share::ObDDLTaskStatus &new_status)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (ObDDLType::DDL_DROP_VEC_IVFFLAT_INDEX == task_type_) {
    if (OB_FAIL(drop_aux_ivfflat_index_table(new_status))) {
    }
  } else if (ObDDLType::DDL_DROP_VEC_IVFSQ8_INDEX == task_type_) {
    if (OB_FAIL(drop_aux_ivfsq8_index_table(new_status))) {
    }
  } else if (ObDDLType::DDL_DROP_VEC_IVFPQ_INDEX == task_type_) {
    if (OB_FAIL(drop_aux_ivfpq_index_table(new_status))) {
    }
  } else {
    ret = OB_ERR_UNEXPECTED;
  }

  // state machine processing: directly switch status if success, otherwise retry if failed
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(switch_status(new_status, true, ret))) {
  } else {
    LOG_INFO("drop_aux_index_table success", K(ret), K(parent_task_id_), K(task_id_), K(*this));
  }
  
  return ret;
}

int ObDropVecIVFIndexTask::drop_aux_ivfflat_index_table(const share::ObDDLTaskStatus &new_status)
{
  int ret = OB_SUCCESS;
  bool has_finished = false;
  ObSchemaGetterGuard schema_guard;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(local_management_service_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(local_management_service_->get_schema_service().get_runtime_schema_guard(schema_guard))) {
  } else if (0 == centroid_.task_id_ && centroid_.is_valid()
      && OB_FAIL(create_drop_index_task(schema_guard, centroid_.table_id_, centroid_.index_name_, centroid_.task_id_, true/* is_domain_index */))) {
  } else if (0 == cid_vector_.task_id_  && cid_vector_.is_valid()
      && OB_FAIL(create_drop_index_task(schema_guard, cid_vector_.table_id_, cid_vector_.index_name_, cid_vector_.task_id_))) {
  } else if (0 == rowkey_cid_.task_id_ && rowkey_cid_.is_valid()
      && OB_FAIL(create_drop_index_task(schema_guard, rowkey_cid_.table_id_, rowkey_cid_.index_name_, rowkey_cid_.task_id_))) {
  } else if (OB_FAIL(update_task_message())) {
  }
  return ret;
}

int ObDropVecIVFIndexTask::drop_aux_ivfsq8_index_table(const share::ObDDLTaskStatus &new_status)
{
  int ret = OB_SUCCESS;
  bool has_finished = false;
  ObSchemaGetterGuard schema_guard;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(local_management_service_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(local_management_service_->get_schema_service().get_runtime_schema_guard(schema_guard))) {
  } else if (0 == centroid_.task_id_ && centroid_.is_valid()
      && OB_FAIL(create_drop_index_task(schema_guard, centroid_.table_id_, centroid_.index_name_, centroid_.task_id_, true/* is_domain_index */))) {
  } else if (0 == cid_vector_.task_id_  && cid_vector_.is_valid()
      && OB_FAIL(create_drop_index_task(schema_guard, cid_vector_.table_id_, cid_vector_.index_name_, cid_vector_.task_id_))) {
  } else if (0 == rowkey_cid_.task_id_ && rowkey_cid_.is_valid()
      && OB_FAIL(create_drop_index_task(schema_guard, rowkey_cid_.table_id_, rowkey_cid_.index_name_, rowkey_cid_.task_id_))) {
  } else if (0 == sq_meta_.task_id_ && sq_meta_.is_valid() 
      && OB_FAIL(create_drop_index_task(schema_guard, sq_meta_.table_id_, sq_meta_.index_name_, sq_meta_.task_id_))) {
  } else if (OB_FAIL(update_task_message())) {
  }
  return ret;
}

int ObDropVecIVFIndexTask::drop_aux_ivfpq_index_table(const share::ObDDLTaskStatus &new_status)
{
  int ret = OB_SUCCESS;
  bool has_finished = false;
  ObSchemaGetterGuard schema_guard;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(local_management_service_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(local_management_service_->get_schema_service().get_runtime_schema_guard(schema_guard))) {
  } else if (0 == centroid_.task_id_ && centroid_.is_valid()
      && OB_FAIL(create_drop_index_task(schema_guard, centroid_.table_id_, centroid_.index_name_, centroid_.task_id_, true/* is_domain_index */))) {
  } else if (0 == pq_centroid_.task_id_  && pq_centroid_.is_valid()
      && OB_FAIL(create_drop_index_task(schema_guard, pq_centroid_.table_id_, pq_centroid_.index_name_, pq_centroid_.task_id_))) {
  } else if (0 == pq_code_.task_id_ && pq_code_.is_valid() 
      && OB_FAIL(create_drop_index_task(schema_guard, pq_code_.table_id_, pq_code_.index_name_, pq_code_.task_id_))) {
  } else if (0 == rowkey_cid_.task_id_ && rowkey_cid_.is_valid()
      && OB_FAIL(create_drop_index_task(schema_guard, rowkey_cid_.table_id_, rowkey_cid_.index_name_, rowkey_cid_.task_id_))) {
  } else if (OB_FAIL(update_task_message())) {
  } 
  return ret;
}


int ObDropVecIVFIndexTask::wait_drop_task_finish(const share::ObDDLTaskStatus &new_status)
{
  int ret = OB_SUCCESS;
  bool has_finished = false;
  ObSEArray<ObVecIndexDDLChildTaskInfo, 2> vec_child_tasks;
  if (task_type_ == ObDDLType::DDL_DROP_VEC_IVFFLAT_INDEX) {
    if (centroid_.is_valid() && OB_FAIL(vec_child_tasks.push_back(centroid_))) {
    } else if (cid_vector_.is_valid() && OB_FAIL(vec_child_tasks.push_back(cid_vector_))) {
    } else if (rowkey_cid_.is_valid() && OB_FAIL(vec_child_tasks.push_back(rowkey_cid_))) {
    }
  } else if (task_type_ == ObDDLType::DDL_DROP_VEC_IVFSQ8_INDEX) {
    if (centroid_.is_valid() && OB_FAIL(vec_child_tasks.push_back(centroid_))) {
    } else if (cid_vector_.is_valid() && OB_FAIL(vec_child_tasks.push_back(cid_vector_))) {
    } else if (rowkey_cid_.is_valid() && OB_FAIL(vec_child_tasks.push_back(rowkey_cid_))) {
    } else if (sq_meta_.is_valid() && OB_FAIL(vec_child_tasks.push_back(sq_meta_))) {
    }
  } else if (task_type_ == ObDDLType::DDL_DROP_VEC_IVFPQ_INDEX) {
    if (centroid_.is_valid() && OB_FAIL(vec_child_tasks.push_back(centroid_))) {
    } else if (pq_centroid_.is_valid() && OB_FAIL(vec_child_tasks.push_back(pq_centroid_))) {
    } else if (pq_code_.is_valid() && OB_FAIL(vec_child_tasks.push_back(pq_code_))) {
    } else if (rowkey_cid_.is_valid() && OB_FAIL(vec_child_tasks.push_back(rowkey_cid_))) {
    } 
  }
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(wait_vec_drop_child_tasks(vec_child_tasks, has_finished))) {
  } else if (has_finished) {
    // overwrite return code
    if (OB_FAIL(switch_status(new_status, true/*enable_flt*/, ret))) {
    } else {
      LOG_INFO("wait_drop_task_finish success", K(ret), K(task_type_));
    }
  }
  return ret;
}

int ObDropVecIVFIndexTask::create_drop_index_task(
    share::schema::ObSchemaGetterGuard &guard,
    const uint64_t index_tid,
    const common::ObString &index_name,
    int64_t &task_id,
    const bool is_domain_index)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(local_management_service_)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ret = submit_vector_index_child_drop(
        guard, index_tid, index_name, task_id, is_domain_index, drop_index_arg_, local_management_service_);
  }
  return ret;
}

int ObDropVecIVFIndexTask::cleanup_impl()
{
  int ret = OB_SUCCESS;
  ObString unused_str;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(local_management_service_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(report_error_code(unused_str))) {
  } else if (OB_ISNULL(GCTX.sql_proxy_)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ret = delete_task_record_and_stop_retry();
  }
  LOG_INFO("clean task finished", K(ret), K(*this));
  return ret;
}

} // end namespace rootserver
} // end namespace oceanbase
