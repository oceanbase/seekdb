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

#ifndef OCEANBASE_DATA_PLANE_API_ACCESS_OB_TABLE_SCAN_PARAM_H_
#define OCEANBASE_DATA_PLANE_API_ACCESS_OB_TABLE_SCAN_PARAM_H_

#include "common/ob_common_types.h"
#include "share/transaction/ob_tx_id.h"
#include "data_plane/transaction/ob_tx_read_snapshot.h"
#include "lib/container/ob_iarray.h"
#include "data_plane/access/ob_tablet_scan.h"

namespace oceanbase
{
namespace blocksstable
{
struct ObDatumRange;
struct ObStorageDatum;
enum class LocalIndexOrder : uint8_t;
}
namespace share
{
namespace schema
{
class ObTableParam;
}
}
namespace data_plane
{
class ILocalStatementWriter;
}
namespace storage
{

struct ObMdsReadInfoCollector;

// A point key already in the storage representation. The producer owns both
// the cells and their payloads until the scan iterator is reused or released.
struct DatumLookupKey
{
  blocksstable::ObStorageDatum *datums_ = nullptr;
  int64_t count_ = 0;
  int64_t group_id_ = 0;
  bool is_valid() const { return nullptr != datums_ && count_ > 0; }
  TO_STRING_KV(K_(count), K_(group_id), KP_(datums));
};

// Synchronous cursor creation attaches ordered range endpoints already in
// storage representation. The scan producer owns the cells and their bytes.
struct DatumScanRange
{
  blocksstable::ObStorageDatum *start_ = nullptr;
  blocksstable::ObStorageDatum *end_ = nullptr;
  int64_t count_ = 0;
  blocksstable::LocalIndexOrder order_{};
  bool is_valid() const { return nullptr != start_ && nullptr != end_ && count_ > 0; }
};

// Broad transitional scan request shared by DAS and the data plane.  Its
// public placement stops implementation-header fan-out; field reduction can
// proceed independently after the boundary is enforced.
class ObTableScanParam : public common::ObVTableScanParam
{
public:
  ObTableScanParam()
    : common::ObVTableScanParam(),
      snapshot_(),
      tx_id_(),
      tx_lock_timeout_(-1),
      table_param_(nullptr),
      allocator_(&CURRENT_CONTEXT->get_arena_allocator()),
      need_scn_(false),
      need_switch_param_(false),
      is_mds_query_(false),
      tx_seq_base_(-1),
      read_version_range_(),
      need_update_tablet_param_(false),
      in_row_cache_threshold_(common::DEFAULT_MAX_MULTI_GET_CACHE_AWARE_ROW_NUM),
      mds_collector_(nullptr),
      row_scan_cnt_(nullptr),
      enable_new_false_range_(false),
      datum_lookup_keys_(nullptr),
      datum_scan_range_(nullptr)
  {}
  virtual ~ObTableScanParam() {}

  transaction::ObTxReadSnapshot snapshot_;
  uint64_t lob_read_scope_ = 0;
  transaction::ObTransID tx_id_;
  int64_t tx_lock_timeout_;
  const share::schema::ObTableParam *table_param_;
  common::ObIAllocator *allocator_;
  common::SampleInfo sample_info_;
  bool need_scn_;
  bool need_switch_param_;
  bool is_mds_query_;
  OB_INLINE virtual bool is_valid() const
  {
    return snapshot_.valid_ && ObVTableScanParam::is_valid()
        && (!is_mds_query_ || nullptr != mds_collector_)
        && (nullptr == datum_lookup_keys_ || (is_get_ && key_ranges_.empty()))
        && (nullptr == datum_scan_range_ || (!is_get_ && key_ranges_.empty() && datum_scan_range_->is_valid()));
  }
  void destroy() override
  {
    datum_lookup_keys_ = nullptr;
    datum_scan_range_ = nullptr;
    locking_read_writer_ = nullptr;
    lob_read_scope_ = 0;
    ObVTableScanParam::destroy();
  }

  int64_t tx_seq_base_;
  common::ObVersionRange read_version_range_;
  bool need_update_tablet_param_;
  int64_t in_row_cache_threshold_;
  ObMdsReadInfoCollector *mds_collector_;
  uint64_t *row_scan_cnt_;
  bool enable_new_false_range_;
  // Local point lookups use exactly one representation, never both this and
  // key_ranges_. Null retains the existing range/virtual-table interface.
  const common::ObIArray<DatumLookupKey> *datum_lookup_keys_;
  const DatumScanRange *datum_scan_range_;

  // Borrowed from the local statement for a locking range check.
  data_plane::ILocalStatementWriter *locking_read_writer_ = nullptr;

  DECLARE_VIRTUAL_TO_STRING;
private:
  DISALLOW_COPY_AND_ASSIGN(ObTableScanParam);
};

} // namespace storage
} // namespace oceanbase

#endif // OCEANBASE_DATA_PLANE_API_ACCESS_OB_TABLE_SCAN_PARAM_H_
