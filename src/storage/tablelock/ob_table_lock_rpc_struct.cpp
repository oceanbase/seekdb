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

#define USING_LOG_PREFIX TABLELOCK
#include "ob_table_lock_rpc_struct.h"

namespace oceanbase
{
using namespace common;
namespace transaction
{
namespace tablelock
{
OB_SERIALIZE_MEMBER(ObLockParam,
                    lock_id_,
                    lock_mode_,
                    owner_id_,
                    op_type_,
                    is_deadlock_avoid_enabled_,
                    is_try_lock_,
                    expired_time_,
                    schema_version_,
                    is_for_replace_,
                    lock_priority_,
                    is_two_phase_lock_);

OB_SERIALIZE_MEMBER_INHERIT(ObReplaceLockParam, ObLockParam,
                            new_lock_mode_,
                            new_owner_id_);

OB_SERIALIZE_MEMBER(ObLockRequest,
                    type_,
                    owner_id_,
                    lock_mode_,
                    op_type_,
                    timeout_us_,
                    is_from_sql_,
                    lock_priority_);

OB_SERIALIZE_MEMBER_INHERIT(ObLockObjRequest, ObLockRequest,
                            obj_type_,
                            obj_id_);

OB_SERIALIZE_MEMBER_INHERIT(ObLockObjsRequest, ObLockRequest,
                            objs_,
                            detect_func_no_,
                            detect_param_);

OB_SERIALIZE_MEMBER_INHERIT(ObLockTableRequest, ObLockRequest,
                            table_id_,
                            detect_func_no_,
                            detect_param_);

OB_SERIALIZE_MEMBER_INHERIT(ObLockPartitionRequest, ObLockTableRequest,
                            part_object_id_,
                            is_sub_part_);

OB_SERIALIZE_MEMBER_INHERIT(ObLockTabletRequest, ObLockTableRequest,
                            tablet_id_);

OB_SERIALIZE_MEMBER_INHERIT(ObLockTabletsRequest, ObLockTableRequest,
                            tablet_ids_);

OB_SERIALIZE_MEMBER_INHERIT(ObLockAloneTabletRequest, ObLockTabletsRequest);

void ObLockParam::reset()
{
  lock_id_.reset();
  lock_mode_ = NO_LOCK;
  owner_id_.reset();
  op_type_ = UNKNOWN_TYPE;
  is_deadlock_avoid_enabled_ = false;
  is_try_lock_ = true;
  expired_time_ = 0;
  schema_version_ = -1;
  is_for_replace_ = false;
  lock_priority_ = ObTableLockPriority::NORMAL;
  is_two_phase_lock_ = false;
}

int ObLockParam::set(
    const ObLockID &lock_id,
    const ObTableLockMode lock_mode,
    const ObTableLockOwnerID &owner_id,
    const ObTableLockOpType type,
    const int64_t schema_version,
    const bool is_deadlock_avoid_enabled,
    const bool is_try_lock,
    const int64_t expired_time,
    const bool is_for_replace)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!lock_id.is_valid()) ||
      OB_UNLIKELY(!is_lock_mode_valid(lock_mode)) ||
      OB_UNLIKELY(!is_op_type_valid(type))) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    lock_id_ = lock_id;
    lock_mode_ = lock_mode;
    owner_id_ = owner_id;
    op_type_ = type;
    is_deadlock_avoid_enabled_ = is_deadlock_avoid_enabled;
    is_try_lock_ = is_try_lock;
    expired_time_ = expired_time;
    schema_version_ = schema_version;
    is_for_replace_ = is_for_replace;
  }
  return ret;
}

bool ObLockParam::is_valid() const
{
  return (lock_id_.is_valid() &&
          is_lock_mode_valid(lock_mode_) &&
          is_op_type_valid(op_type_) &&
          !(ObTableLockPriority::NORMAL != lock_priority_ && !is_two_phase_lock_) &&
          (schema_version_ >= 0 ||
           (ObLockOBJType::OBJ_TYPE_COMMON_OBJ == lock_id_.obj_type_
            || ObLockOBJType::OBJ_TYPE_RUNTIME == lock_id_.obj_type_
            || ObLockOBJType::OBJ_TYPE_LS == lock_id_.obj_type_
            || ObLockOBJType::OBJ_TYPE_ONLINE_DDL_TABLE == lock_id_.obj_type_
            || ObLockOBJType::OBJ_TYPE_ONLINE_DDL_TABLET == lock_id_.obj_type_
            || ObLockOBJType::OBJ_TYPE_DATABASE_NAME == lock_id_.obj_type_
            || ObLockOBJType::OBJ_TYPE_OBJECT_NAME == lock_id_.obj_type_
            || ObLockOBJType::OBJ_TYPE_DBMS_LOCK == lock_id_.obj_type_
            || ObLockOBJType::OBJ_TYPE_MYSQL_LOCK_FUNC == lock_id_.obj_type_
            || ObLockOBJType::OBJ_TYPE_REFRESH_VECTOR_INDEX == lock_id_.obj_type_)));
}

