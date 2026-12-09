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

#ifndef OCEANBASE_STORAGE_TABLELOCK_OB_TABLE_LOCK_RPC_STRUCT_H_
#define OCEANBASE_STORAGE_TABLELOCK_OB_TABLE_LOCK_RPC_STRUCT_H_

#include "storage/tablelock/ob_table_lock_owner_id.h"
#include "lib/utility/ob_unify_serialize.h"

#include "common/ob_tablet_id.h"
#include "storage/tablelock/ob_table_lock_common.h"
#include "storage/tablelock/ob_table_lock_live_detect_func.h"
#include "storage/concurrency_control/ob_transaction_types.h"

namespace oceanbase
{

namespace share
{
}

namespace transaction
{

namespace tablelock
{

enum ObTableLockTaskType
{
  INVALID_LOCK_TASK_TYPE = -1,
  LOCK_TABLE = 0,
  UNLOCK_TABLE = 1,
  LOCK_TABLET = 2,
  UNLOCK_TABLET = 3,
  PRE_CHECK_TABLET = 4,
  LOCK_PARTITION = 5,
  UNLOCK_PARTITION = 6,
  LOCK_SUBPARTITION = 7,
  UNLOCK_SUBPARTITION = 8,
  LOCK_OBJECT = 9,
  UNLOCK_OBJECT = 10,
  LOCK_DDL_TABLE = 11,     // unused
  UNLOCK_DDL_TABLE = 12,   // unused
  LOCK_DDL_TABLET = 13,    // unused
  UNLOCK_DDL_TABLET = 14,  // unused
  LOCK_ALONE_TABLET = 15,
  UNLOCK_ALONE_TABLET = 16,
  ADD_LOCK_INTO_QUEUE = 17,
  REPLACE_LOCK_TABLE = 18,
  REPLACE_LOCK_TABLETS = 19,
  REPLACE_LOCK_PARTITION = 20,
  REPLACE_LOCK_SUBPARTITION = 21,
  REPLACE_LOCK_OBJECTS = 22,
  REPLACE_LOCK_ALONE_TABLET = 23,
  REPLACE_ALL_LOCKS = 24,
  ADD_LOCK_INTO_QUEUE_WITHOUT_CHECK = 25,
  MAX_TASK_TYPE,
};

static inline bool is_unlock_task(const ObTableLockTaskType &task_type)
{
  return (UNLOCK_TABLE == task_type || UNLOCK_PARTITION == task_type || UNLOCK_SUBPARTITION == task_type
          || UNLOCK_TABLET == task_type || UNLOCK_OBJECT == task_type || UNLOCK_ALONE_TABLET == task_type
          || UNLOCK_DDL_TABLE == task_type || UNLOCK_DDL_TABLET == task_type);
}

static inline bool is_replace_lock_task(const ObTableLockTaskType &task_type)
{
  return (REPLACE_LOCK_TABLE == task_type || REPLACE_LOCK_PARTITION == task_type
          || REPLACE_LOCK_SUBPARTITION == task_type || REPLACE_LOCK_TABLETS == task_type
          || REPLACE_LOCK_OBJECTS == task_type || REPLACE_LOCK_ALONE_TABLET == task_type);
}

static inline bool is_tablet_lock_task(const ObTableLockTaskType &task_type)
{
  return (LOCK_TABLET == task_type || UNLOCK_TABLET == task_type || LOCK_ALONE_TABLET == task_type
          || UNLOCK_ALONE_TABLET == task_type || REPLACE_LOCK_TABLETS == task_type
          || REPLACE_LOCK_ALONE_TABLET == task_type);
}

static inline bool is_obj_lock_task(const ObTableLockTaskType &task_type)
{
  return (LOCK_OBJECT == task_type || UNLOCK_OBJECT == task_type || REPLACE_LOCK_OBJECTS == task_type);
}

struct ObLockParam
{
  OB_UNIS_VERSION_V(1);
public:
  ObLockParam() :
      lock_id_(),
      lock_mode_(NO_LOCK),
      owner_id_(ObTableLockOwnerID::default_owner()),
      op_type_(UNKNOWN_TYPE),
      is_deadlock_avoid_enabled_(false),
      is_try_lock_(true),
      expired_time_(0),
      schema_version_(-1),
      is_for_replace_(false),
      lock_priority_(ObTableLockPriority::NORMAL),
      is_two_phase_lock_(false)
  {}
  virtual ~ObLockParam() { reset(); }
  void reset();
  int set(const ObLockID &lock_id,
          const ObTableLockMode lock_mode,
          const ObTableLockOwnerID &owner_id,
          const ObTableLockOpType op_type,
          const int64_t schema_version,
          const bool is_deadlock_avoid_enabled = false,
          const bool is_try_lock = true,
          const int64_t expired_time = 0,
          const bool is_for_replace = false);
  bool is_valid() const;
  TO_STRING_KV(K_(lock_id),
               K_(lock_mode),
               K_(owner_id),
               K_(op_type),
               K_(is_deadlock_avoid_enabled),
               K_(is_try_lock),
               K_(expired_time),
               K_(schema_version),
               K_(lock_priority),
               K_(is_two_phase_lock),
               K_(is_for_replace));
  ObLockID lock_id_;
  ObTableLockMode lock_mode_;
  ObTableLockOwnerID owner_id_;
  ObTableLockOpType op_type_;
  // whether use deadlock avoid or not.
  bool is_deadlock_avoid_enabled_;
  // while a lock/unlock conflict occur, return immediately if
  // true, else retry until expired_time_.
  bool is_try_lock_;
  // wait until this time if it is not try lock/unlock op.
  int64_t expired_time_;
  // current schema version
  int64_t schema_version_;
  bool is_for_replace_;
  ObTableLockPriority lock_priority_;
  bool is_two_phase_lock_;
};

struct ObReplaceLockParam : public ObLockParam
{
  OB_UNIS_VERSION_V(1);

public:
  ObReplaceLockParam() : ObLockParam(), new_lock_mode_(NO_LOCK), new_owner_id_() { is_for_replace_ = true; }
  virtual ~ObReplaceLockParam() { reset(); }
  void reset();
  bool is_valid() const;
  INHERIT_TO_STRING_KV("ObLockParam", ObLockParam, K_(new_lock_mode), K_(new_owner_id));

