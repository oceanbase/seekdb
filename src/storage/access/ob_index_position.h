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

#include <cstdint>

namespace oceanbase::common
{
class ObStoreRowkey;
}

namespace oceanbase::blocksstable
{
struct ObDatumRange;
struct ObStorageDatum;
}

namespace oceanbase::storage
{
using MemtableIndexKeyReader = const common::ObStoreRowkey *(*)(const void *, int64_t) noexcept;

int compare_memtable_index_keys(
    const common::ObStoreRowkey &left, const common::ObStoreRowkey &right, int &cmp);
int seek_memtable_index_node(const void *node, MemtableIndexKeyReader read,
    const common::ObStoreRowkey &bound, int64_t count, int &position, bool &equal);
int compare_memtable_index_bound(const common::ObStoreRowkey &key,
    const blocksstable::ObDatumRange &range, bool upper, int &cmp);
int seek_memtable_index_start(const void *node, MemtableIndexKeyReader read,
    const blocksstable::ObDatumRange &range, int64_t count, int &position, bool &equal);

using DatumIndexCellReader = int (*)(void *, int64_t, int64_t, blocksstable::ObStorageDatum &);
int seek_datum_index_page(void *page, DatumIndexCellReader read, const blocksstable::ObDatumRange &range,
    int64_t count, bool left_border, bool right_border, bool child_separators, int64_t &begin, int64_t &last);
}
