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

#ifndef OB_STORAGE_BLOCKSSTABLE_OB_IMICRO_BLOCK_READER_H_
#define OB_STORAGE_BLOCKSSTABLE_OB_IMICRO_BLOCK_READER_H_

#include <array>
#include "share/ob_define.h"
#include "lib/utility/ob_print_utils.h"
#include "common/ob_store_format.h"
#include "common/ob_store_range.h"
#include "storage/access/ob_table_param.h"
#include "storage/access/ob_table_read_info.h"
#include "ob_block_sstable_struct.h"
#include "ob_datum_range.h"
#include "ob_micro_block_header.h"

namespace oceanbase
{
namespace sql
{
struct PushdownFilterInfo;
class ObPushdownFilterExecutor;
class ObWhiteFilterExecutor;
};
using namespace storage;
namespace storage
{
class ObAggDatumBuf;
class ObAggCellBase;
class ObAggCell;
class ObGroupByCellBase;
class ObGroupByCell;
};
namespace memtable {
class ObIMvccCtx;
};
namespace blocksstable
{
namespace micro_block
{
enum class ExpandedOrigin : uint8_t;
}
struct ObMicroIndexInfo;
struct MicroBlockRowMeta
{
  ObDmlRowFlag row_flag_;
  ObMultiVersionRowFlag mvcc_flag_;
  int64_t trans_id_ = 0;

  ObDmlRowFlag get_row_flag() const { return row_flag_; }
  uint8_t get_mvcc_row_flag() const { return mvcc_flag_.flag_; }
  ObMultiVersionRowFlag get_row_multi_version_flag() const { return mvcc_flag_; }
  int64_t get_trans_id() const { return trans_id_; }
  TO_STRING_KV(K_(row_flag), K_(mvcc_flag), K_(trans_id));
};

#define FREE_PTR_FROM_CONTEXT(ctx, ptr, T)                                  \
  do {                                                                      \
    if (nullptr != ptr) {                                                   \
      ptr->~T();                                                            \
      if (OB_LIKELY(nullptr != ctx &&                                       \
          nullptr != ctx->get_long_life_allocator())) {                     \
        ctx->get_long_life_allocator()->free(ptr);                          \
      }                                                                     \
      ptr = nullptr;                                                        \
    }                                                                       \
  } while (0)

struct ObRowIndexIterator
{
public:
  typedef ObRowIndexIterator self_t;
  typedef std::random_access_iterator_tag iterator_category;
  typedef int64_t value_type;
  typedef int64_t difference_type;
  typedef int64_t *pointer;
  typedef int64_t &reference;

  static const self_t &invalid_iterator()
  { static self_t invalid_iter(INT64_MIN); return invalid_iter; }

  ObRowIndexIterator() : row_id_(0) {}
  explicit ObRowIndexIterator(const int64_t id) : row_id_(id) {}

  int64_t operator *() const { return row_id_; }
  bool operator ==(const self_t &r) const { return row_id_ == r.row_id_; }
  bool operator !=(const self_t &r) const { return row_id_ != r.row_id_; }
  bool operator <(const self_t &r) const { return row_id_ < r.row_id_; }
  bool operator >(const self_t &r) const { return row_id_ > r.row_id_; }
  bool operator >=(const self_t &r) const { return row_id_ >= r.row_id_; }
  bool operator <=(const self_t &r) const { return row_id_ <= r.row_id_; }
  difference_type operator -(const self_t &r) const { return row_id_ - r.row_id_; }
  self_t operator -(difference_type step) const { return self_t(row_id_ - step); }
  self_t operator +(difference_type step) const { return self_t(row_id_ + step); }
  self_t &operator -=(difference_type step) { row_id_ -= step; return *this; }
  self_t &operator +=(difference_type step) { row_id_ += step; return *this; }
  self_t &operator ++() { row_id_ ++; return *this; }
  self_t operator ++(int) { return self_t(row_id_++); }
  self_t &operator --() { row_id_ --; return *this; }
  self_t operator --(int) { return self_t(row_id_--); }

  TO_STRING_KV(K_(row_id));
  int64_t row_id_;
};

struct ObMicroBlockData
{
  enum Type
  {
    DATA_BLOCK,
    INDEX_BLOCK,
    DDL_BLOCK_TREE,
    DDL_MERGE_INDEX_BLOCK,
    MAX_TYPE
  };
public:
  ObMicroBlockData()
    : buf_(NULL), size_(0),
      extra_buf_(0), extra_size_(0),
      type_(DATA_BLOCK) {}

