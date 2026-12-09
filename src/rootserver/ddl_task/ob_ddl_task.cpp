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

#define USING_LOG_PREFIX RS

#include "ob_ddl_task.h"
#include "rust/table_access.h"
#include "data_plane/transaction/ob_tx_control.h"
#include "data_plane/transaction/ob_transaction_version.h"
#include "share/rc/ob_server_runtime.h"
#include <inttypes.h>
#include "share/ob_ddl_error_message_table_operator.h"
#include "rootserver/ob_ddl_service_launcher.h"
#include "rootserver/ob_local_management_service.h"
#include "rootserver/ob_rootserver_local_runtime.h"
#include "storage/ob_common_id_utils.h"
#include "storage/tablet/ob_tablet_binding_helper.h"
#include "query/session/ob_inner_sql_connection_access.h"
#include "storage/ls/ob_ts_mgr.h"
#include "rootserver/ddl_task/ob_modify_autoinc_task.h"
#include "rootserver/ddl_task/ob_sys_ddl_util.h"
#include "rootserver/ddl_task/ob_rebuild_index_task.h"
#include "rootserver/ddl_task/ob_vec_index_build_task.h"
#include "rootserver/ddl_task/ob_vec_ivf_index_build_task.h"
#include "rootserver/ddl_task/ob_fts_index_build_task.h"
#include "rootserver/ddl_task/ob_drop_fts_index_task.h"

namespace oceanbase
{
using namespace common;
using namespace common::sqlclient;
using namespace obcall;
using namespace share;
using namespace share::schema;
using namespace sql;
using namespace blocksstable;

namespace rootserver
{


ObDDLTaskKey::ObDDLTaskKey()
  : object_id_(OB_INVALID_ID), schema_version_(0)
{
}

ObDDLTaskKey::ObDDLTaskKey(const int64_t object_id, const int64_t schema_version)
  : object_id_(object_id), schema_version_(schema_version)
{
}

uint64_t ObDDLTaskKey::hash() const
{
  uint64_t hash_val = murmurhash(&object_id_, sizeof(object_id_), 0);
  hash_val = murmurhash(&schema_version_, sizeof(schema_version_), hash_val);
  return hash_val;
}

bool ObDDLTaskKey::operator==(const ObDDLTaskKey &other) const
{
  return object_id_ == other.object_id_ && schema_version_ == other.schema_version_;
}

int ObDDLTaskKey::assign(const ObDDLTaskKey &other)
{
  int ret = OB_SUCCESS;
  
  object_id_ = other.object_id_;
  schema_version_ = other.schema_version_;
  return ret;
}

ObDDLTaskID::ObDDLTaskID()
  : task_id_(0)
{
}

ObDDLTaskID::ObDDLTaskID(const int64_t task_id)
  : task_id_(task_id)
{
}

uint64_t ObDDLTaskID::hash() const
{
  uint64_t hash_val = murmurhash(&task_id_, sizeof(task_id_), 0);
  return hash_val;
}

bool ObDDLTaskID::operator==(const ObDDLTaskID &other) const
{
  return task_id_ == other.task_id_;
}


int ObDDLTaskID::assign(const ObDDLTaskID &other)
{
  int ret = OB_SUCCESS;
  if (!other.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    
    task_id_ = other.task_id_;
  }
  return ret;
}

void ObDDLSliceInfo::reset()
{
  autoinc_range_interval_ = 0;
  part_ranges_.reset();
}

int ObDDLSliceInfo::assign(const ObDDLSliceInfo &other)
{
  autoinc_range_interval_ = other.autoinc_range_interval_;
  return part_ranges_.assign(other.part_ranges_);
}

int ObDDLSliceInfo::deep_copy(const ObDDLSliceInfo &other, ObIAllocator &allocator)
{
  int ret = OB_SUCCESS;
  reset();
  char *dummy_buf = nullptr;
  int64_t dummy_size = 0;
  int64_t dummy_pos = 0;
  autoinc_range_interval_ = other.autoinc_range_interval_;
  for (int64_t i = 0; OB_SUCC(ret) && i < other.part_ranges_.count(); ++i) {
    ObPxTabletRange cur_tablet_range;
    if (OB_FAIL(cur_tablet_range.deep_copy_from<true/*use allocator*/>(other.part_ranges_.at(i), allocator,
            dummy_buf, dummy_size, dummy_pos))) {
    } else if (OB_FAIL(part_ranges_.push_back(cur_tablet_range))) {
    }
  }
  return ret;
}

OB_SERIALIZE_MEMBER(ObDDLSliceInfo, part_ranges_, autoinc_range_interval_);

ObDDLTaskSerializeField::ObDDLTaskSerializeField(const int64_t task_version,
                                                 const int64_t parallelism,
                                                 const uint64_t data_format_version,
                                                 const bool is_abort,
                                                 const int32_t sub_task_trace_id,
                                                 const bool is_unique_index,
                                                 const bool is_global_index)
{
  task_version_ = task_version;
  parallelism_ = parallelism;
  data_format_version_ = data_format_version;
  is_abort_ = is_abort;
  sub_task_trace_id_ = sub_task_trace_id;
  is_unique_index_ = is_unique_index;
  is_global_index_ = is_global_index;
}

void ObDDLTaskSerializeField::reset()
{
  task_version_ = 0;
  parallelism_ = 0;
  data_format_version_ = 0;
  is_abort_ = false;
  sub_task_trace_id_ = 0;
  is_unique_index_ = false;
  is_global_index_ = false;
}

OB_SERIALIZE_MEMBER(ObDDLTaskSerializeField,
                    task_version_,
                    parallelism_,
                    data_format_version_,
                    is_abort_,
                    sub_task_trace_id_,
                    is_unique_index_,
                    is_global_index_);

ObCreateDDLTaskParam::ObCreateDDLTaskParam()
  : sub_task_trace_id_(0), object_id_(OB_INVALID_ID), schema_version_(0), parallelism_(0),
    parent_task_id_(0), task_id_(0), type_(DDL_INVALID), src_table_schema_(nullptr),
    dest_table_schema_(nullptr), ddl_arg_(nullptr), allocator_(nullptr),
    aux_rowkey_doc_schema_(nullptr), aux_doc_rowkey_schema_(nullptr), fts_index_aux_schema_(nullptr), aux_doc_word_schema_(nullptr),
    vec_rowkey_vid_schema_(nullptr), vec_vid_rowkey_schema_(nullptr), vec_domain_index_schema_(nullptr), vec_index_id_schema_(nullptr), vec_snapshot_data_schema_(nullptr),
    vec_centroid_schema_(nullptr), vec_cid_vector_schema_(nullptr), vec_rowkey_cid_schema_(nullptr), vec_sq_meta_schema_(nullptr), vec_pq_centroid_schema_(nullptr), vec_pq_code_schema_(nullptr),
    hybrid_vec_embedded_schema_(nullptr), data_format_version_(0), ddl_need_retry_at_executor_(false), is_pre_split_(false)
{
}

ObCreateDDLTaskParam::ObCreateDDLTaskParam(const share::ObDDLType &type,
                                           const ObTableSchema *src_table_schema,
                                           const ObTableSchema *dest_table_schema,
                                           const int64_t object_id,
                                           const int64_t schema_version,
                                           const int64_t parallelism,
                                           ObIAllocator *allocator,
                                           const obcall::ObDDLArg *ddl_arg,
                                           const int64_t parent_task_id,
                                           const int64_t task_id,
                                           const bool ddl_need_retry_at_executor)
  : sub_task_trace_id_(0), object_id_(object_id), schema_version_(schema_version), parallelism_(parallelism),
    parent_task_id_(parent_task_id), task_id_(task_id), type_(type), src_table_schema_(src_table_schema), dest_table_schema_(dest_table_schema),
    ddl_arg_(ddl_arg), allocator_(allocator), aux_rowkey_doc_schema_(nullptr), aux_doc_rowkey_schema_(nullptr),
    fts_index_aux_schema_(nullptr), aux_doc_word_schema_(nullptr), 
    vec_rowkey_vid_schema_(nullptr), vec_vid_rowkey_schema_(nullptr), vec_domain_index_schema_(nullptr), vec_index_id_schema_(nullptr), vec_snapshot_data_schema_(nullptr), 
    vec_centroid_schema_(nullptr), vec_cid_vector_schema_(nullptr), vec_rowkey_cid_schema_(nullptr), vec_sq_meta_schema_(nullptr), vec_pq_centroid_schema_(nullptr), vec_pq_code_schema_(nullptr), 
    hybrid_vec_embedded_schema_(nullptr), data_format_version_(0),
    ddl_need_retry_at_executor_(ddl_need_retry_at_executor), is_pre_split_(false), new_snapshot_version_(0)
{
}

template <typename TaskInfo>
static int deep_copy_ddl_child_task_info(
    TaskInfo &dest, const TaskInfo &other, common::ObIAllocator &allocator)
{
  int ret = OB_SUCCESS;
  if (&dest != &other) {
    if (OB_FAIL(ob_write_string(allocator, other.index_name_, dest.index_name_))) {
    } else {
      dest.table_id_ = other.table_id_;
      dest.task_id_ = other.task_id_;
    }
  }
  return ret;
}

int ObFTSDDLChildTaskInfo::deep_copy_from_other(
    const ObFTSDDLChildTaskInfo &other,
    common::ObIAllocator &allocator)
{
  return deep_copy_ddl_child_task_info(*this, other, allocator);
}

OB_SERIALIZE_MEMBER(ObFTSDDLChildTaskInfo, index_name_, table_id_, task_id_);


int ObVecIndexDDLChildTaskInfo::deep_copy_from_other(
    const ObVecIndexDDLChildTaskInfo &other,
    common::ObIAllocator &allocator)
{
  return deep_copy_ddl_child_task_info(*this, other, allocator);
}

OB_SERIALIZE_MEMBER(ObVecIndexDDLChildTaskInfo, index_name_, table_id_);


int ObDDLTask::cleanup()
{
  int ret = cleanup_impl();
  if (OB_SUCC(ret)) {
    need_retry_ = false;
  }
  return ret;
}

int ObDDLTask::get_ddl_type_str(const int64_t ddl_type, const char *&ddl_type_str)
{
  int ret = OB_SUCCESS;
  switch (ddl_type) {
    case DDL_CREATE_INDEX:
    case DDL_CREATE_MULTIVALUE_INDEX:
      ddl_type_str =  "create index";
      break;
    case DDL_CREATE_FTS_INDEX:
      ddl_type_str =  "create fts index";
      break;
    case DDL_CREATE_VEC_INDEX:
    case DDL_CREATE_VEC_IVFFLAT_INDEX:
    case DDL_CREATE_VEC_IVFSQ8_INDEX:
    case DDL_CREATE_VEC_IVFPQ_INDEX:
    case DDL_CREATE_VEC_SPIV_INDEX:
      ddl_type_str =  "create vec index";
      break;
    case DDL_REBUILD_INDEX:
      ddl_type_str =  "rebuild vec index";
      break;
    case DDL_CREATE_PARTITIONED_LOCAL_INDEX:
      ddl_type_str =  "create partitioned local index";
      break;
    case DDL_MODIFY_COLUMN:
      ddl_type_str = "modify column";
      break;
    case DDL_CHECK_CONSTRAINT:
      ddl_type_str = "add or modify check constraint";
      break;
    case DDL_FOREIGN_KEY_CONSTRAINT:
      ddl_type_str = "add or modify foreign key";
      break;
    case DDL_ADD_PRIMARY_KEY:
      ddl_type_str = "add primary key";
      break;
    case DDL_DROP_PRIMARY_KEY:
      ddl_type_str = "drop primary key";
      break;
    case DDL_ALTER_PRIMARY_KEY:
      ddl_type_str = "alter primary key";
      break;
    case DDL_ALTER_PARTITION_BY:
      ddl_type_str = "alter partition by";
      break;
    case DDL_DROP_COLUMN:
      ddl_type_str = "drop column";
      break;
    case DDL_NORMAL_TYPE:
      ddl_type_str = "normal ddl";
      break;
    case DDL_ADD_NOT_NULL_COLUMN:
      ddl_type_str = "add not null column";
      break;
    case DDL_CONVERT_TO_CHARACTER:
      ddl_type_str = "convert to character";
      break;
    case DDL_ADD_COLUMN_ONLINE:
      ddl_type_str = "add column online";
      break;
    case DDL_ADD_COLUMN_OFFLINE:
      ddl_type_str = "add column offline";
      break;
    case DDL_COLUMN_REDEFINITION:
      ddl_type_str = "column redefinition";
      break;
    case DDL_TABLE_REDEFINITION:
      ddl_type_str = "table redefinition";
      break;
    case DDL_MODIFY_AUTO_INCREMENT:
      ddl_type_str = "modify auto increment";
      break;
    case DDL_DROP_DATABASE:
      ddl_type_str = "drop database";
      break;
    case DDL_DROP_TABLE:
      ddl_type_str = "drop table";
      break;
    case DDL_TRUNCATE_TABLE:
      ddl_type_str = "truncate table";
      break;
    case DDL_FORK_TABLE:
      ddl_type_str = "fork table";
      break;
    case DDL_DROP_PARTITION:
      ddl_type_str = "drop table";
      break;
    case DDL_DROP_SUB_PARTITION:
      ddl_type_str = "drop sub partition";
      break;
    case DDL_RENAME_PARTITION:
      ddl_type_str = "rename partition";
      break;
    case DDL_RENAME_SUB_PARTITION:
      ddl_type_str = "rename sub partition";
      break;
    case DDL_TRUNCATE_PARTITION:
      ddl_type_str = "truncate partition";
      break;
    case DDL_TRUNCATE_SUB_PARTITION:
      ddl_type_str = "truncate sub partition";
      break;
    case DDL_DROP_INDEX:
      ddl_type_str = "drop index";
      break;
    case DDL_DROP_FTS_INDEX:
      ddl_type_str = "drop fts index";
      break;
    case DDL_DROP_MULVALUE_INDEX:
      ddl_type_str = "drop mulvalue index";
      break;
    case DDL_DROP_VEC_INDEX:
    case DDL_DROP_VEC_IVFFLAT_INDEX:
    case DDL_DROP_VEC_IVFSQ8_INDEX:
    case DDL_DROP_VEC_IVFPQ_INDEX:
      ddl_type_str = "drop vec index";
      break;
    case DDL_MODIFY_AUTO_INCREMENT_WITH_REDEFINITION:
      ddl_type_str = "modify auto increment column with redefinition";
      break;
    default:
      ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

void ObDDLTask::add_event_info(const ObString &ddl_event_stmt)
{
  char object_id_buffer[256];
  const char *status_str = ddl_task_status_to_str(task_status_);
  snprintf(object_id_buffer, sizeof(object_id_buffer), "object_id:%" PRIu64 ", target_object_id:%" PRIu64, object_id_, target_object_id_);
  MANAGEMENT_EVENT_ADD("ddl scheduler", ddl_event_stmt.ptr(),
    "ret", ret_code_,
    K_(trace_id),
    K_(task_id),
    "task_status", status_str,
    K_(schema_version),
    "object_id", object_id_buffer);
}

void ObDDLTask::add_event_info(const share::ObDDLTaskStatus status)
{
  const char *status_str = ddl_task_status_to_str(status);
  char object_id_buffer[256];
  snprintf(object_id_buffer, sizeof(object_id_buffer), "object_id:%" PRIu64 ", target_object_id:%" PRIu64, object_id_, target_object_id_);
  if (status_str) {
    MANAGEMENT_EVENT_ADD("ddl scheduler", "switch_state",
                          "ret", ret_code_,
                          "trace_id", *ObCurTraceId::get_trace_id(),
                          K_(task_id),
                          "object_id", object_id_buffer,
                          K_(snapshot_version),
                          "info", status_str);
  } else {
    MANAGEMENT_EVENT_ADD("ddl scheduler", "switch_state",
                          "ret", ret_code_,
                          "trace_id", *ObCurTraceId::get_trace_id(),
                          K_(task_id),
                          "object_id", object_id_buffer,
                          K_(snapshot_version),
                          "info", status);
  }
}

int ObDDLTask::deep_copy_table_arg(common::ObIAllocator &allocator, const ObDDLArg &source_arg, ObDDLArg &dest_arg)
{
  return deep_copy_ddl_arg(allocator, source_arg, dest_arg);
}

static int check_vec_drop_index_finish(const int64_t task_id,
    const int64_t table_id,
    bool &has_finished)
{
  int ret = OB_SUCCESS;
  const ObAddr unused_addr;
  int64_t unused_user_msg_len = 0;
  share::ObDDLErrorMessageTableOperator::ObBuildDDLErrorMessage error_message;
  has_finished = false;
  if (OB_UNLIKELY(task_id <= 0 || OB_INVALID_ID == table_id)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(share::ObDDLErrorMessageTableOperator::get_ddl_error_message(task_id,
                                                       -1/*target_object_id*/,
                                                       table_id,
                                                       *GCTX.sql_proxy_,
                                                       error_message,
                                                       unused_user_msg_len))) {
    if (OB_ENTRY_NOT_EXIST == ret) {
      ret = OB_SUCCESS;
      LOG_INFO("ddl task not finish", K(ret),  K(task_id), K(table_id));
    } else {
    }
  } else {
    ret = error_message.ret_code_;
    has_finished = true;
  }
  LOG_INFO("wait build index finish", K(ret), K(task_id), K(table_id), K(has_finished));
  return ret;
}

int ObDDLTask::persist_task_message(const lib::ObLabel &label, common::ObISQLClient *proxy)
{
  int ret = OB_SUCCESS;
  common::ObArenaAllocator allocator(label);
  const int64_t serialize_param_size = get_serialize_param_size();
  char *buf = nullptr;
  int64_t pos = 0;
  if (OB_ISNULL(buf = static_cast<char *>(allocator.alloc(serialize_param_size)))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_FAIL(serialize_params_to_message(buf, serialize_param_size, pos))) {
  } else if (nullptr == proxy && OB_ISNULL(proxy = GCTX.sql_proxy_)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObString msg;
    msg.assign(buf, serialize_param_size);
    if (OB_FAIL(ObDDLTaskRecordOperator::update_message(*proxy, task_id_, msg))) {
    }
  }
  return ret;
}

int ObDDLTask::wait_failed_vec_index_drop(
    const int64_t drop_index_task_id,
    bool &drop_index_task_submitted,
    bool &is_finish)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (ObDDLTaskStatus::FAIL != task_status_) {
    ret = OB_STATE_NOT_MATCH;
  } else if (-1 == drop_index_task_id) {
    is_finish = true;
  } else {
    HEAP_VAR(ObDDLErrorMessageTableOperator::ObBuildDDLErrorMessage, error_message) {
      if (OB_FAIL(ObDDLErrorMessageTableOperator::get_ddl_error_message(
          drop_index_task_id, *GCTX.sql_proxy_, error_message))) {
        if (OB_ENTRY_NOT_EXIST == ret) {
          ret = OB_SUCCESS;
          LOG_INFO("ddl task not finish", "drop_index_task_id_", drop_index_task_id);
        } else {
        }
      } else {
        if (error_message.ret_code_ != OB_SUCCESS) {
          ret = error_message.ret_code_;
          drop_index_task_submitted = false; // retry
        } else {
          is_finish = true;
        }
      }
    }
  }
  return ret;
}

int ObDDLTask::wait_vec_drop_child_tasks(
    const common::ObIArray<ObVecIndexDDLChildTaskInfo> &child_task_ids,
    bool &has_finished)
{
  int ret = OB_SUCCESS;
  if (0 == child_task_ids.count()) {
    has_finished = true;
  } else {
    bool finished = true;
    for (int64_t i = 0; OB_SUCC(ret) && finished && i < child_task_ids.count(); ++i) {
      const ObVecIndexDDLChildTaskInfo &task_info = child_task_ids.at(i);
      finished = false;
      if (-1 == task_info.task_id_) {
        finished = true;
      } else if (OB_FAIL(check_vec_drop_index_finish(task_info.task_id_, task_info.table_id_, finished))) {
      } else if (!finished) { // nothing to do
        LOG_INFO("child task hasn't been finished", K(task_info));
      }
    }
    if (OB_SUCC(ret) && finished) {
      has_finished = true;
    }
  }
  return ret;
}

int ObDDLTask::fetch_new_task_id(ObMySQLProxy &sql_proxy, int64_t &new_task_id)
{
  int ret = OB_SUCCESS;
  ObCommonID tmp_task_id;
  UNUSED(sql_proxy);
  if (OB_FAIL(ObCommonIDUtils::gen_unique_id(tmp_task_id))) {
  } else {
    new_task_id = tmp_task_id.id();
  }
  return ret;
}

int ObDDLTask::set_ddl_stmt_str(const ObString &ddl_stmt_str)
{
  int ret = OB_SUCCESS;
  if (!ddl_stmt_str.empty()) {
    char *buf = nullptr;
    if (OB_ISNULL(buf = static_cast<char *>(allocator_.alloc(ddl_stmt_str.length())))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else {
      MEMCPY(buf, ddl_stmt_str.ptr(), ddl_stmt_str.length());
      ddl_stmt_str_.assign(buf, ddl_stmt_str.length());
    }
  }
  return ret;
}

int ObDDLTask::serialize_params_to_message(char *buf, const int64_t buf_size, int64_t &pos) const
{
  int ret = OB_SUCCESS;
  ObDDLTaskSerializeField serialize_field(task_version_, parallelism_, data_format_version_, is_abort_,
                                          sub_task_trace_id_, is_unique_index_, is_global_index_);
  
  if (OB_UNLIKELY(nullptr == buf || buf_size <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(serialize_field.serialize(buf, buf_size, pos))) {
  }
  return ret;
}

int ObDDLTask::deserialize_params_from_message(const char *buf, const int64_t buf_size, int64_t &pos)
{
  int ret = OB_SUCCESS;
  ObDDLTaskSerializeField serialize_field;
  serialize_field.reset();
  if (OB_FAIL(serialize_field.deserialize(buf, buf_size, pos))) {
  } else {
    task_version_ = serialize_field.task_version_;
    parallelism_ = serialize_field.parallelism_;
    data_format_version_ = serialize_field.data_format_version_;
    is_abort_ = serialize_field.is_abort_;
    sub_task_trace_id_ = serialize_field.sub_task_trace_id_;
    is_unique_index_ = serialize_field.is_unique_index_;
    is_global_index_ = serialize_field.is_global_index_;
  }
  return ret;
}

int64_t ObDDLTask::get_serialize_param_size() const
{
  ObDDLTaskSerializeField serialize_field(task_version_, parallelism_, data_format_version_, is_abort_,
                                          sub_task_trace_id_, is_unique_index_, is_global_index_);
  return serialize_field.get_serialize_size(); 
}

bool ObDDLTask::is_ddl_task_can_be_cancelled() const
{
  bool can_be_cancelled = true;
  if (task_type_ == ObDDLType::DDL_DROP_INDEX ||
      task_type_ == ObDDLType::DDL_DROP_VEC_INDEX ||
      task_type_ == ObDDLType::DDL_DROP_FTS_INDEX ||
      task_type_ == ObDDLType::DDL_DROP_MULVALUE_INDEX ||
      task_type_ == ObDDLType::DDL_DROP_VEC_IVFFLAT_INDEX ||
      task_type_ == ObDDLType::DDL_DROP_VEC_IVFSQ8_INDEX ||
      task_type_ == ObDDLType::DDL_DROP_VEC_IVFPQ_INDEX) {
    can_be_cancelled = false;
  }
  return can_be_cancelled;
}

int ObDDLTask::convert_to_record(
    ObDDLTaskRecord &task_record,
    common::ObIAllocator &allocator)
{
  int ret = OB_SUCCESS;
  const int64_t serialize_param_size = get_serialize_param_size();
  int64_t pos = 0;
  task_record.gmt_create_ = get_gmt_create();
  task_record.object_id_ = get_object_id(); 
  task_record.target_object_id_ = get_target_object_id();
  task_record.schema_version_ = get_schema_version(); // dest schema version.
  task_record.ddl_type_ = get_task_type();
  task_record.trace_id_ = get_trace_id();
  task_record.task_status_ = get_task_status();
  task_record.task_id_ = get_task_id();
  task_record.parent_task_id_ = get_parent_task_id();
  task_record.task_version_ = get_task_version();
  task_record.execution_id_ = get_execution_id();
  task_record.ret_code_ = get_ret_code();
  task_record.ddl_need_retry_at_executor_ = !is_ddl_retryable();
  task_record.snapshot_version_ = get_snapshot_version();
  const ObString &ddl_stmt_str = get_ddl_stmt_str();
  if (serialize_param_size > 0) {
    char *buf = nullptr;
    if (OB_ISNULL(buf = static_cast<char *>(allocator.alloc(serialize_param_size)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_FAIL(serialize_params_to_message(buf, serialize_param_size, pos))) {
    } else {
      task_record.message_.assign(buf, serialize_param_size);
    }
  }
  if (OB_SUCC(ret) && ddl_stmt_str.length() > 0) {
    char *buf = nullptr;
    if (OB_ISNULL(buf = static_cast<char *>(allocator.alloc(ddl_stmt_str.length())))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else {
      MEMCPY(buf, ddl_stmt_str.ptr(), ddl_stmt_str.length());
      task_record.ddl_stmt_str_.assign(buf, ddl_stmt_str.length());
    }
  }
  return ret;
}

int ObDDLTask::update_task_record_status_and_msg(common::ObISQLClient &proxy, const ObDDLTaskStatus real_new_status)
{
  int ret = OB_SUCCESS;
  char *buf = nullptr;
  int64_t pos = 0;
  ObString msg;
  const int64_t serialize_param_size = get_serialize_param_size();
  ObArenaAllocator allocator(lib::ObLabel("DDLTask"));
  if (OB_ISNULL(buf = static_cast<char *>(allocator.alloc(serialize_param_size)))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_FAIL(serialize_params_to_message(buf, serialize_param_size, pos))) {
  } else {
    msg.assign(buf, serialize_param_size);
    if (OB_FAIL(ObDDLTaskRecordOperator::update_status_and_message(
            proxy, task_id_, static_cast<int64_t>(real_new_status), msg))) {
      ret = OB_EAGAIN;
    }
  }
  return ret;
}

int ObDDLTask::switch_status_if_inited(const ObDDLTaskStatus new_status)
{
  return OB_UNLIKELY(!is_inited_) ? OB_NOT_INIT : switch_status(new_status, true, OB_SUCCESS);
}

int ObDDLTask::switch_status(const ObDDLTaskStatus new_status, const bool enable_flt,
                             const int ret_code, const bool persist_parameters)
{
  int ret = OB_SUCCESS;
  UNUSED(enable_flt);
  int tmp_ret = OB_SUCCESS;
  bool is_cancel = false;
  int real_ret_code = ret_code;
  ObDDLTaskStatus real_new_status = new_status;
  const ObDDLTaskStatus old_status = task_status_;
  const bool error_need_retry = OB_SUCCESS != ret_code && is_error_need_retry(ret_code);
  if (OB_TMP_FAIL(check_ddl_task_is_cancel(trace_id_, is_cancel))) {
  }
  if (is_cancel) {
    real_ret_code = (OB_SUCCESS == ret_code || error_need_retry) ? OB_CANCELED : ret_code;
    FLOG_INFO("ddl task is cancelled", K(task_type_), K(task_id_), K(parent_task_id_), K(object_id_),
        K(target_object_id_), K(ret_code), K(error_need_retry), K(real_ret_code));
  } else if (SUCCESS == old_status || error_need_retry) {
    LOG_INFO("error code found, but execute again", K(task_id_), K(parent_task_id_),
        K(ret_code), K(ret_code_), K(old_status), K(new_status), K(err_code_occurence_cnt_));
    real_new_status = old_status;
    real_ret_code = OB_SUCCESS;
  }
  ret_code_ = OB_SUCCESS == ret_code_ ? real_ret_code : ret_code_;
  real_new_status = OB_SUCCESS != real_ret_code ? FAIL : real_new_status;
  ObMySQLTransaction trans;
  if (OB_ISNULL(GCTX.sql_proxy_)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(trans.start(GCTX.sql_proxy_))) {
  } else {
    int64_t table_task_status = 0;
    int64_t execution_id = -1;
    int64_t ret_code = OB_SUCCESS;
    int64_t snapshot_version = OB_INVALID_VERSION;
    if (OB_FAIL(ObDDLTaskRecordOperator::select_for_update(trans, task_id_, 
        table_task_status, execution_id, ret_code, snapshot_version))) {
      if (OB_ENTRY_NOT_EXIST == ret) {
        need_retry_ = false;
      }
    } else if (table_task_status == FAIL && old_status != table_task_status) {
      // task failed marked by user
      real_new_status = FAIL;
      ret_code_ = OB_CANCELED;
    } else if (old_status != table_task_status) {
      // refresh status, ret_code and snapshot_version
      real_new_status = static_cast<ObDDLTaskStatus>(table_task_status);
      ret_code_ = ret_code;
      snapshot_version_ = snapshot_version;
      LOG_INFO("refresh status", K(task_id_), K(real_new_status), K(snapshot_version), K(ret_code_));
    } else if (old_status == real_new_status) {
      // do nothing
    } else {
      if (persist_parameters && FAIL != real_new_status) {
        ret = update_task_record_status_and_msg(trans, real_new_status);
      } else {
        ret = ObDDLTaskRecordOperator::update_task_status(
            trans, task_id_, static_cast<int64_t>(real_new_status));
      }
      if (OB_SUCC(ret) && FAIL == real_new_status) {
        if (OB_FAIL(ObDDLTaskRecordOperator::update_ret_code(trans, task_id_, ret_code_))) {
        }
      }
    }

    bool commit = (OB_SUCCESS == ret);
    int tmp_ret = trans.end(commit);
    if (OB_SUCCESS != tmp_ret) {
      ret = (OB_SUCCESS == ret) ? tmp_ret : ret;
    }
    if (OB_SUCC(ret) && old_status != real_new_status) {
      add_event_info(real_new_status);
      task_status_ = real_new_status;
      delay_schedule_time_ = 0; // when status changed, schedule immediately
      clear_old_status_context();
      LOG_INFO("ddl_scheduler switch status", K(ret), "ddl_event_info", ObDDLEventInfo(GCTX.self_addr()), K(task_status_));
    }

    if (old_status != real_new_status) {
      if (OB_TMP_FAIL(inner_refresh_task_context(real_new_status))) {
      }
      ret = (OB_SUCCESS == ret) ? tmp_ret : ret;
    }

    if (OB_CANCELED == real_ret_code || ObDDLTaskStatus::FAIL == task_status_) {
      (void)ObDDLTaskRecordOperator::kill_task_inner_sql(*GCTX.sql_proxy_,
          trace_id_, task_id_, snapshot_version_); // ignore return code
      LOG_WARN("ddl_task switch_status kill_task_inner_sql");
    }
  }
  return ret;
}

int ObDDLTask::refresh_status()
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(switch_status(task_status_, false, OB_SUCCESS))) {
  }
  return ret;
}

int ObDDLTask::refresh_schema_version()
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(ObDDLUtil::check_schema_version_refreshed(*GCTX.schema_service_, schema_version_))) {
    if (OB_SCHEMA_EAGAIN != ret) {
    }
  }
  return ret;
}

int ObDDLTask::refresh_task_status_and_schema()
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (!ObDDLServiceLauncher::is_ddl_service_started()) {
    ret = OB_STATE_NOT_MATCH;
    need_retry_ = false;
  } else if (OB_FAIL(refresh_status())) {
  } else if (OB_FAIL(refresh_schema_version())) {
  }
  return ret;
}

int ObDDLTask::submit_vector_index_child_drop(
    ObSchemaGetterGuard &guard, const uint64_t index_tid, const ObString &index_name,
    int64_t &task_id, const bool is_domain_index, const ObDropIndexArg &parent_arg,
    ObLocalManagementService *local_service)
{
  int ret = OB_SUCCESS;
  ObSqlString drop_index_sql;
  const ObTableSchema *index_schema = nullptr;
  const ObDatabaseSchema *database_schema = nullptr;
  const ObTableSchema *data_table_schema = nullptr;
  bool is_index_exist = false;
  if (OB_UNLIKELY(OB_INVALID_ID == index_tid || index_name.empty())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(guard.check_table_exist(index_tid, is_index_exist))) {
  } else if (!is_index_exist) {
    // nothing to do, just by pass.
    task_id = -1;
  } else if (OB_FAIL(guard.get_table_schema(index_tid, index_schema))) {
  } else if (OB_ISNULL(index_schema)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(guard.get_database_schema(index_schema->get_database_id(), database_schema))) {
  } else if (OB_FAIL(guard.get_table_schema(index_schema->get_data_table_id(), data_table_schema))) {
  } else if (OB_UNLIKELY(nullptr == database_schema || nullptr == data_table_schema)) {
    if (OB_ISNULL(data_table_schema) && parent_arg.is_hidden_) {
      task_id = -1;
      LOG_INFO("hidden data_table maybe removed when offline ddl is failed, skip drop",
        K(ret), K(index_tid), K(index_name));
    } else {
      ret = OB_ERR_UNEXPECTED;
    }
  } else if (is_domain_index && OB_FAIL(drop_index_sql.assign(parent_arg.ddl_stmt_str_))) {
  } else {
    int64_t ddl_rpc_timeout_us = 0;
    obcall::ObDropIndexArg arg;
    obcall::ObDropIndexRes res;
    arg.is_inner_            = true;
    arg.index_table_id_      = index_tid;
    arg.session_id_          = data_table_schema->get_session_id();
    arg.index_name_          = index_name;
    arg.table_name_          = data_table_schema->get_table_name();
    arg.database_name_       = database_schema->get_database_name_str();
    arg.index_action_type_   = obcall::ObIndexArg::DROP_INDEX;
    arg.ddl_stmt_str_        = drop_index_sql.string();
    arg.is_add_to_scheduler_ = true;
    arg.task_id_             = task_id_;
    arg.is_hidden_           = parent_arg.is_hidden_;
    if (OB_FAIL(ObDDLUtil::get_ddl_rpc_timeout(
            index_schema->get_all_part_num() + data_table_schema->get_all_part_num(), ddl_rpc_timeout_us))) {
      if (nullptr == local_service) {
        ret = OB_INVALID_ARGUMENT;
      }
    } else if (OB_FAIL(share::local_ddl_serial_call([&] {
          auto *service = nullptr != local_service ? local_service : share::server_service<ObLocalManagementService>();
          return service->drop_index(arg, res);
        }))) {
    } else {
      task_id = res.task_id_;
    }
    LOG_INFO("drop index", K(ret), K(index_tid), K(index_name), K(task_id),
        "data table name", data_table_schema->get_table_name_str(),
        "database name", database_schema->get_database_name_str());
  }
  return ret;
}

int ObDDLTask::delete_task_record_and_stop_retry()
{
  const int ret = ObDDLTaskRecordOperator::delete_record(*GCTX.sql_proxy_, task_id_);
  if (OB_SUCCESS == ret) {
    need_retry_ = false;
  }
  return ret;
}

void ObDDLTask::notify_parent_task_on_finish()
{
  if (parent_task_id_ > 0) {
    const ObDDLTaskID parent_task_id(parent_task_id_);
    ObSysDDLSchedulerUtil::on_ddl_task_finish(parent_task_id, get_task_key(), ret_code_, trace_id_);
  }
}

int ObDDLTask::finish_index_cleanup(const bool task_record_removed)
{
  const int ret = task_record_removed ? OB_SUCCESS : ObDDLTaskRecordOperator::delete_record(*GCTX.sql_proxy_, task_id_);
  if (OB_SUCCESS == ret) {
    need_retry_ = false;
    notify_parent_task_on_finish();
  }
  return ret;
}

int ObDDLTask::remove_task_record()
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(GCTX.sql_proxy_)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ObDDLTaskRecordOperator::delete_record(*GCTX.sql_proxy_,
                                                            task_id_))) {
  }
  return ret;
}

