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

#include "ob_pl_ddl_operator.h"
#include <inttypes.h>
#include "share/schema/ob_routine_sql_service.h"
#include "share/schema/ob_trigger_sql_service.h"
#include "share/schema/ob_user_sql_service.h"
#include "share/schema/ob_table_sql_service.h"
#include "share/schema/ob_dependency_info.h"
#include "share/schema/ob_priv_sql_service.h"
#include "share/schema/native_routine_signature.h"
#include "pl/pl_cache/ob_pl_cache_mgr.h"
#include "sql/resolver/ddl/ob_trigger_source_builder.h"
#include <string>

namespace oceanbase
{
namespace rootserver
{

struct RoutineIdReservation::Identity
{
  ObSchemaService *service_ = nullptr;
  uint64_t id_ = OB_INVALID_ID;
  uint64_t database_ = OB_INVALID_ID;
  uint64_t owner_ = OB_INVALID_ID;
  ObRoutineType type_ = INVALID_ROUTINE_TYPE;
  std::string name_;
  bool native_ = false;
  int64_t slot_ = 0;
  std::string input_;
};

RoutineIdReservation::RoutineIdReservation() = default;
RoutineIdReservation::~RoutineIdReservation() = default;
RoutineIdReservation::RoutineIdReservation(RoutineIdReservation &&) noexcept = default;
RoutineIdReservation &RoutineIdReservation::operator=(RoutineIdReservation &&) noexcept = default;

uint64_t RoutineIdReservation::id() const
{
  return identity_ ? identity_->id_ : OB_INVALID_ID;
}

int RoutineIdReservation::reserve(ObSchemaService &service, const ObRoutineInfo &routine,
                                  RoutineIdReservation &output)
{
  if (output.identity_) return OB_INIT_TWICE;
  const auto &name = routine.get_routine_name();
  if (routine.get_database_id() == 0 || routine.get_database_id() > INT64_MAX ||
      routine.get_owner_id() == 0 || routine.get_owner_id() > INT64_MAX ||
      (routine.get_routine_type() != ROUTINE_FUNCTION_TYPE &&
       routine.get_routine_type() != ROUTINE_PROCEDURE_TYPE) ||
      routine.get_package_id() != OB_INVALID_ID || routine.get_overload() < 0 ||
      (!routine.is_native() && routine.get_overload() != 0) ||
      name.ptr() == nullptr || name.length() <= 0 || name.length() > OB_MAX_ROUTINE_NAME_BINARY_LENGTH)
    return OB_INVALID_ARGUMENT;
  try {
    auto identity = std::make_unique<Identity>();
    identity->service_ = &service;
    identity->database_ = routine.get_database_id();
    identity->owner_ = routine.get_owner_id();
    identity->type_ = routine.get_routine_type();
    identity->name_.assign(name.ptr(), name.length());
    identity->native_ = routine.is_native();
    identity->slot_ = routine.get_overload();
    if (identity->native_) {
      const int ret = NativeRoutineSignature::input_identity(routine, identity->input_);
      if (ret != OB_SUCCESS) return ret;
    }
    // Allocate the owned identity/name BEFORE consuming a sequence value.
    int ret = service.fetch_new_sys_pl_object_id(identity->id_);
    if (OB_SUCC(ret) && (identity->id_ == 0 || identity->id_ > INT64_MAX)) ret = OB_INVALID_DATA;
    if (OB_SUCC(ret)) output.identity_ = std::move(identity);
    return ret;
  } catch (const std::bad_alloc &) { return OB_ALLOCATE_MEMORY_FAILED; }
  catch (...) { return OB_ERR_UNEXPECTED; }
}

int RoutineIdReservation::take(ObSchemaService &service, const ObRoutineInfo &routine, uint64_t &id)
{
  id = OB_INVALID_ID;
  auto identity = std::move(identity_);
  if (!identity) return OB_STATE_NOT_MATCH;
  const auto &name = routine.get_routine_name();
  std::string input;
  if (routine.is_native()) {
    const int ret = NativeRoutineSignature::input_identity(routine, input);
    if (ret != OB_SUCCESS) return ret;
  }
  if (identity->service_ != &service || identity->id_ != routine.get_routine_id() ||
      identity->database_ != routine.get_database_id() || identity->owner_ != routine.get_owner_id() ||
      identity->type_ != routine.get_routine_type() || routine.get_package_id() != OB_INVALID_ID ||
      routine.is_native() != identity->native_ || routine.get_overload() != identity->slot_ ||
      input != identity->input_ || name.ptr() == nullptr || name.length() <= 0 ||
      identity->name_.size() != static_cast<size_t>(name.length()) ||
      identity->name_.compare(0, identity->name_.size(), name.ptr(), name.length()) != 0)
    return OB_STATE_NOT_MATCH;
  id = identity->id_;
  return OB_SUCCESS;
}

struct RoutineVersionReservation::Identity
{
  ObMultiVersionSchemaService *service_ = nullptr;
  ObSchemaService *sql_service_ = nullptr;
  ObMySQLTransaction *transaction_ = nullptr;
  uint64_t id_ = OB_INVALID_ID, database_ = OB_INVALID_ID, owner_ = OB_INVALID_ID;
  ObRoutineType type_ = INVALID_ROUTINE_TYPE;
  std::string name_;
  int64_t version_ = OB_INVALID_VERSION, delete_parameters_version_ = OB_INVALID_VERSION;
  int64_t old_version_ = OB_INVALID_VERSION, old_parameters_ = 0;
  bool drop_ = false;
  bool native_ = false;
  int64_t slot_ = 0;
  std::string input_;