void ObLockRequest::reset()
{
  owner_id_.set_default();
  lock_mode_ = NO_LOCK;
  op_type_ = UNKNOWN_TYPE;
  timeout_us_ = 0;
  is_from_sql_ = false;
  lock_priority_ = ObTableLockPriority::NORMAL;
}

bool ObLockRequest::is_valid() const
{
  return (is_lock_mode_valid(lock_mode_) &&
          is_op_type_valid(op_type_));
}

void ObLockRequest::set_to_unlock_type()
{
  if (is_unlock_request()) {
    LOG_WARN_RET(OB_INVALID_ARGUMENT, "it has been unlock request, no need to change", KPC(this));
  } else {
    switch (type_) {
    case ObLockMsgType::LOCK_OBJ_REQ: {
      type_ = ObLockMsgType::UNLOCK_OBJ_REQ;
      break;
    }
    case ObLockMsgType::LOCK_TABLE_REQ: {
      type_ = ObLockMsgType::UNLOCK_TABLE_REQ;
      break;
    }
    case ObLockMsgType::LOCK_PARTITION_REQ: {
      type_ = ObLockMsgType::UNLOCK_PARTITION_REQ;
      break;
    }
    case ObLockMsgType::LOCK_TABLET_REQ: {
      type_ = ObLockMsgType::UNLOCK_TABLET_REQ;
      break;
    }
    case ObLockMsgType::LOCK_ALONE_TABLET_REQ: {
      type_ = ObLockMsgType::UNLOCK_ALONE_TABLET_REQ;
      break;
    }
    default: {
      LOG_WARN_RET(OB_INVALID_ARGUMENT, "meet unexpected request type", KPC(this));
    }
    }
  }
}

void ObReplaceLockParam::reset()
{
  ObLockParam::reset();
  new_owner_id_.reset();
  new_lock_mode_ = NO_LOCK;
}

bool ObReplaceLockParam::is_valid() const
{
  return (ObLockParam::is_valid() &&
          is_lock_mode_valid(new_lock_mode_) &&
          new_owner_id_.is_valid());
}

void ObLockObjRequest::reset()
{
  ObLockRequest::reset();
  obj_type_ = ObLockOBJType::OBJ_TYPE_INVALID;
  obj_id_ = 0;
}

bool ObLockObjRequest::is_valid() const
{
  return (ObLockMsgType::LOCK_OBJ_REQ == type_ &&
          ObLockRequest::is_valid() &&
          is_lock_obj_type_valid(obj_type_) &&
          is_valid_id(obj_id_));
}

ObUnLockObjRequest::ObUnLockObjRequest() :
      ObLockObjRequest()
      {
        type_ = ObLockMsgType::UNLOCK_OBJ_REQ;
}

bool ObUnLockObjRequest::is_valid() const
{
  bool valid = true;
  valid = (ObLockRequest::is_valid() &&
           is_lock_obj_type_valid(obj_type_) &&
           is_valid_id(obj_id_));

  valid = valid && (ObLockMsgType::LOCK_OBJ_REQ == type_ ||
                    ObLockMsgType::UNLOCK_OBJ_REQ == type_);
  return valid;
}

void ObLockObjsRequest::reset()
{
  ObLockRequest::reset();
  objs_.reset();
  detect_func_no_ = INVALID_DETECT_TYPE;
  detect_param_.reset();
}

bool ObLockObjsRequest::is_valid() const
{
  bool is_valid = true;
  is_valid = (ObLockMsgType::LOCK_OBJ_REQ == type_ &&
              ObLockRequest::is_valid());
  for (int64_t i = 0; i < objs_.count() && is_valid; i++) {
    is_valid = is_valid && objs_.at(i).is_valid();
  }
  return is_valid;
}