// Notice that,
// to solve rows affected by drop database, `affected_rows` is introduced,
// to solve forward user error msg for ddl_retry_task, `forward_user_message` is introduced.
int ObDDLTask::report_error_code(const ObString &forward_user_message, const int64_t affected_rows)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else {
    ObDDLErrorMessageTableOperator::ObBuildDDLErrorMessage error_message;
    error_message.affected_rows_ = affected_rows;
    const bool is_ddl_retry_task = is_drop_schema_block_concurrent_trans(task_type_);
    if (OB_SUCCESS != ret_code_) {
      if (OB_ISNULL(GCTX.sql_proxy_)) {
        ret = OB_INVALID_ARGUMENT;
      } else if (OB_FAIL(ObDDLErrorMessageTableOperator::load_ddl_user_error(task_id_, object_id_,
              *GCTX.sql_proxy_, error_message))) {
        if (OB_ITER_END == ret) {     // no local build error message found, use ret_code_
          ret = OB_SUCCESS;
          const char *ddl_type_str = nullptr;
          const char *str_user_error = ob_errpkt_str_user_error(ret_code_);
          const char *str_error = ob_errpkt_strerror(ret_code_);
          const int64_t buf_size = is_ddl_retry_task ? forward_user_message.length() + 1 : OB_MAX_ERROR_MSG_LEN;
          error_message.ret_code_ = ret_code_;
          error_message.ddl_type_ = task_type_;
          if (OB_FAIL(get_ddl_type_str(task_type_, ddl_type_str))) {
          } else if (OB_FAIL(databuff_printf(error_message.dba_message_, OB_MAX_ERROR_MSG_LEN, "ddl_type:%s", ddl_type_str))) {
          } else if (OB_FAIL(error_message.prepare_user_message_buf(buf_size))) {
          } else if (is_ddl_retry_task) {
            // databuff_printf will ignore characters after '\0', thus use memcpy here.
            MEMCPY(error_message.user_message_, forward_user_message.ptr(), forward_user_message.length());
          } else if (OB_FAIL(databuff_printf(error_message.user_message_, buf_size, "%s", str_error))) {
          }
        }
      }
    } else {
      const int64_t buf_size = is_ddl_retry_task ? forward_user_message.length() + 1: OB_MAX_ERROR_MSG_LEN;
      error_message.ret_code_ = ret_code_;
      error_message.ddl_type_ = task_type_;
      if (OB_FAIL(databuff_printf(error_message.dba_message_, OB_MAX_ERROR_MSG_LEN, "%s", "Successful ddl"))) {
      } else if (OB_FAIL(error_message.prepare_user_message_buf(buf_size))) {
      } else if (is_ddl_retry_task) {
        MEMCPY(error_message.user_message_, forward_user_message.ptr(), forward_user_message.length());
      } else if (OB_FAIL(databuff_printf(error_message.user_message_, buf_size, "%s", "Successful ddl"))) {
      }
    }

    if (OB_SUCC(ret)) {
      if (OB_FAIL(ObDDLErrorMessageTableOperator::report_ddl_error_message(error_message, trace_id_, task_id_, parent_task_id_,
          target_object_id_, schema_version_, -1/*object id*/, GCTX.self_addr(), *GCTX.sql_proxy_))) {
      }
    }
  }
  return ret;
}

int ObDDLTask::check_ddl_task_is_cancel(const TraceId &trace_id, bool &is_cancel)
{
  int ret = OB_SUCCESS;
  if (get_is_abort()) {
    is_cancel = true;
  } else if (trace_id.is_invalid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(SYS_TASK_STATUS_MGR.is_task_cancel(trace_id, is_cancel))) {
  } 
  if (OB_SUCC(ret) && is_cancel) {
    if (!is_ddl_task_can_be_cancelled()) {
      is_cancel = false;
      LOG_INFO("ddl task can not be cancelled", K(task_type_), K(task_id_));
    }
  }
  return ret;
}