  ObTableLockMode new_lock_mode_;
  ObTableLockOwnerID new_owner_id_;
};

struct ObLockRequest
{
  OB_UNIS_VERSION_V(1);
public:
  enum class ObLockMsgType
  {
    UNKNOWN_MSG_TYPE        = 0,
    INTRANS_LOCK_TABLE_REQ  = 1, // reserved for old LockTableMsg
    INTRANS_LOCK_TABLET_REQ = 2, // reserved for old LockTableMsg
    LOCK_OBJ_REQ =            3,
    LOCK_TABLE_REQ =          4,
    LOCK_PARTITION_REQ =      5,
    LOCK_TABLET_REQ =         6,
    LOCK_ALONE_TABLET_REQ =   7,
    UNLOCK_OBJ_REQ =          8,
    UNLOCK_TABLE_REQ =        9,
    UNLOCK_PARTITION_REQ =    10,
    UNLOCK_TABLET_REQ =       11,
    UNLOCK_ALONE_TABLET_REQ = 12,
  };

public:
  ObLockRequest() :
    type_(ObLockMsgType::UNKNOWN_MSG_TYPE),
    owner_id_(ObTableLockOwnerID::default_owner()),
    lock_mode_(NO_LOCK),
    op_type_(UNKNOWN_TYPE),
    timeout_us_(0),
    is_from_sql_(false),
    lock_priority_(ObTableLockPriority::NORMAL) // default priority should be normal
  {}
  virtual ~ObLockRequest() { reset(); }
  virtual void reset();
  virtual bool is_valid() const;
  virtual ObTableLockTaskType get_task_type() const { return INVALID_LOCK_TASK_TYPE; }
  bool is_unlock_request() const
  {
    return (ObLockMsgType::UNLOCK_OBJ_REQ == type_ ||
            ObLockMsgType::UNLOCK_TABLE_REQ == type_ ||
            ObLockMsgType::UNLOCK_PARTITION_REQ == type_ ||
            ObLockMsgType::UNLOCK_TABLET_REQ == type_ ||
            ObLockMsgType::UNLOCK_ALONE_TABLET_REQ == type_);
  }
  bool is_lock_request() const
  {
    return !is_unlock_request();
  }
  void set_to_unlock_type();
  VIRTUAL_TO_STRING_KV(K_(type), K_(owner_id), K_(lock_mode), K_(op_type), K_(timeout_us),
                       K_(is_from_sql), K_(lock_priority));
public:
  ObLockMsgType type_;
  ObTableLockOwnerID owner_id_;
  ObTableLockMode lock_mode_;
  ObTableLockOpType op_type_;
  int64_t timeout_us_;
  bool is_from_sql_;
  ObTableLockPriority lock_priority_;
};
using ObUnLockRequest = ObLockRequest;

struct ObLockObjRequest : public ObLockRequest
{
  OB_UNIS_VERSION_V(1);
public:
  ObLockObjRequest() :
      ObLockRequest(),
      obj_type_(ObLockOBJType::OBJ_TYPE_INVALID),
      obj_id_(0)
  { type_ = ObLockMsgType::LOCK_OBJ_REQ; }
  virtual ~ObLockObjRequest() { reset(); }
  virtual void reset();
  virtual bool is_valid() const;
  virtual ObTableLockTaskType get_task_type() const { return LOCK_OBJECT; }
  INHERIT_TO_STRING_KV("ObLockRequest", ObLockRequest, K_(obj_type), K_(obj_id));
public:
  // which object should we lock
  ObLockOBJType obj_type_;
  uint64_t obj_id_;
};

struct ObUnLockObjRequest : ObLockObjRequest
{
public:
  ObUnLockObjRequest();
  virtual ~ObUnLockObjRequest() { reset(); }
  virtual bool is_valid() const;
  virtual ObTableLockTaskType get_task_type() const { return UNLOCK_OBJECT; }
};

struct ObLockObjsRequest : public ObLockRequest
{
  OB_UNIS_VERSION_V(1);
public:
  ObLockObjsRequest()
    : ObLockRequest(),
      objs_(),
      detect_func_no_(INVALID_DETECT_TYPE),
      detect_param_()
  { type_ = ObLockMsgType::LOCK_OBJ_REQ; }
  virtual ~ObLockObjsRequest() { reset(); }
  virtual void reset();
  virtual bool is_valid() const;
  virtual ObTableLockTaskType get_task_type() const { return LOCK_OBJECT; }
  int assign(const ObLockObjRequest &arg);
  INHERIT_TO_STRING_KV("ObLockRequest", ObLockRequest,
                       K_(objs), K_(detect_func_no), K_(detect_param));
public:
  // which objects should we lock
  common::ObSEArray<ObLockID, 2> objs_;
  ObTableLockDetectType detect_func_no_;
  ObString detect_param_;
};

struct ObUnLockObjsRequest : public ObLockObjsRequest
{
public:
  ObUnLockObjsRequest();
  virtual ~ObUnLockObjsRequest() { reset(); }
  virtual bool is_valid() const;
  virtual ObTableLockTaskType get_task_type() const { return UNLOCK_OBJECT; }
};

struct ObLockTableRequest : public ObLockRequest
{
  OB_UNIS_VERSION_V(1);
public:
  ObLockTableRequest()
    : ObLockRequest(),
      table_id_(0),
      detect_func_no_(INVALID_DETECT_TYPE),
      detect_param_()
  { type_ = ObLockMsgType::LOCK_TABLE_REQ; }
  virtual ~ObLockTableRequest() { reset(); }
  virtual void reset();
  virtual bool is_valid() const;
  virtual ObTableLockTaskType get_task_type() const { return LOCK_TABLE; }
  INHERIT_TO_STRING_KV("ObLockRequest", ObLockRequest,
                       K_(table_id), K_(detect_func_no), K_(detect_param));
public:
  // which table should we lock
  uint64_t table_id_;
  ObTableLockDetectType detect_func_no_;
  ObString detect_param_;
};

struct ObUnLockTableRequest : public ObLockTableRequest
{
public:
  ObUnLockTableRequest();
  virtual ~ObUnLockTableRequest() { reset(); }
  virtual bool is_valid() const;
  virtual ObTableLockTaskType get_task_type() const { return UNLOCK_TABLE; }
};

struct ObLockPartitionRequest : public ObLockTableRequest
{
  OB_UNIS_VERSION_V(1);
public:
  ObLockPartitionRequest() : ObLockTableRequest(), part_object_id_(0), is_sub_part_(false)
  { type_ = ObLockMsgType::LOCK_PARTITION_REQ; }
  virtual ~ObLockPartitionRequest() { reset(); }
  virtual void reset();
  virtual bool is_valid() const;
  virtual ObTableLockTaskType get_task_type() const
  {
    if (is_sub_part_) {
      return LOCK_SUBPARTITION;
    } else {
      return LOCK_PARTITION;
    }
  }
  INHERIT_TO_STRING_KV("ObLockTableRequest", ObLockTableRequest, K_(part_object_id));
public:
  uint64_t part_object_id_;
  bool is_sub_part_;
};

struct ObUnLockPartitionRequest : public ObLockPartitionRequest
{
public:
  ObUnLockPartitionRequest();
  virtual ~ObUnLockPartitionRequest() { reset(); }
  virtual bool is_valid() const;
  virtual ObTableLockTaskType get_task_type() const {
    if (is_sub_part_) {
      return UNLOCK_SUBPARTITION;
    } else {
      return UNLOCK_PARTITION;
    }
  }
};

struct ObLockTabletRequest : public ObLockTableRequest
{
  OB_UNIS_VERSION_V(1);
public:
  ObLockTabletRequest() : tablet_id_()
  { type_ = ObLockMsgType::LOCK_TABLET_REQ; }
  virtual ~ObLockTabletRequest() { reset(); }
  virtual void reset();
  virtual bool is_valid() const;
  virtual ObTableLockTaskType get_task_type() const { return LOCK_TABLET; }
  INHERIT_TO_STRING_KV("ObLockTableRequest", ObLockTableRequest, K_(tablet_id));
public:
  common::ObTabletID tablet_id_;
};

struct ObUnLockTabletRequest : public ObLockTabletRequest
{
public:
  ObUnLockTabletRequest();
  virtual ~ObUnLockTabletRequest() { reset(); }
  virtual bool is_valid() const;
  virtual ObTableLockTaskType get_task_type() const { return UNLOCK_TABLET; }
};

struct ObLockTabletsRequest : public ObLockTableRequest
{
  OB_UNIS_VERSION_V(1);
public:
  ObLockTabletsRequest() : tablet_ids_()
  { type_ = ObLockMsgType::LOCK_TABLET_REQ; }
  virtual ~ObLockTabletsRequest() { reset(); }
  virtual void reset();
  virtual bool is_valid() const;
  virtual ObTableLockTaskType get_task_type() const { return LOCK_TABLET; }
  int assign(const ObLockTabletRequest &arg);
  INHERIT_TO_STRING_KV("ObLockTableRequest", ObLockTableRequest, K_(tablet_ids));
 public:
  common::ObTabletIDArray tablet_ids_;
};

struct ObUnLockTabletsRequest : public ObLockTabletsRequest
{
public:
  ObUnLockTabletsRequest();
  virtual ~ObUnLockTabletsRequest() { reset(); }
  virtual bool is_valid() const;
  virtual ObTableLockTaskType get_task_type() const { return UNLOCK_TABLET; }
};

struct ObLockAloneTabletRequest : public ObLockTabletsRequest
{
  OB_UNIS_VERSION_V(1);
public:
  ObLockAloneTabletRequest()
  { type_ = ObLockMsgType::LOCK_ALONE_TABLET_REQ; }
  virtual ~ObLockAloneTabletRequest() { reset(); }
  virtual void reset();
  virtual bool is_valid() const;
  virtual ObTableLockTaskType get_task_type() const { return LOCK_ALONE_TABLET; }
};

struct ObUnLockAloneTabletRequest : public ObLockAloneTabletRequest
{
public:
  ObUnLockAloneTabletRequest();
  virtual ~ObUnLockAloneTabletRequest() { reset(); }
  virtual bool is_valid() const;
  virtual ObTableLockTaskType get_task_type() const { return UNLOCK_ALONE_TABLET; }
};

// --------------------- used for client request ------------------------------
struct ObOutTransLockTableRequest
{
  OB_UNIS_VERSION(1);
public:
  ObOutTransLockTableRequest()
    : table_id_(),
    lock_mode_(),
    lock_owner_(),
    timeout_us_() {}
  ~ObOutTransLockTableRequest() {}

