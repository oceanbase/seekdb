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
 #include "rust/config.h"
 #include "rust/sql_command.h"
#include "rootserver/ddl/ob_create_view_helper.h"
 #include "rootserver/ob_table_creator.h"
 #include "sql/resolver/ddl/ob_create_view_resolver.h"
 #include "share/schema/ob_multi_version_schema_service.h"
 #include "share/schema/ob_table_sql_service.h"
 #include "share/schema/ob_trigger_sql_service.h"
 #include "share/schema/ob_priv_sql_service.h"
 #include "rootserver/ddl_task/ob_ddl_scheduler.h"
 #include "storage/compaction/ob_compaction_schedule_util.h"
 #include "rootserver/ddl_task/ob_sys_ddl_util.h" // for ObSysDDLSchedulerUtil
 #include "share/ob_rpc_struct.h"
 using namespace oceanbase::lib;
 using namespace oceanbase::common;
 using namespace oceanbase::share;
 using namespace oceanbase::share::schema;
 using namespace oceanbase::rootserver;

ObCreateViewHelper::ObCreateViewHelper(
    share::schema::ObMultiVersionSchemaService *schema_service,
    const obcall::ObCreateTableArg &arg_,
    obcall::ObCreateTableRes &res)
  : ObDDLHelper(schema_service, "create view"),
    arg_(arg_),
    res_(res),
    new_view_schema_(nullptr),
    ddl_stmt_str_(),
    database_schema_(nullptr),
    orig_table_id_(OB_INVALID_ID),
    orig_table_schema_(nullptr),
    dep_objs_(),
    dep_views_(),
    trigger_infos_(),
    obj_privs_(),
    raw_obj_privs_()
{}

ObCreateViewHelper::~ObCreateViewHelper()
{
}


 int ObCreateViewHelper::init_()
 {
   int ret = OB_SUCCESS;
   if (OB_FAIL(check_inner_stat_())) {
   } else if (OB_UNLIKELY(USER_VIEW != arg_.schema_.get_table_type())) {
     ret = OB_NOT_SUPPORTED;
   } else if (OB_UNLIKELY(OB_INVALID_ID != arg_.schema_.get_table_id())) {
     ret = OB_NOT_SUPPORTED;
   } else if (OB_UNLIKELY(OB_INVALID_ID != arg_.schema_.get_tablespace_id())) {
     ret = OB_NOT_SUPPORTED;
   } else if (OB_UNLIKELY(PARTITION_LEVEL_ZERO != arg_.schema_.get_part_level())) {
     ret = OB_NOT_SUPPORTED;
   }
   return ret;
 }

int ObCreateViewHelper::check_schemas_()
{
  int ret = OB_SUCCESS;
  uint64_t database_id = OB_INVALID_ID;
  if (OB_FAIL(check_database_legitimacy_(arg_.db_name_, database_id))) {
  } else if (database_id != arg_.schema_.get_database_id()) {
    ret = OB_ERR_PARALLEL_DDL_CONFLICT;
  } else if (OB_FAIL(check_view_name_())) {
  } else if (OB_FAIL(fetch_view_dependencies_())) {
  } else if (OB_FAIL(check_create_view_dependencies_(arg_))) {
  }
  return ret;
}

namespace oceanbase::sql::command
{
struct ViewNameCatalog
{
  ObSchemaGuardWrapper &guard;
  const obcall::ObCreateTableArg &arg;
};

ViewMockParent lookup_view_mock_parent(ViewNameCatalog &catalog) noexcept
{
  const auto &schema = catalog.arg.schema_;
  uint64_t id = OB_INVALID_ID;
  const int32_t code = catalog.guard.get_mock_fk_parent_table_id(
      schema.get_database_id(), schema.get_table_name_str(), id);
  return {code, id != OB_INVALID_ID};
}

ViewTargetLookup lookup_view_target(ViewNameCatalog &catalog) noexcept
{
  const auto &schema = catalog.arg.schema_;
  uint64_t id = OB_INVALID_ID;
  ObTableType table_type = MAX_TABLE_TYPE;
  int64_t version = OB_INVALID_VERSION;
  const int32_t code = catalog.guard.get_table_id(
      schema.get_database_id(), schema.get_session_id(), schema.get_table_name_str(), id, table_type, version);
  auto kind = ViewTargetKind::Other;
  if (table_type == USER_VIEW) {
    kind = ViewTargetKind::UserView;
  } else if (table_type == SYSTEM_VIEW) {
    kind = ViewTargetKind::SystemView;
  }
  return {code, id != OB_INVALID_ID, id, kind};
}

bool may_replace_system_view(const ViewNameCatalog &) noexcept
{
  return config::enable_sys_table_ddl();
}
} // namespace oceanbase::sql::command