// wait trans end, but not hold snapshot.
int ObDDLTask::wait_trans_end(
    ObDDLWaitTransEndCtx &wait_trans_ctx,
    const ObDDLTaskStatus next_task_status)
{
  int ret = OB_SUCCESS;
  int tmp_ret = OB_SUCCESS;
  int64_t tmp_snapshot_version = 0;;
  ObSchemaGetterGuard schema_guard;
  const ObTableSchema *data_table_schema = nullptr;
  ObDDLTaskStatus new_status = PREPARE;
  ObMultiVersionSchemaService &schema_service = ObMultiVersionSchemaService::get_instance();
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(schema_service.get_runtime_schema_guard(schema_guard))) {
  } else if (OB_FAIL(schema_guard.get_table_schema( object_id_, data_table_schema))) {
  } else if (OB_ISNULL(data_table_schema)) {
    ret = OB_TABLE_NOT_EXIST;
  }

  if (OB_SUCC(ret) && new_status != next_task_status && !wait_trans_ctx.is_inited()) {
    if (OB_FAIL(wait_trans_ctx.init(task_id_, task_status_, object_id_,
      ObDDLWaitTransEndCtx::WAIT_SCHEMA_TRANS, data_table_schema->get_schema_version()))) {
    }
  }
  // try wait transaction end
  if (OB_SUCC(ret) && new_status != next_task_status && tmp_snapshot_version <= 0) {
    bool is_trans_end = false;
    if (OB_FAIL(wait_trans_ctx.try_wait(is_trans_end, tmp_snapshot_version, true /*need_wait_trans_end */))) {
      if (OB_EAGAIN != ret) {
      } else {
        ret = OB_SUCCESS;
      }
    }
  }
  DEBUG_SYNC(DDL_REDEFINITION_WAIT_TRANS_END);
  if (OB_SUCC(ret) && new_status != next_task_status && tmp_snapshot_version > 0) {
    new_status = next_task_status;
    wait_trans_ctx.reset();
  }

  // overwrite ret
  if (new_status == next_task_status || OB_FAIL(ret)) {
    if (OB_FAIL(switch_status(new_status, true, ret))) {
    }
  }
  return ret;
}

// For idempotence, release snapshot version and update snapshot_version 0 
// in ALL_DDL_TASK_STATUS should be done in single trans.
int ObDDLTask::batch_release_snapshot(
      const int64_t snapshot_version, 
      const common::ObIArray<common::ObTabletID> &tablet_ids)
{
  int ret = OB_SUCCESS;
  bool need_commit = false;
  ObMySQLTransaction trans;
  SCN snapshot_scn;
  ObTimeoutCtx timeout_ctx;
  int64_t timeout = 0;
  if (OB_ISNULL(GCTX.sql_proxy_)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(snapshot_scn.convert_for_tx(snapshot_version))) {
  } else if (OB_FAIL(ObDDLUtil::get_ddl_tx_timeout(tablet_ids.count(), timeout))) {
  } else if (OB_FAIL(timeout_ctx.set_trx_timeout_us(timeout))) {
  } else if (OB_FAIL(timeout_ctx.set_timeout(timeout))) {
  } else if (OB_FAIL(trans.start(GCTX.sql_proxy_))) {
  } else if (OB_ISNULL(::oceanbase::share::server_service<::oceanbase::rootserver::ObLocalManagementService>())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(!::oceanbase::share::server_service<::oceanbase::rootserver::ObLocalManagementService>()->get_ddl_service().is_inited())) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(::oceanbase::share::server_service<::oceanbase::rootserver::ObLocalManagementService>()->get_ddl_service().get_snapshot_mgr().batch_release_snapshot_in_trans(
          trans, SNAPSHOT_FOR_DDL, schema_version_, snapshot_scn, tablet_ids))) {
  } else if (OB_FAIL(ObDDLTaskRecordOperator::update_snapshot_version(trans,
                                                                      task_id_,
                                                                      0 /* snapshot_version */))) {
  } else {
    need_commit = true;
  }
  int tmp_ret = trans.end(need_commit);
  if (OB_SUCCESS != tmp_ret) {
  }
  ret = OB_SUCC(ret) ? tmp_ret : ret;
  if (OB_SUCC(ret)) {
    snapshot_version_ = 0;
  }
  return ret;
}

int ObDDLTask::collect_longops_stat(ObLongopsValue &value)
{
  // do nothing
  int ret = OB_SUCCESS;
  return ret;
};

int ObDDLTask::copy_longops_stat(ObLongopsValue &value)
{
  int ret = OB_SUCCESS;
  value.trace_id_ = trace_id_;
  
  
  value.start_time_ = gmt_create_;
  value.finish_time_ = stat_info_.finish_time_;
  value.elapsed_seconds_ = (ObTimeUtility::current_time() - value.start_time_);
  value.time_remaining_ = stat_info_.time_remaining_;
  value.last_update_time_ = ObTimeUtility::current_time();
  MEMCPY(value.op_name_, stat_info_.op_name_, common::MAX_LONG_OPS_NAME_LENGTH);
  value.op_name_[common::MAX_LONG_OPS_NAME_LENGTH - 1] = '\0';
  MEMCPY(value.target_, stat_info_.target_, common::MAX_LONG_OPS_TARGET_LENGTH);
  value.target_[common::MAX_LONG_OPS_TARGET_LENGTH - 1] = '\0';
  MEMCPY(value.message_, stat_info_.message_, common::MAX_LONG_OPS_MESSAGE_LENGTH);
  value.message_[common::MAX_LONG_OPS_MESSAGE_LENGTH - 1] = '\0';
  return ret;
}

int64_t ObDDLTask::get_execution_id() const
{
  TCRLockGuard guard(lock_);
  return execution_id_;
}

// calculate task execution id or tablet execution id
// @param execution_id: task execution id or tablet execution id
// @param next_execution_id: next task execution id or next tablet execution id
int ObDDLTask::calc_next_execution_id(int64_t execution_id, const bool ddl_can_retry, int64_t &next_execution_id)
{
  int ret = OB_SUCCESS;
  if (ObDDLUtil::use_idempotent_mode()) {
    if (1 == execution_id && !ddl_can_retry) {
      ret = OB_TASK_EXPIRED;
    } else {
      if (-1 == execution_id) {
        execution_id = 0;
      }
      next_execution_id = execution_id + 1;
    }
  } else {
    if (-1 == execution_id) {
      execution_id = 0;
    }
    next_execution_id = execution_id + 1;
  }
  return ret;
}

int ObDDLTask::push_task_execution_id(const int64_t task_id, const ObDDLType ddl_type, const bool ddl_can_retry, int64_t &new_task_execution_id)
{
  int ret = OB_SUCCESS;
  new_task_execution_id = DEFAULT_EXECUTION_ID;
  ObMySQLTransaction trans;
  int64_t task_status = 0;
  int64_t task_execution_id = 0;
  int64_t ret_code = OB_SUCCESS;
  int64_t unused_snapshot_ver = OB_INVALID_VERSION;
  if (OB_ISNULL(GCTX.sql_proxy_)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(trans.start(GCTX.sql_proxy_))) {
  } else {
    if (OB_FAIL(ObDDLTaskRecordOperator::select_for_update(trans, task_id, task_status, task_execution_id, ret_code, unused_snapshot_ver))) {
    } else {
      if (OB_FAIL(calc_next_execution_id(task_execution_id, ddl_can_retry, new_task_execution_id))) {
      } else if (OB_FAIL(ObDDLTaskRecordOperator::update_execution_id(trans, task_id, new_task_execution_id))) {
      }
    }

    LOG_INFO("push execution id", K(ret), K(task_id), K(ddl_type), K(task_status), K(task_execution_id), K(ret_code), K(new_task_execution_id));
    bool commit = (OB_SUCCESS == ret);
    int tmp_ret = trans.end(commit);
    if (OB_SUCCESS != tmp_ret) {
      LOG_WARN("fail to end trans", K(tmp_ret));
      ret = (OB_SUCCESS == ret) ? tmp_ret : ret;
    }
  }
  return ret;
}

// The length of [min_dt, max_dt] controls the execution rate of ddl tasks.
void ObDDLTask::calc_next_schedule_ts(const int ret_code, const int64_t total_task_cnt)
{
  int ret = OB_SUCCESS;
  int64_t ddl_rpc_timeout = ObDDLUtil::get_default_ddl_rpc_timeout();
  if (OB_TIMEOUT == ret_code) {
    const int64_t SEC = 1000000;
    const int64_t max_delay = std::min(total_task_cnt * ddl_rpc_timeout * 10, static_cast<int64_t>(600 * 1000 * 1000)/*10 min*/);
    delay_schedule_time_ = std::min(delay_schedule_time_ * 6/5 + SEC/10, max_delay);
    const int64_t max_dt = delay_schedule_time_;
    const int64_t min_dt = max_dt / 2;
    next_schedule_ts_ = ObTimeUtility::current_time() + ObRandom::rand(min_dt, max_dt);
  } else {
    // if delay_schedule_time_ is set 0, means that the task need schedule immediately.
    // that usually happens when task status changed, after that, recover the default delay to awoid spin
    next_schedule_ts_ = max(next_schedule_ts_, ObTimeUtility::current_time() + delay_schedule_time_);
    delay_schedule_time_ = DEFAULT_TASK_IDLE_TIME_US;
  }
  return;
}

// check if the current local build task should be scheduled again.
bool ObDDLTask::is_local_build_need_retry(
    const int ret_code)
{
  int ret = OB_SUCCESS;
  bool need_retry = true;
  ObSchemaGetterGuard schema_guard;
  if (ObIDDLTask::in_ddl_retry_white_list(ret_code) 
    || OB_REPLICA_NOT_READABLE == ret_code
    || OB_ERR_INSUFFICIENT_PX_WORKER == ret_code) {
    // need retry.
  } else if (OB_TABLE_NOT_EXIST == ret_code) {
    // Sometimes, the tablet leader has not refreshed the latest schema.
    // Thus, check whether the table really does not exist.
    const ObTableSchema *table_schema = nullptr;
    if (OB_FAIL(ObMultiVersionSchemaService::get_instance().get_runtime_schema_guard(schema_guard))) {
    } else if (OB_FAIL(ObDDLUtil::check_table_exist(object_id_, schema_guard))) {
    } else if (OB_FAIL(schema_guard.get_table_schema( object_id_, table_schema))) {
    } else if (OB_ISNULL(table_schema)) {
      ret = OB_TABLE_NOT_EXIST;
      LOG_INFO("table schema not exist", K(ret), K(object_id_));
    } else {
      if (ObDDLType::DDL_CHECK_CONSTRAINT == task_type_ || ObDDLType::DDL_ADD_NOT_NULL_COLUMN == task_type_) {
        // need retry.
      } else if (ObDDLType::DDL_FOREIGN_KEY_CONSTRAINT == task_type_) {
        // check whether the parent/child table does not exist. 
        bool found = false;
        const ObIArray<ObForeignKeyInfo> &fk_infos = table_schema->get_foreign_key_infos();
        for (int64_t i = 0; OB_SUCC(ret) && !found && i < fk_infos.count(); ++i) {
          if (target_object_id_ != fk_infos.at(i).foreign_key_id_) {
          } else {
            found = true;
            if (OB_FAIL(ObDDLUtil::check_table_exist(fk_infos.at(i).parent_table_id_, schema_guard))) {
            } else if (OB_FAIL(ObDDLUtil::check_table_exist(fk_infos.at(i).child_table_id_, schema_guard))) {
            }
          }
        }
      } else if (OB_FAIL(ObDDLUtil::check_table_exist(target_object_id_, schema_guard))) {
      }
    }
  } else {
    // ret_code is not in some predefined error code list.
    need_retry = is_error_need_retry(ret_code);
  }
  need_retry = OB_TABLE_NOT_EXIST == ret ? false : need_retry;
  return need_retry;
}

void ObDDLTask::check_ddl_task_execute_too_long()
{
  int ret = OB_SUCCESS;
  const int64_t execute_time = ObTimeUtility::current_time() - start_time_;
  if (execute_time > TASK_EXECUTE_TIME_THRESHOLD) {
    if (REACH_TIME_INTERVAL(3600LL * 1000 * 1000L)) {
      ret = OB_DDL_TASK_EXECUTE_TOO_MUCH_TIME;
      LOG_DBA_ERROR(OB_DDL_TASK_EXECUTE_TOO_MUCH_TIME, "msg","ddl task executes too much time", K(ret), K(task_id_), K(execute_time));
    }
  }
}


/******************           ObDDLWaitTransEndCtx         *************/

ObDDLWaitTransEndCtx::ObDDLWaitTransEndCtx()
{
  reset();
}

ObDDLWaitTransEndCtx::~ObDDLWaitTransEndCtx()
{

}

int ObDDLWaitTransEndCtx::init(
    const int64_t ddl_task_id,
    const share::ObDDLTaskStatus ddl_task_status,
    const uint64_t table_id,
    const WaitTransType wait_trans_type,
    const int64_t wait_version)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(is_inited_)) {
    ret = OB_INIT_TWICE;
  } else if (OB_UNLIKELY(ddl_task_id <= 0
        || table_id <= 0
        || !is_wait_trans_type_valid(wait_trans_type)
        || wait_version <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FALSE_IT(tablet_ids_.reset())) {
  } else if (OB_FAIL(ObDDLUtil::get_tablets(*GCTX.schema_service_, table_id, tablet_ids_))) {
  } else if (OB_UNLIKELY(tablet_ids_.count() <= 0)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < tablet_ids_.count(); ++i) {
      if (OB_FAIL(snapshot_array_.push_back(0))) {
      }
    }
    if (OB_SUCC(ret)) {
      ddl_task_id_ = ddl_task_id;
      table_id_ = table_id;
      wait_type_ = wait_trans_type;
      wait_version_ = wait_version;
      is_trans_end_ = false;
      ddl_task_status_ = ddl_task_status;
      is_write_defensive_done_ = false;
      is_inited_ = true;
    }
  }
  return ret;
}

int ObDDLWaitTransEndCtx::init(
    const int64_t ddl_task_id,
    const share::ObDDLTaskStatus ddl_task_status,
    const uint64_t table_id,
    const ObIArray<ObTabletID> &tablet_ids,
    const WaitTransType wait_trans_type,
    const int64_t wait_version)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(is_inited_)) {
    ret = OB_INIT_TWICE;
  } else if (OB_UNLIKELY(ddl_task_id <= 0
        || table_id <= 0
        || tablet_ids.count() <= 0
        || !is_wait_trans_type_valid(wait_trans_type)
        || wait_version <= 0)) {
  } else if (OB_FAIL(tablet_ids_.assign(tablet_ids))) {
  } else if (OB_FAIL(snapshot_array_.prepare_allocate(tablet_ids_.count()))) {
  } else {
    ddl_task_id_ = ddl_task_id;
    table_id_ = table_id;
    wait_type_ = wait_trans_type;
    wait_version_ = wait_version;
    is_trans_end_ = false;
    ddl_task_status_ = ddl_task_status;
    is_write_defensive_done_ = false;
    is_inited_ = true;
  }
  return ret;
}

void ObDDLWaitTransEndCtx::reset()
{
  is_inited_ = false;
  table_id_ = 0;
  is_trans_end_ = false;
  wait_type_ = WaitTransType::MIN_WAIT_TYPE;
  wait_version_ = 0;
  tablet_ids_.reset();
  snapshot_array_.reset();
  ddl_task_id_ = 0;
  ddl_task_status_ = ObDDLTaskStatus::PREPARE;
  is_write_defensive_done_ = false;
}

struct SendItem final
{
public:
  TO_STRING_KV(K_(tablet_id), KP_(other_info));
public:
  ObTabletID tablet_id_;
  void *other_info_;
};

int build_send_items(const ObIArray<ObTabletID> &tablet_ids, ObArray<SendItem> &send_items)
{
  int ret = OB_SUCCESS;
  send_items.reuse();
  if (OB_FAIL(send_items.reserve(tablet_ids.count()))) {
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < tablet_ids.count(); ++i) {
    SendItem item;
    item.tablet_id_ = tablet_ids.at(i);
    if (OB_FAIL(send_items.push_back(item))) {
    }
  }
  return ret;
}

template<typename Arg, typename Res, typename Fn>
int check_trans_end(const ObArray<SendItem> &send_array,
                    Arg &arg,
                    Fn &&fn, // int(const Arg&, Res&) — direct handler
                    ObIArray<int> &ret_array,
                    ObIArray<int64_t> &snapshot_array,
                    transaction::ObTransID &pending_tx_id)
{
  int ret = OB_SUCCESS;
  ret_array.reuse();
  snapshot_array.reuse();
  hash::ObHashMap<obcall::ObTabletPair, obcall::ObCheckTransElapsedResult> result_map;
  pending_tx_id.reset();
  if (OB_UNLIKELY(send_array.empty())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(result_map.create(send_array.count(), "check_trans_map"))) {
  } else {
    // seekdb: all tablets are local, call handler directly in one batch.
    arg.tablets_.reuse();
    for (int64_t i = 0; OB_SUCC(ret) && i < send_array.count(); ++i) {
      const SendItem &send_item = send_array.at(i);
      ObTabletPair tablet_pair;
      tablet_pair.tablet_id_ = send_item.tablet_id_;
      if (OB_FAIL(arg.tablets_.push_back(tablet_pair))) {
      }
    }
    if (OB_SUCC(ret) && arg.tablets_.count() > 0) {
      Res result;
      int call_ret = fn(arg, result);
      if (OB_SUCCESS == call_ret) {
        if (OB_UNLIKELY(arg.tablets_.count() != result.results_.count())) {
          ret = OB_ERR_UNEXPECTED;
          LOG_WARN("result count mismatch", K(ret), K(arg.tablets_.count()), K(result.results_.count()));
        } else {
          for (int64_t j = 0; OB_SUCC(ret) && j < result.results_.count(); ++j) {
            const ObTabletPair &send_item = arg.tablets_.at(j);
            const ObCheckTransElapsedResult &result_item = result.results_.at(j);
            if (OB_FAIL(result_map.set_refactored(send_item, result_item))) {
            }
          }
        }
      } else {
        // Fill all results with error code.
        ObCheckTransElapsedResult error_item;
        error_item.ret_code_ = call_ret;
        for (int64_t j = 0; j < arg.tablets_.count(); ++j) {
          result_map.set_refactored(arg.tablets_.at(j), error_item);
        }
      }
    }
    if (OB_SUCC(ret)) {
      if (OB_FAIL(ret_array.reserve(send_array.count()))) {
      } else if (OB_FAIL(snapshot_array.reserve(send_array.count()))) {
      }
      for (int64_t i = 0; OB_SUCC(ret) && i < send_array.count(); ++i) {
      const SendItem &send_item = send_array.at(i);
      ObTabletPair tablet_pair;
      tablet_pair.tablet_id_ = send_item.tablet_id_;
      ObCheckTransElapsedResult result_item;
      if (OB_FAIL(result_map.get_refactored(tablet_pair, result_item))) {
        } else if (OB_FAIL(ret_array.push_back(result_item.ret_code_))) {
        } else if (OB_FAIL(snapshot_array.push_back(result_item.snapshot_))) {
        } else if (result_item.pending_tx_id_.is_valid() && !pending_tx_id.is_valid()) {
          pending_tx_id = result_item.pending_tx_id_;
        }
      }
    }
  }
  return ret;
}

