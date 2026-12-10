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

#ifndef OCEANBASE_OBSERVER_OMT_OB_AI_SERVICE_H_
#define OCEANBASE_OBSERVER_OMT_OB_AI_SERVICE_H_

#include "share/ai_service/ob_ai_service_struct.h"
#include "share/rc/ob_server_runtime.h"
#include "lib/lock/ob_tc_rwlock.h"
#include "lib/container/ob_se_array.h"
#include "sql/privilege_check/ob_ai_model_priv_util.h"
#include "share/ob_server_struct.h"
#include "lib/worker.h"

namespace oceanbase
{
namespace common
{
class ObStoreRowkey;
}
namespace share
{
namespace schema
{
class ObDatabaseSchema;
class ObTableSchema;
class ObAIColumnSchema;
}
}
namespace observer
{
class ObInnerSQLConnection;
}
namespace omt
{

// Strings belong to the batch allocator. The key belongs to its change-stream batch.
struct AIColumnResult
{
  uint64_t table_id_;
  uint64_t column_id_;
  int64_t spec_version_;
  const common::ObStoreRowkey *rowkey_;
  common::ObString request_hex_;
  common::ObString result_hex_;
  int evaluation_error_;
};

int evaluate_ai_column_change(observer::ObInnerSQLConnection &conn,
                              const share::schema::ObDatabaseSchema &database,
                              const share::schema::ObTableSchema &table,
                              const share::schema::ObAIColumnSchema &definition,
                              const common::ObStoreRowkey &rowkey,
                              common::ObIAllocator &allocator,
                              AIColumnResult &result, bool &publish);
int scan_ai_column_baseline(observer::ObInnerSQLConnection &writer,
                            const share::schema::ObDatabaseSchema &database,
                            const share::schema::ObTableSchema &table,
                            const share::schema::ObAIColumnSchema &definition);
int publish_ai_column_change(observer::ObInnerSQLConnection &conn, const AIColumnResult &result);


class ObAiServiceGuard
{
public:
  ObAiServiceGuard();
  ~ObAiServiceGuard();
  int get_ai_endpoint_by_ai_model_name(const common::ObString &ai_model_name, const share::ObAiModelEndpointInfo *&endpoint_info, bool need_check = true);
private:
  int check_access_privilege();
  ObArenaAllocator local_allocator_;
  DISALLOW_COPY_AND_ASSIGN(ObAiServiceGuard);
};

class ObAiService
{
public:
  ObAiService() = default;
  int get_ai_service_guard(ObAiServiceGuard &ai_service_guard);
private:
  DISALLOW_COPY_AND_ASSIGN(ObAiService);
};

} // namespace omt
} // namespace oceanbase

#endif // OCEANBASE_OBSERVER_OMT_OB_AI_SERVICE_H_