int ObCreateViewHelper::check_view_name_()
{
  using namespace oceanbase::sql::command;
  const auto &database_name = arg_.db_name_;
  const auto &table_name = arg_.schema_.get_table_name_str();
  ViewNameCatalog catalog{schema_guard_wrapper_, arg_};
  const auto result = admit_create_view_name(catalog, arg_.if_not_exist_, arg_.is_alter_view_);
  switch (result.status) {
    case ViewNameStatus::Ready:
      if (result.has_existing) {
        orig_table_id_ = result.id;
      }
      return OB_SUCCESS;
    case ViewNameStatus::ServiceError:
      return result.code;
    case ViewNameStatus::Occupied:
      LOG_USER_ERROR(OB_ERR_TABLE_EXIST, table_name.length(), table_name.ptr());
      return OB_ERR_TABLE_EXIST;
    case ViewNameStatus::Missing: {
      ObCStringHelper helper;
      LOG_USER_ERROR(OB_TABLE_NOT_EXIST, helper.convert(database_name), helper.convert(table_name));
      return OB_TABLE_NOT_EXIST;
    }
    case ViewNameStatus::WrongObject: {
      ObCStringHelper helper;
      LOG_USER_ERROR(OB_ERR_WRONG_OBJECT, helper.convert(database_name), helper.convert(table_name), "VIEW");
      return OB_ERR_WRONG_OBJECT;
    }
    case ViewNameStatus::SystemViewDisabled:
      LOG_USER_ERROR(OB_OP_NOT_ALLOW, "replace sys view when enable_sys_table_ddl is false");
      return OB_OP_NOT_ALLOW;
  }
  return OB_ERR_UNEXPECTED;
}

int ObCreateViewHelper::fetch_view_dependencies_()
{
  int ret = OB_SUCCESS;
  if (OB_INVALID_ID != orig_table_id_) {
    if (OB_FAIL(schema_guard_wrapper_.get_table_schema(orig_table_id_, orig_table_schema_))) {
    } else if (OB_ISNULL(orig_table_schema_)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(ObDependencyInfo::collect_all_dep_objs(
                   orig_table_id_, *sql_proxy_, dep_objs_))) {
    }
  }
  return ret;
}

namespace oceanbase::sql::command
{
struct ViewGenerationCatalog
{
  ObCreateViewHelper &helper;
  // Catalog pointers remain valid under the helper's schema guard for this call.
  const ObTriggerInfo *trigger = nullptr;
  const ObTableSchema *dependent_view = nullptr;

  ViewGenerationId allocate_identity()
  {
    ObIDGenerator generator;
    uint64_t id = OB_INVALID_ID;
    const int code = helper.gen_object_ids_(1, generator);
    return {code == OB_SUCCESS ? generator.next(id) : code, id};
  }

  int stage_view(uint64_t id)
  {
    int ret = OB_SUCCESS;
    auto &schema = helper.new_view_schema_;
    if (OB_FAIL(ObSchemaUtils::alloc_schema(helper.allocator_, helper.arg_.schema_, schema))) {
    } else if (schema == nullptr) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      schema->set_table_id(id);
    }
    return ret;
  }

  int expand_definition()
  {
    return helper.print_view_expanded_definition_();
  }

  ViewGenerationCount load_privileges(uint64_t id)
  {
    auto &privileges = helper.obj_privs_;
    const int code = helper.schema_guard_wrapper_.get_obj_privs(id, ObObjectType::TABLE, privileges);
    return {code, static_cast<size_t>(privileges.count())};
  }

