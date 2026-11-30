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

#ifndef OCEANBASE_SHARE_DOMAIN_INDEX_BUILDER_UTIL_H_
#define OCEANBASE_SHARE_DOMAIN_INDEX_BUILDER_UTIL_H_

#include "rootserver/ddl_task/ob_ddl_task.h"

namespace oceanbase
{
namespace rootserver
{

struct ObDomainDependTaskStatus final
{
public:
ObDomainDependTaskStatus()
    : ret_code_(INT64_MAX), task_id_(0)
{}
~ObDomainDependTaskStatus() = default;
TO_STRING_KV(K_(task_id), K_(ret_code));
public:
int64_t ret_code_;
int64_t task_id_;
};

class ObDomainIndexBuilderUtil
{
public:
  static int record_domain_child_result(
      const bool is_inited,
      common::TCRWLock &lock,
      common::hash::ObHashMap<uint64_t, ObDomainDependTaskStatus> &dependent_task_result_map,
      const uint64_t child_task_key,
      const int ret_code);
  static int prepare_aux_table(bool &task_submitted,
                                uint64_t &aux_table_id,
                                int64_t &res_task_id,
                                const common::TCRWLock& lock,
                                const uint64_t& data_table_id,
                                const int64_t& task_id,
                                obcall::ObCreateIndexArg& index_arg,
                                rootserver::ObLocalManagementService *local_management_service,
                                common::hash::ObHashMap<uint64_t, ObDomainDependTaskStatus> &map,
                                const oceanbase::common::ObAddr &addr,
                                int map_num,
                                const int64_t snapshot_version);
  static int retrieve_complete_domain_index(const ObIArray<ObTableSchema> &shared_schema_array,
                                            const ObIArray<ObTableSchema> &domain_schema_array,
                                            const ObIArray<ObTableSchema> &aux_schema_array,
                                            ObArenaAllocator &allocator,
                                            const uint64_t new_data_table_id,
                                            ObIArray<ObTableSchema> &rebuid_index_schemas,
                                            const bool need_doc_id,
                                            const bool need_vid);

private:
  static int locate_aux_index_schema_by_name(const ObString &inner_index_name,
                                             const uint64_t new_data_table_id,
                                             const ObIArray<ObTableSchema> &domain_index_schemas,
                                             const share::schema::ObIndexType type,
                                             ObArenaAllocator &allocator,
                                             int64_t &index_aux_schema_idx);
};


}//end namespace rootserver
}//end namespace oceanbase

#endif //OCEANBASE_SHARE_DOMAIN_INDEX_BUILDER_UTIL_H_