  bool matches(const ObRoutineInfo &routine) const {
    const auto &name = routine.get_routine_name();
    std::string input;
    if (routine.is_native() && NativeRoutineSignature::input_identity(routine, input) != OB_SUCCESS) return false;
    return routine.get_routine_id() == id_ && routine.get_database_id() == database_ &&
        routine.get_owner_id() == owner_ && routine.get_routine_type() == type_ &&
        routine.get_package_id() == OB_INVALID_ID && routine.get_overload() == slot_ &&
        routine.is_native() == native_ && input == input_ &&
        name.ptr() != nullptr && name.length() > 0 && name_.size() == static_cast<size_t>(name.length()) &&
        name_.compare(0, name_.size(), name.ptr(), name.length()) == 0;
  }
};

RoutineVersionReservation::RoutineVersionReservation() = default;
RoutineVersionReservation::~RoutineVersionReservation() = default;
RoutineVersionReservation::RoutineVersionReservation(RoutineVersionReservation &&) noexcept = default;
RoutineVersionReservation &RoutineVersionReservation::operator=(RoutineVersionReservation &&) noexcept = default;
int64_t RoutineVersionReservation::version() const
{ return identity_ ? identity_->version_ : OB_INVALID_VERSION; }

int RoutineVersionReservation::reserve(ObMultiVersionSchemaService &service,
    ObMySQLTransaction &transaction, const ObRoutineInfo &routine,
    const ObRoutineInfo *old_routine, RoutineVersionReservation &output)
{ return reserve_impl(service, transaction, routine, old_routine, false, output); }

int RoutineVersionReservation::reserve_drop(ObMultiVersionSchemaService &service,
    ObMySQLTransaction &transaction, const ObRoutineInfo &routine, RoutineVersionReservation &output)
{ return reserve_impl(service, transaction, routine, &routine, true, output); }

int RoutineVersionReservation::reserve_impl(ObMultiVersionSchemaService &service,
    ObMySQLTransaction &transaction, const ObRoutineInfo &routine,
    const ObRoutineInfo *old_routine, bool drop, RoutineVersionReservation &output)
{
  if (output.identity_) return OB_INIT_TWICE;
  if (!transaction.is_started()) return OB_STATE_NOT_MATCH;
  if (service.get_schema_service() == nullptr) return OB_NOT_INIT;
  const auto &name = routine.get_routine_name();
  if (routine.get_routine_id() == 0 || routine.get_routine_id() > INT64_MAX ||
      routine.get_database_id() == 0 || routine.get_database_id() > INT64_MAX ||
      routine.get_owner_id() == 0 || routine.get_owner_id() > INT64_MAX ||
      (routine.get_routine_type() != ROUTINE_FUNCTION_TYPE && routine.get_routine_type() != ROUTINE_PROCEDURE_TYPE) ||
      routine.get_package_id() != OB_INVALID_ID || routine.get_overload() < 0 ||
      (!routine.is_native() && routine.get_overload() != 0) ||
      name.ptr() == nullptr || name.length() <= 0 || name.length() > OB_MAX_ROUTINE_NAME_BINARY_LENGTH)
    return OB_INVALID_ARGUMENT;
  try {
    auto identity = std::make_unique<Identity>();
    identity->service_ = &service;
    identity->sql_service_ = service.get_schema_service();
    identity->transaction_ = &transaction;
    identity->drop_ = drop;
    identity->id_ = routine.get_routine_id();
    identity->database_ = routine.get_database_id();
    identity->owner_ = routine.get_owner_id();
    identity->type_ = routine.get_routine_type();
    identity->name_.assign(name.ptr(), name.length());
    identity->native_ = routine.is_native();
    identity->slot_ = routine.get_overload();
    if (identity->native_) {
      const int ret = NativeRoutineSignature::input_identity(routine, identity->input_);
      if (ret != OB_SUCCESS) return ret;
    }
    if (old_routine != nullptr) {
      if (!identity->matches(*old_routine) || old_routine->get_schema_version() <= 0)
        return OB_INVALID_ARGUMENT;
      identity->old_version_ = old_routine->get_schema_version();
      identity->old_parameters_ = old_routine->get_routine_params().count();
    }
    int ret = OB_SUCCESS;
    if (!drop && identity->old_parameters_ > 0) {
      ret = service.gen_new_schema_version(identity->delete_parameters_version_);
      if (OB_SUCC(ret) && identity->delete_parameters_version_ <= identity->old_version_) ret = OB_INVALID_DATA;
    }
    if (OB_SUCC(ret)) ret = service.gen_new_schema_version(identity->version_);
    if (OB_SUCC(ret) && (identity->version_ <= 0 || identity->version_ <= identity->old_version_ ||
        identity->version_ <= identity->delete_parameters_version_)) ret = OB_INVALID_DATA;
    if (OB_SUCC(ret)) output.identity_ = std::move(identity);
    return ret;
  } catch (const std::bad_alloc &) { return OB_ALLOCATE_MEMORY_FAILED; }
  catch (...) { return OB_ERR_UNEXPECTED; }
}

int RoutineVersionReservation::take(ObMultiVersionSchemaService &service,
    ObMySQLTransaction &transaction, const ObRoutineInfo &routine, const ObRoutineInfo *old_routine,
    int64_t &version, int64_t &delete_parameters_version)
{ return take_impl(service, transaction, routine, old_routine, false, version, delete_parameters_version); }

int RoutineVersionReservation::take_drop(ObMultiVersionSchemaService &service,
    ObMySQLTransaction &transaction, const ObRoutineInfo &routine, int64_t &version)
{
  int64_t unused = OB_INVALID_VERSION;
  return take_impl(service, transaction, routine, &routine, true, version, unused);
}

int RoutineVersionReservation::take_impl(ObMultiVersionSchemaService &service,
    ObMySQLTransaction &transaction, const ObRoutineInfo &routine, const ObRoutineInfo *old_routine,
    bool drop, int64_t &version, int64_t &delete_parameters_version)
{
  version = delete_parameters_version = OB_INVALID_VERSION;
  auto identity = std::move(identity_);
  if (!identity || identity->service_ != &service || identity->sql_service_ != service.get_schema_service() ||
      identity->transaction_ != &transaction || !transaction.is_started() || !identity->matches(routine) ||
      identity->drop_ != drop || routine.get_schema_version() != (drop ? identity->old_version_ : identity->version_) ||
      (old_routine == nullptr) != (identity->old_version_ == OB_INVALID_VERSION)) return OB_STATE_NOT_MATCH;
  if (old_routine != nullptr && (!identity->matches(*old_routine) ||
      old_routine->get_schema_version() != identity->old_version_ ||
      old_routine->get_routine_params().count() != identity->old_parameters_)) return OB_STATE_NOT_MATCH;
  version = identity->version_;
  delete_parameters_version = identity->delete_parameters_version_;
  return OB_SUCCESS;
}

ObPLDDLOperator::ObPLDDLOperator(ObMultiVersionSchemaService &schema_service,
                                 common::ObMySQLProxy &sql_proxy)
                                : ObDDLOperator(schema_service, sql_proxy)
{
}

ObPLDDLOperator::~ObPLDDLOperator()
{
}


// functions for managing routine
int ObPLDDLOperator::create_routine(share::schema::ObRoutineInfo &routine_info,
                                    common::ObMySQLTransaction &trans,
                                    share::schema::ObErrorInfo &error_info,
                                    common::ObIArray<share::schema::ObDependencyInfo> &dep_infos,
                                    const common::ObString *ddl_stmt_str/*=NULL*/,
                                    RoutineIdReservation *reservation,
                                    RoutineVersionReservation *version_reservation)
{
  int ret = OB_SUCCESS;
  uint64_t new_routine_id = OB_INVALID_ID;
  
  int64_t new_schema_version = OB_INVALID_VERSION;
  int64_t unused_parameter_version = OB_INVALID_VERSION;
  ObSchemaService *schema_service = schema_service_.get_schema_service();

  if (OB_ISNULL(schema_service)) {
    ret = OB_ERR_SYS;
    LOG_ERROR("schema_service must not null", K(ret));
  } else if (version_reservation != nullptr && reservation == nullptr) {
    // A version bound to a new identity cannot be paired with an ordinary
    // CREATE that ignores that identity and allocates a different one.
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(reservation == nullptr
      ? schema_service->fetch_new_sys_pl_object_id(new_routine_id)
      : reservation->take(*schema_service, routine_info, new_routine_id))) {
  } else if (OB_FAIL(version_reservation == nullptr
      ? schema_service_.gen_new_schema_version(new_schema_version)
      : version_reservation->take(schema_service_, trans, routine_info, nullptr,
                                  new_schema_version, unused_parameter_version))) {
  } else {
    routine_info.set_routine_id(new_routine_id);
    routine_info.set_schema_version(new_schema_version);
    if (OB_FAIL(schema_service->get_routine_sql_service().create_routine(routine_info,
                                                                         &trans,
                                                                         ddl_stmt_str))) {
      LOG_WARN("create routine sql catalog failed", K(ret), K(routine_info.get_routine_name()),
               K(routine_info.get_routine_id()), K(routine_info.get_schema_version()));
    }
  }
  if (OB_SUCC(ret) && OB_FAIL(ObDependencyInfo::insert_dependency_infos(
        trans, dep_infos, routine_info.get_routine_id(), routine_info.get_schema_version(),
        routine_info.get_owner_id()))) {
    LOG_WARN("create routine dependency catalog failed", K(ret), K(routine_info.get_routine_name()),
             K(routine_info.get_routine_id()), K(routine_info.get_schema_version()),
             K(dep_infos.count()));
  }

  if (OB_SUCC(ret)) {
    if (OB_FAIL(error_info.handle_error_info(trans, &routine_info))) {
      LOG_WARN("create routine error catalog failed", K(ret), K(routine_info.get_routine_name()),
               K(routine_info.get_routine_id()), K(routine_info.get_schema_version()));
    }
  }
  return ret;
}

int ObPLDDLOperator::replace_routine(share::schema::ObRoutineInfo &routine_info,
                                      const share::schema::ObRoutineInfo *old_routine_info,
                                      common::ObMySQLTransaction &trans,
                                      share::schema::ObErrorInfo &error_info,
                                      common::ObIArray<share::schema::ObDependencyInfo> &dep_infos,
                                      const common::ObString *ddl_stmt_str/*=NULL*/,
                                      RoutineVersionReservation *version_reservation)
{
  int ret = OB_SUCCESS;
  ObSchemaService *schema_service = schema_service_.get_schema_service();
  CK(OB_NOT_NULL(schema_service));
  CK(OB_NOT_NULL(old_routine_info));
  
  int64_t del_param_schema_version = OB_INVALID_VERSION;
  int64_t new_schema_version = OB_INVALID_VERSION;
  if (OB_SUCC(ret) && version_reservation != nullptr) {
    ret = version_reservation->take(schema_service_, trans, routine_info, old_routine_info,
                                    new_schema_version, del_param_schema_version);
  } else if (OB_SUCC(ret) && old_routine_info->get_routine_params().count() > 0) {
    if (OB_FAIL(schema_service_.gen_new_schema_version(del_param_schema_version))) {
    }
  }

  if (OB_FAIL(ret)) {
  } else if (version_reservation == nullptr && OB_FAIL(schema_service_.gen_new_schema_version(new_schema_version))) {
  } else {
    routine_info.set_routine_id(old_routine_info->get_routine_id());
    routine_info.set_schema_version(new_schema_version);
  }
  OZ (ObDependencyInfo::delete_schema_object_dependency(trans,
                                     old_routine_info->get_routine_id(),
                                     new_schema_version,
                                     old_routine_info->get_object_type()));
  if (OB_SUCC(ret)
      && OB_FAIL(schema_service->get_routine_sql_service().replace_routine(routine_info,
                                                                           old_routine_info,
                                                                           del_param_schema_version,
                                                                           &trans,
                                                                           ddl_stmt_str))) {
  }

  OZ (ObDependencyInfo::insert_dependency_infos(trans, dep_infos, routine_info.get_routine_id(),
                                routine_info.get_schema_version(),
                                routine_info.get_owner_id()));
  if (OB_SUCC(ret)) {
    if (OB_FAIL(error_info.handle_error_info(trans, &routine_info))) {
    }
  }
  return ret;
}

int ObPLDDLOperator::alter_routine(const share::schema::ObRoutineInfo &routine_info,
                                    common::ObMySQLTransaction &trans,
                                    share::schema::ObErrorInfo &error_info,
                                    const common::ObString *ddl_stmt_str/*=NULL*/)
{
  int ret = OB_SUCCESS;
  UNUSEDx(ddl_stmt_str);
  if (OB_FAIL(error_info.handle_error_info(trans, &routine_info))) {
  }
  return ret;
}

static int drop_native_routine_object_privileges(ObMultiVersionSchemaService &service,
    ObMySQLTransaction &transaction, const ObRoutineInfo &routine)
{
  int ret = OB_SUCCESS;
  auto *sql_service = service.get_schema_service();
  if (!sql_service) return OB_ERR_UNEXPECTED;
  try {
    ObSEArray<ObObjPriv, 4> grants;
    // Read the caller's transaction, not the committed privilege cache: GRANT
    // and DROP can belong to the same uncommitted extension install/update.
    if (OB_FAIL(ObPrivSqlService::get_native_routine_privileges_for_drop(routine, transaction, grants))) return ret;
    for (int64_t i = 0; OB_SUCC(ret) && i < grants.count(); ++i) {
      int64_t version = OB_INVALID_VERSION;
      if (OB_FAIL(service.gen_new_schema_version(version))) {
      } else if (version <= routine.get_schema_version()) ret = OB_STATE_NOT_MATCH;
      else ret = sql_service->get_priv_sql_service().delete_obj_priv(grants.at(i), version, transaction);
      // A missing row after our transactional read/lock is not a stale cache
      // result. Propagate it and roll back; never proceed with partial cleanup.
    }
  } catch (const std::bad_alloc &) { ret = OB_ALLOCATE_MEMORY_FAILED; }
  catch (...) { ret = OB_ERR_UNEXPECTED; }
  return ret;
}

int ObPLDDLOperator::drop_routine(const share::schema::ObRoutineInfo &routine_info,
                                  common::ObMySQLTransaction &trans,
                                  share::schema::ObErrorInfo &error_info,
                                  const common::ObString *ddl_stmt_str/*=NULL*/,
                                  RoutineVersionReservation *version_reservation,
                                  IRoutineCacheInvalidation *invalidation)
{
  int ret = OB_SUCCESS;
  
  int64_t new_schema_version = OB_INVALID_VERSION;
  ObSchemaService *schema_service = schema_service_.get_schema_service();

  if (OB_ISNULL(schema_service)) {
    ret = OB_ERR_SYS;
    LOG_ERROR("schema_service must not null", K(ret));
  } else if (version_reservation != nullptr && OB_FAIL(version_reservation->take_drop(
      schema_service_, trans, routine_info, new_schema_version))) {
  } else if (routine_info.is_native() && OB_FAIL(drop_native_routine_object_privileges(
      schema_service_, trans, routine_info))) {
  } else if (!routine_info.is_native() && OB_FAIL(drop_obj_privs(routine_info.get_routine_id(),
                                    static_cast<uint64_t>(routine_info.get_object_type()),
                                    trans))) {
  } else if (version_reservation == nullptr && OB_FAIL(schema_service_.gen_new_schema_version(new_schema_version))) {
  } else if (OB_FAIL(schema_service->get_routine_sql_service().drop_routine(
                     routine_info, new_schema_version, trans, ddl_stmt_str))) {
  }
  uint64_t rt_id = routine_info.get_routine_id();
  uint64_t db_id = routine_info.get_database_id();
  OZ (invalidation != nullptr ? invalidation->on_drop(rt_id, db_id)
      : pl::ObPLCacheMgr::flush_pl_cache_by_sql(rt_id, db_id, schema_service_));
  OZ (ObDependencyInfo::delete_schema_object_dependency(trans,
                                     routine_info.get_routine_id(),
                                     new_schema_version,
                                     routine_info.get_object_type()));
  if (OB_SUCC(ret)) {
    if (OB_FAIL(error_info.handle_error_info(trans, &routine_info))) {
    }
  }

  return ret;
}

// functions for managing package
int ObPLDDLOperator::create_package(const ObPackageInfo *old_package_info,
                                    ObPackageInfo &new_package_info,
                                    ObMySQLTransaction &trans,
                                    ObSchemaGetterGuard &schema_guard,
                                    ObIArray<ObRoutineInfo> &public_routine_infos,
                                    ObErrorInfo &error_info,
                                    ObIArray<ObDependencyInfo> &dep_infos,
                                    const ObString *ddl_stmt_str)
{
  int ret = OB_SUCCESS;
  uint64_t new_package_id = OB_INVALID_ID;
  
  int64_t new_schema_version = OB_INVALID_VERSION;
  bool is_replace = false;
  ObSchemaService *schema_service = schema_service_.get_schema_service();
  if (OB_ISNULL(schema_service)) {
    ret = OB_ERR_SYS;
    LOG_ERROR("schema_service must not null", K(ret));
  } else {
    if (OB_NOT_NULL(old_package_info)) {
      is_replace = true;
      new_package_id = old_package_info->get_package_id();
      if (old_package_info->is_package() && OB_FAIL(del_routines_in_package(*old_package_info, trans, schema_guard))) {
      } else {}
    } else {
      {
        if (OB_FAIL(schema_service->fetch_new_sys_pl_object_id(new_package_id))) {
        }
      }
    }
    if (OB_SUCC(ret)) {
      new_package_info.set_package_id(new_package_id);
      if (OB_FAIL(schema_service_.gen_new_schema_version(new_schema_version))) {
      } else if (FALSE_IT(new_package_info.set_schema_version(new_schema_version))) {
      } else if (OB_FAIL(schema_service->get_routine_sql_service().create_package(new_package_info,
          &trans, is_replace, ddl_stmt_str))) {
      } else {
        ARRAY_FOREACH(public_routine_infos, routine_idx) {
          ObRoutineInfo &routine_info = public_routine_infos.at(routine_idx);
          if (new_package_info.is_package()) {
            if (OB_FAIL(update_routine_info(routine_info,
                                            new_package_info.get_package_id(),
                                            new_package_info.get_owner_id(),
                                            new_package_info.get_database_id(),
                                            routine_info.get_routine_id()))) {
            } else if (OB_FAIL(schema_service->get_routine_sql_service().create_routine(routine_info,
                                                                         &trans, NULL))) {
            }
          } else if (OB_INVALID_ID == routine_info.get_routine_id()) {
            OZ (update_routine_info(routine_info,
                                    routine_info.get_package_id(),
                                    routine_info.get_owner_id(),
                                    routine_info.get_database_id()));
            OZ (schema_service->get_routine_sql_service().create_routine(routine_info, &trans, NULL));
          } else {
            // update routine route sql
            int64_t new_schema_version = OB_INVALID_VERSION;
            OZ (schema_service_.gen_new_schema_version(new_schema_version));
            OX (routine_info.set_schema_version(new_schema_version));
            OZ (schema_service->get_routine_sql_service().update_routine(routine_info, &trans));
          }
        }
      }
    }

    if (is_replace) {
      OZ (ObDependencyInfo::delete_schema_object_dependency(trans,
                                     old_package_info->get_package_id(),
                                     new_schema_version,
                                     old_package_info->get_object_type()));
    }
    OZ (ObDependencyInfo::insert_dependency_infos(trans, dep_infos, new_package_info.get_package_id(),
                                new_package_info.get_schema_version(),
                                new_package_info.get_owner_id()));
    if (OB_SUCC(ret)) {
      if (OB_FAIL(error_info.handle_error_info(trans, &new_package_info))) {
      }
    }
  }
  return ret;
}

int ObPLDDLOperator::drop_package(const ObPackageInfo &package_info,
                                  ObMySQLTransaction &trans,
                                  ObSchemaGetterGuard &schema_guard,
                                  ObErrorInfo &error_info,
                                const ObString *ddl_stmt_str)
{
  int ret = OB_SUCCESS;
  ObSchemaService *schema_service_impl = schema_service_.get_schema_service();
  
  int64_t new_schema_version = OB_INVALID_VERSION;
  uint64_t package_id = package_info.get_package_id();
  if (OB_ISNULL(schema_service_impl)) {
    ret = OB_ERR_SYS;
    LOG_ERROR("schema_service must not null", K(ret));
  } else if (OB_INVALID_ID == package_id) {
    ret = OB_INVALID_ARGUMENT;
  }
  if (OB_SUCC(ret)) {
    if (package_info.is_package()
        && OB_FAIL(del_routines_in_package(package_info, trans, schema_guard))) {
    }
  }

  if (OB_SUCC(ret)) {
    if (ObPackageType::PACKAGE_TYPE == package_info.get_type()) {
      // delete privs on package
      OZ (drop_obj_privs(package_info.get_package_id(),
                         static_cast<uint64_t>(ObObjectType::PACKAGE),
                         trans));
      uint64_t database_id = package_info.get_database_id();
      const ObString &package_name = package_info.get_package_name();
      const ObPackageInfo *package_body_info = NULL;
      if (OB_FAIL(schema_guard.get_package_info( database_id, package_name, ObPackageType::PACKAGE_BODY_TYPE,
                                                package_body_info))) {
      } else if (OB_FAIL(schema_service_.gen_new_schema_version(new_schema_version))) {
      } else if (NULL != package_body_info) {
        if (OB_FAIL(schema_service_impl->get_routine_sql_service().drop_package(package_body_info->get_database_id(),
                                                                                package_body_info->get_package_id(),
                                                                                new_schema_version, trans))) {
        }
      }
      if (OB_SUCC(ret)) {
        // package spec
        OZ (ObDependencyInfo::delete_schema_object_dependency(trans,
                                                        package_info.get_package_id(),
                                                        new_schema_version,
                                                        package_info.get_object_type()));
        OZ (pl::ObPLCacheMgr::flush_pl_cache_by_sql(package_info.get_package_id(), package_info.get_database_id(),
                                                              schema_service_));
        if (OB_NOT_NULL(package_body_info)) {
          OZ (ObDependencyInfo::delete_schema_object_dependency(trans,
                                                        package_body_info->get_package_id(),
                                                        new_schema_version,
                                                        package_body_info->get_object_type()));
          OZ (pl::ObPLCacheMgr::flush_pl_cache_by_sql(package_body_info->get_package_id(), package_body_info->get_database_id(), schema_service_));
        }
      }
    } else {
      OZ (pl::ObPLCacheMgr::flush_pl_cache_by_sql(package_info.get_package_id(),
                                                  package_info.get_database_id(),
                                                  schema_service_));
    }
  }

  if (OB_SUCC(ret)) {
    if (OB_FAIL(schema_service_.gen_new_schema_version(new_schema_version))) {
    } else if (OB_FAIL(schema_service_impl->get_routine_sql_service().drop_package(package_info.get_database_id(),
                                                                                   package_info.get_package_id(),
                                                                                   new_schema_version,
                                                                                   trans,
                                                                                   ddl_stmt_str))) {
    }
  }
  if (OB_SUCC(ret)) {
    if (OB_FAIL(error_info.handle_error_info(trans, &package_info))) {
    }
  }

  return ret;
}

int ObPLDDLOperator::del_routines_in_package(const ObPackageInfo &package_info,
                                           ObMySQLTransaction &trans,
                                           ObSchemaGetterGuard &schema_guard)
{
  int ret = OB_SUCCESS;
  ObSchemaService *schema_service_impl = schema_service_.get_schema_service();
  
  uint64_t package_id = package_info.get_package_id();
  if (OB_INVALID_ID == package_id) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObArray<const ObRoutineInfo *> routines;
    if (OB_FAIL(schema_guard.get_routine_infos_in_package(package_id, routines))) {
    } else {
      for (int64_t i = 0; OB_SUCC(ret) && i < routines.count(); ++i) {
        const ObRoutineInfo *routine_info = routines.at(i);
        int64_t new_schema_version = OB_INVALID_VERSION;
        if (OB_ISNULL(routine_info)) {
          ret = OB_ERR_UNEXPECTED;
        } else if (OB_FAIL(schema_service_.gen_new_schema_version(new_schema_version))) {
        } else if (OB_FAIL(schema_service_impl->get_routine_sql_service().drop_routine(
                           *routine_info, new_schema_version, trans))) {
        }
      }
    }
  }
  return ret;
}

// functions for managing trigger
int ObPLDDLOperator::create_trigger(share::schema::ObTriggerInfo &trigger_info,
                                    common::ObMySQLTransaction &trans,
                                    share::schema::ObErrorInfo &error_info,
                                    ObIArray<ObDependencyInfo> &dep_infos,
                                    int64_t &table_schema_version,
                                    const common::ObString *ddl_stmt_str,
                                    bool is_update_table_schema_version,
                                    bool is_for_truncate_table)
                {
  int ret = OB_SUCCESS;
  table_schema_version = OB_INVALID_VERSION;
  ObSchemaService *schema_service = schema_service_.get_schema_service();
  
  int64_t new_schema_version = OB_INVALID_VERSION;
  bool is_replace = false;
  OV (OB_NOT_NULL(schema_service));
  if (!is_for_truncate_table) {
    // If create_trigger through truncate table, trigger_info already has its own trigger_id.
    // but there is no such trigger in the internal table at this time, so is_replace must be false
    OX (is_replace = (OB_INVALID_ID != trigger_info.get_trigger_id()));
    if (!is_replace) {
      OZ (fill_trigger_id(*schema_service, trigger_info), trigger_info.get_trigger_name());
    }
  }
  OZ (schema_service_.gen_new_schema_version(new_schema_version),
      trigger_info.get_trigger_name());
  OX (trigger_info.set_schema_version(new_schema_version));
  OZ (schema_service->get_trigger_sql_service().create_trigger(trigger_info,
                                                               is_replace,
                                                               trans,
                                                               ddl_stmt_str),
      trigger_info.get_trigger_name(), is_replace);
  if (OB_SUCC(ret) && is_update_table_schema_version) {
    uint64_t base_table_id = trigger_info.get_base_object_id();
    OZ (schema_service_.gen_new_schema_version(new_schema_version));
    OX (table_schema_version = new_schema_version);
    OZ (schema_service->get_table_sql_service().update_data_table_schema_version(
        trans, base_table_id, false/*in offline ddl white list*/, new_schema_version),
        base_table_id, trigger_info.get_trigger_name());
  }
  if (OB_FAIL(ret)) {
  } else if (!is_update_table_schema_version) {
  } else {
    uint64_t base_table_id = trigger_info.get_base_object_id();
    OZ (schema_service_.gen_new_schema_version(new_schema_version));
    OX (table_schema_version = new_schema_version);
    OZ (schema_service->get_table_sql_service().update_data_table_schema_version(
        trans, base_table_id, false/*in offline ddl white list*/, new_schema_version),
        base_table_id, trigger_info.get_trigger_name());
  }
  if (OB_FAIL(ret)) {
  } else if (0 == dep_infos.count()) {
    // create trigger in mysql mode or create trigger when truncate table, dep_infos.count() is 0,
    // no need to deal with dependencies.
  } else {
    OZ (ObDependencyInfo::delete_schema_object_dependency(trans,
                                                          trigger_info.get_trigger_id(),
                                                          trigger_info.get_schema_version(),
                                                          trigger_info.get_object_type()));
    OZ (ObDependencyInfo::insert_dependency_infos(trans,
                                dep_infos,
                                trigger_info.get_trigger_id(),
                                trigger_info.get_schema_version(),
                                trigger_info.get_owner_id()));

  }
  if (OB_SUCC(ret)) {
    if (OB_FAIL(error_info.handle_error_info(trans, &trigger_info))) {
    }
  }
  return ret;
}
int ObPLDDLOperator::drop_trigger(const share::schema::ObTriggerInfo &trigger_info,
                                  common::ObMySQLTransaction &trans,
                                  const common::ObString *ddl_stmt_str,
                                  bool is_update_table_schema_version,
                                  const bool in_offline_ddl_white_list)
{
  int ret = OB_SUCCESS;
  ObSchemaService *schema_service = schema_service_.get_schema_service();
  
  int64_t new_schema_version = OB_INVALID_VERSION;
  OV (OB_NOT_NULL(schema_service));
  OZ (schema_service_.gen_new_schema_version(new_schema_version),
      trigger_info.get_trigger_name());
  OZ (schema_service->get_trigger_sql_service().drop_trigger(trigger_info,
                                                             false,
                                                             new_schema_version,
                                                             trans,
                                                             ddl_stmt_str),
      trigger_info.get_trigger_name());
  OZ (ObDependencyInfo::delete_schema_object_dependency(trans,
                                                        trigger_info.get_trigger_id(),
                                                        new_schema_version,
                                                        trigger_info.get_object_type()));
  uint64_t spec_trig_id = share::schema::ObTriggerInfo::get_trigger_spec_package_id(trigger_info.get_trigger_id());
  uint64_t body_trig_id = share::schema::ObTriggerInfo::get_trigger_body_package_id(trigger_info.get_trigger_id());
  OZ (pl::ObPLCacheMgr::flush_pl_cache_by_sql(spec_trig_id,
                                              trigger_info.get_database_id(),
                                              schema_service_));
  OZ (pl::ObPLCacheMgr::flush_pl_cache_by_sql(body_trig_id,
                                              trigger_info.get_database_id(),
                                              schema_service_));
  if (OB_FAIL(ret)) {
  } else if (!is_update_table_schema_version) {
  } else {
    uint64_t base_table_id = trigger_info.get_base_object_id();
    OZ (schema_service->get_table_sql_service().update_data_table_schema_version(
        trans, base_table_id, in_offline_ddl_white_list),
        base_table_id, trigger_info.get_trigger_name());
  }
  if (OB_SUCC(ret)) {
    ObErrorInfo error_info;
    if (OB_FAIL(error_info.handle_error_info(trans, &trigger_info))) {
    }
  }
  return ret;
}
int ObPLDDLOperator::drop_trigger_to_recyclebin(const share::schema::ObTriggerInfo &trigger_info,
                                                share::schema::ObSchemaGetterGuard &schema_guard,
                                                common::ObMySQLTransaction &trans)
{
  int ret = OB_SUCCESS;
  ObSchemaService *schema_service = schema_service_.get_schema_service();
  
  uint64_t recyclebin_id = OB_RECYCLEBIN_SCHEMA_ID;
  uint64_t base_database_id = OB_INVALID_ID;
  bool recyclebin_exist = false;
  int64_t new_schema_version = OB_INVALID_VERSION;
  const ObSimpleTableSchemaV2 *base_table_schema = NULL;
  ObTriggerInfo new_trigger_info;
  ObSqlString new_trigger_name;
  ObRecycleObject recyclebin_object;
  OV (OB_NOT_NULL(schema_service));
  OV (true, OB_INVALID_ARGUMENT);
  OZ (schema_guard.check_database_exist(recyclebin_id, recyclebin_exist));
  OV (recyclebin_exist);
  OZ (schema_service_.gen_new_schema_version(new_schema_version));
  OZ (new_trigger_info.deep_copy(trigger_info));
  OX (new_trigger_info.set_database_id(recyclebin_id));
  OX (new_trigger_info.set_schema_version(new_schema_version));
  OZ (construct_new_name_for_recyclebin(new_trigger_info, new_trigger_name));
  OZ (new_trigger_info.set_trigger_name(new_trigger_name.string()));
  OZ (schema_guard.get_simple_table_schema( trigger_info.get_base_object_id(), base_table_schema),
      trigger_info.get_base_object_id());
  OV (OB_NOT_NULL(base_table_schema), trigger_info.get_base_object_id());
  OX (base_database_id = base_table_schema->get_database_id());
  OX (recyclebin_object.set_database_id(base_database_id));
  OX (recyclebin_object.set_table_id(trigger_info.get_trigger_id()));
  OZ (recyclebin_object.set_object_name(new_trigger_name.string()));
  OZ (recyclebin_object.set_original_name(trigger_info.get_trigger_name()));
  OX (recyclebin_object.set_type(ObRecycleObject::TRIGGER));
  OZ (schema_service->insert_recyclebin_object(recyclebin_object, trans));
  OZ (schema_service->get_trigger_sql_service().drop_trigger(new_trigger_info, true,
                                                             new_schema_version, trans),
      trigger_info.get_trigger_name());
  return ret;
}

int ObPLDDLOperator::alter_trigger(share::schema::ObTriggerInfo &trigger_info,
                                   common::ObMySQLTransaction &trans,
                                   const common::ObString *ddl_stmt_str,
                                   bool is_update_table_schema_version)
{
  int ret = OB_SUCCESS;
  ObSchemaService *schema_service = schema_service_.get_schema_service();
  
  int64_t new_schema_version = OB_INVALID_VERSION;
  OV (OB_NOT_NULL(schema_service));
  OZ (schema_service_.gen_new_schema_version(new_schema_version), 1UL,
      trigger_info.get_trigger_name());
  OX (trigger_info.set_schema_version(new_schema_version));
  OZ (schema_service->get_trigger_sql_service().alter_trigger(trigger_info, new_schema_version, trans, ddl_stmt_str),
      trigger_info.get_trigger_name());
  if (OB_SUCC(ret) && is_update_table_schema_version) {
      uint64_t base_table_id = trigger_info.get_base_object_id();
      OZ (schema_service->get_table_sql_service().update_data_table_schema_version(
          trans, base_table_id, false/*in offline ddl white list*/),
          base_table_id, trigger_info.get_trigger_name());
  }
  ObErrorInfo error_info;
  OZ (error_info.handle_error_info(trans, &trigger_info), error_info);
  return ret;
}

int ObPLDDLOperator::restore_trigger(const share::schema::ObTriggerInfo &trigger_info,
                                       uint64_t new_database_id,
                                       const common::ObString &new_table_name,
                                       share::schema::ObSchemaGetterGuard &schema_guard,
                                       common::ObMySQLTransaction &trans)
{
  int ret = OB_SUCCESS;
  ObSchemaService *schema_service = schema_service_.get_schema_service();
  
  const ObDatabaseSchema *database_schema = NULL;
  ObSEArray<ObRecycleObject, 1> recycle_objects;
  ObArenaAllocator allocator(ObModIds::OB_SCHEMA);
  ObString new_trigger_name;
  int64_t new_schema_version = OB_INVALID_VERSION;
  ObTriggerInfo new_trigger_info;
  OV (OB_NOT_NULL(schema_service));
  OZ (schema_service->fetch_recycle_object(trigger_info.get_trigger_name(),
                                           ObRecycleObject::TRIGGER, trans, recycle_objects));
  OV (1 == recycle_objects.count(), OB_ERR_UNEXPECTED, recycle_objects.count());
  OZ (new_trigger_info.deep_copy(trigger_info));
  // database id.
  if (OB_INVALID_ID == new_database_id) {
    OX (new_database_id = recycle_objects.at(0).get_database_id());
  }
  OZ (schema_guard.get_database_schema( new_database_id, database_schema), new_database_id);
  OV (OB_NOT_NULL(database_schema), new_database_id);
  OV (!database_schema->is_in_recyclebin(), OB_OP_NOT_ALLOW, new_database_id);
  OX (new_trigger_info.set_database_id(new_database_id));
  // trigger name.
  OZ (build_recyclebin_restore_object_name(new_trigger_info, NULL, "OBTRG",
                                           schema_guard, allocator, new_trigger_name));
  OX (new_trigger_info.set_trigger_name(new_trigger_name));
  // other operation.
  OZ (schema_service_.gen_new_schema_version(new_schema_version), 1UL);
  OZ (schema_service->delete_recycle_object(recycle_objects.at(0), trans));
  if (OB_FAIL(ret)) {
    //do nothing
  } else if (new_table_name.empty()) {
    // If new_table_name is empty, it means that the table does not have a rename, and rebuild_trigger_on_rename is not required.
    // Otherwise, table rename is required, and rebuild_trigger_on_rename is required.
    OZ (schema_service->get_trigger_sql_service().restore_trigger(new_trigger_info,
                                                                    new_schema_version,
                                                                    trans),
        new_trigger_info.get_trigger_id());
  } else {
    OZ (sql::ObTriggerSourceBuilder::replace_table_name_in_body(
            new_trigger_info,
            allocator,
            database_schema->get_database_name(),
            new_table_name),
        database_schema->get_database_name(), new_table_name);
    OZ (schema_service->get_trigger_sql_service().update_trigger_on_rename(
            new_trigger_info,
            new_schema_version,
            trans,
            OB_DDL_RESTORE_TRIGGER_FROM_RECYCLEBIN),
        database_schema->get_database_name(), new_table_name);
  }
  return ret;
}

int ObPLDDLOperator::purge_table_trigger(const share::schema::ObTableSchema &table_schema,
                                        share::schema::ObSchemaGetterGuard &schema_guard,
                                        common::ObMySQLTransaction &trans,
                                        ObDDLOperator &ddl_operator)
{
  int ret = OB_SUCCESS;
  
  const ObIArray<uint64_t> &trigger_id_list = table_schema.get_trigger_list();
  const ObTriggerInfo *trigger_info = NULL;
  ObPLDDLOperator pl_operator(ddl_operator.get_multi_schema_service(), ddl_operator.get_sql_proxy());
  for (int i = 0; OB_SUCC(ret) && i < trigger_id_list.count(); i++) {
    OZ (schema_guard.get_trigger_info( trigger_id_list.at(i), trigger_info), trigger_id_list.at(i));
    OV (OB_NOT_NULL(trigger_info), OB_ERR_UNEXPECTED, trigger_id_list.at(i));
    OZ (pl_operator.purge_trigger(*trigger_info, trans), trigger_id_list.at(i));
  }
  return ret;
}

int ObPLDDLOperator::purge_trigger(const share::schema::ObTriggerInfo &trigger_info,
                                   common::ObMySQLTransaction &trans)
{
  int ret = OB_SUCCESS;
  ObSchemaService *schema_service = schema_service_.get_schema_service();
  ObRecycleObject::RecycleObjType recycle_type = ObRecycleObject::TRIGGER;
  ObArray<ObRecycleObject> recycle_objects;
  OV (OB_NOT_NULL(schema_service));
  OZ (schema_service->fetch_recycle_object(trigger_info.get_trigger_name(),
                                           recycle_type,
                                           trans,
                                           recycle_objects));
  OV (1 == recycle_objects.count(), OB_ERR_UNEXPECTED, recycle_objects.count());
  OZ (schema_service->delete_recycle_object(recycle_objects.at(0),
                                            trans));
  OZ (drop_trigger(trigger_info, trans, NULL));
  return ret;
}

int ObPLDDLOperator::rebuild_trigger_on_rename(const share::schema::ObTriggerInfo &trigger_info,
                                               const common::ObString &database_name,
                                               const common::ObString &table_name,
                                               common::ObMySQLTransaction &trans)
{
  int ret = OB_SUCCESS;
  ObSchemaService *schema_service = schema_service_.get_schema_service();
  ObArenaAllocator allocator(ObModIds::OB_SCHEMA);
  ObTriggerInfo rebuilt_trigger(&allocator);
  int64_t new_schema_version = OB_INVALID_VERSION;
  OV (OB_NOT_NULL(schema_service));
  OZ (rebuilt_trigger.deep_copy(trigger_info));
  OZ (sql::ObTriggerSourceBuilder::replace_table_name_in_body(
          rebuilt_trigger, allocator, database_name, table_name));
  OZ (schema_service_.gen_new_schema_version(new_schema_version),
      trigger_info.get_trigger_name());
  OZ (schema_service->get_trigger_sql_service().update_trigger_on_rename(
          rebuilt_trigger,
          new_schema_version,
          trans),
      trigger_info.get_trigger_name());
  return ret;
}

int ObPLDDLOperator::drop_trigger_in_drop_database(const ObDatabaseSchema &db_schema,
                                                   ObDDLOperator &ddl_operator,
                                                   ObMySQLTransaction &trans)
{
  int ret = OB_SUCCESS;
  //delete triggers in database, only delete trigger_database != base_table_database triggers
  // trigger_database == base_table_database's trigger will be deleted when drop table is executed
  ObArray<uint64_t> trigger_ids;
  ObSchemaGetterGuard schema_guard;
  const uint64_t database_id = db_schema.get_database_id();
  ObPLDDLOperator pl_operator(ddl_operator.get_multi_schema_service(), ddl_operator.get_sql_proxy());
  if (OB_FAIL(pl_operator.schema_service_.get_runtime_schema_guard(schema_guard))) {
  } else if (OB_FAIL(schema_guard.get_trigger_ids_in_database(database_id, trigger_ids))) {
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < trigger_ids.count(); i++) {
      const ObTriggerInfo *tg_info = NULL;
      const uint64_t trigger_id = trigger_ids.at(i);
      if (OB_FAIL(pl_operator.schema_service_.get_runtime_schema_guard(schema_guard))) {
      } else if (OB_FAIL(schema_guard.get_trigger_info( trigger_id, tg_info))) {
      } else if (OB_ISNULL(tg_info)) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        const ObSimpleTableSchemaV2 * tbl_schema = NULL;
        OZ (schema_guard.get_simple_table_schema( tg_info->get_base_object_id(), tbl_schema));
        CK (OB_NOT_NULL(tbl_schema));
        if (OB_SUCC(ret) && database_id != tbl_schema->get_database_id()) {
          OZ (pl_operator.drop_trigger(*tg_info, trans, NULL));
        }
      }
    }
  }
  return ret;
}