int ObDDLWaitTransEndCtx::check_schema_trans_end(
    const int64_t schema_version,
    const common::ObIArray<common::ObTabletID> &tablet_ids,
    common::ObIArray<int> &ret_array,
    common::ObIArray<int64_t> &snapshot_array,
    const bool need_wait_trans_end,
    const bool need_write_defensive)
{
  int ret = OB_SUCCESS;
  ret_array.reset();
  snapshot_array.reset();
  ObArray<SendItem> send_array;
  if (OB_UNLIKELY(schema_version <= 0 || tablet_ids.count() <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(build_send_items(tablet_ids, send_array))) {
  } else if (need_write_defensive && !is_write_defensive_done_) {
    if (OB_FAIL(do_write_defensive(ddl_task_id_, ddl_task_status_, tablet_ids, schema_version))) {
    } else {
      is_write_defensive_done_ = true;
    }
  }
  if (OB_SUCC(ret)) {
    obcall::ObCheckSchemaVersionElapsedArg arg;
    
    
    arg.schema_version_ = schema_version;
    arg.need_wait_trans_end_ = need_wait_trans_end;
    arg.ddl_task_id_ = ddl_task_id_;
    auto schema_fn = [](const obcall::ObCheckSchemaVersionElapsedArg &a,
                        obcall::ObCheckSchemaVersionElapsedResult &r) -> int {
      return rootserver_local_runtime()->check_schema_version_elapsed(a, r);
    };
    if (OB_FAIL((check_trans_end<obcall::ObCheckSchemaVersionElapsedArg,
                    obcall::ObCheckSchemaVersionElapsedResult>(
                    send_array, arg, schema_fn, ret_array, snapshot_array, pending_tx_id_)))) {
    }
  }
  return ret;
}

int ObDDLWaitTransEndCtx::do_write_defensive(const int64_t ddl_task_id,
    const ObDDLTaskStatus ddl_task_status,
    const ObIArray<ObTabletID> &tablet_ids,
    const int64_t schema_version)
{
  int ret = OB_SUCCESS;
  rootserver::ObLocalManagementService *local_management_service = ::oceanbase::share::server_service<::oceanbase::rootserver::ObLocalManagementService>();
  ObMySQLTransaction trans;
  int64_t timeout_us = 0;
  int64_t cur_task_status = 0;
  int64_t execution_id = 0;
  int64_t ret_code = OB_SUCCESS;
  int64_t snapshot_version = OB_INVALID_VERSION;
  if (OB_ISNULL(local_management_service)) {
    ret = OB_ERR_SYS;
  } else if (OB_FAIL(ObDDLUtil::get_ddl_rpc_timeout(tablet_ids.count(), timeout_us))) {
  } else if (OB_ISNULL(GCTX.sql_proxy_)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(trans.start(GCTX.sql_proxy_))) {
  } else if (OB_FAIL(ObDDLTaskRecordOperator::select_for_update(trans, ddl_task_id, cur_task_status, execution_id, ret_code, snapshot_version))) {
  } else if (OB_UNLIKELY(ddl_task_status != static_cast<share::ObDDLTaskStatus>(cur_task_status))) {
    ret = OB_STATE_NOT_MATCH;
  } else if (OB_FAIL(storage::ObTabletBindingMdsHelper::modify_tablet_binding_for_write_defensive(tablet_ids, schema_version, ObTimeUtility::current_time() + timeout_us, trans))) {
  }
  if (trans.is_started()) {
    int temp_ret = OB_SUCCESS;
    if (OB_SUCCESS != (temp_ret = trans.end(OB_SUCC(ret)))) {
      LOG_ERROR_RET(temp_ret, "trans end failed", "is_commit", OB_SUCCESS == ret, K(temp_ret));
      ret = (OB_SUCC(ret)) ? temp_ret : ret;
    }
  }
  return ret;
}

int ObDDLWaitTransEndCtx::check_sstable_trans_end(const int64_t sstable_exist_ts,
    const common::ObIArray<common::ObTabletID> &tablet_ids,
    common::ObIArray<int> &ret_array,
    common::ObIArray<int64_t> &snapshot_array)
{
  int ret = OB_SUCCESS;
  ret_array.reset();
  snapshot_array.reset();
  ObArray<SendItem> send_array;
  if (OB_UNLIKELY(sstable_exist_ts <= 0 || tablet_ids.count() <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(build_send_items(tablet_ids, send_array))) {
  } else {
    obcall::ObCheckModifyTimeElapsedArg arg;
    
    
    arg.sstable_exist_ts_ = sstable_exist_ts;
    arg.ddl_task_id_ = ddl_task_id_;
    auto modify_fn = [](const obcall::ObCheckModifyTimeElapsedArg &a,
                        obcall::ObCheckModifyTimeElapsedResult &r) -> int {
      return rootserver_local_runtime()->check_modify_time_elapsed(a, r);
    };
    if (OB_FAIL((check_trans_end<obcall::ObCheckModifyTimeElapsedArg,
                    obcall::ObCheckModifyTimeElapsedResult>(
                    send_array, arg, modify_fn, ret_array, snapshot_array, pending_tx_id_)))) {
    }
  }
  return ret;
}

int ObDDLWaitTransEndCtx::try_wait(bool &is_trans_end, int64_t &snapshot_version, const bool need_wait_trans_end)
{
  int ret = OB_SUCCESS;
  int64_t tablet_count = 0;
  is_trans_end = false;
  snapshot_version = 0;
  if (is_inited_ && wait_type_ == WAIT_SCHEMA_TRANS && need_wait_trans_end) {
    ObArray<ObTabletID> tablets;
    ObArray<int64_t> positions;
    transaction::ObTxReadSnapshot view;
    if (!is_write_defensive_done_) {
      if (OB_FAIL(get_snapshot_check_list(tablets, positions))) {
      } else if (!tablets.empty()
                 && OB_FAIL(do_write_defensive(ddl_task_id_, ddl_task_status_, tablets, wait_version_))) {
      } else {
        // Rust publishes the floor only after all writers on these Tablets have drained.
        is_write_defensive_done_ = true;
      }
    }
    if (OB_SUCC(ret)) {
      const int64_t deadline = ObTimeUtility::current_time() + ObDDLUtil::calc_inner_sql_execute_timeout();
      if (OB_FAIL(data_plane::open_local_read(nullptr, deadline, view))) {
      } else {
        snapshot_version = view.version().get_val_for_tx();
        is_trans_end = is_trans_end_ = true;
      }
    }
    return ret;
  }
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (is_trans_end_) {
    // do nothing
  } else {
    ObArray<common::ObTabletID> need_check_tablets;
    ObArray<int64_t> tablet_pos_indexes;
    if (OB_FAIL(get_snapshot_check_list(need_check_tablets, tablet_pos_indexes))) {
    } else if (need_check_tablets.empty()) {
      is_trans_end_ = true;
    } else {
      const int64_t check_count = need_check_tablets.count();
      ObArray<int> ret_codes;
      ObArray<int64_t> tmp_snapshots;
      int64_t retry_ret_count = 0;
      int64_t succ_count = 0;
      switch (wait_type_) {
        case WaitTransType::WAIT_SCHEMA_TRANS: {
          if (OB_FAIL(check_schema_trans_end(
              wait_version_, need_check_tablets, ret_codes, tmp_snapshots,
              need_wait_trans_end, true/*need_write_defensive*/))) {
          }
          break;
        }
        case WaitTransType::WAIT_SCHEMA_TRANS_WITHOUT_WRITE_DEFENSIVE: {
          if (OB_FAIL(check_schema_trans_end(
              wait_version_, need_check_tablets, ret_codes, tmp_snapshots,
              need_wait_trans_end, false/*need_write_defensive*/))) {
          }
          break;
        }
        case WaitTransType::WAIT_SSTABLE_TRANS: {
          if (OB_FAIL(check_sstable_trans_end(wait_version_, need_check_tablets,
              ret_codes, tmp_snapshots))) {
          }
          break;
        }
        default: {
          ret = OB_NOT_SUPPORTED;
          break;
        }
      }
      if (OB_FAIL(ret)) {
      } else if (ret_codes.count() != check_count || tmp_snapshots.count() != check_count) {
        ret = OB_ERR_UNEXPECTED;
        LOG_WARN("check count not match", K(ret),
            K(check_count), K(ret_codes.count()), K(tmp_snapshots.count()));
      } else {
        tablet_count = check_count;
        for (int64_t i = 0; OB_SUCC(ret) && i < check_count; ++i) {
          if (OB_SUCCESS == ret_codes.at(i) && tmp_snapshots.at(i) > 0) {
            snapshot_array_.at(tablet_pos_indexes.at(i)) = tmp_snapshots.at(i);
            ++succ_count;
          } else if (ObIDDLTask::in_ddl_retry_white_list(ret_codes.at(i))) {
            retry_ret_count += 1;
          } else if (OB_SUCCESS != ret_codes.at(i)) {
            ret = ret_codes.at(i);
          }
        }
        if (OB_SUCC(ret) && check_count == succ_count) {
          is_trans_end_ = true;
        }
      }
      if (OB_FAIL(ret)) {
      } else if (!need_wait_trans_end && !is_trans_end_) {
        // No need to wait trans end at the phase of obtain_snapshot,
        // and meanwhile the snapshot version can be obtained is sured.
        if (check_count == (succ_count + retry_ret_count)) {
          ret = OB_EAGAIN;
        } else {
          ret = OB_ERR_UNEXPECTED;
        }
      }
    }
  }
  if (OB_SUCC(ret) && is_trans_end_) {
    if (OB_FAIL(get_snapshot(snapshot_version))) {
    } else {
      is_trans_end = is_trans_end_;
    }
  }
  MANAGEMENT_EVENT_ADD("ddl scheduler", "ddl wait trans end ctx try_wait",
      "ret", ret,
      "trace_id", *ObCurTraceId::get_trace_id(),
      "wait_type", wait_type_,
      "tablet_count", tablet_count,
      "snapshot_version", snapshot_version,
      "info", is_trans_end_);
  LOG_INFO("ddl wait trans end ctx try_wait", K(ret), "ddl_event_info", ObDDLEventInfo(GCTX.self_addr()), K(wait_type_));
  return ret;
}

int ObDDLWaitTransEndCtx::get_snapshot(int64_t &snapshot_version)
{
  int ret = OB_SUCCESS;
  snapshot_version = 0;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (!is_trans_end_) {
    ret = OB_STATE_NOT_MATCH;
  } else {
    int64_t max_snapshot = 0;
    for (int64_t i = 0; OB_SUCC(ret) && i < snapshot_array_.count(); ++i) {
      int64_t cur_snapshot = snapshot_array_.at(i);
      if (0 >= cur_snapshot) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        max_snapshot = max(max_snapshot, cur_snapshot);
      }
    }
    if (OB_SUCC(ret)) {
      if (OB_FAIL(ObDDLTaskUtil::calc_snapshot_with_gts(
              snapshot_version, ddl_task_id_, max_snapshot, INDEX_SNAPSHOT_VERSION_DIFF))) {
      } else if (OB_UNLIKELY(snapshot_version <= 0)) { // defensive check.
        ret = OB_ERR_UNEXPECTED;
      }
    }
  }
  return ret;
}

bool ObDDLWaitTransEndCtx::is_wait_trans_type_valid(const WaitTransType wait_trans_type)
{
  return wait_trans_type > WaitTransType::MIN_WAIT_TYPE
    && wait_trans_type < WaitTransType::MAX_WAIT_TYPE;
}

int ObDDLWaitTransEndCtx::get_snapshot_check_list(
    ObIArray<common::ObTabletID> &need_check_tablets,
    ObIArray<int64_t> &tablet_pos_indexes)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else {
    const int64_t tablet_count = tablet_ids_.count();
    for (int64_t i = 0; OB_SUCC(ret) && i < tablet_count; ++i) {
      if (0 == snapshot_array_.at(i)) {
        const ObTabletID &tablet_id = tablet_ids_.at(i);
        if (OB_FAIL(need_check_tablets.push_back(tablet_id))) {
        } else if (OB_FAIL(tablet_pos_indexes.push_back(i))) {
        }
      }
    }
  }
  return ret;
}


/***************         ObDDLWaitColumnChecksumCtx        *************/

ObDDLWaitColumnChecksumCtx::ObDDLWaitColumnChecksumCtx()
{
  reset();
}

ObDDLWaitColumnChecksumCtx::~ObDDLWaitColumnChecksumCtx()
{

}

int ObDDLWaitColumnChecksumCtx::init(
    const int64_t task_id,
    const uint64_t source_table_id,
    const uint64_t target_table_id,
    const int64_t schema_version,
    const int64_t snapshot_version,
    const int64_t execution_id,
    const int64_t timeout_us,
    const int64_t parallelism,
    const uint64_t validation_hold_id)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(is_inited_)) {
    ret = OB_INIT_TWICE;
  } else if (OB_UNLIKELY(
        task_id <= 0
        || OB_INVALID_ID == source_table_id
        || OB_INVALID_ID == target_table_id
        || source_table_id == target_table_id
        || schema_version <= 0
        || snapshot_version <= 0
        || execution_id < 0
        || timeout_us <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObArray<ObTabletID> tablet_ids;
    hash::ObHashSet<ObTabletID> tablet_set;
    PartitionColChecksumStat tmp_stat;
    const int64_t NEED_CALC_CHECKSUM_COUNT =  2;  // source table and target table
    tmp_stat.col_checksum_stat_ = CCS_INVALID;
    tmp_stat.execution_id_ = execution_id;
    tmp_stat.snapshot_ = -1;
    if (OB_FAIL(tablet_set.create(1023))) {
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < NEED_CALC_CHECKSUM_COUNT; ++i) {
      const uint64_t cur_table_id =  0 == i ? source_table_id : target_table_id;
      tablet_ids.reset();
      if (OB_UNLIKELY(cur_table_id <= 0)) {
        ret = OB_INVALID_ARGUMENT;
      } else if (OB_FAIL(ObDDLUtil::get_tablets(*GCTX.schema_service_, cur_table_id, tablet_ids))) {
      } else if (OB_UNLIKELY(tablet_ids.count() <= 0)) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        for (int64_t j = 0; OB_SUCC(ret) && j < tablet_ids.count(); ++j) {
          tmp_stat.tablet_id_ = tablet_ids.at(j);
          tmp_stat.table_id_ = cur_table_id;
          if (OB_FAIL(tablet_set.set_refactored(tmp_stat.tablet_id_, 0/*not cover exists object*/))) {
          } else if (OB_FAIL(stat_array_.push_back(tmp_stat))) {
          }
        }
      }
    }
    if (OB_SUCC(ret)) {
      source_table_id_ = source_table_id;
      target_table_id_ = target_table_id;
      schema_version_ = schema_version;
      snapshot_version_ = snapshot_version;
      execution_id_ = execution_id;
      timeout_us_ = timeout_us;
      task_id_ = task_id;
      is_inited_ = true;
      parallelism_ = parallelism;
      validation_hold_id_ = validation_hold_id;
    }
  }
  return ret;
}

void ObDDLWaitColumnChecksumCtx::reset()
{
  is_inited_ = false;
  source_table_id_ = OB_INVALID_ID;
  target_table_id_ = OB_INVALID_ID;
  schema_version_ = 0;
  snapshot_version_ = 0;
  execution_id_ = -1;
  timeout_us_ = 0;
  last_drive_ts_ = 0;
  stat_array_.reset();
  task_id_ = 0;
  parallelism_ = 0;
  validation_hold_id_ = 0;
}

int ObDDLWaitColumnChecksumCtx::try_wait(bool &is_column_checksum_ready)
{
  is_column_checksum_ready = false;
  int64_t success_count = 0;
  int64_t send_succ_count = 0;
  int ret = OB_SUCCESS;
  bool is_calc_done = false;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (!is_calc_done) {
    SpinRLockGuard guard(lock_);
    const int64_t check_count = stat_array_.count();
    for (int64_t i = 0; OB_SUCC(ret) && i < check_count; ++i) {
      const PartitionColChecksumStat &item = stat_array_.at(i);
      if (!item.is_valid()) {
        ret = OB_ERR_UNEXPECTED;
      } else if (item.snapshot_ <= 0) {
        // calc rpc not send, by pass
      } else if (CCS_FAILED == item.col_checksum_stat_) {
        is_calc_done = true;
        ret = item.ret_code_;
        LOG_ERROR("current column checksum status failed", K(ret), K(item));
      } else if (item.col_checksum_stat_ == ColChecksumStat::CCS_SUCCEED) {
        ++success_count;
      }
    }
    if (check_count == success_count) {
      is_calc_done = true;
      is_column_checksum_ready = true;
    }
  }
  if (OB_SUCC(ret) && !is_calc_done) {
    if (0 != last_drive_ts_  && last_drive_ts_ + timeout_us_ < ObTimeUtility::current_time()) {
      // wait too long, refresh to retry send rpc
      if (OB_FAIL(refresh_zombie_task())) {
      }
    }
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(send_calc_rpc(send_succ_count))) {
    } else if (send_succ_count > 0) {
      last_drive_ts_ = ObTimeUtility::current_time();
    }
  }
  if (REACH_TIME_INTERVAL(1000L * 1000L)) {
    LOG_INFO("try wait checksum", K(ret), K(stat_array_.count()), K(success_count), K(send_succ_count), "ddl_event_info", ObDDLEventInfo(GCTX.self_addr()));
    if (REACH_TIME_INTERVAL(600 * 1000L * 1000L)) { //10min
      MANAGEMENT_EVENT_ADD("ddl scheduler", "ddl wait column checksum ctx try_wait",
        "ret", ret,
        "trace_id", *ObCurTraceId::get_trace_id(),
        "success_count", success_count,
        "send_succ_count", send_succ_count,
        "check_count", stat_array_.count());
    }
  }
  return ret;
}

int ObDDLWaitColumnChecksumCtx::update_status(const common::ObTabletID &tablet_id, const int ret_code)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(!tablet_id.is_valid() || ret_code > 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    SpinWLockGuard guard(lock_);
    bool found = false;
    for (int64_t i = 0; OB_SUCC(ret) && !found && i < stat_array_.count(); ++i) {
      PartitionColChecksumStat &item = stat_array_.at(i);
      if (tablet_id == item.tablet_id_) {
        found = true;
        if (OB_SUCCESS == ret_code) {
          item.col_checksum_stat_ = ColChecksumStat::CCS_SUCCEED;
        } else if (ObIDDLTask::in_ddl_retry_white_list(ret_code)) {
          item.col_checksum_stat_ = CCS_NOT_MASTER;
        } else {
          item.ret_code_ = ret_code;
          item.retry_cnt_++;
          if (item.retry_cnt_ < ObDDLTask::MAX_ERR_TOLERANCE_CNT) {
            item.col_checksum_stat_ = CCS_NOT_MASTER;
            LOG_ERROR("column checksum calc failed, but retry", K(ret_code), K(item));
          } else {
            item.col_checksum_stat_ = CCS_FAILED;
            LOG_ERROR("column checksum calc failed", K(ret_code), K(item));
          }
        }
      }
    }
    if (!found) {
      ret = OB_ENTRY_NOT_EXIST;
      LOG_ERROR("column_checksum_stat not found", K(ret), K(tablet_id));
    } else {
      int64_t last_found_pos = -1;
      for (int64_t i = 0; i < stat_array_.count(); ++i) {
        PartitionColChecksumStat &item = stat_array_.at(i);
        if (tablet_id == item.tablet_id_) {
          if (last_found_pos < 0) {
            last_found_pos = i;
          } else {
            LOG_ERROR("duplicated tablet id for validating checksum", K(tablet_id), K(last_found_pos), K(i));
          }
        }
      }
    }
  }
  return ret;
}

int ObDDLWaitColumnChecksumCtx::refresh_zombie_task()
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < stat_array_.count(); ++i) {
      PartitionColChecksumStat &item = stat_array_.at(i);
      if (snapshot_version_ == item.snapshot_ && CCS_INVALID == item.col_checksum_stat_) {
        item.snapshot_ = -1;
      }
    }
  }
  return ret;
}

int send_batch_calc_rpc(const ObCalcColumnChecksumRequestArg &arg,
                        ObCalcColumnChecksumRequestRes &res,
                        ObIArray<SendItem> &send_array,
                        common::SpinRWLock &item_lock,
                        int64_t &send_succ_count)
{
  int ret = OB_SUCCESS;
  const int64_t tablet_count = arg.calc_items_.count();
  if (OB_FAIL(rootserver_local_runtime()->calc_column_checksum_request(arg, res))) {
  } else if (res.ret_codes_.count() != tablet_count || send_array.count() != tablet_count) {
    ret = OB_ERR_UNEXPECTED;
    LOG_WARN("return codes count not match the argument", K(ret), K(arg.calc_items_.count()),
        K(res.ret_codes_.count()), K(send_array.count()));
  } else {
    LOG_INFO("send checksum validation task", K(arg));
    SpinWLockGuard guard(item_lock);
    for (int64_t i = 0; i < tablet_count; ++i) { // ignore ret
      PartitionColChecksumStat *item = reinterpret_cast<PartitionColChecksumStat *>(send_array.at(i).other_info_);
      int ret_code = res.ret_codes_.at(i);
      if (OB_SUCCESS == ret_code) {
        item->snapshot_ = arg.snapshot_version_;
        item->col_checksum_stat_ = CCS_INVALID;
        ++send_succ_count;
      } else if (OB_EAGAIN == ret_code || OB_HASH_EXIST == ret_code) { // ignore
        LOG_INFO("send checksum rpc not success", K(ret), KPC(item));
      } else {
        ret = OB_SUCCESS == ret ? ret_code : ret; // keep first error code
        LOG_ERROR("fail to calc column checksum request", K(ret_code), K(arg), KPC(item));
      }
    }
  }
  return ret;
}