int ObLockObjsRequest::assign(const ObLockObjRequest &arg)
{
  int ret = OB_SUCCESS;
  ObLockID lock_id;
  owner_id_ = arg.owner_id_;
  lock_mode_ = arg.lock_mode_;
  op_type_ = arg.op_type_;
  timeout_us_ = arg.timeout_us_;
  is_from_sql_ = arg.is_from_sql_;
  if (OB_FAIL(lock_id.set(arg.obj_type_, arg.obj_id_))) {
  } else if (OB_FAIL(objs_.push_back(lock_id))) {
  }
  return ret;
}

ObUnLockObjsRequest::ObUnLockObjsRequest()
  : ObLockObjsRequest()
{
  type_ = ObLockMsgType::UNLOCK_OBJ_REQ;
}

bool ObUnLockObjsRequest::is_valid() const
{
  bool is_valid = true;
  is_valid = (ObLockRequest::is_valid());
  for (int64_t i = 0; i < objs_.count() && is_valid; i++) {
    is_valid = is_valid && objs_.at(i).is_valid();
  }
  is_valid = is_valid && (ObLockMsgType::LOCK_OBJ_REQ == type_ ||
                          ObLockMsgType::UNLOCK_OBJ_REQ == type_);
  return is_valid;
}

void ObLockTableRequest::reset()
{
  ObLockRequest::reset();
  table_id_ = 0;
  detect_func_no_ = INVALID_DETECT_TYPE;
  detect_param_.reset();
}

bool ObLockTableRequest::is_valid() const
{
  return (ObLockMsgType::LOCK_TABLE_REQ == type_ &&
          ObLockRequest::is_valid() &&
          is_valid_id(table_id_));
}

ObUnLockTableRequest::ObUnLockTableRequest() : ObLockTableRequest()
{
  type_ = ObLockMsgType::UNLOCK_TABLE_REQ;
}

bool ObUnLockTableRequest::is_valid() const
{
  bool is_valid = true;
  is_valid = (ObLockRequest::is_valid() &&
              is_valid_id(table_id_) &&
              (ObLockMsgType::LOCK_TABLE_REQ == type_ ||
               ObLockMsgType::UNLOCK_TABLE_REQ == type_));
  return is_valid;
}

void ObLockPartitionRequest::reset()
{
  ObLockTableRequest::reset();
  part_object_id_ = 0;
}

bool ObLockPartitionRequest::is_valid() const
{
  return (ObLockMsgType::LOCK_PARTITION_REQ == type_ &&
          ObLockRequest::is_valid() &&
          is_valid_id(table_id_) &&
          is_valid_id(part_object_id_));
}

ObUnLockPartitionRequest::ObUnLockPartitionRequest()
  : ObLockPartitionRequest()
{
  type_ = ObLockMsgType::UNLOCK_PARTITION_REQ;
}

bool ObUnLockPartitionRequest::is_valid() const
{
  return ((ObLockMsgType::LOCK_PARTITION_REQ == type_ ||
           ObLockMsgType::UNLOCK_PARTITION_REQ == type_) &&
          ObLockRequest::is_valid() &&
          is_valid_id(table_id_) &&
          is_valid_id(part_object_id_));
}

void ObLockTabletRequest::reset()
{
  ObLockTableRequest::reset();
  tablet_id_.reset();
}

bool ObLockTabletRequest::is_valid() const
{
  return (ObLockMsgType::LOCK_TABLET_REQ == type_ &&
          ObLockRequest::is_valid() &&
          is_valid_id(table_id_) &&
          tablet_id_.is_valid());
}

ObUnLockTabletRequest::ObUnLockTabletRequest() : ObLockTabletRequest()
{
  type_ = ObLockMsgType::UNLOCK_TABLET_REQ;
}

bool ObUnLockTabletRequest::is_valid() const
{
  return ((ObLockMsgType::LOCK_TABLET_REQ == type_ ||
           ObLockMsgType::UNLOCK_TABLET_REQ == type_) &&
          ObLockRequest::is_valid() &&
          is_valid_id(table_id_) &&
          tablet_id_.is_valid());
}

void ObLockTabletsRequest::reset()
{
  ObLockTableRequest::reset();
  tablet_ids_.reset();
}

