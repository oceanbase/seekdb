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

#define USING_LOG_PREFIX STORAGE

#include "ob_tablet_table_store_flag.h"

using namespace oceanbase::common;

namespace oceanbase
{
namespace storage
{

/* ObTabletTableStoreFlag */

ObTabletTableStoreFlag::ObTabletTableStoreFlag()
  : with_major_sstable_(ObTabletTableStoreWithMajorFlag::WITH_MAJOR_SSTABLE),
    is_user_data_table_(false),
    reserved_()
{
}

ObTabletTableStoreFlag::~ObTabletTableStoreFlag()
{
}

void ObTabletTableStoreFlag::reset()
{
  with_major_sstable_ = ObTabletTableStoreWithMajorFlag::WITH_MAJOR_SSTABLE;
  is_user_data_table_ = false;
}

int ObTabletTableStoreFlag::serialize(char *buf, const int64_t len, int64_t &pos) const
{
  return serialization::encode_checked_i64(buf, len, pos, status_);
}

int ObTabletTableStoreFlag::deserialize(const char *buf, const int64_t len, int64_t &pos)
{
  return serialization::decode_checked_i64(buf, len, pos, &status_);
}

int64_t ObTabletTableStoreFlag::get_serialize_size() const
{
  return serialization::encoded_length_i64(status_);
}

} // end namespace storage
} // end namespace oceanbase
