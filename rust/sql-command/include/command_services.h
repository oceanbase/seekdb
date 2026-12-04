/*
 * Copyright (c) 2026 OceanBase.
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

#include <cstdint>
#include "rust/cxx.h"

namespace oceanbase::share::schema
{
class ObTableSchema;
class ObColumnSchemaV2;
}

namespace oceanbase::obcall
{
struct ObAlterTableArg;
}

namespace oceanbase::sql
{
class ObExecContext;
class ObRawExpr;
class ObSQLSessionInfo;
struct ObResolverParams;

namespace peg
{
struct Node;
enum class Privilege : uint8_t;
enum class PrivilegeObject : uint8_t;
} // namespace peg

namespace command
{
enum class DdlExpressionFunction : uint8_t;
struct DdlExpressionPurity;
int64_t read_ddl_expression_arity(const ObRawExpr &expr) noexcept;
const ObRawExpr *read_ddl_expression_child(const ObRawExpr &expr, size_t slot) noexcept;
DdlExpressionFunction classify_ddl_expression_function(const ObRawExpr &expr) noexcept;
DdlExpressionPurity read_ddl_system_function_purity(const ObRawExpr &expr) noexcept;
struct ForeignKeyColumnReader;
struct ForeignKeyStorageColumn;
struct ForeignKeyStoragePair;
enum class ForeignKeyColumnDiagnostic : uint8_t;
ForeignKeyStorageColumn foreign_key_storage_column(const share::schema::ObColumnSchemaV2 &column);
int report_foreign_key_column_diagnostic(ForeignKeyColumnDiagnostic diagnostic,
    const share::schema::ObColumnSchemaV2 *child, const share::schema::ObColumnSchemaV2 *parent);
bool foreign_key_columns_share_name(const ForeignKeyColumnReader &reader, size_t slot) noexcept;
ForeignKeyStoragePair read_foreign_key_column_pair(ForeignKeyColumnReader &reader, size_t slot) noexcept;
struct ReplacementColumnReader;
struct ReplacementColumnLayout;
ReplacementColumnLayout load_replacement_child(ReplacementColumnReader &reader, size_t foreign_key) noexcept;
bool replacement_has_child_column(const ReplacementColumnReader &reader, size_t slot) noexcept;
bool replacement_has_parent_name(const ReplacementColumnReader &reader, size_t slot) noexcept;
bool replacement_columns_share_name(const ReplacementColumnReader &reader, size_t slot) noexcept;
ForeignKeyStoragePair read_replacement_column_pair(ReplacementColumnReader &reader, size_t slot) noexcept;
struct ForeignKeyIndexCatalog;
struct ForeignKeyIndexFacts;
struct ForeignKeyIndexCount;
ForeignKeyIndexFacts read_foreign_key_primary_key(ForeignKeyIndexCatalog &catalog) noexcept;
ForeignKeyIndexCount count_foreign_key_indexes(ForeignKeyIndexCatalog &catalog) noexcept;
ForeignKeyIndexFacts read_foreign_key_index(
    ForeignKeyIndexCatalog &catalog, size_t slot, bool unique_only) noexcept;
rust::Slice<const uint8_t> foreign_key_index_column(const ForeignKeyIndexCatalog &catalog, size_t slot) noexcept;
bool foreign_key_column_names_equal(rust::Slice<const uint8_t> left, rust::Slice<const uint8_t> right) noexcept;
struct StoredForeignKeyCatalog;
struct ForeignKeyCatalogName;
enum class ForeignKeyCatalogReference : uint8_t;
enum class ForeignKeyCatalogLookup : uint8_t;
struct ForeignKeyCatalogParent;
ForeignKeyCatalogName lookup_foreign_key_catalog_name(StoredForeignKeyCatalog &catalog) noexcept;
int32_t bind_foreign_key_catalog_reference(
    StoredForeignKeyCatalog &catalog, ForeignKeyCatalogReference reference) noexcept;
ForeignKeyCatalogParent lookup_foreign_key_catalog_parent(
    StoredForeignKeyCatalog &catalog, ForeignKeyCatalogLookup lookup) noexcept;
struct SchemaChangeCatalog;
struct SchemaChangeVersion;
int32_t check_schema_change_ready(SchemaChangeCatalog &catalog) noexcept;
int32_t initialize_schema_change(SchemaChangeCatalog &catalog) noexcept;
SchemaChangeVersion read_schema_change_version(SchemaChangeCatalog &catalog) noexcept;
int32_t start_schema_change(SchemaChangeCatalog &catalog, int64_t version) noexcept;
int32_t check_schema_change(SchemaChangeCatalog &catalog) noexcept;
int32_t generate_schema_change(SchemaChangeCatalog &catalog) noexcept;
int32_t write_schema_change(SchemaChangeCatalog &catalog) noexcept;
bool schema_change_started(const SchemaChangeCatalog &catalog) noexcept;
int32_t before_schema_change_commit(SchemaChangeCatalog &catalog) noexcept;
int32_t end_schema_change(SchemaChangeCatalog &catalog, bool commit) noexcept;
int32_t publish_schema_change(SchemaChangeCatalog &catalog) noexcept;
int32_t adjust_schema_change_result(SchemaChangeCatalog &catalog, int32_t code) noexcept;
struct SchemaDependencyCatalog;
struct SchemaDependencyEntry;
struct SchemaDependencyBatch;
struct SchemaDependencyVersion;
struct CreateForeignKeyParent;
struct ReplacedMockChildren;
struct MockChildPresence;
enum class SchemaDependencyKind : uint8_t;
SchemaDependencyEntry read_schema_dependency(const SchemaDependencyCatalog &catalog, size_t slot) noexcept;
struct ViewReferenceEntry;
ViewReferenceEntry read_view_reference(const SchemaDependencyCatalog &catalog, size_t slot) noexcept;
SchemaDependencyBatch load_schema_dependency_versions(
    SchemaDependencyCatalog &catalog, SchemaDependencyKind kind, rust::Slice<const uint64_t> ids) noexcept;
SchemaDependencyVersion read_schema_dependency_version(
    const SchemaDependencyCatalog &catalog, SchemaDependencyKind kind, size_t slot) noexcept;
CreateForeignKeyParent read_create_foreign_key_parent(const SchemaDependencyCatalog &catalog, size_t slot) noexcept;
ReplacedMockChildren load_replaced_mock_children(SchemaDependencyCatalog &catalog, uint64_t id) noexcept;
MockChildPresence read_replaced_mock_child(SchemaDependencyCatalog &catalog, size_t slot) noexcept;
struct CreatePrefetchCatalog;
struct ActiveDdlDatabaseCatalog;
struct DdlDatabaseEntry;
struct DdlDatabaseState;
DdlDatabaseEntry lookup_active_ddl_database(ActiveDdlDatabaseCatalog &catalog) noexcept;
DdlDatabaseState read_active_ddl_database(ActiveDdlDatabaseCatalog &catalog, uint64_t id) noexcept;
struct CreateLikeCatalog;
enum class CreateLikeSide : uint8_t;
struct CreateLikeTable;
struct CreateLikeSource;
ActiveDdlDatabaseCatalog &create_like_database_catalog(CreateLikeCatalog &catalog, CreateLikeSide side) noexcept;
CreateLikeTable lookup_create_like_table(CreateLikeCatalog &catalog, CreateLikeSide side, uint64_t database) noexcept;
CreateLikeSource read_create_like_source(CreateLikeCatalog &catalog, uint64_t id) noexcept;
struct ViewNameCatalog;
struct ViewMockParent;
struct ViewTargetLookup;
ViewMockParent lookup_view_mock_parent(ViewNameCatalog &catalog) noexcept;
ViewTargetLookup lookup_view_target(ViewNameCatalog &catalog) noexcept;
bool may_replace_system_view(const ViewNameCatalog &catalog) noexcept;
struct ViewGenerationCatalog;
struct ViewGenerationId;
struct ViewCatalogCount;
struct ViewTriggerLookup;
struct ViewDependentId;
struct ViewDependentLookup;
ViewGenerationId allocate_view_identity(ViewGenerationCatalog &catalog) noexcept;
int32_t stage_view_schema(ViewGenerationCatalog &catalog, uint64_t id) noexcept;
int32_t expand_view_definition(ViewGenerationCatalog &catalog) noexcept;
ViewCatalogCount load_view_privileges(ViewGenerationCatalog &catalog, uint64_t id) noexcept;
int32_t stage_view_privilege(ViewGenerationCatalog &catalog, size_t slot) noexcept;
size_t view_trigger_count(const ViewGenerationCatalog &catalog) noexcept;
ViewTriggerLookup load_view_trigger(ViewGenerationCatalog &catalog, size_t slot) noexcept;
int32_t stage_view_trigger(ViewGenerationCatalog &catalog) noexcept;
size_t view_dependent_count(const ViewGenerationCatalog &catalog) noexcept;
ViewDependentId view_dependent_id(const ViewGenerationCatalog &catalog, size_t slot) noexcept;
ViewDependentLookup load_dependent_view(ViewGenerationCatalog &catalog, uint64_t id) noexcept;
int32_t stage_dependent_view(ViewGenerationCatalog &catalog) noexcept;
struct ViewPersistenceCatalog;
struct ViewPrivilegeGroups;
struct ViewDefinitionState;
struct ViewCatalogVersion;
ViewCatalogCount view_write_trigger_count(const ViewPersistenceCatalog &catalog) noexcept;
int32_t remove_view_trigger(ViewPersistenceCatalog &catalog, size_t slot) noexcept;
ViewCatalogCount view_write_dependent_count(const ViewPersistenceCatalog &catalog) noexcept;
int32_t invalidate_view_dependent(ViewPersistenceCatalog &catalog, size_t slot) noexcept;
ViewCatalogCount view_write_old_privilege_count(const ViewPersistenceCatalog &catalog) noexcept;
int32_t remove_view_privilege(ViewPersistenceCatalog &catalog, size_t slot) noexcept;
int32_t remove_original_view(ViewPersistenceCatalog &catalog) noexcept;
int32_t create_catalog_view(ViewPersistenceCatalog &catalog) noexcept;
ViewCatalogCount view_write_dependency_count(const ViewPersistenceCatalog &catalog) noexcept;
int32_t insert_view_dependency(ViewPersistenceCatalog &catalog, size_t slot) noexcept;
ViewCatalogCount view_write_new_privilege_count(const ViewPersistenceCatalog &catalog) noexcept;
ViewPrivilegeGroups retarget_view_privilege(ViewPersistenceCatalog &catalog, size_t slot) noexcept;
int32_t restore_view_privilege(ViewPersistenceCatalog &catalog, size_t slot, bool grantable) noexcept;
ViewDefinitionState view_definition_state(const ViewPersistenceCatalog &catalog) noexcept;
ViewCatalogVersion view_catalog_last_version(ViewPersistenceCatalog &catalog) noexcept;
int32_t record_view_original_version(ViewPersistenceCatalog &catalog, int64_t version) noexcept;
struct PrefetchDatabaseId;
struct PrefetchDatabaseState;
struct PrefetchTable;
struct PrefetchParent;
PrefetchDatabaseId read_prefetch_database_id(CreatePrefetchCatalog &catalog, size_t slot) noexcept;
PrefetchDatabaseState read_prefetch_database_state(CreatePrefetchCatalog &catalog, uint64_t database) noexcept;
PrefetchTable read_prefetch_table(CreatePrefetchCatalog &catalog, size_t slot, uint64_t database) noexcept;
PrefetchDatabaseId read_prefetch_mock_parent(CreatePrefetchCatalog &catalog, size_t slot, uint64_t database) noexcept;
PrefetchParent read_prefetch_parent(const CreatePrefetchCatalog &catalog, size_t slot) noexcept;
void set_prefetch_child_database(CreatePrefetchCatalog &catalog, uint64_t database) noexcept;
void set_prefetch_existing_table(CreatePrefetchCatalog &catalog, uint64_t table, int64_t version) noexcept;
void set_prefetch_parent(CreatePrefetchCatalog &catalog, size_t slot, uint64_t database, bool has_table, uint64_t table) noexcept;
struct ForeignKeyDropReader;
struct ForeignKeyDropEntry;
struct ForeignKeyDropAction;
ForeignKeyDropEntry read_foreign_key_drop_entry(const ForeignKeyDropReader &reader, size_t slot) noexcept;
uint64_t read_foreign_key_drop_child_column(const ForeignKeyDropReader &reader, size_t key, size_t slot) noexcept;
ForeignKeyDropAction read_foreign_key_drop_action(const ForeignKeyDropReader &reader, size_t slot) noexcept;
uint64_t read_foreign_key_dropped_column(const ForeignKeyDropReader &reader, size_t slot) noexcept;
bool catalog_constraint_names_equal(rust::Slice<const uint8_t> left, rust::Slice<const uint8_t> right) noexcept;
struct ForeignKeyProjectionCatalog;
enum class ForeignKeyProjectionSide : uint8_t;
struct ForeignKeyProjectionColumn;
ForeignKeyProjectionColumn read_foreign_key_projection_column(
    const ForeignKeyProjectionCatalog &catalog, ForeignKeyProjectionSide side, size_t slot) noexcept;
int32_t append_foreign_key_projection_column(
    ForeignKeyProjectionCatalog &catalog, ForeignKeyProjectionSide side, uint64_t id) noexcept;
struct ForeignKeyNameCatalog;
enum class ForeignKeyNameReservation : uint8_t;
struct ForeignKeyNameReservationResult;
int64_t foreign_key_name_timestamp() noexcept;
ForeignKeyNameReservationResult publish_and_reserve_foreign_key_name(
    ForeignKeyNameCatalog &catalog, rust::Slice<const uint8_t> name, ForeignKeyNameReservation reservation) noexcept;
struct ForeignKeyBindingCatalog;
struct ForeignKeyParentLookup;
struct ForeignKeyParentIndex;
int32_t bind_self_foreign_key_parent(ForeignKeyBindingCatalog &catalog) noexcept;
ForeignKeyParentLookup lookup_foreign_key_parent(ForeignKeyBindingCatalog &catalog) noexcept;
bool read_foreign_key_checks(const ForeignKeyBindingCatalog &catalog) noexcept;
void mark_foreign_key_mock_parent(ForeignKeyBindingCatalog &catalog) noexcept;
bool foreign_key_child_is_user_table(const ForeignKeyBindingCatalog &catalog) noexcept;
bool foreign_key_parent_is_user_table(const ForeignKeyBindingCatalog &catalog) noexcept;
int32_t track_foreign_key_mock_parent(ForeignKeyBindingCatalog &catalog) noexcept;
int32_t validate_bound_foreign_key_types(const ForeignKeyBindingCatalog &catalog) noexcept;
ForeignKeyParentIndex select_bound_foreign_key_index(ForeignKeyBindingCatalog &catalog) noexcept;
int32_t track_foreign_key_named_parent(ForeignKeyBindingCatalog &catalog) noexcept;
int32_t validate_bound_foreign_key_actions(const ForeignKeyBindingCatalog &catalog) noexcept;
struct ForeignKeyActionCatalog;
struct ForeignKeyActionColumn;
struct ForeignKeyGeneratedBase;
ForeignKeyActionColumn read_foreign_key_action_column(const ForeignKeyActionCatalog &catalog, size_t slot) noexcept;
ForeignKeyGeneratedBase read_foreign_key_generated_base(const ForeignKeyActionCatalog &catalog, uint64_t column) noexcept;
struct MovedConstraintCatalog;
struct CatalogConstraintLookup;
CatalogConstraintLookup lookup_moved_constraint_name(MovedConstraintCatalog &catalog, bool foreign_key, size_t slot) noexcept;
struct CreatedConstraintCatalog;
struct CopiedConstraintCatalog;
bool created_constraint_name_is_empty(const CreatedConstraintCatalog &catalog, size_t slot) noexcept;
CatalogConstraintLookup lookup_created_constraint_name(CreatedConstraintCatalog &catalog, size_t slot) noexcept;
int32_t generate_copied_constraint_name(CopiedConstraintCatalog &catalog, size_t slot) noexcept;
bool copied_constraint_matches_previous(const CopiedConstraintCatalog &catalog, size_t slot) noexcept;
CatalogConstraintLookup lookup_copied_constraint_name(CopiedConstraintCatalog &catalog) noexcept;
int32_t apply_copied_constraint(CopiedConstraintCatalog &catalog, size_t slot) noexcept;
struct AlterConstraintCatalog;
struct CatalogConstraintEntry;
struct CatalogConstraintLookup;
CatalogConstraintEntry read_alter_constraint_entry(const AlterConstraintCatalog &catalog, bool pending, size_t slot) noexcept;
uint64_t read_dropped_check_column(const AlterConstraintCatalog &catalog, size_t slot) noexcept;
CatalogConstraintLookup lookup_alter_constraint_name(AlterConstraintCatalog &catalog, size_t slot) noexcept;
void apply_alter_constraint_identity(AlterConstraintCatalog &catalog, size_t pending, size_t stored) noexcept;
struct CheckRefillCatalog;
struct CheckRefillWriter;
struct CheckRenameCatalog;
struct CheckRenameWriter;
struct CheckRenameStatus;
struct StoredCheckFact;
enum class StoredCheckKind : uint8_t;
struct CheckReferenceCount;
struct CheckCatalogColumn;
struct CheckRenameReference;
StoredCheckFact read_stored_check(const CheckRefillCatalog &catalog, size_t slot) noexcept;
StoredCheckKind stored_check_kind(const CheckRefillWriter &writer, size_t slot) noexcept;
CheckReferenceCount read_stored_check_references(CheckRefillWriter &writer, size_t slot) noexcept;
bool check_references_new_column(const CheckRefillWriter &writer) noexcept;
CheckCatalogColumn find_stored_check_column(const CheckRefillWriter &writer, size_t reference) noexcept;
int32_t store_stored_check_ids(CheckRefillWriter &writer, size_t slot, rust::Slice<const uint64_t> ids) noexcept;
int32_t refill_stored_not_null(CheckRefillWriter &writer, size_t slot) noexcept;
CheckRenameReference read_check_rename_reference(const CheckRenameCatalog &catalog, size_t slot) noexcept;
int32_t bind_check_rename_column(const CheckRenameCatalog &catalog, size_t slot) noexcept;
bool stored_check_has_expression(const CheckRenameWriter &writer, size_t slot) noexcept;
bool stored_check_matches_drop(const CheckRenameWriter &writer, size_t slot, size_t dropped) noexcept;
CheckRenameStatus rebuild_renamed_check(CheckRenameWriter &writer, size_t slot) noexcept;
int32_t apply_renamed_check(CheckRenameWriter &writer, size_t slot) noexcept;
int32_t persist_renamed_check(const CheckRenameWriter &writer, size_t slot) noexcept;

struct CheckExpressionBinder;
struct CheckDefinitionInstaller;
struct CheckRollbackWriter;
struct CheckRollbackRefresh;
struct ConstraintRollbackFlag;
int32_t prepare_check_rollback(CheckRollbackWriter &writer, bool added) noexcept;
CheckRollbackRefresh refresh_check_rollback(CheckRollbackWriter &writer) noexcept;
int32_t drop_added_check_rollback(CheckRollbackWriter &writer) noexcept;
int32_t restore_check_rollback(
    CheckRollbackWriter &writer, ConstraintRollbackFlag enabled, ConstraintRollbackFlag relied, ConstraintRollbackFlag validated) noexcept;
void before_submit_check_rollback(CheckRollbackWriter &writer) noexcept;
int32_t submit_check_rollback(CheckRollbackWriter &writer) noexcept;
struct ForeignKeyValidationCatalog;
enum class ForeignKeyValidationSide : uint8_t;
struct ForeignKeyValidationObject;
struct ForeignKeyValidationKey;
ForeignKeyValidationObject read_foreign_key_validation_table(
    ForeignKeyValidationCatalog &catalog, ForeignKeyValidationSide side, uint64_t id) noexcept;
ForeignKeyValidationObject read_foreign_key_validation_database(
    ForeignKeyValidationCatalog &catalog, ForeignKeyValidationSide side, uint64_t id) noexcept;
ForeignKeyValidationKey read_foreign_key_validation_key(ForeignKeyValidationCatalog &catalog, int64_t id) noexcept;
struct ForeignKeyValidationPublisher;
struct ForeignKeyPublicationPreparation;
ForeignKeyPublicationPreparation prepare_foreign_key_publication(ForeignKeyValidationPublisher &publisher) noexcept;
int32_t prepare_foreign_key_publication_timeout(const ForeignKeyValidationPublisher &publisher) noexcept;
void before_foreign_key_publication(const ForeignKeyValidationPublisher &publisher) noexcept;
void mark_foreign_key_validated(ForeignKeyValidationPublisher &publisher) noexcept;
int32_t refresh_foreign_key_publication_name(ForeignKeyValidationPublisher &publisher) noexcept;
int32_t publish_named_foreign_key_validation(ForeignKeyValidationPublisher &publisher) noexcept;
int32_t publish_hidden_foreign_key_validation(ForeignKeyValidationPublisher &publisher) noexcept;
struct ForeignKeyValidationRollback;
struct ForeignKeyRollbackRefresh;
struct ConstraintRollbackState;
int32_t copy_foreign_key_validation_rollback(ForeignKeyValidationRollback &rollback) noexcept;
ForeignKeyRollbackRefresh refresh_foreign_key_rollback_name(ForeignKeyValidationRollback &rollback) noexcept;
ConstraintRollbackState read_foreign_key_rollback_state(const ForeignKeyValidationRollback &rollback) noexcept;
int32_t prepare_foreign_key_rollback_drop(ForeignKeyValidationRollback &rollback) noexcept;
int32_t restore_foreign_key_rollback_flags(
    ForeignKeyValidationRollback &rollback, ConstraintRollbackFlag enabled,
    ConstraintRollbackFlag relied, ConstraintRollbackFlag validated) noexcept;
void before_foreign_key_rollback_timeout(const ForeignKeyValidationRollback &rollback) noexcept;
int32_t prepare_foreign_key_rollback_timeout(const ForeignKeyValidationRollback &rollback) noexcept;
void mark_foreign_key_rollback_internal(ForeignKeyValidationRollback &rollback) noexcept;
struct CheckValidationReader;
struct CheckValidationRow;
int32_t prepare_check_validation(CheckValidationReader &reader, rust::Slice<const uint8_t> predicate) noexcept;
void before_check_validation_query(CheckValidationReader &reader) noexcept;
CheckValidationRow query_check_validation(CheckValidationReader &reader) noexcept;
struct CheckValidationPublisher;
struct CheckPublicationPreparation;
struct CheckPublicationConstraint;
struct CheckPublicationColumn;
struct CheckPublicationObject;
struct CheckPublicationNullability;
CheckPublicationPreparation copy_check_validation_publication(
    CheckValidationPublisher &publisher, bool assign_id, uint64_t id) noexcept;
CheckPublicationConstraint select_check_publication_constraint(CheckValidationPublisher &publisher, size_t slot) noexcept;
int32_t prepare_check_publication_timeout(const CheckValidationPublisher &publisher) noexcept;
CheckPublicationObject publish_hidden_check_validation(CheckValidationPublisher &publisher) noexcept;
CheckPublicationColumn prepare_named_check_publication(CheckValidationPublisher &publisher) noexcept;
int32_t mark_check_publication_column_not_null(CheckValidationPublisher &publisher, uint64_t id) noexcept;
CheckPublicationObject refresh_named_check_publication(CheckValidationPublisher &publisher) noexcept;
CheckPublicationNullability read_check_publication_nullability(
    const CheckValidationPublisher &publisher, uint64_t id) noexcept;
void before_named_check_publication(const CheckValidationPublisher &publisher) noexcept;
int32_t publish_named_check_validation(CheckValidationPublisher &publisher) noexcept;
struct ConstraintDiagnosticWriter;
enum class ConstraintDiagnosticTask : uint8_t;
enum class ConstraintDiagnosticMessage : uint8_t;
int32_t prepare_constraint_diagnostic(ConstraintDiagnosticWriter &writer, ConstraintDiagnosticTask task) noexcept;
int32_t write_constraint_admin_diagnostic(ConstraintDiagnosticWriter &writer, bool success) noexcept;
int32_t write_constraint_client_diagnostic(ConstraintDiagnosticWriter &writer, ConstraintDiagnosticMessage message) noexcept;
int32_t submit_constraint_diagnostic(const ConstraintDiagnosticWriter &writer) noexcept;
struct ConstraintValidationProgress;
struct ConstraintLifecycle;
struct ConstraintSourceTable;
enum class ConstraintLifecycleStage : uint8_t;
struct ConstraintValidationReply;
struct ConstraintValidationTiming;
enum class ConstraintValidationRequest : uint8_t;
bool constraint_schema_service_available(const ConstraintLifecycle &task) noexcept;
bool constraint_ddl_service_started(const ConstraintLifecycle &task) noexcept;
void stop_constraint_lifecycle_retry(ConstraintLifecycle &task) noexcept;
int32_t refresh_constraint_lifecycle_status(ConstraintLifecycle &task) noexcept;
int32_t refresh_constraint_lifecycle_schema(ConstraintLifecycle &task) noexcept;
ConstraintSourceTable read_constraint_source_table(const ConstraintLifecycle &task) noexcept;
bool may_retry_constraint_catalog(const ConstraintLifecycle &task, int32_t code) noexcept;
void mark_constraint_catalog_failure(ConstraintLifecycle &task, int32_t code) noexcept;
ConstraintLifecycleStage read_constraint_lifecycle_stage(const ConstraintLifecycle &task) noexcept;
int32_t run_constraint_wait_stage(ConstraintLifecycle &task) noexcept;
int32_t run_constraint_validation_stage(ConstraintLifecycle &task) noexcept;
ConstraintValidationRequest read_constraint_publication_kind(const ConstraintLifecycle &task) noexcept;
int32_t publish_constraint_stage(ConstraintLifecycle &task, ConstraintValidationRequest kind) noexcept;
void after_constraint_publication(const ConstraintLifecycle &task) noexcept;
int32_t finish_constraint_publication(ConstraintLifecycle &task, int32_t code) noexcept;
int32_t run_constraint_failure_stage(ConstraintLifecycle &task) noexcept;
int32_t run_constraint_success_stage(ConstraintLifecycle &task) noexcept;
enum class ConstraintValidationTransition : uint8_t;
ConstraintValidationReply read_constraint_validation_reply(const ConstraintValidationProgress &progress) noexcept;
void record_constraint_validation_result(ConstraintValidationProgress &progress, int32_t code) noexcept;
bool may_retry_constraint_validation(ConstraintValidationProgress &progress, int32_t code) noexcept;
void reset_constraint_validation_retry(ConstraintValidationProgress &progress) noexcept;
ConstraintValidationTiming read_constraint_validation_timing(const ConstraintValidationProgress &progress) noexcept;
void clear_constraint_validation_request(ConstraintValidationProgress &progress) noexcept;
int32_t submit_constraint_validation_request(
    ConstraintValidationProgress &progress, ConstraintValidationRequest request) noexcept;
void after_constraint_validation_submit(const ConstraintValidationProgress &progress) noexcept;
int32_t persist_constraint_validation_transition(
    ConstraintValidationProgress &progress, ConstraintValidationTransition transition, int32_t code) noexcept;
struct ConstraintLockRelease;
struct ConstraintLockTable;
struct ConstraintLockDependency;
enum class ConstraintLockTarget : uint8_t;
int32_t open_constraint_lock_catalog(ConstraintLockRelease &release) noexcept;
ConstraintLockTable read_constraint_lock_table(ConstraintLockRelease &release, ConstraintLockTarget target, uint64_t id) noexcept;
size_t count_constraint_lock_dependencies(const ConstraintLockRelease &release) noexcept;
ConstraintLockDependency read_constraint_lock_dependency(const ConstraintLockRelease &release, size_t slot) noexcept;
int32_t prepare_constraint_lock_timeout(ConstraintLockRelease &release, int64_t partition_count) noexcept;
int32_t begin_constraint_lock_release(ConstraintLockRelease &release) noexcept;
int32_t prepare_constraint_lock_owner(ConstraintLockRelease &release) noexcept;
int32_t unlock_constraint_table(ConstraintLockRelease &release, ConstraintLockTarget target) noexcept;
int32_t end_constraint_lock_release(ConstraintLockRelease &release, bool commit) noexcept;
struct ConstraintTerminal;
int32_t rollback_terminal_constraint(ConstraintTerminal &task) noexcept;
void after_terminal_constraint_rollback(ConstraintTerminal &task) noexcept;
int32_t cleanup_terminal_constraint(ConstraintTerminal &task) noexcept;
int32_t release_terminal_constraint_snapshot(ConstraintTerminal &task, int64_t version) noexcept;
int32_t release_terminal_constraint_locks(ConstraintTerminal &task) noexcept;
int32_t report_terminal_constraint(ConstraintTerminal &task) noexcept;
void after_terminal_constraint_report(ConstraintTerminal &task) noexcept;
int32_t remove_terminal_constraint_record(ConstraintTerminal &task) noexcept;
void stop_terminal_constraint_retry(ConstraintTerminal &task) noexcept;
void notify_terminal_constraint_parent(ConstraintTerminal &task) noexcept;
struct ConstraintSnapshot;
struct ConstraintSnapshotTable;
int32_t open_constraint_snapshot_catalog(ConstraintSnapshot &snapshot) noexcept;
ConstraintSnapshotTable read_constraint_snapshot_table(ConstraintSnapshot &snapshot, uint64_t table_id) noexcept;
int32_t append_constraint_snapshot_tablets(ConstraintSnapshot &snapshot, uint64_t table_id) noexcept;
int32_t convert_constraint_snapshot_version(ConstraintSnapshot &snapshot, int64_t version) noexcept;
bool constraint_snapshot_service_ready(const ConstraintSnapshot &snapshot) noexcept;
int32_t acquire_constraint_snapshot(ConstraintSnapshot &snapshot) noexcept;
int32_t release_constraint_snapshot_tablets(ConstraintSnapshot &snapshot, int64_t version) noexcept;
struct ConstraintSnapshotWait;
struct ConstraintSnapshotVersion;
bool constraint_snapshot_wait_ready(const ConstraintSnapshotWait &wait) noexcept;
int32_t init_constraint_snapshot_wait(ConstraintSnapshotWait &wait) noexcept;
ConstraintSnapshotVersion poll_constraint_snapshot(ConstraintSnapshotWait &wait) noexcept;
void after_constraint_snapshot_wait(const ConstraintSnapshotWait &wait) noexcept;
int32_t begin_constraint_snapshot_wait(ConstraintSnapshotWait &wait) noexcept;
ConstraintSnapshotVersion persist_constraint_snapshot(ConstraintSnapshotWait &wait, int64_t version) noexcept;
int32_t hold_waited_constraint_snapshot(ConstraintSnapshotWait &wait, int64_t version) noexcept;
void reset_constraint_snapshot_wait(ConstraintSnapshotWait &wait) noexcept;
int32_t finish_constraint_snapshot_wait(ConstraintSnapshotWait &wait, bool commit) noexcept;
void record_waited_constraint_snapshot(ConstraintSnapshotWait &wait, int64_t version) noexcept;
int32_t transition_constraint_snapshot_wait(ConstraintSnapshotWait &wait, bool validate, int32_t code) noexcept;
struct CheckDefinitionExpression;
struct BoundCheckFlags;
int32_t initialize_check_definition(CheckDefinitionInstaller &installer, rust::Slice<const uint8_t> name) noexcept;
CheckDefinitionExpression bind_new_check_definition(CheckDefinitionInstaller &installer) noexcept;
int32_t publish_check_definition(CheckDefinitionInstaller &installer, const BoundCheckFlags &flags) noexcept;
struct CheckExpressionReference;
struct CheckExpressionColumn;
struct CheckExpressionType;
struct CheckFunctionPurity;
enum class CheckExpressionDiagnostic : uint8_t;
CheckExpressionReference read_check_reference(const CheckExpressionBinder &binder, size_t slot) noexcept;
CheckFunctionPurity check_function_purity(CheckExpressionBinder &binder, size_t slot) noexcept;
int32_t link_check_function_argument(CheckExpressionBinder &binder, size_t previous) noexcept;
int32_t bind_check_function(CheckExpressionBinder &binder, size_t slot) noexcept;
CheckExpressionColumn select_check_column(CheckExpressionBinder &binder, size_t slot) noexcept;
int32_t bind_selected_check_column(CheckExpressionBinder &binder, size_t slot) noexcept;
int32_t publish_check_column_ids(CheckExpressionBinder &binder, rust::Slice<const uint64_t> ids) noexcept;
CheckExpressionType formalize_check_expression(CheckExpressionBinder &binder) noexcept;
int32_t store_check_expression(CheckExpressionBinder &binder) noexcept;
int32_t publish_check_references(CheckExpressionBinder &binder) noexcept;
int32_t report_check_expression_error(const CheckExpressionBinder &binder, CheckExpressionDiagnostic diagnostic,
    size_t slot) noexcept;

struct SkipIndexColumns;
struct SkipIndexColumnFacts;
struct SkipIndexSize;
SkipIndexColumnFacts read_skip_index_column(const SkipIndexColumns &columns, size_t slot) noexcept;
SkipIndexSize read_skip_index_size(const SkipIndexColumns &columns, size_t slot) noexcept;
int validate_table_skip_indexes(const share::schema::ObTableSchema &schema);

struct DdlParallelHint;
struct DdlParallelismDegree;
struct DdlParallelismEnabled;
DdlParallelismDegree forced_ddl_parallelism(const ObSQLSessionInfo &session) noexcept;
DdlParallelismEnabled ddl_parallelism_enabled(const ObSQLSessionInfo &session) noexcept;

struct ColumnAttributeAdapter;
struct DefaultLiteralContext {
  ObSQLSessionInfo *session;
};
struct BoundDefaultValue;
struct ColumnAttributeEffect;
struct ColumnCheckNames;
struct DefinitionName;
struct PreparedColumnDefault;
int32_t apply_column_attribute(ColumnAttributeAdapter &ctx, ColumnAttributeEffect effect) noexcept;
const DefaultLiteralContext &column_literal_context(const ColumnAttributeAdapter &ctx) noexcept;
PreparedColumnDefault prepare_column_default(ColumnAttributeAdapter &ctx, const BoundDefaultValue &value) noexcept;
bool stored_column_default_is_null(const ColumnAttributeAdapter &ctx) noexcept;
ColumnCheckNames existing_column_checks(const ColumnAttributeAdapter &ctx) noexcept;
DefinitionName generate_column_check_name(const ColumnAttributeAdapter &ctx) noexcept;
int32_t apply_column_check(ColumnAttributeAdapter &ctx, const peg::Node &expression,
    rust::Slice<const uint8_t> name, bool generated, bool enforced) noexcept;

struct DefaultTemporalResult;
struct DefaultFloatResult;
enum class DefaultLiteralKind : uint8_t;
DefaultTemporalResult default_temporal(const DefaultLiteralContext &ctx, DefaultLiteralKind kind,
    rust::Slice<const uint8_t> text) noexcept;
DefaultFloatResult default_float(rust::Slice<const uint8_t> text) noexcept;
int64_t default_date_unit(rust::Slice<const uint8_t> name, int64_t fallback) noexcept;

int32_t compare_enum_set_members(int32_t collation, rust::Slice<const uint8_t> left,
    rust::Slice<const uint8_t> right) noexcept;

struct DdlWaitAdapter;
struct TaskObservation;
TaskObservation observe_ddl_task(DdlWaitAdapter &ctx, int64_t task_id, bool retry_task) noexcept;
bool ddl_writes_blocked() noexcept;
int32_t ddl_session_interruption(const DdlWaitAdapter &ctx, bool index_drop) noexcept;
bool request_ddl_cancel(const DdlWaitAdapter &ctx) noexcept;
bool ddl_runtime_stopping(const DdlWaitAdapter &ctx) noexcept;
void pause_ddl_poll(uint64_t interval_us) noexcept;

struct IndexDefinitionAdapter;
struct IndexTableResult;
struct IndexQualifierResult;
struct IndexColumnInput;
struct IndexResolverNames;
struct IndexCatalogNames;
struct IndexNameCatalogFact;
struct IndexMetadataWriter;
enum class IndexMetadataStep : uint8_t;
int32_t apply_index_metadata_step(IndexMetadataWriter &writer, IndexMetadataStep step) noexcept;
struct MockParentRemovalWriter;
struct RemovedMockParentKey;
enum class MockParentUpdate : uint8_t;
RemovedMockParentKey read_removed_mock_parent_key(const MockParentRemovalWriter &writer, size_t slot) noexcept;
int32_t load_mock_parent_for_removal(MockParentRemovalWriter &writer, uint64_t parent) noexcept;
rust::Vec<uint64_t> read_mock_parent_keys(const MockParentRemovalWriter &writer, size_t slot) noexcept;
int32_t retain_mock_parent_keys(MockParentRemovalWriter &writer, size_t slot,
    rust::Slice<const size_t> keys) noexcept;
rust::Vec<uint64_t> read_mock_parent_columns(const MockParentRemovalWriter &writer, size_t slot) noexcept;
rust::Vec<uint64_t> read_mock_parent_key_columns(const MockParentRemovalWriter &writer, size_t slot,
    size_t key) noexcept;
int32_t stage_mock_parent_update(MockParentRemovalWriter &writer, size_t slot, MockParentUpdate update,
    rust::Slice<const size_t> columns) noexcept;
struct MockParentDropWriter;
struct MockParentDropKey;
struct MockParentDropChild;
enum class MockParentDropRejection : uint8_t;
MockParentDropKey read_mock_parent_drop_key(const MockParentDropWriter &writer, size_t slot) noexcept;
MockParentDropChild lookup_mock_parent_drop_child(MockParentDropWriter &writer, size_t slot) noexcept;
int32_t reject_mock_parent_drop(const MockParentDropWriter &writer, MockParentDropRejection reason) noexcept;
int32_t begin_mock_parent_for_drop(MockParentDropWriter &writer) noexcept;
int32_t add_mock_parent_drop_key(MockParentDropWriter &writer, size_t slot) noexcept;
rust::Vec<uint64_t> read_mock_parent_drop_columns(const MockParentDropWriter &writer, size_t slot) noexcept;
int32_t add_mock_parent_drop_column(MockParentDropWriter &writer, uint64_t column) noexcept;
struct CreateBaseCatalog;
int32_t prepare_create_base_partitions(CreateBaseCatalog &catalog) noexcept;
int32_t admit_create_base_constraints(CreateBaseCatalog &catalog) noexcept;
int32_t reserve_create_base_ids(CreateBaseCatalog &catalog, size_t count) noexcept;
int32_t install_create_base_identity(CreateBaseCatalog &catalog) noexcept;
int32_t install_create_base_constraint(CreateBaseCatalog &catalog, size_t slot) noexcept;
struct CreateSchemaCatalog;
int32_t lock_create_dictionary(CreateSchemaCatalog &catalog, size_t slot) noexcept;
int32_t stamp_create_schema_version(CreateSchemaCatalog &catalog, size_t slot) noexcept;
bool create_schema_is_vector_delta(const CreateSchemaCatalog &catalog, size_t slot) noexcept;
int32_t add_create_vector_jobs(CreateSchemaCatalog &catalog, size_t slot) noexcept;
int32_t write_create_schema_batch(CreateSchemaCatalog &catalog) noexcept;
struct CreateTabletCatalog;
struct CreateTabletFacts;
CreateTabletFacts read_create_tablet_facts(const CreateTabletCatalog &catalog, size_t slot) noexcept;
int32_t collect_create_local_tablet(CreateTabletCatalog &catalog, size_t slot) noexcept;
int32_t queue_create_global_tablet(CreateTabletCatalog &catalog, size_t slot) noexcept;
int32_t collect_create_origin_version(CreateTabletCatalog &catalog, size_t slot) noexcept;
int32_t write_create_origin_versions(CreateTabletCatalog &catalog) noexcept;
int32_t queue_create_local_tablets(CreateTabletCatalog &catalog) noexcept;
int32_t execute_create_tablets(CreateTabletCatalog &catalog) noexcept;
struct CreateAuxiliaryCatalog;
struct CopyBaseCatalog;
struct CopyBaseSchemaFacts;
struct CopyBaseIdentity;
enum class CopyBaseTargetKind : uint8_t;
CopyBaseSchemaFacts clone_copy_base_schema(CopyBaseCatalog &catalog) noexcept;
int32_t reserve_copy_base_ids(CopyBaseCatalog &catalog, size_t count) noexcept;
CopyBaseIdentity install_copy_base_identity(CopyBaseCatalog &catalog) noexcept;
int32_t bind_copy_base_constraints(CopyBaseCatalog &catalog) noexcept;
void set_copy_base_kind(CopyBaseCatalog &catalog, CopyBaseTargetKind kind) noexcept;
int32_t publish_copy_base_schema(CopyBaseCatalog &catalog) noexcept;
struct CopyAuxiliaryCatalog;
struct CopyAuxiliaryCount;
struct CopyStoredIndex;
struct CopyIndexRoleFacts;
enum class CopyAuxIndexRole : uint8_t;
CopyAuxiliaryCount load_copy_aux_indexes(CopyAuxiliaryCatalog &catalog) noexcept;
bool copy_schema_has_lob(const CopyAuxiliaryCatalog &catalog) noexcept;
int32_t reserve_copy_aux_ids(CopyAuxiliaryCatalog &catalog, size_t count) noexcept;
CopyStoredIndex lookup_copy_aux_index(CopyAuxiliaryCatalog &catalog, size_t slot) noexcept;
CopyIndexRoleFacts prepare_copy_aux_index(CopyAuxiliaryCatalog &catalog) noexcept;
int32_t append_copy_aux_index(CopyAuxiliaryCatalog &catalog, CopyAuxIndexRole role) noexcept;
int32_t assemble_copy_domain_indexes(CopyAuxiliaryCatalog &catalog) noexcept;
int32_t build_copy_aux_lob(CopyAuxiliaryCatalog &catalog) noexcept;
struct CreateAuxLobFacts;
struct CreateAuxIndexFacts;
enum class CreateAuxIndexLayout : uint8_t;
CreateAuxLobFacts read_create_aux_lob(const CreateAuxiliaryCatalog &catalog) noexcept;
int32_t reserve_create_aux_ids(CreateAuxiliaryCatalog &catalog, size_t count) noexcept;
CreateAuxIndexFacts read_create_aux_index(const CreateAuxiliaryCatalog &catalog, size_t slot) noexcept;
int32_t build_create_aux_index(CreateAuxiliaryCatalog &catalog, size_t slot, CreateAuxIndexLayout layout) noexcept;
int32_t build_create_aux_lob(CreateAuxiliaryCatalog &catalog, bool from_index) noexcept;
struct CreateForeignKeyGenerator;
struct CreateKeyAdmission;
int32_t reserve_created_foreign_keys(CreateForeignKeyGenerator &generator, size_t count) noexcept;
CreateKeyAdmission admit_created_foreign_key_slot(CreateForeignKeyGenerator &generator, size_t slot) noexcept;
int32_t stage_created_foreign_key_mock(CreateForeignKeyGenerator &generator) noexcept;
int32_t bind_created_foreign_key_columns(CreateForeignKeyGenerator &generator) noexcept;
int32_t append_created_child_key(CreateForeignKeyGenerator &generator) noexcept;
int32_t append_created_mock_key(CreateForeignKeyGenerator &generator) noexcept;
int32_t collect_created_mock_parents(CreateForeignKeyGenerator &generator) noexcept;
CreateKeyAdmission replace_created_mock_parent(CreateForeignKeyGenerator &generator, uint64_t id) noexcept;
int32_t append_created_mock_replacement(CreateForeignKeyGenerator &generator) noexcept;
struct CreateMockStagingCatalog;
struct MockStagingPresence;
MockStagingPresence read_previous_create_mock(CreateMockStagingCatalog &catalog, uint64_t id) noexcept;
MockStagingPresence find_staged_create_mock(CreateMockStagingCatalog &catalog) noexcept;
int32_t allocate_create_mock(CreateMockStagingCatalog &catalog) noexcept;
int32_t clone_previous_create_mock(CreateMockStagingCatalog &catalog) noexcept;
int32_t initialize_new_create_mock(CreateMockStagingCatalog &catalog) noexcept;
int32_t register_create_mock(CreateMockStagingCatalog &catalog) noexcept;
int32_t bind_staged_create_mock(CreateMockStagingCatalog &catalog) noexcept;
struct MockPublicationCatalog;
struct MockPublicationEntry;
struct MockPublicationChildren;
struct MockPublicationVersionTarget;
MockPublicationEntry prepare_mock_publication(MockPublicationCatalog &catalog, size_t slot) noexcept;
int32_t insert_published_mock(MockPublicationCatalog &catalog, size_t slot) noexcept;
int32_t alter_published_mock(MockPublicationCatalog &catalog, size_t slot) noexcept;
MockPublicationChildren replace_published_mock(MockPublicationCatalog &catalog, size_t slot, uint64_t previous) noexcept;
MockPublicationVersionTarget read_mock_publication_child(
    MockPublicationCatalog &catalog, size_t slot, size_t child) noexcept;
int32_t refresh_mock_publication_version(MockPublicationCatalog &catalog, uint64_t id, bool offline_ddl_allowed) noexcept;
struct MockParentReplacementWriter;
struct MockParentReplacementColumn;
struct MockParentReplacementColumns;
struct MockParentReplacementIndex;
rust::Vec<uint64_t> read_replacement_foreign_key(const MockParentReplacementWriter &writer, size_t slot) noexcept;
MockParentReplacementColumn lookup_replacement_column(
    const MockParentReplacementWriter &writer, uint64_t column) noexcept;
MockParentReplacementColumns read_replacement_primary_key(const MockParentReplacementWriter &writer) noexcept;
MockParentReplacementIndex read_replacement_index(const MockParentReplacementWriter &writer, size_t slot) noexcept;
int32_t stage_replacement_foreign_key(MockParentReplacementWriter &writer, size_t slot,
    rust::Slice<const uint64_t> columns, bool unique, uint64_t index_id) noexcept;
size_t index_name_character_width(rust::Slice<const uint8_t> bytes) noexcept;
bool index_name_byte_is_space(uint8_t byte) noexcept;
bool resolver_index_name_exists(const IndexResolverNames &names, rust::Slice<const uint8_t> candidate) noexcept;
IndexNameCatalogFact read_catalog_index_name(const IndexCatalogNames &names,
    rust::Slice<const uint8_t> candidate) noexcept;
struct IndexOptionsResult;
struct BoundIndexOptions;
struct BoundPartition;
struct IndexBuildLayout;
enum class IndexFinalizationStep : uint8_t;
struct GlobalIndexTargetResult;
struct GlobalIndexSchemaWriter;
enum class GlobalIndexSchemaWrite : uint8_t;
struct TableNameInput;
enum class IndexForm : uint8_t;
IndexTableResult load_index_table(IndexDefinitionAdapter &ctx, TableNameInput table, IndexForm form) noexcept;
IndexQualifierResult compare_index_qualifier(const IndexDefinitionAdapter &ctx,
    rust::Slice<const uint8_t> qualifier) noexcept;
int32_t lower_index_name(IndexDefinitionAdapter &ctx, rust::Slice<const uint8_t> name) noexcept;
struct StandaloneIndexKeyStart;
struct OrdinaryIndexKey;
struct OrdinaryIndexKeyWriter;
enum class OrdinaryIndexKeyWrite : uint8_t;
OrdinaryIndexKey begin_ordinary_index_key(OrdinaryIndexKeyWriter &ctx, size_t slot) noexcept;
int64_t ordinary_index_schema_column_count(const OrdinaryIndexKeyWriter &ctx) noexcept;
int32_t write_ordinary_index_key(OrdinaryIndexKeyWriter &ctx, OrdinaryIndexKeyWrite step) noexcept;
struct IndexKeyStorageWriter;
struct SpatialIndexColumnIds;
enum class IndexKeyStorageWrite : uint8_t;
uint64_t index_key_max_column_id(const IndexKeyStorageWriter &ctx) noexcept;
SpatialIndexColumnIds spatial_index_column_ids(const IndexKeyStorageWriter &ctx) noexcept;
int32_t remember_spatial_index_column(IndexKeyStorageWriter &ctx, size_t slot) noexcept;
int32_t write_index_key_storage(IndexKeyStorageWriter &ctx, IndexKeyStorageWrite step) noexcept;
struct IndexTableColumnWriter;
struct PhysicalIndexColumn;
enum class IndexColumnRole : uint8_t;
enum class IndexColumnFinalize : uint8_t;
enum class IndexColumnDiagnostic : uint8_t;
PhysicalIndexColumn read_physical_index_column(IndexTableColumnWriter &ctx, IndexColumnRole role, size_t slot) noexcept;
int32_t append_physical_index_column(IndexTableColumnWriter &ctx, IndexColumnRole role, bool rowkey) noexcept;
int32_t finalize_physical_index_columns(IndexTableColumnWriter &ctx, IndexColumnFinalize step) noexcept;
int32_t report_physical_index_column_error(const IndexTableColumnWriter &ctx, IndexColumnRole role,
    IndexColumnDiagnostic diagnostic) noexcept;
struct IndexShadowWriter;
struct IndexShadowSourceCount;
struct IndexShadowColumn;
enum class IndexShadowSource : uint8_t;
enum class IndexShadowError : uint8_t;
IndexShadowSourceCount load_index_shadow_source(IndexShadowWriter &ctx, IndexShadowSource source) noexcept;
int32_t prepare_index_shadow_name(IndexShadowWriter &ctx, size_t slot) noexcept;
IndexShadowColumn read_index_shadow_column(IndexShadowWriter &ctx, size_t slot, bool dependency) noexcept;
int32_t clone_index_shadow_column(IndexShadowWriter &ctx) noexcept;
int32_t set_index_shadow_attributes(IndexShadowWriter &ctx, uint64_t id) noexcept;
uint64_t index_shadow_max_column_id(const IndexShadowWriter &ctx) noexcept;
void set_index_shadow_max_column_id(IndexShadowWriter &ctx, uint64_t id) noexcept;
bool index_shadow_column_is_registered(const IndexShadowWriter &ctx) noexcept;
int32_t append_index_shadow_column(IndexShadowWriter &ctx, bool draft, bool rowkey) noexcept;
int32_t index_shadow_error_code(IndexShadowError error) noexcept;
struct StandaloneIndexDomainCheck;
enum class StandaloneIndexKeyDiagnostic : uint8_t;
StandaloneIndexKeyStart begin_standalone_index_key(IndexDefinitionAdapter &ctx, const IndexColumnInput &column) noexcept;
void set_standalone_multivalue_storage(IndexDefinitionAdapter &ctx) noexcept;
int32_t validate_standalone_vector_type(const IndexDefinitionAdapter &ctx) noexcept;
int32_t check_standalone_index_key_catalog(const IndexDefinitionAdapter &ctx) noexcept;
bool standalone_multivalue_enabled() noexcept;
int32_t check_standalone_index_key_domain(IndexDefinitionAdapter &ctx, const IndexColumnInput &column,
    StandaloneIndexDomainCheck input) noexcept;
int32_t append_standalone_index_key(IndexDefinitionAdapter &ctx, int32_t prefix) noexcept;
int32_t finish_standalone_vector_key(IndexDefinitionAdapter &ctx) noexcept;
int32_t report_standalone_index_key_error(const IndexDefinitionAdapter &ctx,
    StandaloneIndexKeyDiagnostic diagnostic) noexcept;
IndexOptionsResult lower_index_definition_options(IndexDefinitionAdapter &ctx,
    const BoundIndexOptions &options, bool use_hash) noexcept;
int32_t apply_index_build_layout(IndexDefinitionAdapter &ctx, IndexBuildLayout layout) noexcept;
GlobalIndexTargetResult lookup_global_index_target(IndexDefinitionAdapter &ctx) noexcept;
int32_t with_global_index_schema(IndexDefinitionAdapter &ctx) noexcept;
int32_t write_global_index_schema(GlobalIndexSchemaWriter &ctx, GlobalIndexSchemaWrite step) noexcept;
int32_t apply_index_build_partition(IndexDefinitionAdapter &ctx, const BoundPartition &partition) noexcept;
void set_index_build_existence(IndexDefinitionAdapter &ctx, bool if_not_exists) noexcept;
int32_t apply_index_build_hint(IndexDefinitionAdapter &ctx, DdlParallelHint hint) noexcept;
bool index_build_is_vector(const IndexDefinitionAdapter &ctx) noexcept;
bool index_build_is_view(const IndexDefinitionAdapter &ctx) noexcept;
int32_t apply_index_finalization(IndexDefinitionAdapter &ctx, IndexFinalizationStep step) noexcept;

enum class RoutineKind : uint8_t;
enum class RoutinePart : uint8_t;
struct RoutineDefinitionAdapter;
struct RoutineActorFact;
struct RoutineDefinerInput;
RoutineActorFact begin_routine_definition(RoutineDefinitionAdapter &ctx) noexcept;
int32_t prepare_routine_header(RoutineDefinitionAdapter &ctx, RoutineKind kind, const peg::Node &name,
    RoutineDefinerInput definer, bool internal) noexcept;
int32_t enter_routine_database(RoutineDefinitionAdapter &ctx) noexcept;
int32_t compile_routine_part(RoutineDefinitionAdapter &ctx, RoutinePart part, const peg::Node &syntax) noexcept;
int32_t restore_routine_database(RoutineDefinitionAdapter &ctx) noexcept;
struct RoutineCreationAdapter;
struct RoutineCreateResult;
RoutineCreateResult publish_routine(RoutineCreationAdapter &ctx) noexcept;

struct PackageTargetFact;
PackageTargetFact read_package_target(const ObResolverParams &ctx, const peg::Node &syntax, bool creating) noexcept;
struct PackageApplyAdapter;
int32_t write_package_definition(PackageApplyAdapter &ctx) noexcept;
int32_t drop_bound_package(const PackageApplyAdapter &ctx, rust::Slice<const uint8_t> database,
    rust::Slice<const uint8_t> name, bool body) noexcept;

struct TriggerDefinitionAdapter;
struct TriggerHeader;
struct TriggerTableFact;
struct TriggerReferenceFact;
struct TriggerDropFact;
RoutineActorFact begin_trigger_definition(TriggerDefinitionAdapter &ctx) noexcept;
TriggerTableFact prepare_trigger_header(TriggerDefinitionAdapter &ctx, TriggerHeader header) noexcept;
TriggerReferenceFact prepare_trigger_order(TriggerDefinitionAdapter &ctx, const peg::Node &reference,
    bool follows) noexcept;
int32_t compile_trigger_body(TriggerDefinitionAdapter &ctx, const peg::Node &body) noexcept;
TriggerDropFact read_trigger_drop_target(TriggerDefinitionAdapter &ctx, const peg::Node &name) noexcept;

struct TriggerApplyAdapter;
struct TriggerPublishResult;
TriggerPublishResult publish_trigger(TriggerApplyAdapter &ctx) noexcept;
TriggerPublishResult analyze_trigger_dependencies(TriggerApplyAdapter &ctx) noexcept;
TriggerPublishResult publish_trigger_dependencies(TriggerApplyAdapter &ctx, int64_t table_version,
    int64_t trigger_version) noexcept;
int32_t drop_bound_trigger(const TriggerApplyAdapter &ctx, rust::Slice<const uint8_t> database,
    rust::Slice<const uint8_t> name, bool if_exists) noexcept;

struct RoutineCatalogAdapter;
struct RoutineTargetFact;
struct RoutineChange;
RoutineTargetFact read_routine_target(RoutineCatalogAdapter &ctx, const peg::Node &qualified_name,
    RoutineKind kind, bool alter) noexcept;
int32_t prepare_routine_alter(RoutineCatalogAdapter &ctx, rust::Slice<const RoutineChange> changes) noexcept;

struct RoutineApplyAdapter;
struct RoutineDropInput;
int32_t drop_standalone_routine(const RoutineApplyAdapter &ctx, RoutineDropInput request) noexcept;
int32_t alter_standalone_routine(RoutineApplyAdapter &ctx) noexcept;

enum class ViewOperation : uint8_t;
enum class ViewCheckOption : uint8_t;
struct ViewDefinitionAdapter;
struct ViewAliasInput;
struct ViewProjection;
int32_t prepare_view_target(ViewDefinitionAdapter &ctx, TableNameInput table, ViewOperation operation) noexcept;
ViewProjection resolve_view_projection(ViewDefinitionAdapter &ctx, const peg::Node &query,
    rust::Slice<const ViewAliasInput> aliases) noexcept;
int32_t assemble_view_schema(ViewDefinitionAdapter &ctx, bool generate_aliases, ViewCheckOption check,
    bool needs_drop_privilege) noexcept;

struct ViewSubmissionAdapter;
int32_t write_view_schema(ViewSubmissionAdapter &ctx, ViewOperation operation) noexcept;

struct CreateIndexAdapter;
struct IndexBuildSubmission;
IndexBuildSubmission submit_index_build(CreateIndexAdapter &ctx) noexcept;
void assign_index_identity(CreateIndexAdapter &ctx, uint64_t index_id, int64_t version) noexcept;
int32_t wait_for_created_index(const CreateIndexAdapter &ctx, int64_t task_id,
    bool retry_at_executor) noexcept;

struct AlterIndexObserverAdapter;
struct AlterIndexInterruption;
struct IndexBuildObservation;
AlterIndexInterruption alter_index_interruption(const AlterIndexObserverAdapter &ctx) noexcept;
IndexBuildObservation observe_alter_index(const AlterIndexObserverAdapter &ctx) noexcept;
void drop_unfinished_index(AlterIndexObserverAdapter &ctx) noexcept;

enum class AccountMutationMode : uint8_t;
struct MutationAccountInput;
struct MutationAccountSnapshot;
struct AccountWriteResult;
struct RenamePair;
struct AccountLookup;
MutationAccountSnapshot read_mutation_accounts(const ObResolverParams &ctx,
    rust::Slice<const MutationAccountInput> accounts, AccountMutationMode mode) noexcept;
int32_t create_roles(const ObExecContext &ctx, rust::Slice<const AccountLookup> roles,
    bool if_not_exists) noexcept;
AccountWriteResult drop_accounts(const ObExecContext &ctx, rust::Slice<const AccountLookup> accounts,
    bool role) noexcept;
AccountWriteResult rename_accounts(const ObExecContext &ctx, rust::Slice<const RenamePair> accounts) noexcept;

struct UserIdentityFact;
struct NewUserInput;
struct UserTlsInput;
struct UserConnectionLimits;
enum class AccessScope : uint8_t;
struct NewUserInput;
struct AccessCatalogOptions;
struct AccessNameFact;
struct TableNameInput;
struct DispatchAdapter;
int32_t dispatch_create_table_or_view(DispatchAdapter &ctx) noexcept;
int32_t dispatch_alter_table(DispatchAdapter &ctx) noexcept;
int32_t dispatch_table_mutation(DispatchAdapter &ctx) noexcept;
int32_t dispatch_global_variables(DispatchAdapter &ctx) noexcept;
int32_t dispatch_create_index(DispatchAdapter &ctx) noexcept;
int32_t dispatch_table_copy(DispatchAdapter &ctx) noexcept;
int32_t dispatch_table_merge(DispatchAdapter &ctx) noexcept;
int32_t dispatch_database(DispatchAdapter &ctx) noexcept;
int32_t dispatch_create_user(DispatchAdapter &ctx) noexcept;
int32_t dispatch_role_activation(DispatchAdapter &ctx) noexcept;
int32_t dispatch_account_management(DispatchAdapter &ctx) noexcept;
int32_t dispatch_password_change(DispatchAdapter &ctx) noexcept;
int32_t dispatch_account_lock(DispatchAdapter &ctx) noexcept;
int32_t dispatch_role_membership(DispatchAdapter &ctx) noexcept;
int32_t dispatch_privilege_change(DispatchAdapter &ctx) noexcept;
int32_t dispatch_management(DispatchAdapter &ctx) noexcept;
int32_t dispatch_session_kill(DispatchAdapter &ctx) noexcept;
int32_t dispatch_table_lock(DispatchAdapter &ctx) noexcept;
int32_t dispatch_outline(DispatchAdapter &ctx) noexcept;
int32_t dispatch_create_routine(DispatchAdapter &ctx) noexcept;
int32_t dispatch_routine_mutation(DispatchAdapter &ctx) noexcept;
int32_t dispatch_package(DispatchAdapter &ctx) noexcept;
int32_t dispatch_trigger(DispatchAdapter &ctx) noexcept;
int32_t dispatch_analyze(DispatchAdapter &ctx) noexcept;

struct SessionKillCompiler;
struct SessionKillAdapter;
struct KillSessionId;
struct KillSessionActor;
struct KillSessionTarget;
enum class SessionTerminationMode : uint8_t;
int32_t compile_session_kill_target(SessionKillCompiler &ctx, const peg::Node &target) noexcept;
KillSessionId evaluate_session_kill_id(SessionKillAdapter &ctx) noexcept;
KillSessionActor read_session_kill_actor(SessionKillAdapter &ctx) noexcept;
KillSessionTarget pin_session_kill_target(SessionKillAdapter &ctx, uint32_t id) noexcept;
int32_t terminate_bound_session(SessionKillAdapter &ctx, SessionTerminationMode mode) noexcept;

struct TableLockCompiler;
struct TableLockAdapter;
struct CompiledTableLock;
struct SessionTableLockTarget;
CompiledTableLock compile_table_lock_target(TableLockCompiler &ctx, const peg::Node &node) noexcept;
int32_t apply_session_table_locks(TableLockAdapter &ctx, rust::Slice<const SessionTableLockTarget> targets) noexcept;
int32_t release_session_table_locks(TableLockAdapter &ctx) noexcept;

struct VariableUpdateAdapter;
enum class VariableUpdateScope : uint8_t;
int32_t apply_variable_update(VariableUpdateAdapter &ctx, size_t index, VariableUpdateScope scope) noexcept;
int32_t finish_variable_update(VariableUpdateAdapter &ctx) noexcept;

struct AlterTableCompileAdapter;
struct TableMutationName;
struct TableOptionFacts;
struct BoundScalarOption;
struct BoundJsonStorage;
struct AlterEncodingState;
struct AlterEncodingId;
enum class ConstraintLookupKind : uint8_t;
struct AlterConstraintMatches;
struct AlterCheckResult;
struct ExistingCheckName;
struct BoundForeignKey;
struct BoundAlterIndex;
struct BoundIndexMutation;
struct BoundPrimaryMutation;
struct AlterPrimaryKeyWriter;
struct AlterPrimaryFacts;
struct PrimaryKeyCatalogBool;
struct AlterPrimaryMember;
enum class PrimaryChangeDiagnostic : uint8_t;
enum class PrimaryKeyDiagnostic : uint8_t;
struct AlterVisibility;
struct AlterConstraintChanges;
struct AlterOptionsFact;
TableMutationName resolve_alteration_target(AlterTableCompileAdapter &ctx, TableNameInput name) noexcept;
int32_t begin_alteration_actions(AlterTableCompileAdapter &ctx) noexcept;
int32_t apply_alteration_rename(AlterTableCompileAdapter &ctx, TableNameInput name) noexcept;
TableOptionFacts begin_alteration_table_options(AlterTableCompileAdapter &ctx) noexcept;
void begin_alteration_conversion(AlterTableCompileAdapter &ctx) noexcept;
AlterEncodingState read_alteration_default_encoding(const AlterTableCompileAdapter &ctx, bool charset) noexcept;
AlterEncodingId lookup_alteration_encoding(bool charset, rust::Slice<const uint8_t> name) noexcept;
int32_t apply_alteration_encoding(AlterTableCompileAdapter &ctx, bool charset, uint16_t id, bool conversion) noexcept;
int32_t apply_alteration_scalar_option(AlterTableCompileAdapter &ctx, const BoundScalarOption &option) noexcept;
int32_t apply_alteration_json_storage(AlterTableCompileAdapter &ctx, const BoundJsonStorage &option) noexcept;
void register_alteration_constraint_action(AlterTableCompileAdapter &ctx) noexcept;
rust::Vec<ExistingCheckName> existing_alteration_checks(const AlterTableCompileAdapter &ctx) noexcept;
DefinitionName generate_alteration_check_name(const AlterTableCompileAdapter &ctx) noexcept;
int32_t apply_alteration_check(AlterTableCompileAdapter &ctx, const peg::Node &expression,
    rust::Slice<const uint8_t> name, bool generated, bool enforced) noexcept;
int32_t apply_alteration_foreign_key(AlterTableCompileAdapter &ctx, const BoundForeignKey &key) noexcept;
int32_t drop_alteration_foreign_key(AlterTableCompileAdapter &ctx, rust::Slice<const uint8_t> name) noexcept;
AlterCheckResult drop_alteration_check(AlterTableCompileAdapter &ctx, rust::Slice<const uint8_t> name) noexcept;
AlterCheckResult change_alteration_check_enforcement(AlterTableCompileAdapter &ctx,
    rust::Slice<const uint8_t> name, bool enforced) noexcept;
AlterConstraintMatches lookup_alteration_constraint(const AlterTableCompileAdapter &ctx,
    rust::Slice<const uint8_t> name, ConstraintLookupKind lookup) noexcept;
void register_alteration_index_addition(AlterTableCompileAdapter &ctx) noexcept;
int32_t apply_alteration_index_mutation(AlterTableCompileAdapter &ctx, const BoundIndexMutation &mutation) noexcept;
int32_t apply_alteration_primary_key(AlterTableCompileAdapter &ctx, const BoundPrimaryMutation &mutation) noexcept;
AlterPrimaryFacts read_alteration_primary_facts(const AlterPrimaryKeyWriter &writer) noexcept;
PrimaryKeyCatalogBool read_alteration_primary_vector_info(const AlterPrimaryKeyWriter &writer) noexcept;
int32_t begin_alteration_primary_key(AlterPrimaryKeyWriter &writer, bool replace) noexcept;
AlterPrimaryMember prepare_alteration_primary_member(AlterPrimaryKeyWriter &writer,
    rust::Slice<const uint8_t> name) noexcept;
int32_t append_alteration_primary_member(AlterPrimaryKeyWriter &writer) noexcept;
int32_t submit_alteration_primary_key(AlterPrimaryKeyWriter &writer) noexcept;
int32_t submit_alteration_primary_drop(AlterPrimaryKeyWriter &writer) noexcept;
int32_t report_alteration_primary_error(const AlterPrimaryKeyWriter &writer,
    PrimaryChangeDiagnostic diagnostic) noexcept;
int32_t report_alteration_primary_column_error(const AlterPrimaryKeyWriter &writer,
    PrimaryKeyDiagnostic diagnostic) noexcept;
struct PrimaryKeyExecutionCatalog;
struct IndexKeyCatalog;
struct IndexKeyMemberFact;
struct CreationKeyLength;
IndexKeyMemberFact read_index_key_member(const IndexKeyCatalog &catalog, size_t slot) noexcept;
CreationKeyLength read_index_key_bytes(const IndexKeyCatalog &catalog, size_t slot) noexcept;
struct PrimaryForeignKeyFact;
PrimaryKeyCatalogBool read_execution_primary_vector_info(const PrimaryKeyExecutionCatalog &catalog) noexcept;
PrimaryForeignKeyFact read_execution_primary_foreign_key(const PrimaryKeyExecutionCatalog &catalog,
    size_t index) noexcept;
PrimaryKeyCatalogBool read_execution_primary_child_rowkey(const PrimaryKeyExecutionCatalog &catalog,
    size_t foreign_key, size_t column) noexcept;
struct PartitionRemovalCatalog;
struct ExchangePartitionCatalog;
struct ExchangeCompatibilityCatalog;
struct ExchangeAuxiliaryCatalog;
struct ExchangeAuxiliaryScan;
struct ExchangeAuxiliaryStorage;
struct ExchangeGlobalIndexWriter;
ExchangeAuxiliaryStorage read_exchange_index_storage(ExchangeAuxiliaryScan &catalog, size_t slot) noexcept;
ExchangeAuxiliaryStorage read_exchange_lob_storage(ExchangeAuxiliaryScan &catalog, bool meta) noexcept;
int32_t retain_exchange_auxiliary(ExchangeAuxiliaryScan &catalog) noexcept;
int32_t invalidate_exchange_global_index(ExchangeGlobalIndexWriter &writer, bool incoming, uint64_t table_id) noexcept;
struct ExchangeAuxiliaryMember;
struct ExchangeAuxiliaryName;
ExchangeAuxiliaryMember read_exchange_auxiliary_member(const ExchangeAuxiliaryCatalog &catalog,
    bool incoming, size_t slot) noexcept;
ExchangeAuxiliaryName read_exchange_auxiliary_name(const ExchangeAuxiliaryCatalog &catalog,
    bool incoming, size_t slot) noexcept;
int32_t check_exchange_auxiliary_index(ExchangeAuxiliaryCatalog &catalog, size_t base, size_t incoming) noexcept;
int32_t record_exchange_auxiliary_pair(ExchangeAuxiliaryCatalog &catalog, size_t base, size_t incoming) noexcept;
struct ExchangeColumn;
struct ExchangeColumnPair;
struct ExchangeValueEquality;
enum class ExchangeDependency : uint8_t;
enum class ExchangeColumnValue : uint8_t;
int32_t check_exchange_dependency(const ExchangeCompatibilityCatalog &catalog, ExchangeDependency dependency) noexcept;
ExchangeColumn next_exchange_column(ExchangeCompatibilityCatalog &catalog, bool incoming) noexcept;
ExchangeColumnPair read_exchange_column_pair(const ExchangeCompatibilityCatalog &catalog) noexcept;
ExchangeValueEquality compare_exchange_column_value(const ExchangeCompatibilityCatalog &catalog,
                                                     ExchangeColumnValue value) noexcept;
int32_t check_exchange_constraint_slot(const ExchangeCompatibilityCatalog &catalog, bool incoming, size_t slot) noexcept;
bool compare_exchange_constraint(const ExchangeCompatibilityCatalog &catalog, size_t base, size_t incoming) noexcept;
struct ExchangeTabletCatalog;
struct ExchangeMetadataWriter;
struct ExchangeMetadataWrite;
bool exchange_metadata_schemas_valid(const ExchangeMetadataWriter &writer) noexcept;
int32_t write_exchange_metadata(ExchangeMetadataWriter &writer, ExchangeMetadataWrite write) noexcept;
struct ExchangeAuxiliaryTabletCatalog;
struct ExchangeAuxiliaryPartition;
struct ExchangeAuxiliaryDataPartition;
uint64_t read_exchange_auxiliary_table_tablet(const ExchangeAuxiliaryTabletCatalog &catalog, bool incoming) noexcept;
ExchangeAuxiliaryDataPartition locate_exchange_auxiliary_data_partition(ExchangeAuxiliaryTabletCatalog &catalog,
    bool incoming, size_t slot, bool child) noexcept;
ExchangeAuxiliaryPartition read_exchange_auxiliary_parent(ExchangeAuxiliaryTabletCatalog &catalog) noexcept;
ExchangeAuxiliaryPartition read_exchange_auxiliary_child(const ExchangeAuxiliaryTabletCatalog &catalog) noexcept;
int32_t append_exchange_auxiliary_tablet_pair(ExchangeAuxiliaryTabletCatalog &catalog,
    uint64_t base, uint64_t incoming) noexcept;
struct ExchangePartitionLookup;
struct ExchangePartitionPair;
struct ExchangeTabletTarget;
enum class ExchangeTabletSource : uint8_t;
ExchangePartitionLookup lookup_exchange_parent(ExchangePartitionCatalog &catalog) noexcept;
ExchangePartitionLookup lookup_exchange_child(ExchangePartitionCatalog &catalog) noexcept;
bool exchange_partition_keys_equal(const ExchangePartitionCatalog &catalog) noexcept;
bool exchange_partition_has_bounds(const ExchangePartitionCatalog &catalog) noexcept;
ExchangePartitionPair read_exchange_partition_pair(const ExchangePartitionCatalog &catalog, int64_t slot) noexcept;
bool exchange_range_bounds_equal(const ExchangePartitionCatalog &catalog, int64_t slot) noexcept;
bool exchange_list_rows_equal(const ExchangePartitionCatalog &catalog, int64_t slot, int64_t row) noexcept;
ExchangeTabletTarget read_exchange_tablet_target(const ExchangeTabletCatalog &catalog) noexcept;
int32_t append_exchange_tablets(ExchangeTabletCatalog &catalog, ExchangeTabletSource source) noexcept;
struct PartitionSchemaFormatCatalog;
struct PartitionKeyExpressionBinder;
struct PartitionFunctionBinder;
struct PartitionElementWriter;
struct PartitionScalarBinder;
struct PartitionScalarReferenceFacts;
PartitionScalarReferenceFacts read_partition_scalar_reference(const PartitionScalarBinder &binder, size_t slot) noexcept;
int32_t replace_partition_scalar_function(PartitionScalarBinder &binder, size_t slot) noexcept;
int32_t formalize_partition_scalar(PartitionScalarBinder &binder) noexcept;
int32_t validate_partition_scalar_functions(PartitionScalarBinder &binder) noexcept;
int32_t validate_partition_scalar_type(PartitionScalarBinder &binder) noexcept;
struct GeneratedReferenceBinder;
struct ResolvedGeneratedExpression;
struct ResolvedGeneratedReference;
struct ResolvedGeneratedColumn;
struct ResolvedGeneratedPrecision;
struct GeneratedPurityResult;
struct GeneratedSourceBinder;
struct GeneratedDefaultRewrite;
void apply_generated_source_name(GeneratedSourceBinder &binder, size_t slot) noexcept;
const ObRawExpr *read_generated_source_root(const GeneratedSourceBinder &binder) noexcept;
GeneratedDefaultRewrite resolve_generated_source_defaults(GeneratedSourceBinder &binder) noexcept;
struct StoredDefaultExpressionBinder;
int64_t first_stored_default_access_count(const StoredDefaultExpressionBinder &binder) noexcept;
bool stored_default_access_is_routine(const StoredDefaultExpressionBinder &binder, size_t slot) noexcept;
int32_t formalize_stored_default(StoredDefaultExpressionBinder &binder) noexcept;
struct StoredDefaultEvaluator;
enum class StoredDefaultCast : uint8_t;
int32_t bind_stored_default_source(StoredDefaultEvaluator &evaluator, bool convert_schema_text) noexcept;
int32_t transform_stored_default(StoredDefaultEvaluator &evaluator) noexcept;
int32_t evaluate_stored_default_value(StoredDefaultEvaluator &evaluator) noexcept;
int32_t cast_stored_default_value(
    StoredDefaultEvaluator &evaluator, StoredDefaultCast target, bool validate) noexcept;
int32_t validate_stored_default_assignment(StoredDefaultEvaluator &evaluator) noexcept;
bool stored_default_source_is_empty(const StoredDefaultEvaluator &evaluator) noexcept;
int32_t store_stored_default_expression(StoredDefaultEvaluator &evaluator, bool empty_literal) noexcept;
int32_t publish_stored_default_value(StoredDefaultEvaluator &evaluator) noexcept;
struct GeneratedOperatorTreeReader;
ObRawExpr *generated_operator_root(const GeneratedOperatorTreeReader &reader) noexcept;
ObRawExpr *read_generated_operator_child(ObRawExpr *expr, size_t slot) noexcept;
GeneratedPurityResult read_generated_operator_policy(ObRawExpr *expr) noexcept;
ResolvedGeneratedReference read_resolved_generated_reference(
    const ResolvedGeneratedExpression &binder, size_t slot) noexcept;
int32_t bind_resolved_generated_column(ResolvedGeneratedExpression &binder, size_t slot) noexcept;
int32_t formalize_resolved_generated_expression(ResolvedGeneratedExpression &binder) noexcept;
int32_t erase_resolved_generated_casts(ResolvedGeneratedExpression &binder) noexcept;
ResolvedGeneratedPrecision read_resolved_generated_precision(const ResolvedGeneratedExpression &binder) noexcept;
void cap_resolved_generated_precision(ResolvedGeneratedExpression &binder, uint8_t precision) noexcept;
GeneratedPurityResult validate_resolved_generated_functions(ResolvedGeneratedExpression &binder) noexcept;
struct GeneratedReferenceFacts;
struct GeneratedDependencyFacts;
enum class GeneratedReferenceLookup : uint8_t;
GeneratedReferenceFacts read_generated_reference(const GeneratedReferenceBinder &binder, size_t slot) noexcept;
GeneratedDependencyFacts lookup_generated_dependency(GeneratedReferenceBinder &binder, size_t slot,
    GeneratedReferenceLookup source) noexcept;
ResolvedGeneratedColumn lookup_resolved_generated_column(
    ResolvedGeneratedExpression &binder, size_t slot, GeneratedReferenceLookup source) noexcept;
int32_t write_generated_dependency(GeneratedReferenceBinder &binder, size_t slot) noexcept;
int32_t add_generated_dependency_group(GeneratedReferenceBinder &binder) noexcept;
void mark_generated_dependency_source(GeneratedReferenceBinder &binder) noexcept;
struct GeneratedExpressionFinalizer;
int32_t formalize_generated_source(GeneratedExpressionFinalizer &finalizer) noexcept;
int32_t resolve_generated_collection_target(GeneratedExpressionFinalizer &finalizer) noexcept;
int32_t erase_generated_operand_casts(GeneratedExpressionFinalizer &finalizer) noexcept;
int32_t prepare_generated_validation_expression(GeneratedExpressionFinalizer &finalizer,
    bool use_declared_cast) noexcept;
int32_t formalize_generated_validation_expression(GeneratedExpressionFinalizer &finalizer) noexcept;
GeneratedPurityResult check_generated_function_purity(GeneratedExpressionFinalizer &finalizer) noexcept;
int32_t extract_generated_local_variables(GeneratedExpressionFinalizer &finalizer) noexcept;
int32_t serialize_generated_source(GeneratedExpressionFinalizer &finalizer) noexcept;
int32_t validate_serialized_generated_source(GeneratedExpressionFinalizer &finalizer) noexcept;
struct PartitionKeyReferenceBinder;
struct PartitionKeyReferenceFacts;
PartitionKeyReferenceFacts read_partition_key_reference(const PartitionKeyReferenceBinder &binder, size_t slot) noexcept;
int32_t replace_partition_key_function(PartitionKeyReferenceBinder &binder, size_t slot) noexcept;
bool partition_key_column_matches(const PartitionKeyReferenceBinder &binder, size_t reference, size_t bound) noexcept;
bool lookup_partition_key_column(PartitionKeyReferenceBinder &binder, size_t slot) noexcept;
int32_t write_partition_key_column(PartitionKeyReferenceBinder &binder, size_t slot) noexcept;
int32_t reuse_partition_key_column(PartitionKeyReferenceBinder &binder, size_t reference, size_t bound) noexcept;
int32_t validate_bound_partition_key(PartitionKeyReferenceBinder &binder) noexcept;
int32_t formalize_bound_partition_key(PartitionKeyReferenceBinder &binder) noexcept;
struct AlterPartitionKeyCatalog;
struct AlterPartitionKeyExpression;
struct AlterKeyFlag;
struct AlterKeyTableSource;
struct AlterKeyNodeFacts;
struct PartitionSchemaCount;
enum class AlterKeyLevel : uint8_t;
AlterKeyFlag altered_partition_key_same_type(const AlterPartitionKeyCatalog &catalog) noexcept;
PartitionSchemaCount read_altered_partition_key_indexes(AlterPartitionKeyCatalog &catalog) noexcept;
AlterKeyFlag read_altered_partition_key_table(AlterPartitionKeyCatalog &catalog, AlterKeyTableSource source) noexcept;
int32_t retain_altered_partition_key_table(AlterPartitionKeyCatalog &catalog) noexcept;
bool find_altered_partition_key_column(AlterPartitionKeyCatalog &catalog, size_t slot) noexcept;
AlterKeyFlag altered_partition_key_membership(const AlterPartitionKeyCatalog &catalog, AlterKeyLevel level) noexcept;
bool altered_partition_key_on_global_index(const AlterPartitionKeyCatalog &catalog) noexcept;
int32_t check_altered_partition_key(AlterPartitionKeyCatalog &catalog, AlterKeyLevel level) noexcept;
AlterKeyNodeFacts read_altered_key_node(const AlterPartitionKeyExpression &expression) noexcept;
int32_t write_altered_key_column(AlterPartitionKeyExpression &expression) noexcept;
int32_t enter_altered_key_argument(AlterPartitionKeyExpression &expression, size_t slot) noexcept;
void leave_altered_key_argument(AlterPartitionKeyExpression &expression) noexcept;
struct PartitionKeyValidator;
struct PartitionKeyShape;
struct PartitionKeyTarget;
struct PartitionKeyColumnFacts;
PartitionKeyShape read_partition_key_shape(const PartitionKeyValidator &validator) noexcept;
PartitionKeyColumnFacts read_partition_key_column(const PartitionKeyValidator &validator,
    PartitionKeyTarget target) noexcept;
int32_t check_partition_key_functions(PartitionKeyValidator &validator, PartitionKeyTarget target) noexcept;
int32_t formalize_partition_key_target(PartitionKeyValidator &validator, PartitionKeyTarget target) noexcept;
int32_t check_partition_key_operands(PartitionKeyValidator &validator, PartitionKeyTarget target) noexcept;
struct DefaultPartitionElementWriter;
void set_default_partition_count(DefaultPartitionElementWriter &writer, int64_t count) noexcept;
int32_t append_default_hash_partition(DefaultPartitionElementWriter &writer, int64_t ordinal,
    rust::Slice<const uint8_t> name) noexcept;
int32_t begin_default_partition_value(DefaultPartitionElementWriter &writer, bool list) noexcept;
int32_t append_default_partition_maximum(DefaultPartitionElementWriter &writer) noexcept;
int32_t append_default_value_partition(DefaultPartitionElementWriter &writer, int64_t ordinal) noexcept;
int32_t write_partition_element_name(PartitionElementWriter &writer, size_t slot) noexcept;
int32_t write_partition_scalar(PartitionElementWriter &writer, const peg::Node &expression, size_t key) noexcept;
int32_t write_partition_maximum(PartitionElementWriter &writer) noexcept;
int32_t begin_partition_value_row(PartitionElementWriter &writer) noexcept;
int32_t reserve_partition_value_row(PartitionElementWriter &writer, size_t capacity) noexcept;
int32_t append_partition_value_group(PartitionElementWriter &writer) noexcept;
int32_t finish_partition_value_row(PartitionElementWriter &writer) noexcept;
int32_t append_partition_element(PartitionElementWriter &writer, bool set_ordinal, size_t ordinal) noexcept;
int32_t bind_partition_element_children(PartitionElementWriter &writer, size_t slot) noexcept;
void finish_partition_elements(PartitionElementWriter &writer, size_t count) noexcept;
enum class BoundPartitionFunction : uint8_t;
int32_t store_partition_function_expression(PartitionFunctionBinder &binder, bool lowercase) noexcept;
int32_t bind_partition_function_keys(PartitionFunctionBinder &binder, BoundPartitionFunction kind) noexcept;
int32_t apply_partition_function_keys(PartitionFunctionBinder &binder) noexcept;
struct PartitionKeyExpressionFact;
PartitionKeyExpressionFact resolve_partition_key_expression(PartitionKeyExpressionBinder &binder,
    const peg::Node &node) noexcept;
int32_t retain_partition_key_expression(PartitionKeyExpressionBinder &binder) noexcept;
size_t partition_expression_key_count(const PartitionKeyExpressionBinder &binder) noexcept;
bool partition_expression_keys_equal(const PartitionKeyExpressionBinder &binder, size_t left, size_t right) noexcept;
struct PartitionSchemaLayout;
struct PartitionSchemaIndex;
struct PartitionSchemaGroup;
PartitionSchemaLayout read_format_partition_layout(const PartitionSchemaFormatCatalog &catalog) noexcept;
PartitionSchemaCount read_format_leaf_count(const PartitionSchemaFormatCatalog &catalog) noexcept;
PartitionSchemaCount read_format_child_count(const PartitionSchemaFormatCatalog &catalog, int64_t parent) noexcept;
int32_t reserve_format_partitions(PartitionSchemaFormatCatalog &catalog, PartitionSchemaGroup group,
                                 int64_t count) noexcept;
int32_t add_format_partition(PartitionSchemaFormatCatalog &catalog, PartitionSchemaGroup group,
                             int64_t template_index, rust::Slice<const uint8_t> name) noexcept;
struct CatalogRemovalName;
CatalogRemovalName read_format_partition_name(const PartitionSchemaFormatCatalog &catalog,
                                               PartitionSchemaGroup group, int64_t slot) noexcept;
PartitionSchemaIndex read_format_partition_index(const PartitionSchemaFormatCatalog &catalog,
                                                 PartitionSchemaGroup group, int64_t slot) noexcept;
int32_t write_format_partition_index(PartitionSchemaFormatCatalog &catalog, PartitionSchemaGroup group,
                                      int64_t slot, int64_t index) noexcept;
void mark_format_template_valid(PartitionSchemaFormatCatalog &catalog) noexcept;
struct PartitionIdentifierSchema;
struct PartitionIdentifierWriter;
struct IdentifierChildren;
enum class IdentifierTarget : uint8_t;
int64_t read_identifier_leaves(const PartitionIdentifierSchema &schema) noexcept;
IdentifierChildren read_identifier_children(const PartitionIdentifierWriter &writer, int64_t parent) noexcept;
int32_t assign_partition_identifier(PartitionIdentifierWriter &writer, IdentifierTarget target,
                                    int64_t parent, int64_t child) noexcept;
struct PartitionAppendCatalog;
struct CatalogAppendParent;
struct CatalogAppendGroup;
struct CatalogAppendRangeResult;
struct CatalogAppendIndex;
struct CatalogAppendExistingParent;
struct CatalogRemovalName;
CatalogAppendParent read_append_parent(const PartitionAppendCatalog &catalog, bool proposed, int64_t slot) noexcept;
CatalogRemovalName read_append_child(const PartitionAppendCatalog &catalog, bool proposed,
                                     int64_t parent, int64_t slot) noexcept;
CatalogAppendRangeResult compare_append_range(const PartitionAppendCatalog &catalog,
    CatalogAppendGroup group, bool previous_proposed, int64_t previous, int64_t next) noexcept;
int32_t check_append_list(const PartitionAppendCatalog &catalog, CatalogAppendGroup group) noexcept;
CatalogAppendIndex read_append_max_parent_index(const PartitionAppendCatalog &catalog) noexcept;
CatalogAppendExistingParent read_append_existing_parent_indexes(const PartitionAppendCatalog &catalog,
                                                                 int64_t slot) noexcept;
CatalogAppendIndex read_append_proposed_child_index(const PartitionAppendCatalog &catalog,
                                                    int64_t parent, int64_t child) noexcept;
struct LocalIndexPartitionCatalog;
struct LocalIndexPartitionPair;
struct LocalIndexPartitionEquality;
struct PartitionNameCount;
PartitionNameCount local_index_partition_child_count(const LocalIndexPartitionCatalog &catalog, size_t parent) noexcept;
LocalIndexPartitionPair select_local_index_parent(LocalIndexPartitionCatalog &catalog, size_t parent,
                                                 bool subpartition, size_t child) noexcept;
LocalIndexPartitionPair select_local_index_child(LocalIndexPartitionCatalog &catalog) noexcept;
LocalIndexPartitionEquality local_index_partition_values_match(const LocalIndexPartitionCatalog &catalog,
                                                               bool child) noexcept;
int32_t apply_local_index_partition_name(LocalIndexPartitionCatalog &catalog, bool child) noexcept;
struct SubpartitionRemovalCatalog;
struct CatalogRemovalForeignKey;
struct CatalogSubpartitionParent;
CatalogRemovalName read_subpartition_removal_request(const SubpartitionRemovalCatalog &catalog, size_t index) noexcept;
CatalogSubpartitionParent read_subpartition_removal_parent(const SubpartitionRemovalCatalog &catalog, size_t index) noexcept;
CatalogRemovalName read_subpartition_removal_child(const SubpartitionRemovalCatalog &catalog,
                                                  size_t parent, size_t child) noexcept;
CatalogRemovalForeignKey read_removal_foreign_key(const PartitionRemovalCatalog &catalog, size_t index) noexcept;
CatalogRemovalName read_removal_partition_name(const PartitionRemovalCatalog &catalog,
                                              bool requested, int64_t index) noexcept;
struct PrimaryRoutingColumn;
struct BoundPartitionChange;
int32_t apply_alteration_partition_change(AlterTableCompileAdapter &ctx,
    const BoundPartitionChange &change) noexcept;
struct AlterColumnFacts;
struct BoundAlterColumns;
struct BoundColumnName;
struct TableNameFact;
AlterColumnFacts read_alteration_column_facts(const AlterTableCompileAdapter &ctx, bool modifying) noexcept;
int32_t apply_alteration_columns(AlterTableCompileAdapter &ctx, const BoundAlterColumns &plan) noexcept;
TableNameFact read_alteration_column_target(const AlterTableCompileAdapter &ctx) noexcept;
const DefaultLiteralContext &alteration_default_context(const AlterTableCompileAdapter &ctx) noexcept;
int32_t register_alteration_column_drop(AlterTableCompileAdapter &ctx) noexcept;
int32_t apply_alteration_column_rename(AlterTableCompileAdapter &ctx,
    const BoundColumnName &original, const BoundColumnName &replacement) noexcept;
int32_t apply_alteration_column_default(AlterTableCompileAdapter &ctx,
    const BoundColumnName &column, rust::Slice<const BoundDefaultValue> value) noexcept;
int32_t apply_alteration_force_columns(AlterTableCompileAdapter &ctx) noexcept;
int32_t check_alteration_skip_indexes(AlterTableCompileAdapter &ctx) noexcept;
int32_t apply_alteration_drop_column(AlterTableCompileAdapter &ctx, const BoundColumnName &column) noexcept;
int32_t compile_alteration_add_index(AlterTableCompileAdapter &ctx, const BoundAlterIndex &index) noexcept;
AlterVisibility alteration_column_visibility(AlterTableCompileAdapter &ctx) noexcept;
AlterConstraintChanges alteration_constraint_changes(const AlterTableCompileAdapter &ctx) noexcept;
struct AlterDependencyCount;
struct AlterDependencyColumn;
struct AlterGeneratedInspection;
enum class AlterDependencyDiagnostic : uint8_t;
AlterDependencyCount read_alter_dependency_count(const AlterTableCompileAdapter &ctx) noexcept;
AlterDependencyColumn read_alter_dependency_column(const AlterTableCompileAdapter &ctx, size_t slot) noexcept;
AlterGeneratedInspection inspect_alter_generated_expression(const AlterTableCompileAdapter &ctx,
    rust::Slice<const uint8_t> source) noexcept;
bool alter_generated_builtin_exists(rust::Slice<const uint8_t> name) noexcept;
int32_t report_alter_dependency_error(AlterDependencyDiagnostic error, rust::Slice<const uint8_t> name) noexcept;
void use_alteration_inplace_algorithm(AlterTableCompileAdapter &ctx) noexcept;
AlterOptionsFact finalize_alteration_options(AlterTableCompileAdapter &ctx) noexcept;
int32_t pin_alteration_dependencies(AlterTableCompileAdapter &ctx) noexcept;
int32_t apply_alteration_parallel_hint(AlterTableCompileAdapter &ctx, DdlParallelHint hint) noexcept;
int32_t finish_alteration_definition(AlterTableCompileAdapter &ctx) noexcept;

struct AlterTableExecutionAdapter;
struct PreparedAlterationFact;
struct AlterConstraintFact;
struct AlterIndexActions;
struct AlterationSubmissionFact;
PreparedAlterationFact prepare_alter_table(AlterTableExecutionAdapter &ctx) noexcept;
rust::Vec<AlterConstraintFact> alter_constraint_facts(const AlterTableExecutionAdapter &ctx) noexcept;
void omit_constraint_validation(AlterTableExecutionAdapter &ctx, size_t constraint) noexcept;
AlterIndexActions read_alter_index_actions(AlterTableExecutionAdapter &ctx) noexcept;
AlterationSubmissionFact submit_alteration(AlterTableExecutionAdapter &ctx, rust::Slice<const size_t> order) noexcept;
AlterationSubmissionFact submit_partition_exchange(AlterTableExecutionAdapter &ctx) noexcept;
int32_t wait_alter_task(AlterTableExecutionAdapter &ctx, int64_t task, bool retry, bool cancellable) noexcept;
int32_t refresh_alter_schema(AlterTableExecutionAdapter &ctx) noexcept;
int32_t observe_alter_added_index(AlterTableExecutionAdapter &ctx, size_t action, size_t result) noexcept;
int32_t observe_alter_partition_index(AlterTableExecutionAdapter &ctx, size_t result) noexcept;
int32_t discard_alter_added_index(AlterTableExecutionAdapter &ctx, size_t action, size_t result) noexcept;
void observe_failed_alter_index(AlterTableExecutionAdapter &ctx) noexcept;
struct CreateTableCompileAdapter;
struct CreationTargetFact;
struct EncodingFact;
struct ExistingCheckName;
struct CreationElementPlan;
struct TableElementOrder;
struct ColumnBindingFacts;
struct CreationColumnNameLimits;
CreationTargetFact resolve_creation_target(CreateTableCompileAdapter &ctx, TableNameInput name) noexcept;
int32_t initialize_creation_schema(CreateTableCompileAdapter &ctx, TableNameInput name) noexcept;
EncodingFact read_creation_database_encoding(const CreateTableCompileAdapter &ctx) noexcept;
struct CreationKeyLayout;
struct CreationStorageFacts;
struct CreationStorageOptions;
bool creation_has_physical_primary(const CreateTableCompileAdapter &ctx) noexcept;
TableOptionFacts begin_creation_options(CreateTableCompileAdapter &ctx, uint16_t charset, uint16_t collation,
    const CreationKeyLayout &layout) noexcept;
int32_t apply_creation_scalar_option(CreateTableCompileAdapter &ctx, const BoundScalarOption &bound) noexcept;
int32_t apply_creation_json_storage(CreateTableCompileAdapter &ctx, const BoundJsonStorage &bound) noexcept;
CreationStorageFacts read_creation_storage_options(const CreateTableCompileAdapter &ctx) noexcept;
int32_t apply_creation_storage_options(CreateTableCompileAdapter &ctx, const CreationStorageOptions &options) noexcept;
struct CreationStoredColumn;
CreationStoredColumn creation_storage_column(const CreateTableCompileAdapter &ctx, size_t slot) noexcept;
ColumnBindingFacts read_creation_column_facts(const CreateTableCompileAdapter &ctx) noexcept;
CreationColumnNameLimits creation_column_name_limits() noexcept;
size_t creation_column_name_chars(rust::Slice<const uint8_t> name) noexcept;
uint64_t creation_column_name_hash(rust::Slice<const uint8_t> name) noexcept;
bool creation_column_names_equal(rust::Slice<const uint8_t> left, rust::Slice<const uint8_t> right) noexcept;
int32_t apply_creation_elements(CreateTableCompileAdapter &ctx, const CreationElementPlan &plan, const TableElementOrder &order,
    bool heap_organized, uint16_t charset, uint16_t collation, rust::Vec<size_t> &indexes) noexcept;
struct CreateTableElementWriter;
struct CreationColumnFacts;
struct CreationUserColumn;
enum class CreationColumnKey : uint8_t;
enum class CreationTimestampPosition : uint8_t;
CreationColumnFacts prepare_creation_column(CreateTableElementWriter &writer, size_t slot) noexcept;
int32_t preserve_creation_generated_default(CreateTableElementWriter &writer, size_t slot) noexcept;
CreationKeyLength creation_column_key_length(const CreateTableElementWriter &writer, size_t slot) noexcept;
int32_t apply_creation_column_key(CreateTableElementWriter &writer, size_t slot, CreationColumnKey key) noexcept;
int32_t publish_creation_column(CreateTableElementWriter &writer, size_t slot, CreationTimestampPosition timestamp) noexcept;
int32_t publish_creation_hidden_columns(CreateTableElementWriter &writer) noexcept;
CreationUserColumn creation_user_column(const CreateTableElementWriter &writer) noexcept;
struct DeclaredPrimaryContext;
struct DeclaredPrimaryMember;
struct DeclaredPrimaryNullability;
DeclaredPrimaryContext declared_primary_context(const CreateTableElementWriter &writer, size_t slot) noexcept;
DeclaredPrimaryMember read_declared_primary_member(const CreateTableElementWriter &writer, size_t key, size_t slot) noexcept;
CreationKeyLength install_declared_primary_member(CreateTableElementWriter &writer, uint64_t id, size_t position, bool measure) noexcept;
DeclaredPrimaryNullability finish_declared_primary_member(CreateTableElementWriter &writer, uint64_t id, bool record_rowkey) noexcept;
int32_t apply_declared_primary_options(CreateTableElementWriter &writer, size_t key) noexcept;
int32_t report_declared_primary_error(const CreateTableElementWriter &writer, size_t key, size_t slot,
    PrimaryKeyDiagnostic error) noexcept;
void finalize_creation_column_ids(CreateTableElementWriter &writer, bool has_auto_increment, uint64_t auto_increment) noexcept;
struct CreationQueryEnvironment;
CreationQueryEnvironment read_creation_query_environment(const CreateTableCompileAdapter &ctx) noexcept;
int32_t compile_creation_select(CreateTableCompileAdapter &ctx, const peg::Node &query, bool specified_columns) noexcept;
int32_t project_creation_select(CreateTableCompileAdapter &ctx) noexcept;
struct CreateTableProjectionWriter;
struct CreationIndexKeyWriter;
struct InlineKeyStart;
struct InlineKeyColumn;
struct RowWidthLength;
enum class InlineKeySource : uint8_t;
InlineKeyStart begin_creation_index_key(CreationIndexKeyWriter &writer, size_t slot) noexcept;
int32_t bind_creation_index_key(
    CreationIndexKeyWriter &writer, size_t slot, InlineKeySource source, int32_t prefix) noexcept;
int32_t check_creation_vector_key(CreationIndexKeyWriter &writer) noexcept;
InlineKeyColumn read_creation_index_key_column(const CreationIndexKeyWriter &writer) noexcept;
int32_t check_creation_index_key_domain(CreationIndexKeyWriter &writer, size_t slot) noexcept;
RowWidthLength measure_creation_index_key(const CreationIndexKeyWriter &writer) noexcept;
int32_t append_creation_index_key(CreationIndexKeyWriter &writer, bool first) noexcept;
struct CreationIndexPreparation;
struct CreationIndexMaterialization;
struct InlineIndexFact;
enum class InlineIndexStorage : uint8_t;
enum class InlineIndexStep : uint8_t;
int32_t resolve_inline_index_name(CreationIndexPreparation &writer) noexcept;
int32_t apply_inline_index_options(CreationIndexPreparation &writer) noexcept;
InlineIndexFact generate_inline_index_argument(CreationIndexPreparation &writer) noexcept;
void apply_inline_index_method(CreationIndexPreparation &writer) noexcept;
InlineIndexStorage read_inline_index_storage(const CreationIndexMaterialization &writer) noexcept;
InlineIndexFact prepare_inline_vector_argument(CreationIndexMaterialization &writer) noexcept;
int32_t apply_inline_index_step(CreationIndexMaterialization &writer, InlineIndexStep step) noexcept;
struct ProjectionFact;
struct ProjectionSourceDefault;
struct ProjectionTarget;
struct ProjectionNullability;
struct ProjectionEdit;
struct ProjectionAccuracy;
enum class ProjectionDefault : uint8_t;
ProjectionFact read_projection(CreateTableProjectionWriter &writer, size_t slot) noexcept;
ProjectionSourceDefault read_projection_source_default(CreateTableProjectionWriter &writer) noexcept;
int32_t apply_projection_default(CreateTableProjectionWriter &writer, ProjectionDefault value) noexcept;
int32_t apply_projection_type(CreateTableProjectionWriter &writer, bool null_as_binary,
    const ProjectionAccuracy &accuracy) noexcept;
ProjectionTarget read_projection_target(CreateTableProjectionWriter &writer) noexcept;
ProjectionNullability read_projection_nullability(const CreateTableProjectionWriter &writer, bool top_scope) noexcept;
int32_t publish_projection(CreateTableProjectionWriter &writer, const ProjectionEdit &edit) noexcept;
struct ImplicitPartitionKeyReader;
struct ImplicitKeyColumnFact;
ImplicitKeyColumnFact read_implicit_key_column(const ImplicitPartitionKeyReader &reader, size_t slot) noexcept;
struct PartitionKeyCoverageReader;
struct SchemaColumnReader;
struct SchemaColumnFacts;
struct RowWidthLength;
SchemaColumnFacts read_schema_column(const SchemaColumnReader &reader, size_t slot) noexcept;
RowWidthLength measure_schema_varchar(const SchemaColumnReader &reader, size_t slot) noexcept;
void warn_schema_column_id(const SchemaColumnReader &reader, size_t slot) noexcept;
struct ColumnTypeReader;
struct ColumnTypeComparison;
bool compare_column_member(const ColumnTypeReader &reader, size_t position) noexcept;
ColumnTypeComparison compare_collection_type(const ColumnTypeReader &reader) noexcept;
struct ColumnOrderReader;
struct ColumnRoutePosition;
ColumnRoutePosition read_next_column_position(ColumnOrderReader &reader) noexcept;
bool column_order_after_is_tail(const ColumnOrderReader &reader) noexcept;
struct AlterColumnRouteReader;
struct ColumnRouteBool;
struct ColumnRouteIndexCount;
struct ColumnRouteVectorSize;
ColumnOrderReader &alter_route_order_reader(AlterColumnRouteReader &reader) noexcept;
ColumnRouteBool read_alter_route_schema_rewrite(AlterColumnRouteReader &reader) noexcept;
ColumnRouteBool read_alter_route_has_vector(const AlterColumnRouteReader &reader) noexcept;
ColumnRouteIndexCount read_alter_route_index_count(AlterColumnRouteReader &reader) noexcept;
ColumnRouteBool load_alter_route_vector_index(AlterColumnRouteReader &reader, size_t slot) noexcept;
ColumnRouteVectorSize read_alter_route_vector_size(const AlterColumnRouteReader &reader) noexcept;
struct AddColumnTaskReader;
struct ColumnTaskActionFact;
ColumnTaskActionFact read_add_column_task_peer(const AddColumnTaskReader &reader, size_t slot) noexcept;
ColumnOrderReader &add_column_task_order(AddColumnTaskReader &reader) noexcept;
struct ColumnTaskPreflightReader;
struct ColumnTaskAddResult;
struct ColumnTaskDropFacts;
ColumnTaskActionFact read_column_task_action(const ColumnTaskPreflightReader &reader, size_t slot) noexcept;
ColumnTaskAddResult read_column_task_add(const ColumnTaskPreflightReader &reader, size_t slot) noexcept;
ColumnTaskDropFacts read_column_task_drop(const ColumnTaskPreflightReader &reader, size_t slot) noexcept;
bool read_column_task_drop_instant() noexcept;
struct ColumnPromotionReader;
struct ColumnPromotionStoredAction;
struct ColumnPromotionLob;
int32_t check_column_promotion_service(const ColumnPromotionReader &reader) noexcept;
ColumnRouteIndexCount load_column_promotion_indexes(ColumnPromotionReader &reader) noexcept;
ColumnRouteIndexCount load_column_promotion_drops(ColumnPromotionReader &reader) noexcept;
int32_t select_column_promotion_index(ColumnPromotionReader &reader, size_t slot) noexcept;
ColumnRouteBool read_column_promotion_index_drop(const ColumnPromotionReader &reader, size_t slot) noexcept;
ColumnRouteBool read_column_promotion_stored(const ColumnPromotionReader &reader, size_t slot) noexcept;
ColumnPromotionStoredAction read_column_promotion_stored_action(const ColumnPromotionReader &reader, size_t slot) noexcept;
ColumnRouteBool read_column_promotion_partition_key(const ColumnPromotionReader &reader, size_t slot) noexcept;
ColumnPromotionLob read_column_promotion_lob(ColumnPromotionReader &reader) noexcept;
struct AlterIndexTaskReader;
struct AlterIndexActionFact;
struct HeapIndexNameMatches;
AlterIndexActionFact read_alter_index_action(const AlterIndexTaskReader &reader, size_t slot) noexcept;
ColumnRouteBool read_alter_index_drop_kind(AlterIndexTaskReader &reader, size_t slot) noexcept;
bool alter_index_reuses_dropped_name(const AlterIndexTaskReader &reader, size_t drop_slot, size_t rename_slot) noexcept;
ColumnRouteIndexCount prepare_alter_heap_names(AlterIndexTaskReader &reader, size_t slot) noexcept;
HeapIndexNameMatches compare_alter_heap_names(AlterIndexTaskReader &reader, size_t action_slot, size_t index_slot) noexcept;
PrimaryRoutingColumn read_alter_index_column(const AlterIndexTaskReader &reader, size_t slot) noexcept;
struct ConstraintTaskReader
{
  const obcall::ObAlterTableArg &argument;
};
struct AlterTaskConstraints;
struct AlterTaskConstraint;
struct AlterConstraintColumn;
struct AlterCharacterEncoding;
struct AlterCharacterColumn;
AlterTaskConstraints read_alter_task_constraints(const ConstraintTaskReader &reader) noexcept;
AlterTaskConstraint read_alter_task_constraint(const ConstraintTaskReader &reader, size_t slot) noexcept;
struct OnlineAlterValidation;
struct OnlineAlterTransaction;
struct OnlineIndexTaskCatalog;
int32_t check_online_index_task_conflict(const OnlineIndexTaskCatalog &catalog) noexcept;
struct OnlineIndexWriter;
struct IndexDropForeignKeys;
uint64_t read_drop_index_reference(const IndexDropForeignKeys &keys, size_t slot) noexcept;
struct OnlineIndexFact;
enum class OnlineIndexStep : uint8_t;
OnlineIndexFact read_online_index_docid(const OnlineIndexWriter &writer) noexcept;
OnlineIndexFact lookup_online_index_rowkey_doc(OnlineIndexWriter &writer) noexcept;
bool online_index_has_tablets(const OnlineIndexWriter &writer) noexcept;
int32_t apply_online_index_step(OnlineIndexWriter &writer, OnlineIndexStep step, bool flag) noexcept;
struct OnlineNotNullPlan;
struct AlterNotNullDeferral;
struct NotNullDeferralColumn;
NotNullDeferralColumn prepare_inplace_not_null_deferral(AlterNotNullDeferral &schema) noexcept;
size_t count_deferred_constraints(const AlterNotNullDeferral &schema) noexcept;
NotNullDeferralColumn read_deferred_constraint_column(const AlterNotNullDeferral &schema, size_t slot) noexcept;
size_t count_deferral_columns(const AlterNotNullDeferral &schema) noexcept;
NotNullDeferralColumn read_deferral_column(const AlterNotNullDeferral &schema, size_t slot) noexcept;
void clear_not_null_validation(AlterNotNullDeferral &schema, size_t slot) noexcept;
struct OnlineAlterOptions;
struct OnlineAlterCommand;
enum class OnlineAlterStep : uint8_t;
OnlineNotNullPlan read_online_not_null_plan(OnlineAlterValidation &reader) noexcept;
int32_t prepare_online_validation_step(OnlineAlterValidation &reader, OnlineAlterStep step) noexcept;
OnlineAlterOptions read_online_runtime_options(const OnlineAlterTransaction &reader) noexcept;
bool read_online_empty_index_fast_path(const OnlineAlterTransaction &reader) noexcept;
size_t read_online_copied_fk_count(const OnlineAlterTransaction &reader) noexcept;
struct OnlineTaskIndexEntry;
struct OnlineTaskIndexBuild;
struct OnlineTaskSchemaVersion;
struct OnlineTaskConstraintId;
struct OnlineForeignKeyFacts;
struct OnlineForeignKeyObject;
enum class OnlineValidationKind : uint8_t;
enum class OnlineValidationStep : uint8_t;
size_t read_online_index_task_count(const OnlineAlterTransaction &reader) noexcept;
OnlineTaskIndexEntry read_online_index_task_action(const OnlineAlterTransaction &reader, size_t slot) noexcept;
OnlineTaskIndexBuild read_online_index_task_build(const OnlineAlterTransaction &reader, size_t slot) noexcept;
OnlineTaskSchemaVersion read_online_task_schema_version(const OnlineAlterTransaction &reader) noexcept;
int32_t store_online_index_version(OnlineAlterTransaction &reader, size_t slot, int64_t version) noexcept;
int32_t collect_online_index_tablets(OnlineAlterTransaction &reader, bool increments) noexcept;
bool online_indexes_applied_by_alter(const OnlineAlterTransaction &reader) noexcept;
int32_t submit_online_index_build(OnlineAlterTransaction &reader, size_t slot, bool use_snapshot) noexcept;
int32_t submit_online_index_drop(OnlineAlterTransaction &reader, size_t slot) noexcept;
const ConstraintTaskReader &online_copied_constraints(const OnlineAlterTransaction &reader) noexcept;
OnlineTaskConstraintId record_online_constraint_response(OnlineAlterTransaction &reader) noexcept;
OnlineNotNullPlan read_online_copied_not_null_plan(OnlineAlterTransaction &reader) noexcept;
void record_online_validation_version(OnlineAlterTransaction &reader) noexcept;
OnlineForeignKeyFacts read_online_copied_foreign_key(const OnlineAlterTransaction &reader) noexcept;
size_t read_online_foreign_key_object_count(const OnlineAlterTransaction &reader) noexcept;
OnlineForeignKeyObject match_online_foreign_key_object(const OnlineAlterTransaction &reader, size_t slot) noexcept;
int32_t prepare_online_validation_parent(OnlineAlterTransaction &reader, uint64_t id) noexcept;
int32_t create_online_validation_task(OnlineAlterTransaction &reader, OnlineValidationKind kind, uint64_t id) noexcept;
int32_t apply_online_validation_step(OnlineAlterTransaction &reader, OnlineValidationStep step) noexcept;
ColumnRouteBool compare_online_progressive_columns(const OnlineAlterTransaction &reader) noexcept;
int32_t apply_online_alter_step(OnlineAlterTransaction &reader, const OnlineAlterCommand &command) noexcept;
struct OfflineAlterTransaction;
enum class OfflineAlterStep : uint8_t;
ColumnRouteBool read_offline_primary_key_action(const OfflineAlterTransaction &transaction, size_t slot) noexcept;
ColumnRouteBool read_offline_not_null_validation(OfflineAlterTransaction &transaction) noexcept;
bool read_offline_lob_threshold_decrease(const OfflineAlterTransaction &transaction) noexcept;
int32_t apply_offline_alter_step(OfflineAlterTransaction &transaction, OfflineAlterStep step) noexcept;
struct AlterTableTaskReader;
enum class AlterTableTaskKind : uint8_t;
const ConstraintTaskReader &alter_task_constraint_reader(const AlterTableTaskReader &reader) noexcept;
AlterConstraintColumn read_alter_constraint_column(const AlterTableTaskReader &reader, size_t slot) noexcept;
AlterCharacterEncoding read_alter_character_encoding(const AlterTableTaskReader &reader) noexcept;
int32_t apply_alter_default_collation(AlterTableTaskReader &reader, int32_t charset) noexcept;
bool valid_alter_character_collation(int32_t charset, int32_t collation) noexcept;
AlterCharacterColumn read_alter_character_column(const AlterTableTaskReader &reader, size_t slot) noexcept;
bool alter_character_column_in_foreign_key(const AlterTableTaskReader &reader, uint64_t id) noexcept;
ColumnRouteBool alter_character_column_in_partition_key(const AlterTableTaskReader &reader, uint64_t id) noexcept;
ColumnRouteBool read_alter_task_has_lob(const AlterTableTaskReader &reader) noexcept;
int32_t check_alter_task_foreign_keys(const AlterTableTaskReader &reader, AlterTableTaskKind task) noexcept;
ColumnRouteBool read_alter_task_unused_columns(const AlterTableTaskReader &reader) noexcept;
ColumnRouteBool read_alter_task_building_index(AlterTableTaskReader &reader) noexcept;
ColumnRouteBool read_alter_task_companion_drop(const AlterTableTaskReader &reader, size_t slot) noexcept;
ColumnRouteBool read_alter_task_sparse_index(AlterTableTaskReader &reader) noexcept;
ColumnRouteBool read_alter_task_domain_index_change(const AlterTableTaskReader &reader) noexcept;
ColumnRouteBool read_alter_task_adding_constraint(const AlterTableTaskReader &reader) noexcept;
bool read_alter_task_drop_and_add_index_enabled() noexcept;
struct AlterDependencyReader;
struct AlterDependencyIndexes;
struct AlterDependencyIndex;
struct AlterDependencyIndexKey;
const ColumnTypeReader &alter_dependency_types(const AlterDependencyReader &reader) noexcept;
AlterDependencyIndexes refresh_alter_dependency_indexes(AlterDependencyReader &reader) noexcept;
AlterDependencyIndex load_alter_dependency_index(AlterDependencyReader &reader, size_t slot) noexcept;
AlterDependencyIndexKey read_alter_dependency_vector_key(const AlterDependencyReader &reader, size_t slot) noexcept;
ColumnTypeComparison read_alter_dependency_cascade(const AlterDependencyReader &reader, uint64_t id, uint64_t source) noexcept;
ColumnTypeComparison read_alter_dependency_index_member(AlterDependencyReader &reader, uint64_t id) noexcept;
bool read_alter_dependency_fk(const AlterDependencyReader &reader, uint64_t id) noexcept;
bool read_alter_dependency_check(const AlterDependencyReader &reader, uint64_t id) noexcept;
ColumnTypeComparison read_alter_dependency_prefix(const AlterDependencyReader &reader) noexcept;
int32_t read_alter_dependency_triggers(const AlterDependencyReader &reader) noexcept;
struct AlterColumnReader;
struct AlterColumnKey;
enum class AlterColumnStatus : uint8_t;
struct ColumnRewriteChange;
enum class ColumnRewriteStatus : uint8_t;
const ColumnTypeReader &alter_column_types(const AlterColumnReader &reader) noexcept;
ColumnRewriteChange read_column_rewrite_change(const ColumnTypeReader &reader) noexcept;
int32_t column_rewrite_error(ColumnRewriteStatus status) noexcept;
bool alter_column_name_in_use(const AlterColumnReader &reader) noexcept;
void alter_column_require_non_null(AlterColumnReader &reader) noexcept;
AlterColumnKey read_alter_column_key(const AlterColumnReader &reader, size_t slot) noexcept;
RowWidthLength measure_alter_column_key(const AlterColumnReader &reader, size_t slot) noexcept;
int32_t alter_column_row_width(const AlterColumnReader &reader) noexcept;
int32_t report_alter_column_error(const AlterColumnReader &reader, AlterColumnStatus status, int64_t limit) noexcept;
struct RowWidthReader;
struct RowWidthColumn;
RowWidthColumn read_row_width_column(const RowWidthReader &reader, size_t slot) noexcept;
RowWidthLength read_row_width_length(const RowWidthReader &reader, size_t slot, bool for_change) noexcept;
struct HeapIndexCoverageReader;
struct HeapIndexMember;
HeapIndexMember read_heap_index_member(const HeapIndexCoverageReader &reader, size_t slot) noexcept;
int validate_heap_index_partition_coverage(const share::schema::ObTableSchema &table,
                                           const share::schema::ObTableSchema &index);
struct PartitionCoverageColumn;
struct PrimaryKeyMember;
PartitionCoverageColumn read_partition_coverage_column(
    const PartitionKeyCoverageReader &reader, bool subpartition, size_t slot) noexcept;
PrimaryKeyMember read_primary_key_member(const PartitionKeyCoverageReader &reader, uint64_t column_id) noexcept;
struct IndexPartitionKeyReader;
struct IndexPartitionColumnFact;
struct IndexPartitionDependencyFact;
IndexPartitionColumnFact read_index_partition_column(
    const IndexPartitionKeyReader &reader, bool subpartition, size_t slot) noexcept;
IndexPartitionDependencyFact read_first_index_partition_dependency(
    const IndexPartitionKeyReader &reader, uint64_t column_id) noexcept;
struct ListRowComparison;
struct ListAppendComparison;
struct ListExistingRow;
enum class ListGroupRelation : uint8_t;
size_t list_comparison_group_count(const ListRowComparison &ctx) noexcept;
ListGroupRelation compare_list_group(const ListRowComparison &ctx, size_t group) noexcept;
size_t list_append_group_count(const ListAppendComparison &ctx, bool proposed) noexcept;
int64_t list_append_row_count(const ListAppendComparison &ctx, bool proposed, size_t group) noexcept;
ListExistingRow list_existing_row(const ListAppendComparison &ctx, size_t group, size_t row) noexcept;
int32_t remember_list_row(ListAppendComparison &ctx, size_t group, size_t row) noexcept;
bool matches_existing_list_row(const ListAppendComparison &ctx, size_t group, size_t row) noexcept;
struct RangeBoundPair;
struct RangeBoundColumn;
int64_t range_bound_width(const RangeBoundPair &bounds) noexcept;
RangeBoundColumn range_bound_column(const RangeBoundPair &bounds, size_t slot) noexcept;
int32_t compare_range_bound_rows(const RangeBoundPair &bounds) noexcept;
int32_t compare_range_bound_columns(const RangeBoundPair &bounds, size_t slot) noexcept;
struct PartitionNameAdapter;
struct PartitionNamePosition;
struct PartitionNameFact;
struct PartitionNameSeed;
enum class PartitionNameGroup : uint8_t;
bool partition_names_equal(rust::Slice<const uint8_t> left, rust::Slice<const uint8_t> right) noexcept;
PartitionNameCount partition_name_count(const PartitionNameAdapter &ctx, PartitionNameGroup group, size_t parent) noexcept;
PartitionNameFact read_partition_name(const PartitionNameAdapter &ctx, const PartitionNamePosition &slot) noexcept;
PartitionNameSeed partition_name_seed(const PartitionNameAdapter &ctx) noexcept;
int32_t write_partition_name(PartitionNameAdapter &ctx, const PartitionNamePosition &slot,
    rust::Slice<const uint8_t> name) noexcept;
struct CreationGeneratedPartitionKey;
int32_t apply_creation_partition_layout(CreateTableCompileAdapter &ctx, const BoundPartition &partition) noexcept;
size_t creation_primary_partition_key_count(const CreateTableCompileAdapter &ctx) noexcept;
CreationGeneratedPartitionKey read_creation_generated_partition_key(const CreateTableCompileAdapter &ctx, size_t slot) noexcept;
int32_t rebind_creation_generated_partition_key(CreateTableCompileAdapter &ctx, uint64_t column_id) noexcept;
int32_t check_creation_partition_coverage(CreateTableCompileAdapter &ctx) noexcept;
int32_t complete_creation_schema(CreateTableCompileAdapter &ctx, bool if_not_exists, bool add_tablet_sequence) noexcept;
struct CreationIndex;
size_t begin_creation_indexes(CreateTableCompileAdapter &ctx) noexcept;
int32_t apply_creation_index(CreateTableCompileAdapter &ctx, const CreationIndex &index) noexcept;
int32_t finish_creation_indexes(CreateTableCompileAdapter &ctx, bool validate) noexcept;
int32_t apply_creation_foreign_key(CreateTableCompileAdapter &ctx, const BoundForeignKey &key) noexcept;
rust::Vec<ExistingCheckName> existing_creation_checks(const CreateTableCompileAdapter &ctx) noexcept;
DefinitionName generate_creation_check_name(const CreateTableCompileAdapter &ctx) noexcept;
int32_t apply_creation_check(CreateTableCompileAdapter &ctx, const peg::Node &expression,
    rust::Slice<const uint8_t> name, bool generated, bool enforced) noexcept;
int32_t retain_creation_partitions(CreateTableCompileAdapter &ctx) noexcept;
int32_t apply_creation_parallel_hint(CreateTableCompileAdapter &ctx, DdlParallelHint hint) noexcept;
struct CreateTableExecutionAdapter;
struct CreatedTableFact;
struct StagingSessionFact;
struct StagingPopulationFact;
struct StagingPublicationFact;
int32_t prepare_table_write(CreateTableExecutionAdapter &ctx) noexcept;
int32_t release_table_definition_snapshot(CreateTableExecutionAdapter &ctx) noexcept;
CreatedTableFact write_created_table(CreateTableExecutionAdapter &ctx) noexcept;
StagingSessionFact begin_create_staging(CreateTableExecutionAdapter &ctx) noexcept;
int32_t prepare_create_staging(CreateTableExecutionAdapter &ctx, rust::Slice<const uint8_t> name) noexcept;
int32_t refresh_created_table(CreateTableExecutionAdapter &ctx, int64_t version) noexcept;
StagingPopulationFact populate_created_table(CreateTableExecutionAdapter &ctx) noexcept;
void before_created_table_publication(CreateTableExecutionAdapter &ctx) noexcept;
StagingPublicationFact publish_created_table(CreateTableExecutionAdapter &ctx) noexcept;
int32_t check_created_table_retry(CreateTableExecutionAdapter &ctx) noexcept;
void drop_create_staging(CreateTableExecutionAdapter &ctx) noexcept;
bool is_create_table_duplicate(int32_t code) noexcept;
void set_created_table_rows(CreateTableExecutionAdapter &ctx, int64_t rows) noexcept;
void record_create_staging(CreateTableExecutionAdapter &ctx, int32_t code) noexcept;
int32_t restore_create_query(CreateTableExecutionAdapter &ctx) noexcept;
struct AnalyzeBindAdapter;
struct AnalyzeExecutionAdapter;
struct AnalyzeTableFact;
struct AnalyzePartitionFact;
struct AnalyzeColumnInput;
int32_t analyze_parallel_degree(const AnalyzeBindAdapter &ctx, uint64_t &degree) noexcept;
uint64_t default_analyze_buckets() noexcept;
AnalyzeTableFact read_analyze_table(AnalyzeBindAdapter &ctx, TableNameInput name) noexcept;
int32_t load_analyze_column_stats(AnalyzeBindAdapter &ctx, TableNameInput name,
    uint64_t database_id, uint64_t table_id) noexcept;
AnalyzePartitionFact load_analyze_partition_stats(AnalyzeBindAdapter &ctx, size_t index) noexcept;
int32_t use_analyze_default_columns(AnalyzeBindAdapter &ctx, size_t index, bool subpartition_histograms) noexcept;
int32_t select_analyze_histogram(AnalyzeBindAdapter &ctx, rust::Slice<const AnalyzeColumnInput> columns,
    uint64_t buckets) noexcept;
int32_t prune_analyze_columns(AnalyzeBindAdapter &ctx) noexcept;
int32_t check_analyze_writable(const AnalyzeExecutionAdapter &ctx) noexcept;
int32_t commit_before_analyze(AnalyzeExecutionAdapter &ctx) noexcept;
int32_t cancel_automatic_analyze(AnalyzeExecutionAdapter &ctx) noexcept;
int32_t prepare_analyze_stats(AnalyzeExecutionAdapter &ctx, uint64_t degree, uint64_t rows) noexcept;
int32_t delete_analyze_histogram(AnalyzeExecutionAdapter &ctx) noexcept;
int32_t begin_analyze_gather(AnalyzeExecutionAdapter &ctx, size_t count) noexcept;
int32_t gather_analyze_stats(AnalyzeExecutionAdapter &ctx, size_t index) noexcept;
void finish_analyze_gather(AnalyzeExecutionAdapter &ctx, size_t failed, int32_t code) noexcept;
struct OutlineBindAdapter;
struct OutlineExecutionAdapter;
struct OutlineSourceFact;
struct OutlineTargetInput;
struct OutlineContentInput;
AccessNameFact resolve_outline_target(OutlineBindAdapter &ctx, bool explicit_db,
    rust::Slice<const uint8_t> database, rust::Slice<const uint8_t> name) noexcept;
int32_t bind_outline_query(OutlineBindAdapter &ctx, const peg::Node &node) noexcept;
OutlineSourceFact read_outline_source(OutlineBindAdapter &ctx, const peg::Node &node) noexcept;
OutlineSourceFact outline_signature(OutlineExecutionAdapter &ctx, rust::Slice<const uint8_t> sql,
    bool format, bool filter_hints) noexcept;
OutlineSourceFact render_outline_plan(OutlineExecutionAdapter &ctx) noexcept;
int32_t release_outline_schema(OutlineExecutionAdapter &ctx, bool retained) noexcept;
int32_t write_outline_create(OutlineExecutionAdapter &ctx, OutlineTargetInput target,
    bool replace, OutlineContentInput content) noexcept;
int32_t write_outline_alter(OutlineExecutionAdapter &ctx, OutlineTargetInput target, OutlineContentInput content) noexcept;
int32_t write_outline_drop(OutlineExecutionAdapter &ctx, OutlineTargetInput target) noexcept;
struct AccessObjectFact;
struct AccessMemberFact;
struct AccessTargetInput;
struct AccessColumnInput;
struct AccessActorFact;
struct AccessActorInput;
AccessCatalogOptions access_catalog_options(const ObResolverParams &ctx) noexcept;
AccessNameFact select_privilege_names(ObResolverParams &ctx, AccessScope scope, bool explicit_db,
    rust::Slice<const uint8_t> database, rust::Slice<const uint8_t> name) noexcept;
AccessNameFact normalize_privilege_names(ObResolverParams &ctx, rust::Slice<const uint8_t> database,
    rust::Slice<const uint8_t> name) noexcept;
AccessObjectFact lookup_privilege_object(ObResolverParams &ctx, peg::PrivilegeObject kind,
    rust::Slice<const uint8_t> database, rust::Slice<const uint8_t> name, bool granting) noexcept;
int32_t check_privilege_table(ObResolverParams &ctx, rust::Slice<const uint8_t> database,
    rust::Slice<const uint8_t> name, bool &exists) noexcept;
AccessMemberFact lookup_revocable_member(ObResolverParams &ctx, AccountLookup account) noexcept;
int32_t check_revocable_member(ObResolverParams &ctx, uint64_t id) noexcept;
int32_t check_revoke_all_authorization(ObResolverParams &ctx) noexcept;
int64_t encode_access_privilege(peg::Privilege privilege, AccessScope scope) noexcept;
AccessActorFact read_access_actor(const ObExecContext &ctx) noexcept;
int32_t apply_object_grant(const ObExecContext &ctx, AccessTargetInput target, int64_t mask,
    rust::Slice<const AccessColumnInput> columns, rust::Slice<const NewUserInput> members,
    bool auto_create, rust::Slice<const uint8_t> ddl_sql) noexcept;
int32_t apply_global_revoke(const ObExecContext &ctx, int64_t mask, bool all, uint64_t member,
    rust::Slice<const uint8_t> ddl_sql) noexcept;
int32_t apply_database_revoke(const ObExecContext &ctx, rust::Slice<const uint8_t> database, int64_t mask,
    uint64_t member, rust::Slice<const uint8_t> ddl_sql) noexcept;
int32_t apply_table_revoke(const ObExecContext &ctx, AccessTargetInput target, int64_t mask,
    rust::Slice<const AccessColumnInput> columns, AccessActorInput actor, uint64_t member,
    rust::Slice<const uint8_t> ddl_sql) noexcept;
int32_t apply_routine_revoke(const ObExecContext &ctx, AccessTargetInput target, int64_t mask, AccessActorInput actor,
    uint64_t member, rust::Slice<const uint8_t> ddl_sql) noexcept;
struct RoleCatalogEntry;
struct MembershipMemberFact;
RoleCatalogEntry resolve_membership_member(ObResolverParams &ctx, const peg::Node &spec) noexcept;
MembershipMemberFact lookup_membership_member(ObResolverParams &ctx, AccountLookup name, bool revoke) noexcept;
RoleCatalogEntry lookup_membership_role(ObResolverParams &ctx, const peg::Node &spec) noexcept;
size_t revoke_role_limit() noexcept;
int32_t require_membership_context(ObResolverParams &ctx) noexcept;
int32_t authorize_role_membership(ObResolverParams &ctx, rust::Slice<const uint64_t> roles) noexcept;
int32_t grant_role_membership(const ObExecContext &ctx, rust::Slice<const AccountLookup> roles,
    rust::Slice<const AccountLookup> members, bool admin_option, rust::Slice<const uint8_t> ddl_sql) noexcept;
int32_t revoke_role_membership(const ObExecContext &ctx, rust::Slice<const uint64_t> roles,
    uint64_t member, rust::Slice<const uint8_t> ddl_sql) noexcept;
struct SessionRoles;
enum class DefaultRoleSelection : uint8_t;
uint64_t role_activation_actor(const ObResolverParams &ctx) noexcept;
RoleCatalogEntry read_role_session_member(const ObResolverParams &ctx) noexcept;
RoleCatalogEntry lookup_default_role_member(ObResolverParams &ctx, const peg::Node &spec, bool alter_user) noexcept;
RoleCatalogEntry lookup_activation_role(ObResolverParams &ctx, const peg::Node &spec) noexcept;
int32_t check_default_role_authorization(ObResolverParams &ctx, bool external) noexcept;
SessionRoles read_session_role_defaults(const ObExecContext &ctx) noexcept;
int32_t use_session_roles(const ObExecContext &ctx, rust::Slice<const uint64_t> roles) noexcept;
int32_t write_default_roles(const ObExecContext &ctx, rust::Slice<const uint64_t> members,
    DefaultRoleSelection selection, rust::Slice<const uint64_t> roles,
    rust::Slice<const uint8_t> ddl_sql) noexcept;
struct PasswordUpdate;
struct PasswordWrite;
UserIdentityFact resolve_password_account(ObResolverParams &ctx, const peg::Node &account) noexcept;
UserIdentityFact read_password_actor(const ObResolverParams &ctx) noexcept;
int32_t check_password_target(ObResolverParams &ctx, AccountLookup account) noexcept;
PasswordWrite write_account_password(const ObExecContext &ctx, PasswordUpdate change) noexcept;
void clear_password_expiration(const ObExecContext &ctx, rust::Slice<const uint8_t> username) noexcept;
UserIdentityFact resolve_login_account(ObResolverParams &ctx, const peg::Node &account) noexcept;
UserIdentityFact resolve_privilege_member(ObResolverParams &ctx, const peg::Node &spec, bool grant) noexcept;
int32_t check_account_password(ObResolverParams &ctx, rust::Slice<const uint8_t> password) noexcept;
AccountWriteResult create_login_accounts(const ObExecContext &ctx, rust::Slice<const NewUserInput> users,
    UserTlsInput tls, UserConnectionLimits limits, bool if_not_exists, rust::Slice<const uint8_t> ddl_sql) noexcept;

struct AccountCatalogSnapshot;
struct AccountUpdateResult;

AccountCatalogSnapshot read_account_catalog(const ObResolverParams &ctx,
    rust::Slice<const AccountLookup> accounts) noexcept;
AccountUpdateResult apply_account_lock(const ObExecContext &ctx,
    rust::Slice<const AccountLookup> accounts, bool locked) noexcept;

struct CacheLimitsResult;
struct CacheNumberResult;
struct CacheDatabaseInput;
struct CacheDatabaseResult;
struct CacheExecution;
CacheLimitsResult cache_limits(const ObResolverParams &ctx, bool needs_session) noexcept;
CacheNumberResult resolve_cache_namespace(rust::Slice<const uint8_t> name) noexcept;
CacheNumberResult resolve_cache_schema_id(const peg::Node &syntax) noexcept;
CacheDatabaseResult read_cache_databases(rust::Slice<const CacheDatabaseInput> names) noexcept;
int32_t evict_cache(CacheExecution request) noexcept;

struct ConfigurationValue;
struct ConfigurationWrite;
ConfigurationValue read_configuration_value(ObResolverParams &params, rust::Slice<const uint8_t> name,
    const peg::Node &value) noexcept;
ConfigurationValue read_configuration_reset(rust::Slice<const uint8_t> name) noexcept;
int32_t write_configuration(const ObExecContext &ctx, rust::Slice<const ConfigurationWrite> updates) noexcept;

enum class TransitionOperation : uint8_t;
struct FreezeResult;
struct TracepointRequest;
int32_t minor_freeze(const ObExecContext &ctx, uint64_t tablet_id) noexcept;
FreezeResult major_freeze(const ObExecContext &ctx) noexcept;
int32_t tablet_major_freeze(const ObExecContext &ctx, uint64_t tablet_id) noexcept;
int32_t transition_role(TransitionOperation operation, bool verify) noexcept;
int32_t set_tracepoint(const ObExecContext &ctx, TracepointRequest request) noexcept;

int32_t suspend_merge(const ObExecContext &ctx) noexcept;
int32_t resume_merge(const ObExecContext &ctx) noexcept;
int32_t clear_merge_error(const ObExecContext &ctx) noexcept;
int32_t cancel_task(const ObExecContext &ctx, rust::Slice<const uint8_t> id) noexcept;
struct ComparisonCatalogAdapter;
struct ComparisonSnapshot;
struct MergeSessionAdapter;
struct MergeRows;
ComparisonSnapshot read_comparison_catalog(const ComparisonCatalogAdapter &ctx,
    TableNameInput incoming, TableNameInput current, bool merge) noexcept;
bool merge_in_transaction(const MergeSessionAdapter &ctx) noexcept;
int32_t merge_start_transaction(MergeSessionAdapter &ctx) noexcept;
int32_t merge_commit(MergeSessionAdapter &ctx) noexcept;
int32_t merge_rollback(MergeSessionAdapter &ctx) noexcept;
MergeRows merge_count_conflicts(MergeSessionAdapter &ctx, rust::Slice<const uint8_t> sql) noexcept;
MergeRows merge_write(MergeSessionAdapter &ctx, rust::Slice<const uint8_t> sql) noexcept;

struct TableMutationCatalogAdapter;
struct RecycleName;
struct RecycleDatabaseId;
struct RecyclePurgeBatch;
struct RecyclePurgeWork;
struct RecyclePurgeCount;
RecycleName read_recycle_name(const TableMutationCatalogAdapter &ctx, TableNameInput name,
    bool allow_missing_database) noexcept;
rust::Vec<uint8_t> recycle_current_database(const TableMutationCatalogAdapter &ctx) noexcept;
RecycleDatabaseId read_recycle_database_id(const TableMutationCatalogAdapter &ctx,
    rust::Slice<const uint8_t> name) noexcept;
uint64_t read_recycled_index_id(const TableMutationCatalogAdapter &ctx, rust::Slice<const uint8_t> name) noexcept;
RecyclePurgeBatch read_recycle_purge_batch() noexcept;
int32_t restore_recycled_table(const ObExecContext &ctx, TableNameInput source, TableNameInput destination,
    rust::Slice<const uint8_t> ddl_sql) noexcept;
int32_t purge_recycled_table(const ObExecContext &ctx, rust::Slice<const uint8_t> name,
    uint64_t database_id, rust::Slice<const uint8_t> ddl_sql) noexcept;
int32_t purge_recycled_index(const ObExecContext &ctx, rust::Slice<const uint8_t> name,
    uint64_t database_id, uint64_t index_id, rust::Slice<const uint8_t> ddl_sql) noexcept;
RecyclePurgeWork has_recycle_purge_work(RecyclePurgeBatch batch) noexcept;
RecyclePurgeCount purge_recycle_batch(const ObExecContext &ctx, RecyclePurgeBatch batch,
    rust::Slice<const uint8_t> ddl_sql) noexcept;

struct DropIndexCatalogEntry;
struct MutationSubmission;
DropIndexCatalogEntry read_drop_index(const TableMutationCatalogAdapter &ctx, TableNameInput table,
    rust::Slice<const uint8_t> index) noexcept;
MutationSubmission submit_drop_index(const ObExecContext &ctx, TableNameInput table,
    rust::Slice<const uint8_t> index, rust::Slice<const uint8_t> ddl_sql) noexcept;
int32_t wait_for_index_drop(const ObExecContext &ctx, int64_t task_id) noexcept;
struct OptimizeCatalogContext;
OptimizeCatalogContext optimize_table_context(const TableMutationCatalogAdapter &ctx) noexcept;
struct DropCatalogContext;
struct RenameCatalogContext;
struct TableMutationName;
struct TableMutationPair;
struct DropTableOptions;
struct RenameOptions;
struct RenameItem;
DropCatalogContext drop_table_context(const TableMutationCatalogAdapter &ctx) noexcept;
TableMutationName read_mutation_table(const TableMutationCatalogAdapter &ctx,
    TableNameInput name, bool truncate) noexcept;
TableMutationPair read_rename_pair(const TableMutationCatalogAdapter &ctx,
    TableNameInput source, TableNameInput destination) noexcept;
RenameCatalogContext read_rename_context(const TableMutationCatalogAdapter &ctx) noexcept;
int32_t write_optimize_tables(const ObExecContext &ctx, rust::Slice<const TableNameInput> names,
    int8_t mode, rust::Slice<const uint8_t> ddl_sql) noexcept;
MutationSubmission submit_drop_tables(const ObExecContext &ctx, rust::Slice<const TableNameInput> names,
    DropTableOptions options, rust::Slice<const uint8_t> ddl_sql) noexcept;
MutationSubmission submit_truncate_table(const ObExecContext &ctx, TableNameInput name,
    rust::Slice<const uint8_t> ddl_sql) noexcept;
int32_t rename_tables(const ObExecContext &ctx, rust::Slice<const RenameItem> pairs,
    RenameOptions options, rust::Slice<const uint8_t> ddl_sql) noexcept;
int32_t wait_for_table_change(const ObExecContext &ctx, int64_t task_id) noexcept;

struct TableCopyCatalogAdapter;
struct ResolvedTablePair;
struct TablePair;
struct TableLikeOptions;
struct ForkResult;
ResolvedTablePair resolve_copy_tables(const TableCopyCatalogAdapter &ctx,
    TableNameInput source, TableNameInput destination, bool like) noexcept;
int32_t create_table_like(const ObExecContext &ctx, TablePair names, TableLikeOptions options,
    rust::Slice<const uint8_t> ddl_sql) noexcept;
ForkResult submit_fork_table(const ObExecContext &ctx, TablePair names,
    rust::Slice<const uint8_t> ddl_sql) noexcept;

struct DatabaseNameResult;
DefinitionName generate_check_name(const ObResolverParams &ctx, rust::Slice<const uint8_t> table) noexcept;
struct EncodingLookup;
struct DefinitionOptions;
struct DatabaseDropFacts;
struct DropResult;
struct CurrentDatabaseMatch;
DefinitionName normalize_definition_name(const ObResolverParams &ctx,
    rust::Slice<const uint8_t> name, bool use_current, bool existing) noexcept;
struct EncodingNameFact;
rust::Vec<EncodingNameFact> read_encoding_options(rust::Slice<const EncodingLookup> options) noexcept;
EncodingFact read_server_encoding(const ObResolverParams &ctx) noexcept;
int32_t submit_create_database(const ObExecContext &ctx, rust::Slice<const uint8_t> name,
    bool if_not_exists, DefinitionOptions options, rust::Slice<const uint8_t> ddl_sql) noexcept;
int32_t submit_alter_database(const ObExecContext &ctx, rust::Slice<const uint8_t> name,
    DefinitionOptions options, rust::Slice<const uint8_t> ddl_sql) noexcept;
bool current_database_is(const ObExecContext &ctx, rust::Slice<const uint8_t> name) noexcept;
int32_t update_session_database_encoding(const ObExecContext &ctx, uint16_t collation) noexcept;
DatabaseDropFacts read_drop_database_facts(const ObResolverParams &ctx,
    rust::Slice<const uint8_t> name) noexcept;
DropResult submit_drop_database(const ObExecContext &ctx,
    rust::Slice<const uint8_t> name, bool if_exists, bool to_recyclebin,
    rust::Slice<const uint8_t> ddl_sql) noexcept;
CurrentDatabaseMatch drop_database_matches_current(const ObExecContext &ctx,
    rust::Slice<const uint8_t> name) noexcept;
int32_t clear_current_database(const ObExecContext &ctx,
    rust::Slice<const uint8_t> collation) noexcept;
DatabaseNameResult normalize_fork_databases(const ObResolverParams &ctx,
    rust::Slice<const uint8_t> source, rust::Slice<const uint8_t> destination) noexcept;
ForkResult submit_fork_database(const ObExecContext &ctx,
    rust::Slice<const uint8_t> source, rust::Slice<const uint8_t> destination,
    rust::Slice<const uint8_t> ddl_sql) noexcept;
int32_t restore_recycled_database(const ObExecContext &ctx,
                                  rust::Slice<const uint8_t> source,
                                  rust::Slice<const uint8_t> target,
                                  rust::Slice<const uint8_t> ddl_sql) noexcept;
int32_t purge_recycled_database(const ObExecContext &ctx,
                                rust::Slice<const uint8_t> database,
                                rust::Slice<const uint8_t> ddl_sql) noexcept;
} // namespace command
} // namespace oceanbase::sql
