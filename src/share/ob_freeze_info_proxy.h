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

#ifndef OCEANBASE_SHARE_OB_FREEZE_INFO_PROXY_H_
#define OCEANBASE_SHARE_OB_FREEZE_INFO_PROXY_H_

#include "lib/ob_define.h"
#include "share/ob_define.h"
#include "lib/string/ob_string.h"
#include "lib/lock/ob_spin_lock.h"
#include "lib/string/ob_sql_string.h"
#include "lib/time/ob_time_utility.h"
#include "lib/queue/ob_fixed_queue.h"
#include "common/storage/ob_freeze_define.h"
#include "share/ob_version_parser.h"
#include "share/scn.h"
#include "share/ob_schema_version_info.h"

namespace oceanbase
{
namespace common
{
class ObMySQLProxy;
class ObMySQLTransaction;
class ObISQLClient;
class ObAddr;
namespace sqlclient
{
class ObMySQLResult;
}
}
namespace share
{
/*
 * the columns of __all_freeze_info are as follows:
 * | frozen_scn | schema_version | data_version |
 * we make sure the row_id of __all_freeze_info equals to frozen_scn
 */
struct ObFreezeInfo
{
  ObFreezeInfo()
    : frozen_scn_(),
      schema_version_(INVALID_SCHEMA_VERSION), 
      data_version_(0)
  {}
  ObFreezeInfo(const SCN &frozen_scn,
                       const int64_t schema_version,
                       const int64_t data_version)
    : schema_version_(schema_version),
      data_version_(data_version)
  {
    frozen_scn_ = frozen_scn;
  }

  void assign(const ObFreezeInfo &other)
  {
    frozen_scn_ = other.frozen_scn_;
    schema_version_ = other.schema_version_;
    data_version_ = other.data_version_;
  }

  void reset()
  {
    frozen_scn_.reset();
    schema_version_ = INVALID_SCHEMA_VERSION;
    data_version_ = 0;
  }

  void set_initial_value(const int64_t data_version)
  {
    schema_version_ = ORIGIN_SCHEMA_VERSION;
    data_version_ = data_version;
    frozen_scn_ = share::SCN::base_scn();
  }

  bool is_valid() const
  {
    return (frozen_scn_.is_valid())
           && (schema_version_ > INVALID_SCHEMA_VERSION);
  }

  bool operator ==(const ObFreezeInfo &other) const
  {
    return ((this == &other)
            || ((this->frozen_scn_ == other.frozen_scn_)
            && (this->schema_version_ == other.schema_version_)
            && (this->data_version_ == other.data_version_)));
  }

  TO_STRING_KV(N_FROZEN_VERSION, frozen_scn_, K_(schema_version),
               K_(data_version));

  static const int64_t INVALID_SCHEMA_VERSION = 0;
  static const int64_t ORIGIN_SCHEMA_VERSION = 1;

  static const uint64_t ZERO_FROZEN_SCN_VAL = 0;
  static const uint64_t INITIAL_FROZEN_SCN_VAL = 1;
  static const uint64_t INVALID_FROZEN_SCN_VAL = UINT64_MAX;

  SCN frozen_scn_;
  int64_t schema_version_;
  int64_t data_version_;

  OB_UNIS_VERSION(1);
};

// Standalone reads use a committed storage snapshot.
int read_latest_freeze_info(ObFreezeInfo &info);
int read_freeze_info_since(const SCN &lower, common::ObIArray<ObFreezeInfo> &rows);
int read_frozen_scn_at_or_before(const SCN &upper, SCN &scn);

class ObFreezeInfoProxy
{
public:
  int get_max_freeze_info(common::ObISQLClient &trans, ObFreezeInfo &info);
  int get_all_freeze_info(common::ObISQLClient &trans, common::ObIArray<ObFreezeInfo> &rows);
  int set_freeze_info(common::ObISQLClient &trans, const ObFreezeInfo &info);
  int batch_delete(common::ObISQLClient &trans, const SCN &upper);

private:
  int construct_frozen_status_(common::sqlclient::ObMySQLResult &result, ObFreezeInfo &info);
};

} // end namespace share
} // end namespace oceanbase

#endif // OCEANBASE_SHARE_OB_FREEZE_INFO_PROXY_H_