bool ObLockTabletsRequest::is_valid() const
{
  bool is_valid = true;
  is_valid = (ObLockMsgType::LOCK_TABLET_REQ == type_ &&
              ObLockRequest::is_valid() &&
              is_valid_id(table_id_));
  for (int64_t i = 0; i < tablet_ids_.count() && is_valid; i++) {
    is_valid = is_valid && tablet_ids_.at(i).is_valid();
  }
  return is_valid;
}

int ObLockTabletsRequest::assign(const ObLockTabletRequest &arg)
{
  int ret = OB_SUCCESS;
  owner_id_ = arg.owner_id_;
  lock_mode_ = arg.lock_mode_;
  op_type_ = arg.op_type_;
  timeout_us_ = arg.timeout_us_;
  is_from_sql_ = arg.is_from_sql_;
  if (OB_FAIL(tablet_ids_.push_back(arg.tablet_id_))) {
  }
  return ret;
}

ObUnLockTabletsRequest::ObUnLockTabletsRequest() : ObLockTabletsRequest()
{
  type_ = ObLockMsgType::UNLOCK_TABLET_REQ;
}

bool ObUnLockTabletsRequest::is_valid() const
{
  bool is_valid = true;
  is_valid = ((ObLockMsgType::LOCK_TABLET_REQ == type_ ||
               ObLockMsgType::UNLOCK_TABLET_REQ == type_) &&
              ObLockRequest::is_valid() &&
              is_valid_id(table_id_));
  for (int64_t i = 0; i < tablet_ids_.count() && is_valid; i++) {
    is_valid = is_valid && tablet_ids_.at(i).is_valid();
  }
  return is_valid;
}

void ObLockAloneTabletRequest::reset()
{
  ObLockTabletsRequest::reset();
}

bool ObLockAloneTabletRequest::is_valid() const
{
  bool is_valid = true;
  is_valid = (ObLockMsgType::LOCK_ALONE_TABLET_REQ == type_ &&
              ObLockRequest::is_valid());
  for (int64_t i = 0; i < tablet_ids_.count() && is_valid; i++) {
    is_valid = is_valid && tablet_ids_.at(i).is_valid();
  }
  return is_valid;
}

ObUnLockAloneTabletRequest::ObUnLockAloneTabletRequest() : ObLockAloneTabletRequest()
{
  type_ = ObLockMsgType::UNLOCK_ALONE_TABLET_REQ;
}

bool ObUnLockAloneTabletRequest::is_valid() const
{
  bool is_valid = true;
  is_valid = ((ObLockMsgType::LOCK_ALONE_TABLET_REQ == type_ ||
               ObLockMsgType::UNLOCK_ALONE_TABLET_REQ == type_) &&
              ObLockRequest::is_valid());
  for (int64_t i = 0; i < tablet_ids_.count() && is_valid; i++) {
    is_valid = is_valid && tablet_ids_.at(i).is_valid();
  }
  return is_valid;
}

OB_SERIALIZE_MEMBER(ObOutTransLockTableRequest, table_id_, lock_mode_, lock_owner_, timeout_us_);


ObInTransLockTableRequest::~ObInTransLockTableRequest()
{
}

OB_SERIALIZE_MEMBER(ObInTransLockTableRequest, type_, table_id_, lock_mode_, timeout_us_);

int ObInTransLockTableRequest::assign(const ObInTransLockTableRequest &arg)
{
  int ret = OB_SUCCESS;
  table_id_ = arg.table_id_;
  lock_mode_ = arg.lock_mode_;
  timeout_us_ = arg.timeout_us_;
  return ret;
}

OB_SERIALIZE_MEMBER_INHERIT(ObInTransLockTabletRequest, ObInTransLockTableRequest, tablet_id_);


OB_SERIALIZE_MEMBER(ObAdminRemoveLockOpArg, lock_op_);

int ObAdminRemoveLockOpArg::set(const ObTableLockOp &lock_op)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!lock_op.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    lock_op_ = lock_op;
  }
  return ret;
}



OB_SERIALIZE_MEMBER(ObAdminUpdateLockOpArg, lock_op_,
                    commit_version_, commit_scn_);

int ObAdminUpdateLockOpArg::set(const ObTableLockOp &lock_op,
                                const share::SCN &commit_version,
                                const share::SCN &commit_scn)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!lock_op.is_valid() ||
                  !commit_version.is_valid() ||
                  !commit_scn.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    lock_op_ = lock_op;
    commit_version_ = commit_version;
    commit_scn_ = commit_scn;
  }
  return ret;
}


    }
}
}