  ObMicroBlockData(const char *buf,
                   const int64_t size,
                   const char *extra_buf = nullptr,
                   const int64_t extra_size = 0,
                   const Type block_type = DATA_BLOCK)
      : buf_(buf), size_(size),
        extra_buf_(extra_buf), extra_size_(extra_size),
        type_(block_type) {}
  bool is_valid() const { return NULL != buf_ && size_ > 0 && type_ < MAX_TYPE; }
  const char *&get_buf() { return buf_; }
  const char *get_buf() const { return buf_; }
  int64_t &get_buf_size() { return size_; }
  int64_t get_buf_size() const { return size_; }

  const char *&get_extra_buf() { return extra_buf_; }
  const char *get_extra_buf() const { return extra_buf_; }
  int64_t get_extra_size() const { return extra_size_; }
  int64_t &get_extra_size() { return extra_size_; }

  int64_t total_size() const { return size_ + extra_size_; }

  bool is_normal_block() const { return INDEX_BLOCK == type_ || DATA_BLOCK == type_; }
  bool is_index_block() const { return INDEX_BLOCK == type_ || DDL_BLOCK_TREE == type_ || DDL_MERGE_INDEX_BLOCK == type_;}

  void reset() { *this = ObMicroBlockData(); }
  int get_micro_header(ObMicroBlockHeader &header) const
  {
    int64_t pos = 0;
    return header.deserialize(buf_, size_, pos);
  }
  ObRowStoreType get_store_type() const
  {
    if (has_admitted_layout()) {
      return row_store_type_;
    }
    ObMicroBlockHeader header;
    return OB_SUCCESS == get_micro_header(header)
      ? static_cast<ObRowStoreType>(header.row_store_type_)
      : MAX_ROW_STORE;
  }
  int admit_expanded_layout();
  // The block must be the direct expansion or an exact copy of this record.
  int admit_expanded_layout(const ObMicroBlockHeader &record);
  const std::array<uint32_t, 7> &get_flat_layout() const { return layout_; }
  const std::array<uint32_t, 7> *get_pax_layout() const
  {
    return has_admitted_layout()
        && (row_store_type_ == ENCODING_ROW_STORE || row_store_type_ == SELECTIVE_ENCODING_ROW_STORE)
        ? &layout_ : nullptr;
  }
  bool has_admitted_layout() const
  {
    return nullptr != admitted_buf_ && buf_ == admitted_buf_ && size_ == admitted_size_;
  }

  TO_STRING_KV(KP_(buf), K_(size), KP_(extra_buf), K_(extra_size), K_(type));

  const char *buf_;
  int64_t size_;
  const char *extra_buf_;
  int64_t extra_size_;
  Type type_;

  static const uint64_t ALIGN_SIZE = 8;
  static const int64_t ALIGN_REDUNDANCY_SIZE = ALIGN_SIZE - 1;

private:
  int admit_expanded_layout(micro_block::ExpandedOrigin origin);
  friend class ObMicroBlockCacheValue;
  friend class ObIMicroBlockFlatReader;
  std::array<uint32_t, 7> layout_{};
  // Proof follows a pinned, immutable buffer. A deep copy must rebind it.
  const char *admitted_buf_ = nullptr;
  int64_t admitted_size_ = 0;
  ObRowStoreType row_store_type_ = MAX_ROW_STORE;
};

class ObMicroBlock
{
public:
  ObMicroBlock()
    : range_(), data_(), payload_data_(), read_info_(nullptr), micro_index_info_(nullptr) {}

  inline bool is_valid() const
  {
    return range_.is_valid() && header_.is_valid() && data_.is_valid() && nullptr != read_info_
      && nullptr != micro_index_info_;
  }

  TO_STRING_KV(K_(range), K_(header), K_(data), K_(payload_data),
      KP_(read_info), KP_(micro_index_info));

  ObDatumRange range_;
  ObMicroBlockHeader header_;
  ObMicroBlockData data_;
  ObMicroBlockData payload_data_;
  const ObITableReadInfo *read_info_;
  const ObMicroIndexInfo *micro_index_info_;
};

struct ObIMicroBlockReaderInfo
{
public:
  static const int64_t INVALID_ROW_INDEX = -1;
  ObIMicroBlockReaderInfo()
      : is_inited_(false),
      row_count_(-1),
      original_data_length_(0),
      read_info_(nullptr),
	  datum_utils_(nullptr)
  {}
  virtual ~ObIMicroBlockReaderInfo() { reset(); }
  OB_INLINE int64_t row_count() const { return row_count_; }
  OB_INLINE int64_t original_data_length() const { return original_data_length_; }
  OB_INLINE void reset()
  {
    row_count_ = -1;
    original_data_length_ = 0;
    read_info_ = nullptr;
    datum_utils_ = nullptr;
    is_inited_ = false;
  }