int ObDDLWaitColumnChecksumCtx::send_calc_rpc(int64_t &send_succ_count)
{
  int ret = OB_SUCCESS;
  send_succ_count = 0;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else {
    ObArray<SendItem> send_array;
    ObCalcColumnChecksumRequestArg arg;
    ObCalcColumnChecksumRequestRes res;
    arg.task_id_ = task_id_;
    arg.source_table_id_ = source_table_id_;
    arg.target_table_id_ = target_table_id_;
    arg.schema_version_ = schema_version_;
    arg.execution_id_ = execution_id_;
    arg.snapshot_version_ = snapshot_version_;
    arg.user_parallelism_ = parallelism_;
    arg.validation_hold_id_ = validation_hold_id_;
    for (int64_t i = 0; OB_SUCC(ret) && i < stat_array_.count(); ++i) {
      PartitionColChecksumStat &item = stat_array_.at(i);
      if (!item.is_valid()) {
        ret = OB_ERR_UNEXPECTED;
      } else if (item.snapshot_ <= 0 || CCS_NOT_MASTER == item.col_checksum_stat_) {
        SendItem send_item;
        send_item.tablet_id_ = item.tablet_id_;
        send_item.other_info_ = reinterpret_cast<void *>(&item);
        ObCalcColumnChecksumRequestArg::SingleItem calc_item;
        calc_item.tablet_id_ = item.tablet_id_;
        calc_item.calc_table_id_ = item.table_id_;
        if (OB_FAIL(send_array.push_back(send_item))) {
        } else if (OB_FAIL(arg.calc_items_.push_back(calc_item))) {
        }
      }
    }

    if (OB_SUCC(ret) && !arg.calc_items_.empty() &&
        OB_FAIL(send_batch_calc_rpc(arg, res, send_array, lock_, send_succ_count))) {
      LOG_WARN("calculate column checksum batch failed", K(ret));
    }
  }
  return ret;
}

/*****************          ObDDLTaskRecord             ****************/

bool ObDDLTaskRecord::is_valid() const
{
  bool is_valid = task_id_ >= 0
    && ddl_type_ != ObDDLType::DDL_INVALID
    && !trace_id_.is_invalid()
    && task_status_ >= 0
    && task_version_ > 0
    && OB_INVALID_ID != object_id_
    && OB_INVALID_ID != target_object_id_
    && schema_version_ > 0
    && execution_id_ >= -1;
  return is_valid;
}

void ObDDLTaskRecord::reset()
{
  gmt_create_ = 0;
  task_id_ = 0;
  parent_task_id_ = 0;
  ddl_type_ = ObDDLType::DDL_INVALID;
  trace_id_.reset();
  task_status_ = 0;
  
  object_id_ = OB_INVALID_ID;
  schema_version_ = 0;
  target_object_id_ = OB_INVALID_ID;
  snapshot_version_ = 0;
  message_.reset();
  task_version_ = 0;
  ret_code_ = OB_SUCCESS;
  execution_id_ = -1;  // -1 is invalid
  ddl_stmt_str_.reset();
}


