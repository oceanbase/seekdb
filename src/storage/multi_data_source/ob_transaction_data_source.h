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

#pragma once

#include "lib/container/ob_se_array.h"
#include "lib/list/ob_list.h"
#include "lib/utility/ob_unify_serialize.h"
#include "lib/string/ob_string.h"
#include "share/scn.h"
#include "data_plane/transaction/ob_tx_seq.h"

namespace oceanbase
{

namespace transaction
{

enum class ObTxDataSourceType : int64_t
{
  UNKNOWN = -1,
  // for memory table
  MEM_TABLE = 0,
  // 1 was TABLE_LOCK. Reserved.
  // for log stream table(create log stream)
  LS_TABLE = 2,
  // 5 was DDL_BARRIER. Reserved; do not reuse.
  // Marker for DDL transactions consumed by the local Change Stream.
  DDL_TRANS = 6,
#define NEED_GENERATE_MDS_FRAME_CODE_FOR_TRANSACTION
#define _GENERATE_MDS_FRAME_CODE_FOR_TRANSACTION_(helper_class_name, buffer_ctx_type, ID, ENUM_NAME) ENUM_NAME = ID,
  #include "storage/multi_data_source/compile_utility/mds_register.h"
#undef _GENERATE_MDS_FRAME_CODE_FOR_TRANSACTION_
#undef NEED_GENERATE_MDS_FRAME_CODE_FOR_TRANSACTION
  MAX_TYPE = 100
};

inline bool uses_builtin_mds_notifier(const ObTxDataSourceType type)
{
  return ObTxDataSourceType::LS_TABLE == type
      || ObTxDataSourceType::DDL_TRANS == type;
}

enum class NotifyType : int64_t
{
  UNKNOWN = -1,
  REGISTER_SUCC = 0,
  ON_REDO = 1,
  TX_END = 2,
  ON_PREPARE = 3,
  ON_COMMIT = 4,
  ON_ABORT = 5
};

struct ObRegisterMdsFlag
{
  bool need_flush_redo_instantly_;
  share::SCN mds_base_scn_;

  ObRegisterMdsFlag() { reset(); }
  void reset()
  {
    need_flush_redo_instantly_ = false;
    mds_base_scn_.reset();
  }

  TO_STRING_KV(K(need_flush_redo_instantly_), K(mds_base_scn_));

  OB_UNIS_VERSION(1);
};

} // transaction

} // oceanbase
