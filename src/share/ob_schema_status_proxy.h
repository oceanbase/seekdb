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

#ifndef OCEANBASE_SHARE_OB_SCHEMA_STATUS_PROXY_H_
#define OCEANBASE_SHARE_OB_SCHEMA_STATUS_PROXY_H_

#include "share/ob_define.h"
#include "lib/oblog/ob_log.h"
#include "lib/oblog/ob_log_module.h"
#include "lib/utility/ob_print_utils.h"
#include "lib/container/ob_iarray.h"
#include "share/schema/ob_schema_struct.h"
#include "lib/lock/ob_spin_rwlock.h"
#include "lib/lock/ob_mutex.h"

namespace oceanbase::table_access { class SchemaStatusStorage; }

namespace oceanbase
{
namespace share
{

// dodge the bug : 
// all operation of __all_core_table must be single partition transaction
class ObSchemaStatusProxy
{
public:
  static const char *OB_ALL_SCHEMA_STATUS_TNAME;
  static const char *ROW_ID_CNAME;
  static const char *SNAPSHOT_TIMESTAMP_CNAME;
  static const char *READABLE_SCHEMA_VERSION_CNAME;
  static const char *CREATED_SCHEMA_VERSION_CNAME;
public:
  ObSchemaStatusProxy() : is_inited_(false) {}
  virtual ~ObSchemaStatusProxy() {}

  int init();


  int get_refresh_schema_status(
      share::schema::ObRefreshSchemaStatus &refresh_schema_status);

  int get_refresh_schema_status(
      common::ObIArray<share::schema::ObRefreshSchemaStatus> &refresh_schema_status_array);

  int load_refresh_schema_status();

  int set_runtime_schema_status(
    const share::schema::ObRefreshSchemaStatus &refresh_schema_status);


private:
  friend class table_access::SchemaStatusStorage;
  int check_inner_stat();
private:
  // Serialize durable reads and writes together with their cache publication.
  lib::ObMutex persistence_lock_;
  share::schema::ObRefreshSchemaStatus schema_status_cache_;
  mutable common::SpinRWLock schema_status_cache_lock_;
  bool is_inited_;
};

} // end namespace share
} // end namespace oceanbase
#endif
