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

#include "lib/container/ob_iarray.h"

namespace oceanbase::common
{
class ObMySQLTransaction;
class ObTabletID;
}
namespace oceanbase::share
{
class ObTabletTablePair;
}
namespace oceanbase::rootserver::tablet_catalog
{
// The DDL caller continues to own the physical transaction and its completion.
int publish_mappings(common::ObMySQLTransaction &trans, const common::ObIArray<share::ObTabletTablePair> &mappings);
int append_history(common::ObMySQLTransaction &trans, int64_t schema_version,
    const common::ObIArray<share::ObTabletTablePair> &mappings);
int record_drop(common::ObMySQLTransaction &trans, int64_t schema_version,
    const common::ObIArray<common::ObTabletID> &tablets);
int replace_owner(common::ObMySQLTransaction &trans, uint64_t table, const common::ObTabletID &tablet);
}