int ObPLDDLOperator::drop_trigger_cascade(const share::schema::ObTableSchema &table_schema,
                                          common::ObMySQLTransaction &trans,
                                          ObDDLOperator &ddl_operator)
{
  int ret = OB_SUCCESS;
  ObSchemaGetterGuard schema_guard;
  const ObIArray<uint64_t> &trigger_list = table_schema.get_trigger_list();
  const ObTriggerInfo *trigger_info = NULL;
  
  uint64_t trigger_id = OB_INVALID_ID;
  ObPLDDLOperator pl_operator(ddl_operator.get_multi_schema_service(), ddl_operator.get_sql_proxy());
  OZ (ddl_operator.get_multi_schema_service().get_runtime_schema_guard(schema_guard));
  for (int64_t i = 0; OB_SUCC(ret) && i < trigger_list.count(); i++) {
    OX (trigger_id = trigger_list.at(i));
    OZ (schema_guard.get_trigger_info( trigger_id, trigger_info));
    OV (OB_NOT_NULL(trigger_info));
    OZ (pl_operator.drop_trigger(*trigger_info, trans, NULL), trigger_info);
  }
  return ret;
}

int ObPLDDLOperator::fill_trigger_id(share::schema::ObSchemaService &schema_service,
                                     share::schema::ObTriggerInfo &trigger_info)
{
  int ret = OB_SUCCESS;
  uint64_t new_trigger_id = OB_INVALID_ID;
  OV (OB_INVALID_ID == trigger_info.get_trigger_id());
  OZ (schema_service.fetch_new_trigger_id(new_trigger_id),
      trigger_info.get_trigger_name());
  OX (trigger_info.set_trigger_id(new_trigger_id));
  return ret;
}