  TO_STRING_KV(K(table_id_), K(lock_mode_), K(lock_owner_), K(timeout_us_));

  uint64_t table_id_;
  ObTableLockMode lock_mode_;
  ObTableLockOwnerID lock_owner_;
  int64_t timeout_us_;
};

// the content of out trans unlock request is the same of lock request.
using ObOutTransUnLockTableRequest = ObOutTransLockTableRequest;

struct ObInTransLockTableRequest
{
  OB_UNIS_VERSION_V(1);
public:
  enum class ObLockTableMsgType
  {
    UNKNOWN_MSG_TYPE        = 0,
    INTRANS_LOCK_TABLE_REQ  = 1,
    INTRANS_LOCK_TABLET_REQ = 2,
    INTRANS_LOCK_OBJ_REQ    = 3,
  };
public:
  ObInTransLockTableRequest()
    : table_id_(),
      lock_mode_(),
      timeout_us_()
  { type_ = ObLockTableMsgType::INTRANS_LOCK_TABLE_REQ; }
  virtual ~ObInTransLockTableRequest();
  int assign(const ObInTransLockTableRequest &arg);

  VIRTUAL_TO_STRING_KV(K_(type), K_(table_id), K_(lock_mode), K_(timeout_us));

  ObLockTableMsgType type_;
  uint64_t table_id_; // as obj_id when lock_obj
  ObTableLockMode lock_mode_;
  int64_t timeout_us_;
};

struct ObInTransLockTabletRequest : public ObInTransLockTableRequest
{
  OB_UNIS_VERSION(1);
public:
  ObInTransLockTabletRequest() : ObInTransLockTableRequest(), tablet_id_()
  { type_ = ObLockTableMsgType::INTRANS_LOCK_TABLET_REQ; }
  ~ObInTransLockTabletRequest() { tablet_id_.reset(); }
  INHERIT_TO_STRING_KV("ObInTransLockTableRequest", ObInTransLockTableRequest, K_(tablet_id));
public:
  common::ObTabletID tablet_id_;
};

struct ObAdminRemoveLockOpArg
{
  OB_UNIS_VERSION(1);
public:
  ObAdminRemoveLockOpArg() : lock_op_() {}
  ~ObAdminRemoveLockOpArg() {}
  int set(const ObTableLockOp &lock_op);
  TO_STRING_KV(K_(lock_op));
public:
  ObTableLockOp lock_op_;
};

struct ObAdminUpdateLockOpArg
{
  OB_UNIS_VERSION(1);
public:
  ObAdminUpdateLockOpArg()
    : lock_op_(),
      commit_version_(),
      commit_scn_()
  {}
  ~ObAdminUpdateLockOpArg()
  {
    commit_version_.reset();
    commit_scn_.reset();
  }
  int set(const ObTableLockOp &lock_op,
          const share::SCN &commit_version,
          const share::SCN &commit_scn);
  TO_STRING_KV(K_(lock_op), K_(commit_version), K_(commit_scn));
public:
  ObTableLockOp lock_op_;
  share::SCN commit_version_;
  share::SCN commit_scn_;
};

} // namespace tablelock
} // namespace transaction
} // namespace oceanbase


#endif /* OCEANBASE_STORAGE_TABLELOCK_OB_TABLE_LOCK_RPC_STRUCT_H_ */