  int stage_privilege(size_t slot)
  {
    int ret = OB_SUCCESS;
    std::pair<ObRawObjPrivArray, ObRawObjPrivArray> unpacked;
    const auto &privilege = helper.obj_privs_.at(slot);
    if (OB_FAIL(ObPrivPacker::raw_option_obj_priv_from_pack(privilege.get_obj_privs(), unpacked.first))) {
    } else if (OB_FAIL(ObPrivPacker::raw_no_option_obj_priv_from_pack(privilege.get_obj_privs(), unpacked.second))) {
    } else {
      ret = helper.raw_obj_privs_.push_back(unpacked);
    }
    return ret;
  }

  const ObIArray<uint64_t> &triggers() const
  {
    return helper.orig_table_schema_->get_trigger_list();
  }

  ViewTriggerLookup load_trigger(size_t slot)
  {
    trigger = nullptr;
    const int code = helper.schema_guard_wrapper_.get_trigger_info(triggers().at(slot), trigger);
    if (code != OB_SUCCESS || trigger == nullptr) {
      return {code, ViewTriggerState::Missing};
    }
    return {code, trigger->is_in_recyclebin() ? ViewTriggerState::Recycled : ViewTriggerState::Live};
  }

  int stage_trigger()
  {
    return helper.trigger_infos_.push_back(trigger);
  }

  size_t dependent_count() const
  {
    return helper.dep_objs_.count();
  }

  ViewDependentId dependent_id(size_t slot) const
  {
    const auto &entry = helper.dep_objs_.at(slot);
    return {entry.second == ObObjectType::VIEW, entry.first};
  }

  ViewDependentLookup load_dependent_view(uint64_t id)
  {
    dependent_view = nullptr;
    const int code = helper.schema_guard_wrapper_.get_table_schema(id, dependent_view);
    if (code != OB_SUCCESS || dependent_view == nullptr) {
      return {code, ViewDependentState::Missing};
    }
    const bool invalid = dependent_view->get_object_status() == ObObjectStatus::INVALID;
    return {code, invalid ? ViewDependentState::Invalid : ViewDependentState::Live};
  }

  int stage_dependent_view()
  {
    return helper.dep_views_.push_back(dependent_view);
  }
};

ViewGenerationId allocate_view_identity(ViewGenerationCatalog &catalog) noexcept
{
  return catalog.allocate_identity();
}

int32_t stage_view_schema(ViewGenerationCatalog &catalog, uint64_t id) noexcept
{
  return catalog.stage_view(id);
}

int32_t expand_view_definition(ViewGenerationCatalog &catalog) noexcept
{
  return catalog.expand_definition();
}

ViewGenerationCount load_view_privileges(ViewGenerationCatalog &catalog, uint64_t id) noexcept
{
  return catalog.load_privileges(id);
}

int32_t stage_view_privilege(ViewGenerationCatalog &catalog, size_t slot) noexcept
{
  return catalog.stage_privilege(slot);
}

size_t view_trigger_count(const ViewGenerationCatalog &catalog) noexcept
{
  return catalog.triggers().count();
}

ViewTriggerLookup load_view_trigger(ViewGenerationCatalog &catalog, size_t slot) noexcept
{
  return catalog.load_trigger(slot);
}

int32_t stage_view_trigger(ViewGenerationCatalog &catalog) noexcept
{
  return catalog.stage_trigger();
}

size_t view_dependent_count(const ViewGenerationCatalog &catalog) noexcept
{
  return catalog.dependent_count();
}

ViewDependentId view_dependent_id(const ViewGenerationCatalog &catalog, size_t slot) noexcept
{
  return catalog.dependent_id(slot);
}

ViewDependentLookup load_dependent_view(ViewGenerationCatalog &catalog, uint64_t id) noexcept
{
  return catalog.load_dependent_view(id);
}

int32_t stage_dependent_view(ViewGenerationCatalog &catalog) noexcept
{
  return catalog.stage_dependent_view();
}
} // namespace oceanbase::sql::command