/*****************          ObDDLTaskRecordOperator             ****************/
int ObDDLTaskRecordOperator::update_task_status(
    common::ObISQLClient &proxy,
    const int64_t task_id,
    const int64_t task_status)
{
  int ret = OB_SUCCESS;
  ObSqlString sql_string;
  int64_t affected_rows = 0;
  if (OB_UNLIKELY(task_id <= 0 || task_status <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(sql_string.assign_fmt(" UPDATE %s SET status = %" PRId64 " WHERE task_id = %" PRId64,
          OB_ALL_DDL_TASK_STATUS_TNAME, task_status, task_id))) {
  } else if (OB_FAIL(proxy.write(sql_string.ptr(), affected_rows))) {
  } else if (OB_UNLIKELY(affected_rows < 0)) {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

int ObDDLTaskRecordOperator::update_snapshot_version_if_not_exist(
    common::ObISQLClient &sql_client,
    const int64_t task_id,
    const int64_t new_fetched_snapshot,
    int64_t &persisted_snapshot)
{
  int ret = OB_SUCCESS;
  persisted_snapshot = 0;
  {
    SMART_VAR(ObMySQLProxy::MySQLResult, res) {
      ObSqlString sql_string;
      sqlclient::ObMySQLResult *result = nullptr;
      if (OB_UNLIKELY(task_id <= 0 || new_fetched_snapshot <= 0)) {
        ret = OB_INVALID_ARGUMENT;
      } else if (OB_FAIL(sql_string.assign_fmt("SELECT snapshot_version FROM %s WHERE task_id = %" PRId64 " FOR UPDATE",
          OB_ALL_DDL_TASK_STATUS_TNAME, task_id))) {
      } else if (OB_FAIL(sql_client.read(res, sql_string.ptr()))) {
      } else if (OB_ISNULL(result = res.get_result())) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(result->next())) {
      } else {
        EXTRACT_UINT_FIELD_MYSQL(*result, "snapshot_version", persisted_snapshot, uint64_t);
      }
    }
  }
  if (OB_SUCC(ret) && persisted_snapshot <= 0) {
    if (OB_FAIL(ObDDLTaskRecordOperator::update_snapshot_version(sql_client, task_id, new_fetched_snapshot))) {
    }
  }
  LOG_INFO("update snapshot info", K(ret), K(task_id), K(new_fetched_snapshot), K(persisted_snapshot));
  return ret;
}

int ObDDLTaskRecordOperator::update_snapshot_version(
    common::ObISQLClient &sql_client,
    const int64_t task_id,
    const int64_t new_fetched_snapshot)
{
  int ret = OB_SUCCESS;
  ObSqlString sql_string;
  int64_t affected_rows = 0;
  if (OB_UNLIKELY(task_id <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(sql_string.assign_fmt(" UPDATE %s SET snapshot_version=%" PRId64 " WHERE task_id=%" PRId64 " ",
          OB_ALL_DDL_TASK_STATUS_TNAME, new_fetched_snapshot < 0 ? 0 : new_fetched_snapshot, task_id))) {
  } else if (OB_FAIL(sql_client.write(sql_string.ptr(), affected_rows))) {
  } else if (OB_UNLIKELY(affected_rows < 0)) {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

int ObDDLTaskRecordOperator::update_ret_code(
    common::ObISQLClient &sql_client,
    const int64_t task_id,
    const int64_t ret_code)
{
  int ret = OB_SUCCESS;
  ObSqlString sql_string;
  int64_t affected_rows = 0;
  if (OB_UNLIKELY(task_id <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(sql_string.assign_fmt(" UPDATE %s SET ret_code=%" PRId64 " WHERE task_id=%" PRId64 " ",
          OB_ALL_DDL_TASK_STATUS_TNAME, ret_code, task_id))) {
  } else if (OB_FAIL(sql_client.write(sql_string.ptr(), affected_rows))) {
  } else if (OB_UNLIKELY(affected_rows < 0)) {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

int ObDDLTaskRecordOperator::update_execution_id(
    common::ObISQLClient &sql_client,
    const int64_t task_id,
    const int64_t execution_id)
{
  int ret = OB_SUCCESS;
  ObSqlString sql_string;
  int64_t affected_rows = 0;
  if (OB_UNLIKELY(task_id <= 0 || execution_id < 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(sql_string.assign_fmt(" UPDATE %s SET execution_id=%" PRId64 " WHERE task_id=%" PRId64 " ",
          OB_ALL_DDL_TASK_STATUS_TNAME, execution_id, task_id))) {
  } else if (OB_FAIL(sql_client.write(sql_string.ptr(), affected_rows))) {
  } else if (OB_UNLIKELY(affected_rows < 0)) {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

int ObDDLTaskRecordOperator::update_message(
    common::ObISQLClient &proxy,
    const int64_t task_id,
    const ObString &message)
{
  int ret = OB_SUCCESS;
  ObSqlString sql_string;
  ObSqlString message_string;
  int64_t affected_rows = 0;
  if (OB_UNLIKELY(message.empty()
        || task_id <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(to_hex_str(message, message_string))) {
  } else if (OB_FAIL(sql_string.assign_fmt(" UPDATE %s SET message=\"%.*s\" WHERE task_id=%" PRId64,
          OB_ALL_DDL_TASK_STATUS_TNAME, static_cast<int>(message_string.length()), message_string.ptr(), task_id))) {
  } else if (OB_FAIL(proxy.write(sql_string.ptr(), affected_rows))) {
  } else if (OB_UNLIKELY(affected_rows < 0)) {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}


int ObDDLTaskRecordOperator::update_status_and_message(
      common::ObISQLClient &proxy,
      const int64_t task_id,
      const int64_t task_status,
      ObString &message)
{
  int ret = OB_SUCCESS;
  ObSqlString sql_string;
  ObSqlString message_string;
  int64_t affected_rows = 0;
  if (OB_UNLIKELY(task_id <= 0 || task_status <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(to_hex_str(message, message_string))) {
  } else if (OB_FAIL(sql_string.assign_fmt(" UPDATE %s SET status = %" PRId64 ", message = \"%.*s\"  WHERE task_id = %" PRId64,
          OB_ALL_DDL_TASK_STATUS_TNAME, task_status, static_cast<int>(message_string.length()), message_string.ptr(), task_id))) {
  } else if (OB_FAIL(proxy.write(sql_string.ptr(), affected_rows))) {
  } else if (OB_UNLIKELY(affected_rows < 0)) {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

int ObDDLTaskRecordOperator::update_parent_task_message(
    const int64_t parent_task_id,
    const ObTableSchema &index_schema,
    const uint64_t target_table_id,
    const uint64_t target_task_id,  // task id maybe is OB_INVALID_ID
    ObDDLUpdateParentTaskIDType update_type,
    ObIAllocator &allocator,
    common::ObISQLClient &proxy)
{
  int ret = OB_SUCCESS;
  ObDDLTaskRecord task_record;
  if (OB_INVALID_ID == parent_task_id || OB_INVALID_ID == target_table_id) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_ISNULL(GCTX.sql_proxy_)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(get_ddl_task_record( parent_task_id, *GCTX.sql_proxy_, allocator, task_record))) {
  } else {
    if (task_record.ddl_type_ == DDL_CREATE_VEC_INDEX) {
      SMART_VAR(ObVecIndexBuildTask, task) {
        if (OB_FAIL(task.init(task_record))) {
        } else if (UPDATE_CREATE_INDEX_ID == update_type) {
          if (index_schema.is_vec_rowkey_vid_type()) {
            task.set_rowkey_vid_aux_table_id(target_table_id);
            task.set_rowkey_vid_task_id(target_task_id);
            task.set_rowkey_vid_task_submitted(true);
          } else if (index_schema.is_vec_vid_rowkey_type()) {
            task.set_vid_rowkey_aux_table_id(target_table_id);
            task.set_vid_rowkey_task_id(target_task_id);
            task.set_vid_rowkey_task_submitted(true);
          } else if (index_schema.is_vec_delta_buffer_type()) {
            task.set_delta_buffer_table_id(target_table_id);
            task.set_delta_buffer_task_id(target_task_id);
            task.set_delta_buffer_task_submitted(true);
          } else if (index_schema.is_vec_index_id_type()) {
            task.set_index_id_table_id(target_table_id);
            task.set_index_id_task_id(target_task_id);
            task.set_index_id_task_submitted(true);
          } else if (index_schema.is_vec_index_snapshot_data_type()) {
            task.set_index_snapshot_data_table_id(target_table_id);
            task.set_index_snapshot_task_id(target_task_id);
            task.set_index_snapshot_data_task_submitted(true);
          } else if (index_schema.is_hybrid_vec_index_log_type()) {
            task.set_delta_buffer_table_id(target_table_id);
            task.set_delta_buffer_task_id(target_task_id);
            task.set_delta_buffer_task_submitted(true);
          } else if (index_schema.is_hybrid_vec_index_embedded_type()) {
            task.set_hybrid_vector_embedded_vec_table_id(target_table_id);
            task.set_hybrid_vector_embedded_vec_task_id(target_task_id);
            task.set_hybrid_vector_embedded_vec_task_submitted(true);
          }
        } else if (UPDATE_DROP_INDEX_TASK_ID == update_type) {
          task.set_drop_index_task_id(target_task_id);
          task.set_drop_index_task_submitted(true);
        }
      }
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(task.update_task_message(proxy))) {
      }
    } else if (DDL_CREATE_FTS_INDEX == task_record.ddl_type_) {
      SMART_VAR(ObFtsIndexBuildTask, task) { 
        if (OB_FAIL(task.init(task_record))) {
        } else if (UPDATE_CREATE_INDEX_ID == update_type) {
          if (index_schema.is_rowkey_doc_id()) {
            task.set_rowkey_doc_aux_table_id(target_table_id);
            task.set_rowkey_doc_aux_task_id(target_task_id);
            task.set_rowkey_doc_task_submitted(true);
          } else if (index_schema.is_doc_id_rowkey()) {
            task.set_doc_rowkey_aux_table_id(target_table_id);
            task.set_doc_rowkey_aux_task_id(target_task_id);
            task.set_doc_rowkey_task_submitted(true);
          } else if (index_schema.is_fts_index_aux()) {
            task.set_fts_index_aux_table_id(target_table_id);
            task.set_fts_index_aux_task_id(target_task_id);
            task.set_fts_index_aux_task_submitted(true);
          } else if (index_schema.is_fts_doc_word_aux()) {
            task.set_fts_doc_word_aux_table_id(target_table_id);
            task.set_fts_doc_word_aux_task_id(target_task_id);
            task.set_fts_doc_word_task_submitted(true);
          }
        } else if (UPDATE_DROP_INDEX_TASK_ID == update_type) {
          task.set_drop_index_task_id(target_task_id);
          task.set_drop_index_task_submitted(true);
        }
      }
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(task.update_task_message(proxy))) {
      }
    } else if (ObRebuildIndexTask::is_ddl_type_for_rebuild_index_task(task_record.ddl_type_)) { // rebuild vec index
      SMART_VAR(ObRebuildIndexTask, task) {
        if (OB_FAIL(task.init(task_record))) {
        } else if (UPDATE_VEC_REBUILD_CREATE_INDEX_TASK_ID == update_type) {
          task.set_new_index_id(target_table_id);
          task.set_index_build_task_id(target_task_id);
        } else if (UPDATE_VEC_REBUILD_DROP_INDEX_TASK_ID == update_type) {
          task.set_index_drop_task_id(target_task_id);
        }
      }
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(task.update_task_message(proxy))) {
      }
    } else if (DDL_CREATE_MULTIVALUE_INDEX == task_record.ddl_type_) {
      SMART_VAR(ObFtsIndexBuildTask, task) { 
        if (OB_FAIL(task.init(task_record))) {
        } else if (UPDATE_CREATE_INDEX_ID == update_type) {
          if (index_schema.is_rowkey_doc_id()) {
            task.set_rowkey_doc_aux_table_id(target_table_id);
            task.set_rowkey_doc_aux_task_id(target_task_id);
            task.set_rowkey_doc_task_submitted(true);
          } else if (index_schema.is_doc_id_rowkey()) {
            task.set_doc_rowkey_aux_table_id(target_table_id);
            task.set_doc_rowkey_aux_task_id(target_task_id);
            task.set_doc_rowkey_task_submitted(true);
          } else if (index_schema.is_multivalue_index_aux()) {
            task.set_fts_index_aux_table_id(target_table_id);
            task.set_fts_index_aux_task_id(target_task_id);
            task.set_fts_index_aux_task_submitted(true);
          }
        } else if (UPDATE_DROP_INDEX_TASK_ID == update_type) {
          task.set_drop_index_task_id(target_task_id);
          task.set_drop_index_task_submitted(true);
        } 
      }
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(task.update_task_message(proxy))) {
      }
    } else if (DDL_CREATE_VEC_SPIV_INDEX == task_record.ddl_type_) {
      SMART_VAR(ObFtsIndexBuildTask, task) { 
        if (OB_FAIL(task.init(task_record))) {
        } else if (UPDATE_CREATE_INDEX_ID == update_type) {
          if (index_schema.is_rowkey_doc_id()) {
            task.set_rowkey_doc_aux_table_id(target_table_id);
            task.set_rowkey_doc_aux_task_id(target_task_id);
            task.set_rowkey_doc_task_submitted(true);
          } else if (index_schema.is_doc_id_rowkey()) {
            task.set_doc_rowkey_aux_table_id(target_table_id);
            task.set_doc_rowkey_aux_task_id(target_task_id);
            task.set_doc_rowkey_task_submitted(true);
          } else if (index_schema.is_vec_spiv_index_aux()) {
            task.set_fts_index_aux_table_id(target_table_id);
            task.set_fts_index_aux_task_id(target_task_id);
            task.set_fts_index_aux_task_submitted(true);
          }
        } else if (UPDATE_DROP_INDEX_TASK_ID == update_type) {
          task.set_drop_index_task_id(target_task_id);
          task.set_drop_index_task_submitted(true);
        } 
      }
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(task.update_task_message(proxy))) {
      }
    } else if (task_record.ddl_type_ == DDL_CREATE_VEC_IVFFLAT_INDEX ||
               task_record.ddl_type_ == DDL_CREATE_VEC_IVFSQ8_INDEX ||
               task_record.ddl_type_ == DDL_CREATE_VEC_IVFPQ_INDEX) {
      SMART_VAR(ObVecIVFIndexBuildTask, task) {
        if (OB_FAIL(task.init(task_record))) {
        } else if (UPDATE_CREATE_INDEX_ID == update_type) {
          if (index_schema.is_vec_ivfflat_centroid_index() ||
              index_schema.is_vec_ivfsq8_centroid_index() ||
              index_schema.is_vec_ivfpq_centroid_index()) {
            task.set_centroid_table_id(target_table_id);
            task.set_centroid_table_task_id(target_task_id);
            task.set_centroid_table_task_submitted(true);
          } else if (index_schema.is_vec_ivfflat_cid_vector_index() ||
                     index_schema.is_vec_ivfsq8_cid_vector_index()) {
            task.set_cid_vector_table_id(target_table_id);
            task.set_cid_vector_table_task_id(target_task_id);
            task.set_cid_vector_table_task_submitted(true);
          } else if (index_schema.is_vec_ivfflat_rowkey_cid_index() ||
                     index_schema.is_vec_ivfsq8_rowkey_cid_index()) {
            task.set_rowkey_cid_table_id(target_table_id);
            task.set_rowkey_cid_table_task_id(target_task_id);
            task.set_rowkey_cid_table_task_submitted(true);
          } else if (index_schema.is_vec_ivfsq8_meta_index()) {
            task.set_sq_meta_table_id(target_table_id);
            task.set_sq_meta_table_task_id(target_task_id);
            task.set_sq_meta_table_task_submitted(true);
          } else if (index_schema.is_vec_ivfpq_pq_centroid_index()) {
            task.set_pq_centroid_table_id(target_table_id);
            task.set_pq_centroid_table_task_id(target_task_id);
            task.set_pq_centroid_table_task_submitted(true);
          } else if (index_schema.is_vec_ivfpq_code_index()) {
            task.set_pq_code_table_id(target_table_id);
            task.set_pq_code_table_task_id(target_task_id);
            task.set_pq_code_table_task_submitted(true);
          } else if (index_schema.is_vec_ivfpq_rowkey_cid_index()) {
            task.set_pq_rowkey_cid_table_id(target_table_id);
            task.set_pq_rowkey_cid_table_task_id(target_task_id);
            task.set_pq_rowkey_cid_table_task_submitted(true);
          }
        } else if (UPDATE_DROP_INDEX_TASK_ID == update_type) {
          task.set_drop_index_task_id(target_task_id);
          task.set_drop_index_task_submitted(true);
        }
      }
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(task.update_task_message(proxy))) {
      }
    } else if (task_record.ddl_type_ == DDL_DROP_FTS_INDEX) {
      SMART_VAR(ObDropFTSIndexTask, task) {
        if (OB_FAIL(task.init(task_record))) {
        } else if (UPDATE_DROP_INDEX_TASK_ID == update_type) {
          if (index_schema.is_fts_index_aux()) {
            task.set_drop_domain_index_task_id(target_task_id);
          } else if (index_schema.is_fts_doc_word_aux()) {
            task.set_drop_doc_word_task_id(target_task_id);
          } else if (index_schema.is_doc_id_rowkey()) {
            task.set_drop_doc_rowkey_task_id(target_task_id);
          } else if (index_schema.is_rowkey_doc_id()) {
            task.set_drop_rowkey_doc_task_id(target_task_id);
          }
        }
        if (OB_FAIL(ret)) {
        } else if (OB_FAIL(task.update_task_message(proxy))) {
        }
      }
    } else {
      // TODO: other ddl type need to be update parent task message, now skip.
    }
  }
  return ret;
}

int ObDDLTaskRecordOperator::update_ret_code_and_message(
      common::ObISQLClient &proxy,
      const int64_t task_id,
      const int ret_code,
      ObString &message)
{
  int ret = OB_SUCCESS;
  ObSqlString sql_string;
  ObSqlString message_string;
  int64_t affected_rows = 0;
  if (OB_UNLIKELY(task_id <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(to_hex_str(message, message_string))) {
  } else if (OB_FAIL(sql_string.assign_fmt(" UPDATE %s SET ret_code = %d, message = \"%.*s\"  WHERE task_id = %" PRId64,
          OB_ALL_DDL_TASK_STATUS_TNAME, ret_code, static_cast<int>(message_string.length()), message_string.ptr(), task_id))) {
  } else if (OB_FAIL(proxy.write(sql_string.ptr(), affected_rows))) {
  } else if (OB_UNLIKELY(affected_rows < 0)) {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

int ObDDLTaskRecordOperator::get_schedule_info(
    common::ObISQLClient &proxy,
    const int64_t task_id,
    ObIAllocator &allocator,
    const bool is_for_update,
    ObDDLSliceInfo &ddl_slice_info,
    bool &is_idempotence_mode)
{
  int ret = OB_SUCCESS;
  ddl_slice_info.reset();
  is_idempotence_mode = false;
  if (OB_UNLIKELY(task_id <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    // select schedule_info for update, unhex and deserialize it into persistent_slice_info
    ObString schedule_info;
    ObString message;
    ObSqlString sql_string;
    SMART_VAR(ObMySQLProxy::MySQLResult, res) {
      sqlclient::ObMySQLResult *result = NULL;
      if (is_for_update) {
        if (OB_FAIL(sql_string.assign_fmt("SELECT UNHEX(message) as message_unhex, UNHEX(schedule_info) as schedule_info_unhex FROM %s WHERE task_id = %" PRId64 " FOR UPDATE",
                OB_ALL_DDL_TASK_STATUS_TNAME, task_id))) {
        }
      } else if (OB_FAIL(sql_string.assign_fmt("SELECT UNHEX(message) as message_unhex, UNHEX(schedule_info) as schedule_info_unhex FROM %s WHERE task_id = %" PRId64,
                     OB_ALL_DDL_TASK_STATUS_TNAME, task_id))) {
      }
      if (OB_FAIL(ret)) {
      } else if (OB_UNLIKELY(!sql_string.is_valid())) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(proxy.read(res, sql_string.ptr()))) {
      } else if (OB_ISNULL(result = res.get_result())) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(result->next())) {
        if (OB_ITER_END == ret) {
          ret = OB_ENTRY_NOT_EXIST;
        } else {
        }
      } else {
        EXTRACT_VARCHAR_FIELD_MYSQL_SKIP_RET(*result, "schedule_info_unhex", schedule_info);
        EXTRACT_VARCHAR_FIELD_MYSQL_SKIP_RET(*result, "message_unhex", message);
        if (OB_SUCC(ret) && !schedule_info.empty()) {
          // deserialize persistent slice info
          int64_t pos = 0;
          ObDDLSliceInfo tmp_slice_info;
          if (OB_FAIL(tmp_slice_info.deserialize(schedule_info.ptr(), schedule_info.length(), pos))) {
          } else if (OB_FAIL(ddl_slice_info.deep_copy(tmp_slice_info, allocator))) {
          }
        }
        if (OB_SUCC(ret)) {
          SMART_VAR(rootserver::ObDDLTask, task) {
            int64_t pos = 0;
            if (OB_FAIL(task.deserialize_params_from_message(message.ptr(), message.length(), pos))) {
            } else {
              is_idempotence_mode = ObDDLUtil::use_idempotent_mode();
            }
          }
        }
      }
    }
  }
  return ret;
}

int ObDDLTaskRecordOperator::update_schedule_info(
    common::ObISQLClient &proxy,
    const int64_t task_id,
    const ObDDLSliceInfo &ddl_slice_info)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(task_id <= 0 || !ddl_slice_info.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    char *buf = nullptr;
    int64_t pos = 0;
    int64_t buf_len = ddl_slice_info.get_serialize_size();
    ObSqlString schedule_info_hex;
    ObSqlString sql_string;
    int64_t affected_rows = 0;
    ObArenaAllocator arena(ObMemAttr("ddl_slice_idem"));
    if (OB_ISNULL(buf = static_cast<char *>(arena.alloc(buf_len)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_FAIL(ddl_slice_info.serialize(buf, buf_len, pos))) {
    } else if (OB_FAIL(to_hex_str(ObString(buf_len, buf), schedule_info_hex))) {
    } else if (OB_FAIL(sql_string.assign_fmt(" UPDATE %s SET schedule_info=\"%.*s\" WHERE task_id=%" PRId64,
            OB_ALL_DDL_TASK_STATUS_TNAME, static_cast<int>(schedule_info_hex.length()), schedule_info_hex.ptr(), task_id))) {
    } else if (OB_FAIL(proxy.write(sql_string.ptr(), affected_rows))) {
    } else if (OB_UNLIKELY(affected_rows < 0)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      FLOG_INFO("set schedule info for idempotent mode", K(task_id), K(ddl_slice_info));
    }
  }
  return ret;
}

int ObDDLTaskRecordOperator::get_or_insert_schedule_info(const int64_t task_id,
    ObIAllocator &allocator,
    ObDDLSliceInfo &ddl_slice_info,
    bool &is_idempotent_mode)
{
  int ret = OB_SUCCESS;
  ObArenaAllocator arena(ObMemAttr("put_ddl_slice"));
  ObDDLSliceInfo persistent_slice_info;
  ObMySQLTransaction trans;
  is_idempotent_mode = false;

  if (OB_UNLIKELY(task_id <= 0 || !ddl_slice_info.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(trans.start(GCTX.sql_proxy_))) {
  } else if (OB_FAIL(get_schedule_info(trans, task_id, arena, true/*is_for_update*/, persistent_slice_info, is_idempotent_mode))) {
  }
  if (OB_SUCC(ret) && is_idempotent_mode) {
    // merge slice info from input params and the persistent one
    ObArenaAllocator arena(ObMemAttr("ddl_sched_info"));
    ObDDLSliceInfo copied_input_slice_info;
    ObDDLSliceInfo output_slice_info;
    ObDDLSliceInfo total_slice_info;
    if (OB_FAIL(copied_input_slice_info.deep_copy(ddl_slice_info, arena))) {
    } else if (persistent_slice_info.is_valid() && OB_FAIL(total_slice_info.assign(persistent_slice_info))) {
      LOG_WARN("assign persistent slice info failed", K(ret));
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < copied_input_slice_info.part_ranges_.count(); ++i) {
      const ObPxTabletRange &input_tablet_range = copied_input_slice_info.part_ranges_.at(i);
      bool is_found = false;
      for (int64_t j = 0; OB_SUCC(ret) && !is_found && persistent_slice_info.is_valid() && j < persistent_slice_info.part_ranges_.count(); ++j) {
        const ObPxTabletRange &persistent_tablet_range = persistent_slice_info.part_ranges_.at(j);
        if (persistent_tablet_range.tablet_id_ == input_tablet_range.tablet_id_) {
          if (OB_FAIL(output_slice_info.part_ranges_.push_back(persistent_tablet_range))) {
          } else {
            is_found = true;
          }
        }
      }
      if (OB_SUCC(ret) && !is_found) {
        if (OB_FAIL(output_slice_info.part_ranges_.push_back(input_tablet_range))) {
        } else if (OB_FAIL(total_slice_info.part_ranges_.push_back(input_tablet_range))) {
        }
      }
    }
    if (OB_SUCC(ret)) {
      if (OB_FAIL(update_schedule_info(trans, task_id, total_slice_info))) {
      } else if (OB_FAIL(ddl_slice_info.deep_copy(output_slice_info, allocator))) {
      }
    }
  }

  // end trans if need
  if (trans.is_started()) {
    int tmp_ret = OB_SUCCESS;
    bool need_commit = OB_SUCC(ret);
    if (OB_TMP_FAIL(trans.end(need_commit))) {
    }
    ret = OB_SUCC(ret) ? tmp_ret : ret;
  }
  return ret;
}

static int convert_sql_rowkey(
    const ObDatumRowkey &storage_key,
    ObIAllocator &allocator,
    sql::ObPxTabletRange::DatumKey &sql_key)
{
  int ret = OB_SUCCESS;
  sql_key.reset();
  if (OB_UNLIKELY(!storage_key.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(sql_key.reserve(storage_key.get_datum_cnt()))) {
  }
  for (int64_t j = 0; OB_SUCC(ret) && j < storage_key.get_datum_cnt(); ++j) {
    const ObStorageDatum &storage_datum = storage_key.get_datum_ptr()[j];
    if (OB_FAIL(sql_key.push_back(storage_datum))) {
    }
  }
  return ret;
}

static int convert_storage_rowkey(
    const sql::ObPxTabletRange::DatumKey &sql_key,
    ObIAllocator &allocator,
    ObDatumRowkey &storage_key)
{
  int ret = OB_SUCCESS;
  storage_key.reset();
  ObStorageDatum *tmp_datums = nullptr;
  if (OB_UNLIKELY(sql_key.empty())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_ISNULL(tmp_datums = static_cast<ObStorageDatum *>(allocator.alloc(sql_key.count() * sizeof(ObStorageDatum))))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < sql_key.count(); ++i) {
      tmp_datums[i].shallow_copy_from_datum(sql_key.at(i));
    }
  }
  if (OB_SUCC(ret)) {
    ObDatumRowkey tmp_key;
    if (OB_FAIL(tmp_key.assign(tmp_datums, sql_key.count()))) {
    } else if (OB_FAIL(tmp_key.deep_copy(storage_key, allocator))) {
    } else {
      allocator.free(tmp_datums);
    }
  }
  if (nullptr != tmp_datums) { // ignore ret
    allocator.free(tmp_datums);
  }
  return ret;
}

int ObDDLTaskRecordOperator::delete_record(common::ObMySQLProxy &proxy, const int64_t task_id)
{
  return proxy.is_inited() ? delete_record(static_cast<common::ObISQLClient &>(proxy), task_id)
                          : OB_INVALID_ARGUMENT;
}

int ObDDLTaskRecordOperator::delete_record(common::ObISQLClient &client, const int64_t task_id)
{
  int ret = OB_SUCCESS;
  ObSqlString sql_string;
  int64_t affected_rows = 0;
  if (OB_UNLIKELY(task_id <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(sql_string.assign_fmt(" DELETE FROM %s WHERE task_id=%" PRId64,
          OB_ALL_DDL_TASK_STATUS_TNAME, task_id))) {
  } else if (OB_FAIL(client.write(sql_string.ptr(), affected_rows))) {
  } else if (OB_UNLIKELY(affected_rows < 0)) {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

// check if is adding check constraint, foreign key, not null constraint
int ObDDLTaskRecordOperator::check_is_adding_constraint(
    common::ObMySQLProxy *proxy,
    common::ObIAllocator &allocator,
    const uint64_t object_id,
    bool &is_building)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(nullptr == proxy || !proxy->is_inited())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObSqlString sql_string;
    SMART_VAR(ObMySQLProxy::MySQLResult, res) {
      sqlclient::ObMySQLResult *result = NULL;
      if (OB_FAIL(sql_string.assign_fmt(GET_DDL_TASK_SQL
          " WHERE object_id = %" PRIu64 " && ddl_type IN (%d, %d, %d)", OB_ALL_DDL_TASK_STATUS_TNAME,
          object_id, DDL_CHECK_CONSTRAINT, DDL_FOREIGN_KEY_CONSTRAINT, DDL_ADD_NOT_NULL_COLUMN))) {
      } else if (OB_FAIL(proxy->read(res, sql_string.ptr()))) {
      } else if (OB_ISNULL(result = res.get_result())) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        ObDDLTaskRecord task_record;
        if (OB_SUCC(ret) && OB_SUCC(result->next())) {
          if (OB_FAIL(fill_task_record(result, allocator, task_record))) {
          } else if (!task_record.is_valid()) {
            ret = OB_ERR_UNEXPECTED;
          } else { // succeed to read at least 1 row
            is_building = true;
          }
        }
        if (OB_ITER_END == ret) {
          ret = OB_SUCCESS;
        }
      }
    }
  }
  return ret;
}

// check whether there are some long running ddl on the specified table.
int ObDDLTaskRecordOperator::check_has_long_running_ddl(
    common::ObISQLClient &client,
    const uint64_t table_id,
    const share::ObCheckExistedDDLMode check_mode,
    bool &has_long_running_ddl)
{
  int ret = OB_SUCCESS;
  has_long_running_ddl = false;
  if (OB_UNLIKELY(OB_INVALID_ID == table_id
    || ObCheckExistedDDLMode::INVALID_DDL_MODE == check_mode)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObSqlString sql_string;
    SMART_VAR(ObMySQLProxy::MySQLResult, res) {
      sqlclient::ObMySQLResult *result = nullptr;
      const ObDDLType lower_bound_type = (ObCheckExistedDDLMode::ALL_LONG_RUNNING_DDL == check_mode 
                                       || ObCheckExistedDDLMode::SIMPLE_TABLE_RUNNING_DDL == check_mode) ? 
                                          ObDDLType::DDL_INVALID : ObDDLType::DDL_DOUBLE_TABLE_OFFLINE;
      const ObDDLType upper_bound_type = (ObCheckExistedDDLMode::ALL_LONG_RUNNING_DDL == check_mode 
                                       || ObCheckExistedDDLMode::DOUBLE_TABLE_RUNNING_DDL == check_mode) ? 
                                          ObDDLType::DDL_NORMAL_TYPE : ObDDLType::DDL_DOUBLE_TABLE_OFFLINE;
      if (OB_FAIL(sql_string.assign_fmt(" SELECT * FROM %s "
          "WHERE object_id = %" PRIu64 " AND ddl_type > %d AND ddl_type < %d", OB_ALL_DDL_TASK_STATUS_TNAME,
          table_id, lower_bound_type, upper_bound_type))) {
      } else if (OB_FAIL(client.read(res, sql_string.ptr()))) {
      } else if (OB_ISNULL(result = res.get_result())) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(result->next())) {
        if (OB_ITER_END == ret) {
          ret = OB_SUCCESS;
        } else {
        }
      } else {
        has_long_running_ddl = true;
      }
    }
  }
  return ret;
}

int ObDDLTaskRecordOperator::check_has_conflict_ddl(
    common::ObMySQLProxy *proxy,
    const uint64_t table_id,
    const int64_t task_id,
    const ObDDLType ddl_type,
    bool &has_conflict_ddl)
{
  int ret = OB_SUCCESS;
  has_conflict_ddl = false;
  if (OB_UNLIKELY(nullptr == proxy || !proxy->is_inited()
    || OB_INVALID_ID == table_id)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObSqlString sql_string;
    SMART_VAR(ObMySQLProxy::MySQLResult, res) {
      sqlclient::ObMySQLResult *result = nullptr;
      if (OB_FAIL(sql_string.assign_fmt(GET_DDL_TASK_SQL
                 " WHERE object_id = %" PRIu64, OB_ALL_DDL_TASK_STATUS_TNAME, table_id))) {
      } else if (OB_FAIL(proxy->read(res, sql_string.ptr()))) {
      } else if (OB_ISNULL(result = res.get_result())) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        ObDDLTaskRecord task_record;
        ObArenaAllocator allocator("DdlTaskRec");
        while (OB_SUCC(ret) && !has_conflict_ddl && OB_SUCC(result->next())) {
          allocator.reuse();
          if (OB_FAIL(fill_task_record(result, allocator, task_record))) {
          } else if (task_record.task_id_ != task_id) {
            switch (ddl_type) {
              case ObDDLType::DDL_DROP_TABLE: {
                if (task_record.ddl_type_ == ObDDLType::DDL_DROP_INDEX
                    && task_record.target_object_id_ != task_record.object_id_) {
                  LOG_WARN("conflict with ddl", K(task_record));
                  has_conflict_ddl = true;
                }
                break;
              } 
              case ObDDLType::DDL_DOUBLE_TABLE_OFFLINE:
              case ObDDLType::DDL_MODIFY_COLUMN:
              case ObDDLType::DDL_ADD_PRIMARY_KEY:
              case ObDDLType::DDL_DROP_PRIMARY_KEY:
              case ObDDLType::DDL_ALTER_PRIMARY_KEY:
              case ObDDLType::DDL_ALTER_PARTITION_BY:
              case ObDDLType::DDL_DROP_COLUMN:
              case ObDDLType::DDL_CONVERT_TO_CHARACTER:
              case ObDDLType::DDL_ADD_COLUMN_OFFLINE:
              case ObDDLType::DDL_COLUMN_REDEFINITION:
              case ObDDLType::DDL_TABLE_REDEFINITION:
                has_conflict_ddl = true;
                break;
              default:
                // do nothing
                break;
            }
          }
        }
        if (OB_ITER_END == ret) {
          ret = OB_SUCCESS;
        }
      }
    }
  }
  return ret;
}

int ObDDLTaskRecordOperator::check_rebuild_index_task_exist(const uint64_t data_table_id,
    const uint64_t index_table_id,
    common::ObISQLClient &proxy,
    common::ObIAllocator &allocator,
    bool &is_exist)
{
  int ret = OB_SUCCESS;
  ObSqlString sql_string;
  is_exist = false;
  if (OB_UNLIKELY(OB_INVALID_ID == data_table_id || 
                  OB_INVALID_ID == index_table_id)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(sql_string.assign_fmt(" SELECT object_id, target_object_id, UNHEX(message) as message_unhex FROM %s WHERE ddl_type = %d",
                                             OB_ALL_DDL_TASK_STATUS_TNAME, ObDDLType::DDL_REBUILD_INDEX))) {
  } else {
    SMART_VAR(ObMySQLProxy::MySQLResult, res) {
      ObDDLTaskRecord task_record;
      ObString task_message;
      sqlclient::ObMySQLResult *result = NULL;
      {
        if (OB_FAIL(proxy.read(res, sql_string.ptr()))) {
        }
      }
      if (OB_FAIL(ret)) {
      } else if (OB_ISNULL(result = res.get_result())) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        while (OB_SUCC(ret) && !is_exist && OB_SUCC(result->next())) {
          EXTRACT_INT_FIELD_MYSQL(*result, "object_id", task_record.object_id_, uint64_t);
          EXTRACT_INT_FIELD_MYSQL(*result, "target_object_id", task_record.target_object_id_, uint64_t);
          EXTRACT_VARCHAR_FIELD_MYSQL(*result, "message_unhex", task_message);
          if (OB_SUCC(ret) && !task_message.empty()) {
            uint64_t new_index_id = OB_INVALID_ID;
            int64_t pos = 0;
            SMART_VAR(rootserver::ObRebuildIndexTask, task) {
              if (OB_FAIL(task.deserialize_params_from_message(task_message.ptr(), task_message.length(), pos))) {
              } else {
                new_index_id = task.get_new_index_id();
              }
            }
            if (OB_FAIL(ret)) {
            } else if ((data_table_id == task_record.object_id_ && index_table_id == new_index_id) ||  // new or old index match
                       (data_table_id == task_record.object_id_ && index_table_id == task_record.target_object_id_)) {
              is_exist = true;
            }
          }
        }
        if (OB_ITER_END == ret) {
          ret = OB_SUCCESS;
        }
      }
    }
  }
  return ret;
}

int ObDDLTaskRecordOperator::check_has_index_task(
    common::ObISQLClient &proxy,
    const ObTableSchema &index_schema,
    const uint64_t data_table_id,
    bool &has_index_task)
{
  int ret = OB_SUCCESS;
  has_index_task = false;
  const uint64_t index_table_id = index_schema.get_table_id();
  if (OB_UNLIKELY(OB_INVALID_ID == data_table_id
    || OB_INVALID_ID == index_table_id)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    if (ObVecIndexBuildTask::is_rebuild_dense_vec_index_task(index_schema)) {
      ObArenaAllocator allocator(ObModIds::OB_SCHEMA);
      if (OB_FAIL(check_rebuild_index_task_exist(data_table_id, index_table_id, proxy, allocator, has_index_task))) {
      }
    }
    if OB_FAIL(ret) {
    } else if (!has_index_task) {
      ObSqlString sql_string;
      SMART_VAR(ObMySQLProxy::MySQLResult, res) {
        sqlclient::ObMySQLResult *result = NULL;
        if (OB_FAIL(sql_string.assign_fmt("SELECT EXISTS(SELECT 1 FROM %s WHERE object_id = %" PRIu64 " AND target_object_id = %" PRIu64 " AND ddl_type IN (%d, %d, %d)) as has",
            OB_ALL_DDL_TASK_STATUS_TNAME, data_table_id, index_table_id, ObDDLType::DDL_CREATE_INDEX,
            ObDDLType::DDL_CREATE_PARTITIONED_LOCAL_INDEX, ObDDLType::DDL_DROP_INDEX))) {
        } else if (OB_FAIL(proxy.read(res, sql_string.ptr()))) {
        } else if (OB_ISNULL(result = res.get_result())) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(result->next())) {
        } else {
          EXTRACT_BOOL_FIELD_MYSQL(*result, "has", has_index_task);
        }
      }
    }
  }
  return ret;
}

int ObDDLTaskRecordOperator::check_no_check_validation(
    ObMySQLTransaction &trans, const uint64_t table_id, const int64_t check_task_id)
{
  int ret = OB_SUCCESS;
  ObSqlString sql;
  SMART_VAR(ObMySQLProxy::MySQLResult, res) {
    sqlclient::ObMySQLResult *result = nullptr;
    if (OB_FAIL(sql.assign_fmt("SELECT task_id, status FROM %s WHERE object_id = %" PRIu64 " AND ddl_type = %d",
        OB_ALL_DDL_TASK_STATUS_TNAME, table_id, ObDDLType::DDL_CHECK_CONSTRAINT))) {
    } else if (OB_FAIL(trans.read(res, sql.ptr()))) {
    } else if (OB_ISNULL(result = res.get_result())) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      bool found_current_task = false;
      while (OB_SUCC(ret) && OB_SUCC(ret = result->next())) {
        int64_t task_id = 0;
        int64_t status = 0;
        EXTRACT_INT_FIELD_MYSQL(*result, "task_id", task_id, int64_t);
        EXTRACT_INT_FIELD_MYSQL(*result, "status", status, int64_t);
        if (OB_FAIL(ret)) {
        } else if (check_task_id <= 0 || task_id != check_task_id) {
          ret = OB_EAGAIN;
        } else if (status != ObDDLTaskStatus::SET_CONSTRAINT_VALIDATE) {
          ret = OB_STATE_NOT_MATCH;
        } else {
          found_current_task = true;
        }
      }
      if (OB_ITER_END == ret) {
        ret = check_task_id > 0 && !found_current_task ? OB_STATE_NOT_MATCH : OB_SUCCESS;
      }
    }
  }
  return ret;
}

int ObDDLTaskRecordOperator::check_no_index_build(ObMySQLTransaction &trans, const uint64_t table_id)
{
  int ret = OB_SUCCESS;
  int64_t task_count = 0;
  if (OB_FAIL(get_create_index_task_cnt(trans, table_id, task_count))) {
  } else if (task_count > 0) {
    ret = OB_EAGAIN;
    LOG_WARN("table has an index build task", K(ret), K(table_id), K(task_count));
  }
  return ret;
}

int ObDDLTaskRecordOperator::get_create_index_task_cnt(
    common::ObISQLClient &proxy,
    const uint64_t data_table_id,
    int64_t &task_cnt)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(OB_INVALID_ID == data_table_id)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObSqlString sql_string;
    SMART_VAR(ObMySQLProxy::MySQLResult, res) {
      sqlclient::ObMySQLResult *result = NULL;
      if (OB_FAIL(sql_string.assign_fmt("SELECT COUNT(*) as cnt FROM %s WHERE object_id = %" PRIu64 " AND ddl_type IN (%d, %d, %d, %d, %d)",
          OB_ALL_DDL_TASK_STATUS_TNAME, data_table_id,
            ObDDLType::DDL_CREATE_INDEX, ObDDLType::DDL_CREATE_PARTITIONED_LOCAL_INDEX,
            ObDDLType::DDL_CREATE_VEC_INDEX, ObDDLType::DDL_CREATE_MULTIVALUE_INDEX, ObDDLType::DDL_CREATE_FTS_INDEX))) {
      } else if (OB_FAIL(proxy.read(res, sql_string.ptr()))) {
      } else if (OB_ISNULL(result = res.get_result())) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(result->next())) {
      } else {
        EXTRACT_INT_FIELD_MYSQL(*result, "cnt", task_cnt, int64_t);
      }
    }
  }
  return ret;
}

int ObDDLTaskRecordOperator::get_task_record(const ObSqlString &sql_string,
                                             common::ObMySQLProxy &proxy,
                                             common::ObIAllocator &allocator,
                                             common::ObIArray<ObDDLTaskRecord> &records)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!proxy.is_inited() || !sql_string.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    records.reset();
    SMART_VAR(ObMySQLProxy::MySQLResult, res) {
      ObDDLTaskRecord record;
      sqlclient::ObMySQLResult *result = NULL;
      {
        if (OB_FAIL(proxy.read(res, sql_string.ptr()))) {
        }
      }
      if (OB_FAIL(ret)) {
      } else if (OB_ISNULL(result = res.get_result())) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        while (OB_SUCC(ret) && OB_SUCC(result->next())) {
          if (OB_FAIL(fill_task_record(result, allocator, record))) {
          } else if (!record.is_valid()) {
            ret = OB_ERR_UNEXPECTED;
          } else if (OB_FAIL(records.push_back(record))) {
          }
        }
        if (OB_ITER_END == ret) {
          ret = OB_SUCCESS;
        }
      }
    }
  }
  return ret;
}

int ObDDLTaskRecordOperator::get_ddl_task_record(const int64_t task_id,
                                                 common::ObMySQLProxy &proxy,
                                                 common::ObIAllocator &allocator,
                                                 ObDDLTaskRecord &record)
{
  int ret = OB_SUCCESS;
  ObSqlString sql_string;
  ObArray<ObDDLTaskRecord> task_records;
  if (OB_UNLIKELY(!proxy.is_inited())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(sql_string.assign_fmt(GET_DDL_TASK_SQL
                                           " WHERE task_id=%" PRId64 " ", OB_ALL_DDL_TASK_STATUS_TNAME, task_id))) {
  } else if (OB_FAIL(get_task_record(sql_string, proxy, allocator, task_records))) {
  } else if (task_records.count() != 1) {
    ret = OB_ENTRY_NOT_EXIST;
  } else if (OB_FAIL(task_records.at(0, record))) {
  } else if (!record.is_valid()) {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

int decode_ddl_recovery_record(const table_access::DdlTaskRecord &row, ObDDLTaskRecord &record)
{
  int ret = OB_SUCCESS;
  record.gmt_create_ = row.created;
  record.task_id_ = row.id;
  record.parent_task_id_ = row.parent;
  record.object_id_ = row.object;
  record.schema_version_ = row.schema_version;
  record.target_object_id_ = row.target;
  record.ddl_type_ = static_cast<ObDDLType>(row.kind);
  record.task_status_ = row.status;
  record.snapshot_version_ = row.snapshot;
  record.task_version_ = row.version;
  record.ret_code_ = row.ret_code;
  record.execution_id_ = row.execution;

  SCN snapshot;
  char trace[257] = {};
  if (row.trace.size() >= sizeof(trace) || row.message.size() > INT32_MAX || row.statement.size() > INT32_MAX) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(snapshot.convert_for_tx(record.snapshot_version_))) {
  } else if (!snapshot.is_valid()) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    MEMCPY(trace, row.trace.data(), row.trace.size());
    if (OB_FAIL(record.trace_id_.parse_from_buf(trace))) {
    } else if (!record.is_valid()) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      record.ddl_stmt_str_ = row.statement.empty() ? ObString() :
          ObString(static_cast<int32_t>(row.statement.size()), reinterpret_cast<const char *>(row.statement.data()));
      record.message_ = row.message.empty() ? ObString() :
          ObString(static_cast<int32_t>(row.message.size()), reinterpret_cast<const char *>(row.message.data()));
    }
  }
  return ret;
}

int ObDDLTaskRecordOperator::get_ddl_recovery_records(
    common::ObIAllocator &allocator, common::ObIArray<ObDDLTaskRecord> &records)
{
  records.reset();
  const table_access::DdlTaskSink sink([&](const table_access::DdlTaskRecord &row) {
    int ret = OB_SUCCESS;
    ObDDLTaskRecord record;
    ObString ddl;
    ObString message;
    if (OB_FAIL(decode_ddl_recovery_record(row, record))) {
    } else if (OB_FAIL(ob_write_string(allocator, record.ddl_stmt_str_, ddl))) {
    } else if (OB_FAIL(ob_write_string(allocator, record.message_, message))) {
    } else {
      record.ddl_stmt_str_ = ddl;
      record.message_ = message;
      ret = records.push_back(record);
    }
    return ret;
  });
  return table_access::visit_ddl_recovery_tasks(sink);
}

int ObDDLTaskRecordOperator::get_ddl_task_record_by_table_id(const uint64_t table_id,
                                                             common::ObMySQLProxy &proxy,
                                                             common::ObIAllocator &allocator,
                                                             common::ObIArray<ObDDLTaskRecord> &records)
{
  int ret = OB_SUCCESS;
  ObSqlString sql_string;
  records.reset();
  if (OB_UNLIKELY(!proxy.is_inited())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(table_id <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(sql_string.assign_fmt(" SELECT time_to_usec(gmt_create) AS create_time, task_id, object_id, target_object_id, ddl_type, "
      "schema_version, parent_task_id, trace_id, status, snapshot_version, task_version, execution_id, "
      "UNHEX(ddl_stmt_str) as ddl_stmt_str_unhex, ret_code, UNHEX(message) as message_unhex FROM %s WHERE object_id=%" PRIu64, OB_ALL_DDL_TASK_STATUS_TNAME, table_id))) {
  } else if (OB_FAIL(get_task_record(sql_string, proxy, allocator, records))) {
  }
  return ret;
}

int ObDDLTaskRecordOperator::check_task_id_exist(common::ObMySQLProxy &proxy, const int64_t task_id, bool &exist)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!proxy.is_inited())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObSqlString sql_string;
    SMART_VAR(ObMySQLProxy::MySQLResult, res) {
      sqlclient::ObMySQLResult *result = NULL;
      if (OB_FAIL(sql_string.assign_fmt("SELECT count(*) as have FROM %s WHERE task_id=%" PRId64, OB_ALL_DDL_TASK_STATUS_TNAME, task_id))) {
      } else if (OB_FAIL(proxy.read(res, sql_string.ptr()))) {
      } else if (OB_ISNULL((result = res.get_result()))) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        int64_t have = 0;
        int64_t cnt = 0;
        while (OB_SUCC(ret) && OB_SUCC(result->next())) {
          EXTRACT_INT_FIELD_MYSQL(*result, "have", have, uint64_t);
          cnt++;
        }
        if (OB_ITER_END == ret) {
          ret = OB_SUCCESS;
        }
        if (OB_SUCC(ret)) {
          exist = (1 == cnt && have >= 1);
        }
      }
    }
  }
  return ret;
}