  bool is_inited_;
  int64_t row_count_;
  int64_t original_data_length_;
  const ObITableReadInfo *read_info_;
  const ObStorageDatumUtils *datum_utils_;
};

class ObIMicroBlockGetReader : public ObIMicroBlockReaderInfo
{
public:
  ObIMicroBlockGetReader()
   : ObIMicroBlockReaderInfo()
  {
  }
  virtual ~ObIMicroBlockGetReader() {};
  virtual int get_row(
      const ObMicroBlockData &block_data,
      const ObDatumRowkey &rowkey,
      const ObITableReadInfo &read_info,
      ObDatumRow &row) = 0;
  virtual int exist_row(
      const ObMicroBlockData &block_data,
      const ObDatumRowkey &rowkey,
      const ObITableReadInfo &read_info,
      bool &exist,
      bool &found) = 0;
  virtual int get_row(
      const ObMicroBlockData &block_data,
      const ObITableReadInfo &read_info,
      const uint32_t row_idx,
      ObDatumRow &row) = 0;
  virtual int get_row_id(
      const ObMicroBlockData &block_data,
      const ObDatumRowkey &rowkey,
      const ObITableReadInfo &read_info,
      int64_t &row_id) = 0;

};

class ObIMicroBlockReader : public ObIMicroBlockReaderInfo
{
public:
  enum ObReaderType
  {
    Reader,
    Decoder,
    MaxReaderType
  };
  ObIMicroBlockReader()
    : ObIMicroBlockReaderInfo()
  { 
    reader_type_ = MaxReaderType;
  }
  virtual ~ObIMicroBlockReader() {}
  virtual void reset() { ObIMicroBlockReaderInfo::reset(); }
  virtual int init(const ObMicroBlockData &block_data, const ObITableReadInfo &read_info) { return OB_NOT_SUPPORTED; }
  //when there is not read_info in input parameters, it indicates reading all columns from all rows
  //when the incoming datum_utils is nullptr, it indicates not calling locate_range or find_bound
  virtual int init(const ObMicroBlockData &block_data, const ObStorageDatumUtils *datum_utils) {return OB_NOT_SUPPORTED; }
  virtual int get_row(const int64_t index, ObDatumRow &row) = 0;
  virtual int get_row_metadata(
      const int64_t row_idx,
      MicroBlockRowMeta &row_meta) { return OB_NOT_SUPPORTED; }
  virtual int get_row_count(int64_t &row_count) { return OB_NOT_SUPPORTED; }
  virtual int get_multi_version_info(
      const int64_t row_idx,
      const int64_t schema_rowkey_cnt,
      MicroBlockRowMeta &row_meta,
      int64_t &trans_version,
      int64_t &sql_sequence) { return OB_NOT_SUPPORTED; }
  int locate_range(
      const ObDatumRange &range,
      const bool is_left_border,
      const bool is_right_border,
      int64_t &begin_idx,
      int64_t &end_idx,
      const bool is_index_block = false);
  virtual int get_row_count(
      int32_t col_id,
      const int32_t *row_ids,
      const int64_t row_cap,
      const bool contains_null,
      const share::schema::ObColumnParam *col_param,
      int64_t &count)
  {
    UNUSEDx(col_id, row_ids, row_cap, contains_null, col_param, count);
    return OB_NOT_SUPPORTED;
  }
  virtual int64_t get_column_count() const { return OB_NOT_SUPPORTED; }
  virtual int find_bound(const ObDatumRowkey &key,
                 const bool lower_bound,
                 const int64_t begin_idx,
                 const int64_t end_idx,
                 int64_t &row_idx,
                 bool &equal)
  {
    return OB_NOT_SUPPORTED;
  }
  virtual int get_column_datum(
      const ObTableIterParam &iter_param,
      const ObTableAccessContext &context,
      const share::schema::ObColumnParam &col_param,
      const int32_t col_offset,
      const int64_t row_index,
      ObStorageDatum &datum)
  {
    UNUSEDx(iter_param, context, col_param, col_offset, row_index, datum);
    return OB_NOT_SUPPORTED;
  }
  // Decode one projected column for either a dense range or selected row ids.
  // This storage-owned value interface deliberately knows nothing about SQL
  // aggregates.  Non-local payloads in `datums` are owned by `allocator` and
  // remain valid until that allocator is reused.
  virtual int read_column_values(
      const int32_t col_offset,
      const int64_t dense_begin,
      const int32_t *row_ids,
      const int64_t row_count,
      common::ObIAllocator &allocator,
      common::ObDatum *datums);
  virtual bool can_pushdown_decoder(
      const share::schema::ObColumnParam &col_param,
      const int32_t col_offset,
      const int32_t *row_ids,
      const int64_t row_cap,
      const storage::ObAggCellBase &agg_cell)
  {
    UNUSEDx(col_param, col_offset, row_ids, row_cap, agg_cell);
    return false;
  }
  // for scalar group by pushdown
  virtual int get_aggregate_result(
      const ObTableIterParam &iter_param,
      const ObTableAccessContext &context,
      const int32_t col_offset,
      const share::schema::ObColumnParam &col_param,
      const int32_t *row_ids,
      const int64_t row_cap,
      storage::ObAggDatumBuf &datum_buf,
      storage::ObAggCell &agg_cell)
  {
    UNUSEDx(col_offset, col_param, row_ids, row_cap, datum_buf, agg_cell);
    return OB_NOT_SUPPORTED;
  }
  // for normal group by pushdown
  virtual int get_distinct_count(const int32_t group_by_col, int64_t &distinct_cnt) const
  {
    UNUSEDx(group_by_col, distinct_cnt);
    return OB_NOT_SUPPORTED;
  }
  virtual int read_distinct(
      const int32_t group_by_col,
      const char **cell_datas,
      const bool is_padding_mode,
      storage::ObGroupByCellBase &group_by_cell) const
  {
    UNUSEDx(group_by_col, cell_datas, is_padding_mode, group_by_cell);
    return OB_NOT_SUPPORTED;
  }
  virtual int read_reference(
      const int32_t group_by_col,
      const int32_t *row_ids,
      const int64_t row_cap,
      storage::ObGroupByCellBase &group_by_cell) const
  {
    UNUSEDx(group_by_col, row_ids, row_cap, group_by_cell);
    return OB_NOT_SUPPORTED;
  }
  virtual int get_group_by_aggregate_result(
      const ObTableIterParam &iter_param,
      const ObTableAccessContext &context,
      const int32_t *row_ids,
      const char **cell_datas,
      const int64_t row_cap,
      storage::ObGroupByCell &group_by_cell)
  {
    UNUSEDx(iter_param, context, row_ids, cell_datas, row_cap, group_by_cell);
    return OB_NOT_SUPPORTED;
  }
  virtual void reserve_reader_memory(bool reserve) { UNUSED(reserve); }
  virtual int find_bound_through_linear_search(
      const ObDatumRowkey &rowkey,
      const int64_t begin_idx,
      int64_t &row_idx)
  {
    UNUSEDx(rowkey, begin_idx, row_idx);
    return OB_NOT_SUPPORTED;
  }
  virtual int find_bound(
      const ObDatumRowkey &key,
      const bool lower_bound,
      const int64_t begin_idx,
      int64_t &row_idx,
      bool &equal)
  {
    return OB_NOT_SUPPORTED;
  }
  virtual int compare_rowkey(
      const ObDatumRowkey &rowkey,
      const int64_t index,
      int32_t &compare_result)
  {
    return OB_NOT_SUPPORTED;
  }
  static int filter_white_filter(
      const sql::ObWhiteFilterExecutor &filter,
      const common::ObDatum &datum,
      bool &filtered);
  virtual bool has_lob_out_row() const = 0;
  OB_INLINE ObReaderType get_type() const { return reader_type_; }
  int locate_border_row_id(
      const ObDatumRowkey &rowkey,
      const int64_t begin_idx,
      const int64_t end_idx,
      int64_t &border_row_idx,
      bool &is_equal);
  static bool need_padding(const bool is_padding_mode, const ObObjMeta &obj_meta)
  {
    return is_padding_mode && obj_meta.is_fixed_len_char_type();
  }

protected:
  static int read_header_row_count(
      const bool inited, const ObMicroBlockHeader *header, int64_t &row_count)
  {
    if (OB_UNLIKELY(!inited)) {
      return OB_NOT_INIT;
    }
    row_count = header->row_count_;
    return OB_SUCCESS;
  }

  virtual int find_bound(const ObDatumRange &range,
      const int64_t begin_idx,
      int64_t &row_idx,
      bool &equal,
      int64_t &end_key_begin_idx,
      int64_t &end_key_end_idx)
  {
    return OB_NOT_SUPPORTED;
  }
  ObReaderType reader_type_;
};

class ObBlockReaderAllocator
{
public:
  ObBlockReaderAllocator(const lib::ObLabel &label, bool reserve_memory = false)
    : inner_allocator_(label, OB_MALLOC_NORMAL_BLOCK_SIZE),
      reserve_memory_ (reserve_memory)
  {
  }
  ~ObBlockReaderAllocator() { reset(); }
  OB_INLINE void reset() { reserve_memory_ = false; inner_allocator_.reset(); }
  OB_INLINE void reuse() { if (!reserve_memory_) inner_allocator_.reuse(); }
  OB_INLINE common::ObArenaAllocator &get_inner_allocator() { return inner_allocator_; }
  OB_INLINE void set_reserve_memory(bool reserve) { reserve_memory_ = reserve;}
private:
  common::ObArenaAllocator inner_allocator_;
  bool reserve_memory_;
};

} //end namespace blocksstable
} //end namespace oceanbase
#endif