int ObCreateViewHelper::generate_schemas_()
{
  using namespace oceanbase::sql::command;
  int ret = check_inner_stat_();
  if (OB_SUCC(ret)) {
    ViewGenerationCatalog catalog{*this};
    const bool replacing = orig_table_schema_ != nullptr;
    const auto result = generate_view_schema(catalog, replacing,
        replacing ? orig_table_schema_->get_table_id() : OB_INVALID_ID);
    switch (result.status) {
      case ViewGenerationStatus::Ready:
        break;
      case ViewGenerationStatus::ServiceError:
        ret = result.code;
        break;
      case ViewGenerationStatus::Conflict:
        ret = OB_ERR_PARALLEL_DDL_CONFLICT;
        break;
      case ViewGenerationStatus::RecycledTrigger:
        ret = OB_ERR_UNEXPECTED;
        break;
    }
  }
  RS_TRACE(generate_schemas);
  return ret;
}

int ObCreateViewHelper::print_view_expanded_definition_()
{
  int ret = OB_SUCCESS;
  char *buf = nullptr;
  int64_t buf_len = OB_MAX_VARCHAR_LENGTH;
  int64_t pos = 0;
  if (OB_FAIL(check_inner_stat_())) {
  } else if (OB_UNLIKELY(OB_ISNULL(new_view_schema_))) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    if (OB_ISNULL(buf = static_cast<char*>(allocator_.alloc(buf_len)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_FAIL(schema_guard_wrapper_.get_database_schema(arg_.schema_.get_database_id(), database_schema_))) {
    } else if (OB_ISNULL(database_schema_)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(databuff_printf(buf, buf_len, pos,
               "CREATE%s VIEW `%s`.`%s` AS %.*s;",
               arg_.if_not_exist_ ? " OR REPLACE" : "",
               database_schema_->get_database_name(),
               new_view_schema_->get_table_name(),
               new_view_schema_->get_view_schema().get_view_definition_str().length(),
               new_view_schema_->get_view_schema().get_view_definition_str().ptr()))) {
    } else {
      ddl_stmt_str_.assign_ptr(buf, static_cast<int32_t>(pos));
    }
  }
  return ret;
}



int ObCreateViewHelper::create_schemas_()
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat_())) {
  } else if (OB_FAIL(create_table_())) {
  } else if (OB_FAIL(insert_schema_object_dependency_())) {
  } else if (OB_FAIL(restore_obj_privs_())) {
  } else if (OB_FAIL(handle_error_info_())) {
  } else {
    int64_t last_schema_version = OB_INVALID_VERSION;
    ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
    ObSchemaService *schema_service_impl = schema_service_->get_schema_service();
    if (OB_ISNULL(schema_service_impl)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_UNLIKELY(OB_ISNULL(new_view_schema_))) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(ddl_service_->get_last_schema_version(last_schema_version))) {
    } else if (OB_UNLIKELY(last_schema_version <= 0)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(ddl_operator.insert_ori_schema_version(get_trans_(), new_view_schema_->get_table_id(), last_schema_version))) {
    }
  }
  RS_TRACE(create_schemas);
  return ret;
}

int ObCreateViewHelper::create_table_()
{
  int ret = OB_SUCCESS;
  ObSchemaService *schema_service_impl = nullptr;
  if (OB_FAIL(check_inner_stat_())) {
  } else if (OB_ISNULL(schema_service_impl = schema_service_->get_schema_service())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(new_view_schema_)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    int64_t new_schema_version = OB_INVALID_VERSION;
    if (OB_FAIL(schema_service_->gen_new_schema_version(new_schema_version))) {
    } else if (FALSE_IT(new_view_schema_->set_schema_version(new_schema_version))) {
    } else if (OB_FAIL(schema_service_impl->get_table_sql_service().create_table(
                       *new_view_schema_,
                       get_trans_(),
                       &ddl_stmt_str_,
                       false /*need sync schema version*/,
                       false /*is truncate table*/))) {
    }
  }
  return ret;
}

int ObCreateViewHelper::insert_schema_object_dependency_()
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat_())) {
  } else if (OB_UNLIKELY(OB_ISNULL(new_view_schema_))) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < arg_.dep_infos_.count(); ++i) {
      ObDependencyInfo dep;
      if (OB_FAIL(dep.assign(arg_.dep_infos_.at(i)))) {
      } else {
        
        dep.set_dep_obj_id(new_view_schema_->get_table_id());
        dep.set_dep_obj_owner_id(new_view_schema_->get_table_id());
        dep.set_schema_version(new_view_schema_->get_schema_version());
        if (OB_FAIL(dep.insert_schema_object_dependency(get_trans_()))) {
        }
      }
    }
  }
  return ret;
}

