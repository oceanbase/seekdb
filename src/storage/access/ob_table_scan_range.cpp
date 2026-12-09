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

#include "ob_table_scan_range.h"
#include "ob_index_position.h"
#include "rust/table_access.h"

namespace oceanbase
{
using namespace share;
using namespace common;
using namespace blocksstable;
namespace storage
{

namespace
{
using table_access::PhysicalIndexCell;
using table_access::PhysicalIndexKind;

int memtable_key_cell(const ObStoreRowkey &key, const int64_t slot, PhysicalIndexCell &out) noexcept
{
  out = {PhysicalIndexKind::Null, 0, {}};
  if (key.is_min() || key.is_max()) {
    out.kind = key.is_min() ? PhysicalIndexKind::Minimum : PhysicalIndexKind::Maximum;
    return OB_SUCCESS;
  } else if (slot < 0 || slot >= key.get_obj_cnt()) {
    return OB_INVALID_ARGUMENT;
  }
  const ObObj &obj = key.get_obj_ptr()[slot];
  if (obj.is_min_value() || obj.is_max_value()) {
    out.kind = obj.is_min_value() ? PhysicalIndexKind::Minimum : PhysicalIndexKind::Maximum;
  } else if (obj.is_null()) {
  } else if (obj.is_integer_type()) {
    out.kind = PhysicalIndexKind::Signed;
    out.integer = obj.get_int();
  } else if (obj.is_string_type()
             && (obj.get_collation_type() == CS_TYPE_BINARY || obj.get_collation_type() == CS_TYPE_UTF8MB4_GENERAL_CI)) {
    out.kind = obj.get_collation_type() == CS_TYPE_BINARY
        ? PhysicalIndexKind::Binary : PhysicalIndexKind::Utf8mb4GeneralCi;
    const ObString bytes = obj.get_string();
    if (!bytes.empty()) {
      out.bytes = {reinterpret_cast<const uint8_t *>(bytes.ptr()), static_cast<size_t>(bytes.length())};
    }
  } else {
    return OB_NOT_SUPPORTED;
  }
  return OB_SUCCESS;
}

struct MemtableIndexProbe
{
  const void *node;
  MemtableIndexKeyReader read;

  static int32_t get(void *context, const int64_t position, const int64_t slot, PhysicalIndexCell &out) noexcept
  {
    const auto &probe = *static_cast<MemtableIndexProbe *>(context);
    const ObStoreRowkey *key = probe.read(probe.node, position);
    return nullptr == key ? OB_ERR_UNEXPECTED : memtable_key_cell(*key, slot, out);
  }
};

int datum_index_cell(const ObStorageDatum &datum, const LocalIndexOrder order, PhysicalIndexCell &out)
{
  out = {PhysicalIndexKind::Null, 0, {}};
  if (datum.is_min() || datum.is_max()) {
    out.kind = datum.is_min() ? PhysicalIndexKind::Minimum : PhysicalIndexKind::Maximum;
  } else if (datum.is_null()) {
  } else if (datum.is_ext() || datum.is_outrow() || datum.has_lob_header()) {
    return OB_NOT_SUPPORTED;
  } else if (order == LocalIndexOrder::Signed) {
    if (datum.len_ != sizeof(int64_t) || nullptr == datum.ptr_) {
      return OB_ERR_UNEXPECTED;
    }
    out.kind = PhysicalIndexKind::Signed;
    out.integer = datum.get_int();
  } else if (order == LocalIndexOrder::Binary || order == LocalIndexOrder::Utf8mb4GeneralCi) {
    out.kind = order == LocalIndexOrder::Binary ? PhysicalIndexKind::Binary : PhysicalIndexKind::Utf8mb4GeneralCi;
    if (datum.len_ != 0) {
      if (OB_ISNULL(datum.ptr_)) {
        return OB_ERR_UNEXPECTED;
      }
      out.bytes = {reinterpret_cast<const uint8_t *>(datum.ptr_), datum.len_};
    }
  } else {
    return OB_NOT_SUPPORTED;
  }
  return OB_SUCCESS;
}

struct DatumPageProbe
{
  void *page;
  DatumIndexCellReader read;
  LocalIndexOrder order;
  ObStorageDatum scratch;

