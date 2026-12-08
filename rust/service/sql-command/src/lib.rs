// Copyright (c) 2026 OceanBase.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

mod bridge;
mod schema_identifier;
mod catalog_outline;
pub mod check_constraint;
mod constraint_cleanup;
mod constraint_diagnostic;
mod constraint_lifecycle;
mod constraint_snapshot;
mod constraint_validation_task;
mod create_catalog;
mod expression_determinism;
mod view_generation;
mod view_persistence;
mod schema_dependency;
mod serial_create;
pub mod column_definition;
mod column_default;
mod column_attributes;
mod generated_column;
mod scalar_table_option;
mod alter_category_tasks;
mod alter_column_admission;
mod alter_column_dependencies;
mod alter_column_rewrite;
mod alter_column_route;
mod alter_column_tasks;
mod alter_index_tasks;
mod alter_offline_execution;
mod alter_online_execution;
mod alter_online_index;
mod alter_online_submission;
mod alter_table_tasks;
mod column_storage_type;
mod storage_chunk;
mod collection_definition;
mod enum_set_definition;
pub mod database_definition;
pub mod ddl_parallelism;
pub mod ddl_wait;
mod digest;
pub mod ddl_history;
pub mod foreign_key;
pub mod index_build;
pub mod index_definition;
mod index_domain;
mod index_columns;
mod index_key;
mod index_name;
mod mock_fk_parent;
pub mod index_drop;
pub mod outline_command;
pub mod package_command;
mod partition_append;
mod partition_bound_order;
pub mod partition_definition;
mod partition_exchange;
mod partition_exchange_compatibility;
mod partition_expression;
mod partition_identifiers;
pub mod partition_keys;
mod primary_key;
mod partition_list_membership;
mod partition_names;
mod partition_schema_format;
mod partition_values;
pub mod recycle_objects;
pub mod routine_mutation;
pub mod system_variables;
mod sql_text;
pub mod table_copy;
pub mod table_alteration;
mod create_auxiliary;
mod create_persistence;
pub mod table_creation;
mod table_elements;
mod table_storage;
pub mod view_definition;
