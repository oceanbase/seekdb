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

#include <initializer_list>

#include "lib/utility/ob_smart_var.h"
#include "rootserver/ddl_task/ob_ddl_task.h"
#include "share/ob_server_struct.h"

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
  struct RecoveredTask
  {
    uint64_t table_id_;
    int64_t task_id_;
  };
  static int restore_dependent_tasks(
      common::hash::ObHashMap<uint64_t, ObDomainDependTaskStatus> &map,
      std::initializer_list<RecoveredTask> tasks);

  static int poll_vector_child_tasks(
      common::hash::ObHashMap<uint64_t, ObDomainDependTaskStatus> &map,
      bool log_ret, bool &child_task_failed, bool &state_finished);

  static int cancel_unfinished_vector_tasks(
      common::hash::ObHashMap<uint64_t, ObDomainDependTaskStatus> &map,
      ObLocalManagementService *local_management_service, int64_t &not_finished_cnt);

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
  template <typename ConstructIndexArg>
  static int prepare_vector_aux_table(
      bool &task_submitted, uint64_t &aux_table_id, int64_t &res_task_id,
      const common::TCRWLock &lock, const uint64_t &data_table_id, const int64_t &task_id,
      ObLocalManagementService *const &local_management_service,
      common::hash::ObHashMap<uint64_t, ObDomainDependTaskStatus> &map, const int map_num,
      const int64_t &snapshot_version, ConstructIndexArg construct_index_arg)
  {
    using namespace common;
    int ret = OB_SUCCESS;
    SMART_VAR(obcall::ObCreateIndexArg, index_arg) {
      if (OB_FAIL(construct_index_arg(index_arg))) {
      } else {
        ret = prepare_aux_table(task_submitted, aux_table_id, res_task_id, lock, data_table_id,
                                task_id, index_arg, local_management_service, map,
                                GCTX.self_addr(), map_num, snapshot_version);
      }
    }
    return ret;
  }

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