  static int32_t get(void *context, const int64_t position, const int64_t slot, PhysicalIndexCell &out) noexcept
  {
    auto &probe = *static_cast<DatumPageProbe *>(context);
    const int ret = probe.read(probe.page, position, slot, probe.scratch);
    return OB_SUCCESS == ret ? datum_index_cell(
        probe.scratch, slot == 0 ? probe.order : LocalIndexOrder::Signed, out) : ret;
  }
};

int memtable_index_bound(const ObDatumRange &range, const bool upper, PhysicalIndexCell (&out)[2])
{
  int ret = OB_SUCCESS;
  const auto &bound = upper ? range.get_end_key() : range.get_start_key();
  if (bound.get_datum_cnt() != 2) {
    return OB_INVALID_ARGUMENT;
  }
  for (int64_t slot = 0; OB_SUCC(ret) && slot < 2; ++slot) {
    ret = datum_index_cell(bound.get_datum(slot), slot == 0 ? range.local_index_order() : LocalIndexOrder::Signed, out[slot]);
  }
  return ret;
}
} // namespace

int compare_memtable_index_keys(const ObStoreRowkey &left, const ObStoreRowkey &right, int &cmp)
{
  int ret = OB_SUCCESS;
  PhysicalIndexCell lhs[2];
  PhysicalIndexCell rhs[2];
  for (int64_t i = 0; OB_SUCC(ret) && i < 2; ++i) {
    if (OB_FAIL(memtable_key_cell(left, i, lhs[i]))) {
    } else if (OB_FAIL(memtable_key_cell(right, i, rhs[i]))) {
    }
  }
  return OB_SUCCESS == ret ? table_access::compare_index_cells({lhs, 2}, {rhs, 2}, cmp) : ret;
}

int seek_memtable_index_node(const void *node, MemtableIndexKeyReader read, const ObStoreRowkey &bound,
    const int64_t count, int &position, bool &equal)
{
  int ret = OB_SUCCESS;
  int64_t result = 0;
  PhysicalIndexCell key[2];
  MemtableIndexProbe context{node, read};
  const table_access::IndexProbe probe(&context, MemtableIndexProbe::get);
  if (OB_FAIL(memtable_key_cell(bound, 0, key[0]))) {
  } else if (OB_FAIL(memtable_key_cell(bound, 1, key[1]))) {
  } else if (OB_FAIL(table_access::seek_index_position(probe, {key, 2}, 0, count, true, result))) {
  } else {
    position = static_cast<int>(result);
    equal = false;
    if (result > 0) {
      const ObStoreRowkey *previous = read(node, result - 1);
      int cmp = 0;
      if (OB_ISNULL(previous)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(compare_memtable_index_keys(*previous, bound, cmp))) {
      } else {
        equal = (cmp == 0);
      }
    }
  }
  return ret;
}

int compare_memtable_index_bound(const ObStoreRowkey &key, const ObDatumRange &range,
    const bool upper, int &cmp)
{
  int ret = OB_SUCCESS;
  PhysicalIndexCell stored[2];
  PhysicalIndexCell bound[2];
  if (OB_FAIL(memtable_key_cell(key, 0, stored[0]))) {
  } else if (OB_FAIL(memtable_key_cell(key, 1, stored[1]))) {
  } else if (OB_FAIL(memtable_index_bound(range, upper, bound))) {
  } else {
    ret = table_access::compare_index_cells({stored, 2}, {bound, 2}, cmp);
  }
  return ret;
}

int seek_memtable_index_start(const void *node, MemtableIndexKeyReader read, const ObDatumRange &range,
    const int64_t count, int &position, bool &equal)
{
  int ret = OB_SUCCESS;
  int64_t result = 0;
  PhysicalIndexCell key[2];
  MemtableIndexProbe context{node, read};
  const table_access::IndexProbe probe(&context, MemtableIndexProbe::get);
  if (OB_FAIL(memtable_index_bound(range, false, key))) {
  } else if (OB_FAIL(table_access::seek_index_position(probe, {key, 2}, 0, count, true, result))) {
  } else {
    position = static_cast<int>(result);
    equal = false;
    if (result > 0) {
      const ObStoreRowkey *previous = read(node, result - 1);
      int cmp = 0;
      if (OB_ISNULL(previous)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_FAIL(compare_memtable_index_bound(*previous, range, false, cmp))) {
      } else {
        equal = (cmp == 0);
      }
    }
  }
  return ret;
}

int seek_datum_index_page(void *page, DatumIndexCellReader read, const ObDatumRange &range,
    const int64_t count, const bool left_border, const bool right_border, const bool child_separators,
    int64_t &begin, int64_t &last)
{
  int ret = OB_SUCCESS;
  PhysicalIndexCell start[4];
  PhysicalIndexCell end[4];
  const auto order = range.local_index_order();
  const auto &start_key = range.get_start_key();
  const auto &end_key = range.get_end_key();
  const size_t start_count = left_border && !start_key.is_min_rowkey() ? start_key.get_datum_cnt() : 0;
  const size_t end_count = right_border && !end_key.is_max_rowkey() ? end_key.get_datum_cnt() : 0;
  if (start_count > ARRAYSIZEOF(start) || end_count > ARRAYSIZEOF(end)) {
    return OB_NOT_SUPPORTED;
  }
  for (size_t slot = 0; OB_SUCC(ret) && slot < start_count; ++slot) {
    ret = datum_index_cell(start_key.get_datum(slot), slot == 0 ? order : LocalIndexOrder::Signed, start[slot]);
  }
  for (size_t slot = 0; OB_SUCC(ret) && slot < end_count; ++slot) {
    ret = datum_index_cell(end_key.get_datum(slot), slot == 0 ? order : LocalIndexOrder::Signed, end[slot]);
  }
  if (OB_FAIL(ret)) {
  } else {
    DatumPageProbe context{page, read, order, {}};
    const table_access::IndexProbe probe(&context, DatumPageProbe::get);
    const table_access::PhysicalIndexBounds bounds{{start, start_count}, {end, end_count},
        range.is_left_closed(), range.is_right_closed(), child_separators};
    if (OB_FAIL(table_access::seek_index_page(probe, bounds, count, begin, last))) {
    } else if (begin > last) {
      ret = OB_BEYOND_THE_RANGE;
    }
  }
  return ret;
}

ObTableScanRange::ObTableScanRange()
  : rowkeys_(sizeof(ObDatumRowkey)),
    ranges_(sizeof(ObDatumRange)),
    allocator_(nullptr),
    status_(EMPTY),
    enable_new_false_range_(false),
    is_inited_(false),
    owns_rowkey_datums_(true),
    owns_range_datums_(true)
{
  rowkeys_.set_attr(ObMemAttr("TScanRowkeys"));
  ranges_.set_attr(ObMemAttr("TScanRanges"));
}

void ObTableScanRange::reset()
{
#define RESET_SCAN_RANGES(RANGES)                                                    \
do {                                                                                 \
  for (int64_t i = 0; i < RANGES.count(); i++) {                                     \
    ObDatumRange &range = RANGES.at(i);                                              \
    if (!range.get_start_key().is_static_rowkey()) {                                 \
      allocator_->free(const_cast<ObStorageDatum *>(range.get_start_key().datums_)); \
    }                                                                                \
    if (!range.get_end_key().is_static_rowkey()) {                                   \
      allocator_->free(const_cast<ObStorageDatum *>(range.get_end_key().datums_));   \
    }                                                                                \
  }                                                                                  \
} while(0)                                                                           \

  if (nullptr != allocator_) {
    if (owns_range_datums_) {
      RESET_SCAN_RANGES(ranges_);
    }

    for (int64_t i = 0; i < rowkeys_.count(); i++) {
      if (owns_rowkey_datums_ && !rowkeys_.at(i).is_static_rowkey()) {
        allocator_->free(const_cast<ObStorageDatum *>(rowkeys_.at(i).datums_));
      }
    }
  }
  rowkeys_.reset();
  ranges_.reset();
  allocator_ = nullptr;
  status_ = EMPTY;
  enable_new_false_range_ = false;
  is_inited_ = false;
  owns_rowkey_datums_ = true;
  owns_range_datums_ = true;
}

int ObTableScanRange::init(ObTableScanParam &scan_param)
{
  int ret = OB_SUCCESS;
  if (IS_INIT) {
    ret = OB_INIT_TWICE;
    STORAGE_LOG(WARN, "ObTableScanRange is inited twice", K(ret), K(*this));
  } else if (OB_UNLIKELY(!scan_param.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
    STORAGE_LOG(WARN, "Invalid scan param", K(ret), K(scan_param));
  } else {
    allocator_ = scan_param.scan_allocator_;
    // Sampling uses the range reader even when every SQL range is a point.
    const bool is_get = scan_param.is_get_
        && (scan_param.sample_info_.is_no_sample() || scan_param.datum_lookup_keys_ != nullptr);
    status_ = is_get ? GET : SCAN;
    enable_new_false_range_ = scan_param.enable_new_false_range_;
    const auto &read_info = scan_param.table_param_->get_read_info();
    const ObStorageDatumUtils *datum_utils = &read_info.get_datum_utils();
    if (OB_UNLIKELY(!datum_utils->is_valid())) {
      ret = OB_ERR_UNEXPECTED;
      STORAGE_LOG(WARN, "Invalid datum utils", K(ret), KPC(scan_param.table_param_));
    } else if (nullptr != scan_param.datum_lookup_keys_) {
      if (OB_FAIL(init_datum_rowkeys(*scan_param.datum_lookup_keys_, scan_param.scan_flag_, *datum_utils))) {
      }
    } else if (nullptr != scan_param.datum_scan_range_) {
      ret = init_datum_range(*scan_param.datum_scan_range_, scan_param.index_id_, read_info);
    } else if (is_get) {
      if (OB_FAIL(init_rowkeys(scan_param.key_ranges_, scan_param.scan_flag_, datum_utils))) {
      }
    } else if (OB_FAIL(init_ranges(scan_param.key_ranges_, scan_param.scan_flag_, datum_utils))) {
    }
    if (OB_SUCC(ret)) {
      is_inited_ = true;
    }
  }
  return ret;
}

int ObTableScanRange::init(
    ObTableScanParam &scan_param,
    const ObSimpleBatch &simple_batch,
    ObIAllocator &allocator)
{
  int ret = OB_SUCCESS;
  ObQueryFlag scan_flag;
  scan_flag.scan_order_ = ObQueryFlag::Forward;
  if (IS_INIT) {
    ret = OB_INIT_TWICE;
    STORAGE_LOG(WARN, "ObTableScanRange is already inited", K(ret), K(*this));
  } else if (OB_UNLIKELY(!simple_batch.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
    STORAGE_LOG(WARN, "Invalid simple batch", K(ret), K(simple_batch));
  } else if (FALSE_IT(allocator_ = &allocator)) {
  } else if (simple_batch.type_ == ObSimpleBatch::T_SCAN) {
    ObSEArray<ObNewRange, 1> ranges;
    if (OB_ISNULL(simple_batch.range_)) {
      ret = OB_INVALID_ARGUMENT;
      STORAGE_LOG(WARN, "Invalid simple batch range", K(ret), K(simple_batch));
    } else if (OB_FAIL(ranges.push_back(*simple_batch.range_))) {
    } else if (OB_FAIL(init_ranges(ranges, scan_flag, nullptr))) {
    }
  } else if (OB_ISNULL(simple_batch.ranges_)) {
    ret = OB_INVALID_ARGUMENT;
    STORAGE_LOG(WARN, "Invalid simple batch ranges", K(ret), K(simple_batch));
  } else if (OB_FAIL(init_ranges(*simple_batch.ranges_, scan_flag, nullptr))) {
  }
  if (OB_SUCC(ret)) {
    status_ = ranges_.empty() ? EMPTY : SCAN;
    enable_new_false_range_ = scan_param.enable_new_false_range_;
    is_inited_ = true;
  }
  return ret;
}

int ObTableScanRange::always_false(const common::ObNewRange &range, bool &is_false)
{
  int ret = OB_SUCCESS;
  int cmp = 0;

  if (OB_LIKELY(enable_new_false_range_)) {
    is_false = false;
  } else if (OB_FAIL(range.get_start_key().compare(range.get_end_key(), cmp))) {
  } else {
    is_false = (cmp > 0) || (0 == cmp && (!range.border_flag_.inclusive_start() || !range.border_flag_.inclusive_end()));
    if (is_false) {
    }
  }
  return ret;
}

int ObTableScanRange::init_rowkeys(
    const common::ObIArray<common::ObNewRange> &ranges,
    const common::ObQueryFlag &scan_flag,
    const blocksstable::ObStorageDatumUtils *datum_utils)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(nullptr == allocator_)) {
    ret = OB_INVALID_ARGUMENT;
    STORAGE_LOG(WARN, "Invalid argument to init rowkeys", K(ret));
  } else if (OB_FAIL(rowkeys_.reserve(ranges.count()))) {
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < ranges.count(); i++) {
      ObDatumRowkey datum_rowkey;
      const ObRowkey &rowkey = ranges.at(i).get_start_key();
      bool is_false = false;
      if (OB_FAIL(always_false(ranges.at(i), is_false))) {
      } else if (is_false) {
      } else if (OB_FAIL(datum_rowkey.from_rowkey(rowkey, *allocator_))) {
      } else if (FALSE_IT(datum_rowkey.set_group_idx(ranges.at(i).get_group_id()))) {
      } else if (OB_FAIL(rowkeys_.push_back(datum_rowkey))) {
      }
    }
    if (OB_SUCC(ret)) {
      if (rowkeys_.empty()) {
        status_ = EMPTY;
      } else if (rowkeys_.count() > 1 && nullptr != datum_utils && scan_flag.is_support_sort_scan()) {
        ObDatumComparor<ObDatumRowkey> comparor(*datum_utils, ret, scan_flag.is_reverse_scan());
        lib::ob_sort(rowkeys_.begin(), rowkeys_.end(), comparor);
      }
    }
  }
  return ret;
}

int ObTableScanRange::init_datum_rowkeys(
    const common::ObIArray<DatumLookupKey> &keys,
    const common::ObQueryFlag &scan_flag,
    const ObStorageDatumUtils &datum_utils)
{
  int ret = OB_SUCCESS;
  // The DAS lookup arena outlives this scan, including rescan. Only the rowkey
  // wrappers are ours; do not free the producer's datums on reset.
  owns_rowkey_datums_ = false;
  ret = rowkeys_.reserve(keys.count());
  for (int64_t i = 0; OB_SUCC(ret) && i < keys.count(); ++i) {
    const DatumLookupKey &key = keys.at(i);
    if (OB_UNLIKELY(!key.is_valid())) {
      ret = OB_INVALID_ARGUMENT;
    } else {
      ObDatumRowkey rowkey(key.datums_, key.count_);
      rowkey.set_group_idx(key.group_id_);
      if (OB_FAIL(rowkeys_.push_back(rowkey))) {
      }
    }
  }
  if (OB_SUCC(ret)) {
    if (rowkeys_.empty()) {
      status_ = EMPTY;
    } else if (rowkeys_.count() > 1 && scan_flag.is_support_sort_scan()) {
      ObDatumComparor<ObDatumRowkey> comparor(datum_utils, ret, scan_flag.is_reverse_scan());
      lib::ob_sort(rowkeys_.begin(), rowkeys_.end(), comparor);
    }
  }
  return ret;
}

int ObTableScanRange::init_datum_range(const DatumScanRange &source, const uint64_t table_id,
    const ObITableReadInfo &read_info)
{
  if (source.count_ != read_info.get_schema_rowkey_count()) {
    return OB_INVALID_ARGUMENT;
  }
  owns_range_datums_ = false;
  ObDatumRange range;
  range.table_id_ = table_id;
  range.start_key_ = ObDatumRowkey(source.start_, source.count_);
  range.end_key_ = ObDatumRowkey(source.end_, source.count_);
  range.set_left_closed();
  range.set_right_closed();
  range.set_local_index_order(source.order_);
  return ranges_.push_back(range);
}

int ObTableScanRange::init_ranges(
    const common::ObIArray<common::ObNewRange> &ranges,
    const common::ObQueryFlag &scan_flag,
    const blocksstable::ObStorageDatumUtils *datum_utils)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(nullptr == allocator_)) {
    ret = OB_INVALID_ARGUMENT;
    STORAGE_LOG(WARN, "Invalid argument to init ranges", K(ret), K(allocator_));
  } else if (ranges.empty() && !enable_new_false_range_) {
    ObDatumRange datum_range;
    datum_range.set_whole_range();
    if (OB_FAIL(ranges_.push_back(datum_range))) {
    }
  } else if (OB_FAIL(ranges_.reserve(ranges.count()))) {
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < ranges.count(); i++) {
      ObDatumRange datum_range;
      bool is_false = false;
      if (OB_FAIL(always_false(ranges.at(i), is_false))) {
      } else if (is_false) {
      } else if (OB_FAIL(datum_range.from_range(ranges.at(i), *allocator_, enable_new_false_range_))) {
      } else if (OB_FAIL(ranges_.push_back(datum_range))) {
      }
    }
    if (OB_SUCC(ret)) {
      if (ranges_.empty()) {
        status_ = EMPTY;
      } else if (ranges_.count() > 1 && nullptr != datum_utils && scan_flag.is_support_sort_scan()) {
        ObDatumComparor<ObDatumRange> comparor(*datum_utils, ret, scan_flag.is_reverse_scan());
        lib::ob_sort(ranges_.begin(), ranges_.end(), comparor);
      }
    }
  }
  return ret;
}

int ObTableScanRange::get_query_iter_type(ObQRIterType &iter_type) const
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!is_valid())) {
    ret = OB_NOT_INIT;
    STORAGE_LOG(WARN, "not inited");
  } else {
    iter_type = T_INVALID_ITER_TYPE;
    if (is_get()) {
      if (get_rowkeys().count() == 1) {
        iter_type = T_SINGLE_GET;
      } else {
        iter_type = T_MULTI_GET;
      }
    } else if (get_ranges().count() == 1) {
      iter_type = T_SINGLE_SCAN;
    } else {
      iter_type = T_MULTI_SCAN;
    }
  }
  return ret;
}
} // namespace storage
} // namespace oceanbase