int ObDDLTaskRecordOperator::to_hex_str(const ObString &src, ObSqlString &dst)
{
  int ret = OB_SUCCESS;
  const int64_t need_len = dst.length() + src.length() * 2;

  if (OB_FAIL(dst.reserve(need_len))) {
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < src.length(); ++i) {
      if (OB_FAIL(dst.append_fmt("%02X", static_cast<uint8_t>(src.ptr()[i])))) {
      }
    }
  }
  return ret;
}

int ObDDLTaskRecordOperator::insert_record(
    common::ObISQLClient &proxy,
    ObDDLTaskRecord &record)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!record.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObSqlString sql_string;
    ObSqlString ddl_stmt_string;
    ObSqlString message_string;
    int64_t affected_rows = 0;
    char trace_id_str[256] = { 0 };
    int64_t pos = 0;
    if (OB_UNLIKELY(0 > (pos = record.trace_id_.to_string(trace_id_str, sizeof(trace_id_str))))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (record.parent_task_id_ > 0) {
      // for child task only.
      SMART_VAR(ObMySQLProxy::MySQLResult, res) {
        ObSqlString query_string;
        sqlclient::ObMySQLResult *result = NULL;
        // vec index need parent_task_id.
        if (OB_FAIL(query_string.assign_fmt("SELECT task_id FROM %s "
            "WHERE object_id = %" PRIu64 " and target_object_id = %" PRIu64 " and parent_task_id = %" PRId64,
            OB_ALL_DDL_TASK_STATUS_TNAME, record.object_id_, record.target_object_id_, record.parent_task_id_))) {
        } else if (OB_FAIL(proxy.read(res, query_string.ptr()))) {
        } else if (OB_UNLIKELY(nullptr == (result = res.get_result()))) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(result->next())) {
          if (OB_ITER_END == ret) {
            ret = OB_SUCCESS;
          } else {
          }
        } else {
          // do not insert duplicated record.
          // When switch RS at copy_table_dependent_objects phase, we rely on the correct task_id to wait child task finish.
          EXTRACT_INT_FIELD_MYSQL(*result, "task_id", record.task_id_, int64_t);
          ret = OB_ENTRY_EXIST;
        }
      }
    }

    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(to_hex_str(record.ddl_stmt_str_, ddl_stmt_string))) {
    } else if (OB_FAIL(to_hex_str(record.message_, message_string))) {
    } else {
      ObDMLSqlSplicer dml;
      if (OB_FAIL(dml.add_gmt_create(record.gmt_create_))) {
      } else if (OB_FAIL(dml.add_gmt_modified(record.gmt_create_))) {
      } else if (OB_FAIL(dml.add_pk_column("task_id", record.task_id_))) {
      } else if (OB_FAIL(dml.add_column("parent_task_id", record.parent_task_id_))) {
      } else if (OB_FAIL(dml.add_column("object_id", record.object_id_))) {
      } else if (OB_FAIL(dml.add_column("schema_version", record.schema_version_))) {
      } else if (OB_FAIL(dml.add_column("target_object_id", get_record_id(record.ddl_type_, record.target_object_id_)))) {
      } else if (OB_FAIL(dml.add_column("ddl_type", record.ddl_type_))) {
      } else if (OB_FAIL(dml.add_column("trace_id", trace_id_str))) {
      } else if (OB_FAIL(dml.add_column("status", record.task_status_))) {
      } else if (OB_FAIL(dml.add_column("task_version", record.task_version_))) {
      } else if (OB_FAIL(dml.add_column("execution_id", record.execution_id_))) {
      } else if (OB_FAIL(dml.add_column("ret_code", record.ret_code_))) {
      } else if (OB_FAIL(dml.add_column("ddl_stmt_str", ddl_stmt_string.string()))) {
      } else if (OB_FAIL(dml.add_column("message", message_string.string()))) {
      } else if (OB_FAIL(dml.add_column("snapshot_version", record.snapshot_version_))) {
      } else if (OB_FAIL(dml.splice_insert_sql(OB_ALL_DDL_TASK_STATUS_TNAME, sql_string))) {
      }
    }
    if (OB_FAIL(proxy.write(sql_string.ptr(), affected_rows))) {
    } else if (OB_UNLIKELY(1 != affected_rows)) {
      ret = OB_ERR_UNEXPECTED;
    }
  }
  return ret;
}

int ObDDLTaskRecordOperator::fill_task_record(const common::sqlclient::ObMySQLResult *result_row,
    common::ObIAllocator &allocator,
    ObDDLTaskRecord &task_record)
{
  int ret = OB_SUCCESS;
  task_record.reset();
  if (OB_ISNULL(result_row)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObString trace_id_str;
    ObString task_message;
    ObString ddl_stmt_str;
    char *buf_ddl_stmt_str = nullptr;
    char *buf_task_message = nullptr;

    EXTRACT_INT_FIELD_MYSQL(*result_row, "create_time", task_record.gmt_create_, uint64_t);
    EXTRACT_INT_FIELD_MYSQL(*result_row, "task_id", task_record.task_id_, uint64_t);
    EXTRACT_INT_FIELD_MYSQL(*result_row, "parent_task_id", task_record.parent_task_id_, uint64_t);
    
    EXTRACT_INT_FIELD_MYSQL(*result_row, "object_id", task_record.object_id_, uint64_t);
    EXTRACT_INT_FIELD_MYSQL(*result_row, "schema_version", task_record.schema_version_, uint64_t);
    EXTRACT_INT_FIELD_MYSQL(*result_row, "target_object_id", task_record.target_object_id_, uint64_t);
    EXTRACT_INT_FIELD_MYSQL(*result_row, "ddl_type", task_record.ddl_type_, ObDDLType);
    EXTRACT_VARCHAR_FIELD_MYSQL(*result_row, "trace_id", trace_id_str);
    EXTRACT_INT_FIELD_MYSQL(*result_row, "status", task_record.task_status_, int64_t);
    EXTRACT_UINT_FIELD_MYSQL(*result_row, "snapshot_version", task_record.snapshot_version_, uint64_t);
    EXTRACT_INT_FIELD_MYSQL(*result_row, "task_version", task_record.task_version_, int64_t);
    EXTRACT_INT_FIELD_MYSQL(*result_row, "ret_code", task_record.ret_code_, int64_t);
    EXTRACT_INT_FIELD_MYSQL(*result_row, "execution_id", task_record.execution_id_, int64_t);
    EXTRACT_VARCHAR_FIELD_MYSQL(*result_row, "message_unhex", task_message);
    EXTRACT_VARCHAR_FIELD_MYSQL(*result_row, "ddl_stmt_str_unhex", ddl_stmt_str);

    if (OB_SUCC(ret)) {
      SCN check_snapshot_version;
      if (OB_FAIL(check_snapshot_version.convert_for_tx(task_record.snapshot_version_))) {
      } else if (!check_snapshot_version.is_valid()) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(task_record.trace_id_.parse_from_buf(trace_id_str.ptr()))) {
      } else if (!ddl_stmt_str.empty()) {
        if (OB_ISNULL(buf_ddl_stmt_str = static_cast<char *>(allocator.alloc(ddl_stmt_str.length())))) {
          ret = OB_ALLOCATE_MEMORY_FAILED;
        } else {
          MEMCPY(buf_ddl_stmt_str, ddl_stmt_str.ptr(), ddl_stmt_str.length());
          task_record.ddl_stmt_str_.assign(buf_ddl_stmt_str, ddl_stmt_str.length());
        }
      }
    }
    if (OB_SUCC(ret) && !task_message.empty()) {
      if (OB_ISNULL(buf_task_message = static_cast<char *>(allocator.alloc(task_message.length())))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else {
        MEMCPY(buf_task_message, task_message.ptr(), task_message.length());
        task_record.message_.assign(buf_task_message, task_message.length());
      }
      if (OB_FAIL(ret) && nullptr != buf_ddl_stmt_str) {
        allocator.free(buf_ddl_stmt_str);
        buf_ddl_stmt_str = nullptr;
      }
      if (OB_FAIL(ret) && nullptr != buf_task_message) {
        allocator.free(buf_task_message);
        buf_task_message = nullptr;
      }
    }
  }
  return ret;
}