int ObCreateViewHelper::drop_schemas_()
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat_())) {
  } else if (OB_ISNULL(orig_table_schema_)) {
    // do nothing
  } else if (OB_FAIL(drop_trigger_schemas_())) {
  } else if (OB_FAIL(modify_obj_status_())) {
  } else if (OB_FAIL(drop_obj_privs_())) {
  } else if (OB_FAIL(drop_table_())) {
  }
  RS_TRACE(drop_schemas);
  return ret;
}

int ObCreateViewHelper::modify_obj_status_()
{
  int ret = OB_SUCCESS;
  ObSchemaService* schema_service = nullptr;
  if (OB_FAIL(check_inner_stat_())) {
  } else if (OB_ISNULL(schema_service = schema_service_->get_schema_service())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < dep_views_.count(); ++i) {
      const ObTableSchema *view_schema = dep_views_.at(i);
      int64_t new_schema_version = OB_INVALID_VERSION;
      if (OB_ISNULL(view_schema)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(schema_service_->gen_new_schema_version(new_schema_version))) {
      } else {
        ObObjectStatus new_status = ObObjectStatus::INVALID;
        const bool update_object_status_ignore_version = false;
        ObDDLOperator ddl_operator(*schema_service_, *sql_proxy_);
        HEAP_VAR(ObTableSchema, new_dep_view) {
        if (OB_FAIL(new_dep_view.assign(*view_schema))) {
        } else if (OB_FAIL(ddl_operator.update_table_status(new_dep_view, new_schema_version, new_status,
                            update_object_status_ignore_version, get_trans_()))) {
        }
        } // end heap var
      }
    }
  }
  return ret;
}

int ObCreateViewHelper::drop_trigger_schemas_() {
  int ret = OB_SUCCESS;
  ObSchemaService* schema_service = nullptr;
  if (OB_FAIL(check_inner_stat_())) {
  } else if (OB_ISNULL(schema_service = schema_service_->get_schema_service())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < trigger_infos_.count(); ++i) {
      const ObTriggerInfo *trigger_info = trigger_infos_.at(i);
      int64_t new_schema_version = OB_INVALID_VERSION;
      if (OB_ISNULL(trigger_info)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(schema_service_->gen_new_schema_version(new_schema_version))) {
      } else if (OB_FAIL(schema_service->get_trigger_sql_service().drop_trigger(*trigger_info,
                                                                    false /* drop to recyclebin */,
                                                                    new_schema_version,
                                                                    get_trans_(),
                                                                    nullptr /* ddl stmt str */))) {
      } else if (OB_FAIL(ObDependencyInfo::delete_schema_object_dependency(get_trans_(),
                                                                           trigger_info->get_trigger_id(),
                                                                           new_schema_version /* not used */,
                                                                           trigger_info->get_object_type()))) {
      }
      if (OB_SUCC(ret)) {
        ObErrorInfo error_info;
        if (OB_FAIL(error_info.handle_error_info(get_trans_(), trigger_info))) {
        }
      }
    }
  }
  return ret;
}

int ObCreateViewHelper::drop_obj_privs_()
{
  int ret = OB_SUCCESS;
  ObSchemaService* schema_service = nullptr;
  if (OB_FAIL(check_inner_stat_())) {
  } else if (OB_ISNULL(schema_service = schema_service_->get_schema_service())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < obj_privs_.count(); ++i) {
      int64_t new_schema_version = OB_INVALID_VERSION;
      if (OB_FAIL(schema_service_->gen_new_schema_version(new_schema_version))) {
      } else if (OB_FAIL(schema_service->get_priv_sql_service().delete_obj_priv(obj_privs_.at(i),
                                                                               new_schema_version, get_trans_()))) {
      }
    }
  }
  return ret;
}

