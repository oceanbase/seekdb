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

#pragma once

#include <memory>
#include "rust/cxx.h"

namespace oceanbase::sql::binding
{
struct NativeCatalogStamp;
struct NativeDatabaseDefinition;
struct NativeTableDefinition;
struct NativeColumnHistory;
struct NativeRelationHistory;
struct NativeTableStorageFacts;
enum class NativeRelationKind : uint8_t;
struct NativePrincipal;
struct NativeAccountRevision;
struct NativeRoleRevision;
struct NativeLoginName;
struct NativeLoginSetting;

// Authentication material belongs to a single connection attempt.
struct LoginCredential {
  rust::Vec<uint8_t> host;
  rust::Vec<uint8_t> verifier;
  rust::Vec<uint8_t> cipher;
  rust::Vec<uint8_t> issuer;
  rust::Vec<uint8_t> subject;
  int64_t changed_at = -1;
  int64_t tls_type = 0;
  bool locked = false;
  bool role = false;
};

class NativeCatalog
{
public:
  ~NativeCatalog();
  int32_t databases(rust::Vec<NativeDatabaseDefinition> &out) noexcept;
  int32_t tables(uint64_t database_id, rust::Vec<NativeTableDefinition> &out) noexcept;
  int32_t column_history(uint64_t table_id, rust::Vec<NativeColumnHistory> &out) const noexcept;
  int32_t table_storage_facts(uint64_t table_id, NativeTableStorageFacts &out) noexcept;
  int32_t relation_history(NativeRelationKind kind, uint64_t table_id,
                           rust::Vec<NativeRelationHistory> &out) const noexcept;
  int32_t login_names(rust::Vec<NativeLoginName> &out) const noexcept;
  int32_t login_settings(rust::Vec<NativeLoginSetting> &out) const noexcept;
  int32_t login_credential(uint64_t id, int64_t version, LoginCredential &out) const noexcept;
  int32_t account_history(uint64_t id, rust::Vec<NativeAccountRevision> &out) const noexcept;
  int32_t role_history(uint64_t id, rust::Vec<NativeRoleRevision> &out) const noexcept;
  int32_t principal(uint64_t id, NativePrincipal &out) const noexcept;

private:
  struct State;
  explicit NativeCatalog(std::unique_ptr<State> state) noexcept;
  std::unique_ptr<State> state_;

  friend std::unique_ptr<NativeCatalog> open_native_catalog(NativeCatalogStamp &, int32_t &) noexcept;
};

int32_t read_greeting_autocommit(bool &enabled) noexcept;
int32_t native_catalog_stamp(NativeCatalogStamp &stamp) noexcept;
std::unique_ptr<NativeCatalog> open_native_catalog(NativeCatalogStamp &stamp, int32_t &code) noexcept;
} // namespace oceanbase::sql::binding