int64_t ObDDLTaskRecordOperator::get_record_id(share::ObDDLType ddl_type, int64_t origin_id)
{
  UNUSED(ddl_type);
  return origin_id;
}

int ObDDLTaskRecordOperator::select_for_update(
    common::ObMySQLTransaction &trans,
    const int64_t task_id,
    int64_t &task_status,
    int64_t &execution_id,
    int64_t &ret_code,
    int64_t &snapshot_version)
{
  int ret = OB_SUCCESS;
  ObSqlString sql_string;
  task_status = 0;
  execution_id = 0; // default in OB_ALL_DDL_TASK_STATUS_TNAME is 0
  if (OB_UNLIKELY(task_id <= 0)) {
    ret = OB_NOT_INIT;
  } else {
    SMART_VAR(ObMySQLProxy::MySQLResult, res) {
      sqlclient::ObMySQLResult *result = NULL;
      if (OB_FAIL(sql_string.assign_fmt("SELECT status, execution_id, ret_code, snapshot_version FROM %s WHERE task_id = %" PRId64 " FOR UPDATE",
          OB_ALL_DDL_TASK_STATUS_TNAME, task_id))) {
      } else if (OB_FAIL(trans.read(res, sql_string.ptr()))) {
      } else if (OB_UNLIKELY(NULL == (result = res.get_result()))) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(result->next())) {
        if (OB_ITER_END == ret) {
          ret = OB_ENTRY_NOT_EXIST;
        } else {
        }
      } else {
        EXTRACT_INT_FIELD_MYSQL(*result, "status", task_status, int64_t);
        EXTRACT_INT_FIELD_MYSQL(*result, "execution_id", execution_id, int64_t);
        EXTRACT_INT_FIELD_MYSQL(*result, "ret_code", ret_code, int64_t);
        EXTRACT_UINT_FIELD_MYSQL(*result, "snapshot_version", snapshot_version, int64_t);
      }
    }
  }
  return ret;
}


int ObDDLTaskRecordOperator::stage_index_build_snapshot(
    ObMySQLTransaction &trans,
    const ObTableSchema &data_schema,
    const int64_t schema_version,
    const int64_t hold_id)
{
  int ret = OB_SUCCESS;
  ObArray<ObTabletID> tablets;
  if (OB_FAIL(data_schema.get_tablet_ids(tablets))) {
  } else if (tablets.empty()) {
    ret = OB_STATE_NOT_MATCH;
  } else if (OB_FAIL(storage::ObTabletBindingMdsHelper::modify_tablet_binding_for_write_defensive(
      tablets, schema_version, 0, trans))) {
  } else if (OB_FAIL(query::ObInnerSQLConnectionAccess::stage_snapshot_hold(
      trans.get_connection(), hold_id, true))) {
  }
  return ret;
}

int ObDDLTaskRecordOperator::get_index_snapshot_hold_id(
    common::ObISQLClient &client,
    const ObIndexType index_type,
    const int64_t task_id,
    uint64_t &hold_id)
{
  int ret = OB_SUCCESS;
  hold_id = task_id;
  if (is_local_fts_index(index_type) || is_multivalue_index_aux(index_type)) {
    ObSqlString sql;
    SMART_VAR(ObMySQLProxy::MySQLResult, res) {
      sqlclient::ObMySQLResult *result = nullptr;
      if (OB_FAIL(sql.assign_fmt(
          "SELECT CAST(COALESCE(parent.task_id, child.task_id) AS SIGNED) AS hold_id "
          "FROM %s child LEFT JOIN %s parent ON parent.task_id=child.parent_task_id "
          "AND parent.ddl_type IN (%d,%d) AND parent.object_id=child.object_id "
          "AND parent.target_object_id=child.target_object_id WHERE child.task_id=%" PRId64,
          OB_ALL_DDL_TASK_STATUS_TNAME, OB_ALL_DDL_TASK_STATUS_TNAME,
          DDL_CREATE_FTS_INDEX, DDL_CREATE_MULTIVALUE_INDEX, task_id))) {
      } else if (OB_FAIL(client.read(res, sql.ptr()))) {
      } else if (OB_ISNULL(result = res.get_result())) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(result->next())) {
      } else {
        EXTRACT_INT_FIELD_MYSQL(*result, "hold_id", hold_id, uint64_t);
      }
    }
  }
  return ret;
}

int ObDDLTaskRecordOperator::lock_index_build_task(
    ObMySQLTransaction &trans,
    const ObTableSchema &index_schema,
    const int64_t task_id,
    const ObDDLTaskStatus expected,
    bool &native_task,
    const int64_t build_snapshot_hold_id)
{
  const auto type = index_schema.get_index_type();
  const bool build_owns_publication = build_snapshot_hold_id >= 0;
  native_task = task_id > 0
      && (build_owns_publication ? build_snapshot_hold_id > 0
          : (is_index_support_empty_table_opt(type) || index_schema.is_spatial_index()
              || is_local_fts_index(type) || is_multivalue_index_aux(type)));
  if (!native_task) {
    return OB_SUCCESS;
  }

  int ret = OB_SUCCESS;
  int64_t snapshot_version = 0;
  ObSqlString sql;
  SMART_VAR(ObMySQLProxy::MySQLResult, res) {
    sqlclient::ObMySQLResult *result = nullptr;
    if (OB_FAIL(sql.assign_fmt(
        "SELECT snapshot_version, ret_code FROM %s WHERE task_id=%" PRId64
        " AND object_id=%" PRIu64 " AND target_object_id=%" PRIu64
        " AND status=%d AND ddl_type IN (%d,%d) FOR UPDATE",
        OB_ALL_DDL_TASK_STATUS_TNAME, task_id,
        index_schema.get_data_table_id(), index_schema.get_table_id(), expected,
        build_owns_publication ? DDL_CREATE_INDEX : get_create_index_type(DATA_CURRENT_VERSION, index_schema),
        build_owns_publication ? DDL_CREATE_PARTITIONED_LOCAL_INDEX : get_create_index_type(DATA_CURRENT_VERSION, index_schema)))) {
    } else if (OB_FAIL(trans.read(res, sql.ptr()))) {
    } else if (OB_ISNULL(result = res.get_result())) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(result->next())) {
      if (ret == OB_ITER_END) {
        ret = OB_STATE_NOT_MATCH;
      }
    } else {
      EXTRACT_UINT_FIELD_MYSQL(*result, "snapshot_version", snapshot_version, int64_t);
      int64_t task_ret = OB_SUCCESS;
      EXTRACT_INT_FIELD_MYSQL(*result, "ret_code", task_ret, int64_t);
      if (OB_SUCC(ret) && expected == ObDDLTaskStatus::TAKE_EFFECT && task_ret != OB_SUCCESS) {
        ret = OB_STATE_NOT_MATCH;
      }
    }
  }

  // A failed task may be cleaned up before it has taken a snapshot.
  if (OB_FAIL(ret) || expected == ObDDLTaskStatus::FAIL) {
    return ret;
  }

  ObTimeoutCtx timeout;
  transaction::ObTxReadSnapshot held;
  uint64_t hold_id = build_owns_publication ? build_snapshot_hold_id : 0;
  if (OB_FAIL(ObShareUtil::set_default_timeout_ctx(timeout, config::rpc_timeout()))) {
  } else if (!build_owns_publication && OB_ISNULL(GCTX.sql_proxy_)) {
    ret = OB_NOT_INIT;
  } else if (!build_owns_publication && OB_FAIL(get_index_snapshot_hold_id(*GCTX.sql_proxy_, type, task_id, hold_id))) {
  } else if (OB_FAIL(data_plane::open_held_local_snapshot(hold_id, timeout.get_abs_timeout(), held))) {
  } else if (held.version().get_val_for_tx() != snapshot_version) {
    ret = OB_SNAPSHOT_DISCARDED;
  }
  return ret;
}

int ObDDLTaskRecordOperator::kill_inner_sql(
    common::ObMySQLProxy &proxy, 
    const uint64_t session_id)
{
  int ret = OB_SUCCESS;
  ObSqlString sql_string;
  int64_t affected_rows = 0;

  LOG_INFO("start to kill inner sql", K(session_id));
  if (OB_UNLIKELY(session_id <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(sql_string.assign_fmt("KILL %" PRIu64, session_id))) {
  } else if (OB_FAIL(proxy.write(sql_string.ptr(), affected_rows))) {
  } else if (OB_UNLIKELY(affected_rows < 0)) {  // kill session affected_rows is 0
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

int ObDDLTaskRecordOperator::kill_task_inner_sql(
    common::ObMySQLProxy &proxy, 
    const common::ObCurTraceId::TraceId &trace_id,
    const int64_t task_id,
    const int64_t snapshot_version)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!proxy.is_inited() || trace_id.is_invalid())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    LOG_INFO("start ddl kill inner sql session", K(ret), K(trace_id));
    ObSqlString sql_string;
    SMART_VAR(ObMySQLProxy::MySQLResult, res) {
      sqlclient::ObMySQLResult *result = NULL;
      char trace_id_str[64] = { 0 };
      char spec_charater = '%';
      const char *trace_id_like = nullptr;
      if (OB_UNLIKELY(0 > trace_id.to_string(trace_id_str, sizeof(trace_id_str)))) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_ISNULL(trace_id_like = ObString(trace_id_str).find('-'))) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(sql_string.assign_fmt(" SELECT id as session_id FROM %s WHERE trace_id like \"%c%s\" "
          " and info like \"%cINSERT%c('ddl_task_id', %" PRId64 ")%cINTO%cSELECT%c%" PRId64 "%c\" ",
          OB_ALL_VIRTUAL_SESSION_INFO_TNAME,
          spec_charater,
          trace_id_like,
          spec_charater,
          spec_charater,
          task_id,
          spec_charater,
          spec_charater,
          spec_charater,
          snapshot_version,
          spec_charater))) {
      }
      LOG_INFO("kill local session inner sql", K(sql_string), K(task_id));
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(proxy.read(res, sql_string.ptr()))) {
      } else if (OB_ISNULL((result = res.get_result()))) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        uint64_t session_id = 0;
        while (OB_SUCC(ret)) {
          if (OB_FAIL(result->next())) {
            if (OB_ITER_END == ret) {
              ret = OB_SUCCESS;
              break;
            } else {
            }
          } else {
            EXTRACT_UINT_FIELD_MYSQL(*result, "session_id", session_id, uint64_t);
            if (OB_SUCC(ret)) {
              if (OB_FAIL(kill_inner_sql(proxy, session_id))){
              } else {
              }
            }
          }
        }
      }
    }
  }
  return ret;
}

int ObDDLTaskRecordOperator::get_running_tasks_inner_sql(
      common::ObMySQLProxy &proxy, 
      const common::ObCurTraceId::TraceId &trace_id,
      const int64_t task_id,
      const int64_t snapshot_version,
      common::ObIAllocator &allocator,
      common::ObIArray<ObString> &records)
{
  int ret = OB_SUCCESS;
  records.reset();
  if (OB_UNLIKELY(!proxy.is_inited() || trace_id.is_invalid() || OB_INVALID_ID == task_id || snapshot_version <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObSqlString sql_string;
    SMART_VAR(ObMySQLProxy::MySQLResult, res) {
      sqlclient::ObMySQLResult *result = NULL;
      char trace_id_str[64] = { 0 };
      char spec_charater = '%';
      const char *trace_id_like = nullptr;
      if (OB_UNLIKELY(0 > trace_id.to_string(trace_id_str, sizeof(trace_id_str)))) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_ISNULL(trace_id_like = ObString(trace_id_str).find('-'))) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(sql_string.assign_fmt(" SELECT info FROM %s WHERE trace_id like \"%c%s\""
          " and info like \"%cINSERT%c('ddl_task_id', %" PRId64 ")%cINTO%cSELECT%cPARTITION%c%" PRId64 "%c\" ",
          OB_ALL_VIRTUAL_SESSION_INFO_TNAME,
          spec_charater,
          trace_id_like,
          spec_charater,
          spec_charater,
          task_id,
          spec_charater,
          spec_charater,
          spec_charater,
          spec_charater,
          snapshot_version,
          spec_charater))) {
      }
      if (OB_FAIL(ret)) {
      } else if (OB_FAIL(proxy.read(res, sql_string.ptr()))) {
      } else if (OB_ISNULL((result = res.get_result()))) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        ObString info;
        while (OB_SUCC(ret)) {
          if (OB_FAIL(result->next())) {
            if (OB_ITER_END == ret) {
              ret = OB_SUCCESS;
              break;
            } else {
            }
          } else {
            EXTRACT_VARCHAR_FIELD_MYSQL(*result, "info", info);
            if (OB_SUCC(ret)) {
              ObString deep_copy_info;
              if (OB_FAIL(deep_copy_ob_string(allocator,
                                              info,
                                              deep_copy_info))) {
              } else if (OB_FAIL(records.push_back(deep_copy_info))) {
              }
            }
          }
        }
      }
    }
  }
  LOG_INFO("get running local sql info", K(ret), K(trace_id), K(task_id), K(snapshot_version), K(records));
  return ret;
}

int ObDDLTask::check_update_autoinc_end(const int64_t &job_ret_code, bool &is_end)
{
  int ret = OB_SUCCESS;
  if (INT64_MAX == job_ret_code) {
    // not finish
  } else {
    is_end = true;
    ret_code_ = job_ret_code;
    ret = ret_code_;
  }
  return ret;
}

int ObDDLTask::submit_autoinc_update(ObLocalManagementService &service, uint64_t column_id,
                                     ObObjType column_type, ObSQLMode sql_mode, int64_t &job_time)
{
  ObUpdateAutoincSequenceTask task(object_id_, target_object_id_, schema_version_,
                                   column_id, column_type, sql_mode, trace_id_, task_id_);
  int ret = service.submit_ddl_local_build_task(task);
  if (OB_SUCC(ret)) {
    job_time = ObTimeUtility::current_time();
  }
  return ret;
}

int ObDDLTask::record_autoinc_update_result(obcall::ObAlterTableArg &arg, int64_t &job_ret_code,
                                           uint64_t autoinc_val, int ret_code)
{
  job_ret_code = ret_code;
  arg.alter_table_schema_.set_auto_increment(autoinc_val);
  return OB_SUCCESS;
}

int ObDDLTask::serialize_alter_table_params(
    const obcall::ObAlterTableArg &arg, char *buf, int64_t buf_len, int64_t &pos) const
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(nullptr == buf || buf_len <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ObDDLTask::serialize_params_to_message(buf, buf_len, pos))) {
  } else if (OB_FAIL(arg.serialize(buf, buf_len, pos))) {
  }
  return ret;
}

int ObDDLTask::deserialize_alter_table_params(
    ObIAllocator &allocator, obcall::ObAlterTableArg &arg,
    const char *buf, int64_t data_len, int64_t &pos)
{
  int ret = OB_SUCCESS;
  obcall::ObAlterTableArg tmp_arg;
  if (OB_UNLIKELY(nullptr == buf || data_len <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(ObDDLTask::deserialize_params_from_message(buf, data_len, pos))) {
  } else if (OB_FAIL(tmp_arg.deserialize(buf, data_len, pos))) {
  } else if (OB_FAIL(deep_copy_table_arg(allocator, tmp_arg, arg))) {
  }
  return ret;
}

int64_t ObDDLTask::alter_table_params_size(const obcall::ObAlterTableArg &arg) const
{
  return arg.get_serialize_size() + ObDDLTask::get_serialize_param_size();
}

int ObDDLTask::init_vec_index_from_record(
    const ObDDLTaskRecord &task_record,
    ObLocalManagementService *&local_management_service, uint64_t &index_table_id)
{
  int ret = OB_SUCCESS;
  const uint64_t data_table_id = task_record.object_id_;
  const uint64_t target_table_id = task_record.target_object_id_;
  const int64_t schema_version = task_record.schema_version_;
  int64_t pos = 0;
  if (OB_UNLIKELY(is_inited_)) {
    ret = OB_INIT_TWICE;
  } else if (OB_ISNULL(local_management_service = ::oceanbase::share::server_service<::oceanbase::rootserver::ObLocalManagementService>())) {
    ret = OB_ERR_SYS;
  } else if (!ObDDLServiceLauncher::is_ddl_service_started()) {
    ret = OB_STATE_NOT_MATCH;
  } else if (!task_record.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(deserialize_params_from_message(task_record.message_.ptr(),
                                                     task_record.message_.length(),
                                                     pos))) {
  } else {
    task_id_ = task_record.task_id_;
    schema_version_ = schema_version;
    parent_task_id_ = task_record.parent_task_id_;
    task_status_ = static_cast<ObDDLTaskStatus>(task_record.task_status_);
    snapshot_version_ = task_record.snapshot_version_;
    object_id_ = data_table_id;
    target_object_id_ = target_table_id;
    index_table_id = target_table_id;
    execution_id_ = task_record.execution_id_;
    ret_code_ = task_record.ret_code_;
    start_time_ = ObTimeUtility::current_time();

    dst_schema_version_ = schema_version_;
    if (OB_FAIL(init_ddl_task_monitor_info(target_table_id))) {
    } else {
      is_inited_ = true;
    }
  }
  return ret;
}

int ObDDLTask::prepare_drop_vec_index(const ObDDLTaskStatus &new_status)
{
  int ret = OB_SUCCESS;
  bool state_finished = false;
  DEBUG_SYNC(DROP_VECTOR_INDEX_PREPARE_STATUS);
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (ObDDLTaskStatus::PREPARE != task_status_) {
    ret = OB_STATE_NOT_MATCH;
  } else {
    state_finished = true;
  }
  if (state_finished) {
    if (OB_FAIL(switch_status(new_status, true, ret))) {
    } else {
      COMMON_LOG(INFO, "prepare success", K(ret), K(parent_task_id_), K(task_id_), K(*this));
    }
  }
  return ret;
}

int ObDDLTask::advance_vec_index_build_stage(
    ObDDLTaskStatus expected_status,
    const ObFunction<int(ObDDLTaskStatus &)> &get_next_status)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!is_inited_)) {
    ret = OB_NOT_INIT;
  } else if (expected_status != task_status_) {
    ret = OB_STATE_NOT_MATCH;
  }
  if (ObDDLTaskStatus::PREPARE == expected_status) {
    DEBUG_SYNC(BUILD_VECTOR_INDEX_PREPARE_STATUS);
  }
  if (OB_SUCC(ret)) {
    ObDDLTaskStatus next_status;
    if (OB_FAIL(get_next_status(next_status))) {
    } else {
      (void)switch_status(next_status, true, ret);
      if (ObDDLTaskStatus::PREPARE == expected_status) {
        LOG_INFO("prepare finished", K(ret), K(parent_task_id_), K(task_id_), K(*this));
      } else {
        LOG_INFO("validate checksum finished", K(ret), K(parent_task_id_), K(task_id_), K(*this));
      }
    }
  } else if (!ObIDDLTask::in_ddl_retry_white_list(ret)) {
    (void)switch_status(ObDDLTaskStatus::FAIL, false, ret);  // allow clean up
    LOG_INFO("prepare failed", K(ret), K(parent_task_id_), K(task_id_), K(*this));
    ret = OB_SUCCESS;
  }
  return ret;
}

int ObDDLTask::init_ddl_task_monitor_info(const uint64_t target_table_id)
{
  int ret = OB_SUCCESS;
  const char *ddl_type_str = nullptr;
  const char *target_name = nullptr;
  if (OB_FAIL(get_ddl_type_str(task_type_, ddl_type_str))) {
  } else if (OB_FAIL(stat_info_.init(ddl_type_str, target_table_id))) {
  }
  return ret;
}

int ObDDLTask::inner_refresh_task_context(const share::ObDDLTaskStatus status)
{
  int ret = OB_SUCCESS;
  // you can refresh the shared context of ddl task here
  // inherit the refresh_task_comtext function to refresh the task specific context
  if (OB_FAIL(refresh_task_context(status))) {
  }
  return ret;
}

OB_SERIALIZE_MEMBER(ObTabletExecutionIdPair, tablet_id_, execution_id_);
void ObDDLTask::clear_old_status_context()
{
  wait_trans_ctx_.reset();
}

} // end namespace rootserver
} // end namespace oceanbase