int ObPLDDLOperator::update_routine_info(share::schema::ObRoutineInfo &routine_info,
                                        int64_t parent_id,
                                        int64_t owner_id,
                                        int64_t database_id,
                                        int64_t routine_id)
{
  int ret = OB_SUCCESS;
  uint64_t new_routine_id = routine_id;
  int64_t new_schema_version = OB_INVALID_VERSION;
  ObSchemaService *schema_service = schema_service_.get_schema_service();
  if (OB_ISNULL(schema_service)) {
    ret = OB_ERR_SYS;
    LOG_ERROR("schema_service must not null", K(ret));
  } else if (OB_INVALID_ID == new_routine_id
        && OB_FAIL(schema_service->fetch_new_sys_pl_object_id(new_routine_id))) {
  } else if (OB_FAIL(schema_service_.gen_new_schema_version(new_schema_version))) {
  } else {
    routine_info.set_database_id(database_id);
    routine_info.set_package_id(parent_id);
    routine_info.set_routine_id(new_routine_id);
    routine_info.set_schema_version(new_schema_version);
  }
  return ret;
}

/* [data_table_prefix]_[data_table_id]_RECYCLE_[object_type_prefix]_[timestamp].
 * data_table_prefix: if not null, use '[data_table_prefix]_[data_table_id]' as prefix,
 *                    otherwise, skip this part.
 * object_type_prefix: OBIDX / OBCHECK / OBTRG ...
 */
