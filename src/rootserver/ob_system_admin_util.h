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

#ifndef OCEANBASE_ROOTSERVER_OB_SYSTEM_ADMIN_UTIL_H_
#define OCEANBASE_ROOTSERVER_OB_SYSTEM_ADMIN_UTIL_H_

#include <stdlib.h>
#include "lib/hash/ob_hashset.h"
#include "lib/utility/ob_macro_utils.h"
#include "common/ob_role.h"
#include "share/config/ob_server_config.h"
#include "share/ob_rpc_struct.h"
#include "share/schema/ob_schema_struct.h"

// system admin command (alter system ...) execute

namespace oceanbase
{
namespace common
{
class ObMySQLProxy;
class ObConfigManager;
}

namespace obcall
{
struct ObAdminSetConfigArg;
struct Bool;
}

namespace share
{
namespace schema
{
class ObMultiVersionSchemaService;
class ObTableSchema;
class ObSchemaGetterGuard;
}
}

namespace rootserver
{
class ObDDLService;
class ObLocalManagementService;
namespace config_error
{
const static char * const NOT_ALLOW_ENABLE_ONE_PHASE_COMMIT_FOR_PRIMARY = "Cannot enable one phase commit while the primary cluster has standby cluster";
const static char * const NOT_ALLOW_ENABLE_ONE_PHASE_COMMIT_FOR_STANDBY = "Cannot enable one phase commit on standby cluster";
const static char * const NOT_ALLOW_ENABLE_ONE_PHASE_COMMIT_FOR_INVALID = "Cannot enable one phase commit on invalid cluster";
const static char * const NOT_ALLOW_ENABLE_ONE_PHASE_COMMIT = "enable_one_phase_commit not supported";
};

class ObAdminSetConfig
{
public:
  ObAdminSetConfig(ObLocalManagementService &service, common::ObConfigManager &manager)
      : service_(service), manager_(manager) {}

  int execute(obcall::ObAdminSetConfigArg &arg);

private:
  int verify_config(obcall::ObAdminSetConfigArg &arg);
  int update_config(obcall::ObAdminSetConfigArg &arg);
  int update_sys_config_(const obcall::ObAdminSetConfigItem &item,
                         obcall::ObAdminSetConfigArg &arg);

private:
  ObLocalManagementService &service_;
  common::ObConfigManager &manager_;
  DISALLOW_COPY_AND_ASSIGN(ObAdminSetConfig);
};

#define OB_INNER_JOB_DEF(JOB)                                \
    JOB(INVALID_INNER_JOB, = 0)                              \
    JOB(ROOT_INSPECTION,)                                    \
    JOB(IO_CALIBRATION,)                                      \
    JOB(MAX_INNER_JOB,)

DECLARE_ENUM(ObInnerJob, inner_job, OB_INNER_JOB_DEF);

} // end namespace rootserver
} // end namespace oceanbase

#endif // OCEANBASE_ROOTSERVER_OB_SYSTEM_ADMIN_UTIL_H_