int ObCreateViewHelper::handle_error_info_()
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat_())) {
  } else if (ERROR_STATUS_HAS_ERROR != arg_.error_info_.get_error_status()) {
    // do nothing
  } else {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}

int ObCreateViewHelper::drop_table_()
{
  int ret = OB_SUCCESS;
  ObSchemaService* schema_service = nullptr;
  int64_t new_schema_version = OB_INVALID_VERSION;
  if (OB_FAIL(check_inner_stat_())) {
  } else if (OB_ISNULL(schema_service = schema_service_->get_schema_service())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(orig_table_schema_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(schema_service_->gen_new_schema_version(new_schema_version))) {
  } else if (OB_FAIL(schema_service->get_table_sql_service().drop_table(*orig_table_schema_,
                                                                        new_schema_version,
                                                                        get_trans_(),
                                                                        nullptr /* ddl_stmt_str */,
                                                                        false /* is_truncate */,
                                                                        false /* is_drop_db */,
                                                                        false /* is_force_drop_lonely_lob_aux_table */,
                                                                        nullptr /* schema_guard */,
                                                                        nullptr /* drop_table_set */))) {
  } else if (OB_FAIL(ObDependencyInfo::delete_schema_object_dependency(get_trans_(),
                                                                       orig_table_schema_->get_table_id(),
                                                                       orig_table_schema_->get_schema_version() /*not used*/,
                                                                       ObObjectType::VIEW))) {
  }
  return ret;
}

int ObCreateViewHelper::restore_obj_privs_()
{
  int ret = OB_SUCCESS;
  ObSchemaService* schema_service = nullptr;
  if (OB_FAIL(check_inner_stat_())) {
  } else if (OB_ISNULL(schema_service = schema_service_->get_schema_service())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(database_schema_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_UNLIKELY(OB_ISNULL(new_view_schema_))) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < obj_privs_.count(); ++i) {
      ObObjPriv &obj_priv = obj_privs_.at(i);
      ObTablePrivSortKey table_key(obj_priv.get_grantee_id(),
                                   database_schema_->get_database_name(),
                                   new_view_schema_->get_table_name());
      obj_priv.set_obj_id(new_view_schema_->get_table_id());
      ObObjPrivSortKey obj_priv_key = obj_priv.get_sort_key();
      const ObRawObjPrivArray &option_priv = raw_obj_privs_.at(i).first;
      const ObRawObjPrivArray &no_option_priv = raw_obj_privs_.at(i).second;
      if (option_priv.count() > 0) {
        int64_t new_schema_version = OB_INVALID_VERSION;
        if (OB_FAIL(schema_service_->gen_new_schema_version(new_schema_version))) {
        } else if (OB_FAIL(schema_service->get_priv_sql_service().grant_table_ora_only(
          nullptr /* ddl_stmt_str */, get_trans_(), option_priv, true /* option */, obj_priv_key,
          new_schema_version, false /* is_delete */, false /* is_delete_all */))) {
        }
      }
      if (OB_SUCC(ret) && no_option_priv.count() > 0) {
        int64_t new_schema_version = OB_INVALID_VERSION;
        if (OB_FAIL(schema_service_->gen_new_schema_version(new_schema_version))) {
        } else if (OB_FAIL(schema_service->get_priv_sql_service().grant_table_ora_only(
          nullptr /* ddl_stmt_str */, get_trans_(), no_option_priv, false /* option */,
          obj_priv_key, new_schema_version, false /* is_delete */, false /* is_delete_all */))) {
        }
      }
    }
  }
  return ret;
}

int ObCreateViewHelper::operate_schemas_()
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(check_inner_stat_())) {
  } else if (OB_FAIL(drop_schemas_())) {
  } else if (OB_FAIL(create_schemas_())) {
  }
  return ret;
}
int ObCreateViewHelper::construct_and_adjust_result_(int ret)
{
  if (OB_FAIL(ret)) {
  } else if (OB_ISNULL(new_view_schema_) || !new_view_schema_->is_valid()) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(ddl_service_->get_last_schema_version(res_.schema_version_))) {
  } else {
    res_.table_id_ = new_view_schema_->get_table_id();
  }
  return ret;
}

//TODO:(yanmu.ztl) to implement