template <typename SchemaType>
int ObPLDDLOperator::build_recyclebin_restore_object_name(const SchemaType &object_schema,
                                                          const char *data_table_prefix,
                                                          const char *object_type_prefix,
                                                          ObSchemaGetterGuard &schema_guard,
                                                          ObIAllocator &allocator,
                                                          ObString &object_name)
{
  int ret = OB_SUCCESS;
  char *buf = NULL;
  int64_t buf_len = 0;
  int64_t pos = 0;
  int64_t saved_pos = 0;
  bool object_exist = true;
  static const char *RECYCLE = "RECYCLE";
  static const int64_t INT64_STR_LEN = 20;
  OV (OB_NOT_NULL(object_type_prefix));
  if (OB_NOT_NULL(data_table_prefix)) {
    OX (buf_len += (STRLEN(data_table_prefix) + 1 +   // [data_table_prefix]_
                    INT64_STR_LEN + 1));              // [data_table_id]_
  }
  OX (buf_len += (STRLEN(RECYCLE) + 1 +               // RECYCLE_
                  STRLEN(object_type_prefix) + 1 +    // [object_type_prefix]_
                  INT64_STR_LEN));                    // [timestamp]
  OV (OB_NOT_NULL(buf = static_cast<char *>(allocator.alloc(buf_len))),
      OB_ALLOCATE_MEMORY_FAILED, buf_len);
  if (OB_NOT_NULL(data_table_prefix)) {
    OZ (BUF_PRINTF("%s_%" PRIu64 "_", data_table_prefix, object_schema.get_data_table_id()));
  }
  OZ (BUF_PRINTF("%s_%s_", RECYCLE, object_type_prefix));
  OX (saved_pos = pos);
  while (OB_SUCC(ret) && object_exist) {
    OX (pos = saved_pos);
    OZ (BUF_PRINTF("%" PRId64 "", ObTimeUtility::current_time()));
    OX (object_name.assign(buf, static_cast<int32_t>(pos)));
    OZ (schema_guard.check_recyclebin_restore_object_exist(object_schema, object_name, object_exist));
  }
  return ret;
}


} // namespace rootserver
} // namespace oceanbase
