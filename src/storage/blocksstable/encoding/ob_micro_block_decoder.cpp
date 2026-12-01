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
#include "ob_micro_block_decoder.h"

#include "lib/charset/ob_ctype.h"
#include "lib/charset/str_uca_type.h"
#include "rust/micro_block.h"
#include "storage/access/ob_pushdown_aggregate.h"
#include "storage/access/ob_table_access_context.h"
#include "storage/access/ob_table_access_param.h"
#include "storage/access/ob_table_access_context.h"
#include "storage/truncate_info/ob_truncate_filter_evaluator.h"

namespace oceanbase
{
using namespace lib;
using namespace common;
using namespace storage;
namespace blocksstable
{
enum class RustNopMode
{
  AS_NULL,
  AS_EXTENDED,
};

static int materialize_rust_cell(
    const micro_block::CellDesc &cell,
    rust::Slice<const uint8_t> decoded_data,
    const char *block_data,
    const int64_t block_size,
    const ObObjType obj_type,
    const int64_t borrowed_integer_mask,
    const int64_t decoded_integer_mask,
    const RustNopMode nop_mode,
    common::ObIAllocator *allocator,
    ObDatum &datum)
{
  int ret = OB_SUCCESS;
  switch (cell.kind) {
    case micro_block::CellKind::Null:
      datum.set_null();
      break;
    case micro_block::CellKind::Nop:
      if (RustNopMode::AS_EXTENDED == nop_mode) {
        datum.set_ext();
        const_cast<ObObj *>(datum.extend_obj_)->set_ext(ObActionFlag::OP_NOP);
      } else {
        datum.set_null();
      }
      break;
    case micro_block::CellKind::UInt: {
      uint32_t datum_len = 0;
      if (OB_FAIL(get_uint_data_datum_len(
              common::ObDatum::get_obj_datum_map_type(obj_type), datum_len))) {
      } else {
        datum.pack_ = datum_len;
        MEMCPY(const_cast<char *>(datum.ptr_), &cell.value, datum_len);
      }
      break;
    }
    case micro_block::CellKind::Decoded: {
      if (cell.offset > decoded_data.size()
          || cell.length > decoded_data.size() - cell.offset) {
        ret = OB_INVALID_DATA;
      } else {
        const uint8_t *bytes = decoded_data.data() + cell.offset;
        if (nullptr != allocator) {
          void *copy = allocator->alloc(std::max<uint64_t>(cell.length, 1));
          if (OB_ISNULL(copy)) {
            ret = OB_ALLOCATE_MEMORY_FAILED;
          } else {
            MEMCPY(copy, bytes, cell.length);
            bytes = static_cast<const uint8_t *>(copy);
          }
        }
        if (OB_SUCC(ret)) {
          ret = load_data_to_datum(obj_type, reinterpret_cast<const char *>(bytes),
                                  cell.length, decoded_integer_mask, datum);
        }
      }
      break;
    }
    case micro_block::CellKind::Borrowed:
      if (cell.offset > static_cast<uint64_t>(block_size)
          || cell.length > static_cast<uint64_t>(block_size) - cell.offset) {
        ret = OB_INVALID_DATA;
      } else {
        ret = load_data_to_datum(
            obj_type, block_data + cell.offset, cell.length, borrowed_integer_mask, datum);
      }
      break;
    default:
      ret = OB_INVALID_DATA;
  }
  return ret;
}

namespace
{
struct EncodedRowkeyComparison
{
  static int32_t compare(
      void *context,
      rust::Slice<const micro_block::CellDesc> cells,
      rust::Slice<const uint8_t> decoded,
      int32_t &ordering) noexcept
  {
    auto &self = *static_cast<EncodedRowkeyComparison *>(context);
    if (cells.size() != self.key_.get_datum_cnt()) {
      return OB_INVALID_DATA;
    }
    int ret = OB_SUCCESS;
    for (size_t i = 0; OB_SUCC(ret) && 0 == ordering && i < cells.size(); ++i) {
      if (cells[i].obj_type >= ObMaxType) {
        return OB_INVALID_DATA;
      }
      const auto obj_type = static_cast<ObObjType>(cells[i].obj_type);
      const int64_t integer_mask = ObIntTC == ob_obj_type_class(obj_type)
          ? ~INTEGER_MASK_TABLE[get_type_size_map()[obj_type]] : 0;
      ObStorageDatum datum;
      datum.reuse();
      ret = materialize_rust_cell(
          cells[i], decoded, self.block_, self.block_size_, obj_type, integer_mask,
          self.point_get_ ? 0 : integer_mask,
          self.point_get_ ? RustNopMode::AS_EXTENDED : RustNopMode::AS_NULL, nullptr, datum);
      if (OB_SUCC(ret)) {
        const auto &cmp = self.datum_utils_.get_cmp_funcs().at(i);
        if (self.point_get_) {
          ret = cmp.compare(self.key_.datums_[i], datum, ordering);
        } else {
          int32_t stored_ordering = 0;
          ret = cmp.compare(datum, self.key_.datums_[i], stored_ordering);
          ordering = (stored_ordering < 0) - (stored_ordering > 0);
        }
      }
    }
    return ret;
  }

  const char *block_;
  int64_t block_size_;
  const ObDatumRowkey &key_;
  const ObStorageDatumUtils &datum_utils_;
  bool point_get_;
};

int pax_reader_code_to_ret(const micro_block::Code code)
{
  switch (code) {
    case micro_block::Code::Ok:
      return OB_SUCCESS;
    case micro_block::Code::Unsupported:
      return OB_NOT_SUPPORTED;
    case micro_block::Code::InvalidArgument:
      return OB_INVALID_ARGUMENT;
    case micro_block::Code::InvalidData:
      return OB_INVALID_DATA;
    case micro_block::Code::ChecksumMismatch:
      return OB_CHECKSUM_ERROR;
    case micro_block::Code::OutputTooSmall:
      return OB_BUF_NOT_ENOUGH;
    case micro_block::Code::SizeOverflow:
      return OB_SIZE_OVERFLOW;
    default:
      return OB_ERR_UNEXPECTED;
  }
}

int search_encoded_rowkey(
    const micro_block::Reader &reader,
    const char *block,
    int64_t block_size,
    const ObDatumRowkey &key,
    const ObStorageDatumUtils &datum_utils,
    bool point_get,
    bool lower_bound,
    int64_t begin_idx,
    int64_t end_idx,
    int64_t &row_idx,
    bool &equal)
{
  row_idx = ObIMicroBlockReaderInfo::INVALID_ROW_INDEX;
  equal = false;
  if (OB_UNLIKELY(!key.is_valid() || !datum_utils.is_valid()
                  || key.get_datum_cnt() > datum_utils.get_rowkey_count()
                  || begin_idx < 0 || begin_idx > end_idx || end_idx > UINT32_MAX)) {
    return OB_INVALID_ARGUMENT;
  }
  EncodedRowkeyComparison context{block, block_size, key, datum_utils, point_get};
  const micro_block::RowkeyComparator comparator(&context, EncodedRowkeyComparison::compare);
  const auto result = micro_block::locate_rowkey(&reader,
      {{reinterpret_cast<const uint8_t *>(block), static_cast<size_t>(block_size)}, {}, micro_block::ReaderFormat::Pax},
      key.get_datum_cnt(), lower_bound ? micro_block::RowkeySearch::LowerBound : micro_block::RowkeySearch::UpperBound,
      begin_idx, end_idx, comparator, nullptr);
  if (OB_SUCCESS != result.compare_error) {
    return result.compare_error;
  }
  const int ret = pax_reader_code_to_ret(result.code);
  if (OB_SUCCESS == ret) {
    row_idx = result.row;
    equal = result.equal;
  }
  return ret;
}
} // namespace

void micro_block::ReaderDeleter::operator()(Reader *reader) const
{
  rust::Box<micro_block::Reader>::from_raw(reader);
}

ObEncodeBlockGetReader::ObEncodeBlockGetReader()
  : request_cnt_(0),
    column_count_(0),
    block_data_(NULL), block_size_(0),
    decoder_allocator_(ObMemAttr(common::ObModIds::OB_DECODER_CTX), OB_MALLOC_NORMAL_BLOCK_SIZE),
    store_id_array_(NULL), default_store_ids_()
{}

void ObEncodeBlockGetReader::reuse()
{
  ObIMicroBlockReaderInfo::reset();
  column_count_ = 0;
  request_cnt_ = 0;
  block_data_ = nullptr;
  block_size_ = 0;
  store_id_array_ = nullptr;
  decoder_allocator_.reuse();
}

int ObEncodeBlockGetReader::prepare(const int64_t column_cnt)
{
  int ret = OB_SUCCESS;
  if (column_cnt > DEFAULT_DECODER_CNT) {
    const int64_t store_ids_size = sizeof(store_id_array_[0]) * column_cnt;
    char *buf = nullptr;
    if (nullptr
        == (buf = reinterpret_cast<char*>(decoder_allocator_.alloc(
          store_ids_size)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else {
      store_id_array_ = reinterpret_cast<int32_t *>(buf);
    }
  } else {
    store_id_array_ = &default_store_ids_[0];
  }
  return ret;
}

int ObEncodeBlockGetReader::do_init(
    const ObMicroBlockData &block_data,
    const int64_t request_cnt)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!block_data.is_valid() || request_cnt <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const rust::Slice<const uint8_t> block(
        reinterpret_cast<const uint8_t *>(block_data.get_buf()), block_data.get_buf_size());
    const auto *layout = block_data.get_pax_layout();
    const auto proof = nullptr == layout ? rust::Slice<const uint32_t>()
        : rust::Slice<const uint32_t>(layout->data(), layout->size());
    if (!pax_reader_) {
      pax_reader_.reset(micro_block::new_reader().into_raw());
    }
    const auto result = micro_block::bind_reader(pax_reader_.get(),
        {block, proof, micro_block::ReaderFormat::Pax}, {micro_block::ProjectionKind::Bound, {}});
    if (OB_FAIL(pax_reader_code_to_ret(result.code))) {
    } else {
      column_count_ = result.column_count;
      row_count_ = result.row_count;
      original_data_length_ = result.original_length;
      request_cnt_ = request_cnt;
      block_data_ = block_data.get_buf();
      block_size_ = block_data.get_buf_size();
    }
  }
  if (OB_FAIL(ret)) {
    column_count_ = 0;
    request_cnt_ = 0;
    block_data_ = nullptr;
    block_size_ = 0;
    pax_reader_.reset();
    store_id_array_ = NULL;
    decoder_allocator_.reset();
  }
  return ret;
}


int ObEncodeBlockGetReader::init_by_read_info(
    const ObMicroBlockData &block_data,
    const ObITableReadInfo &read_info)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!block_data.is_valid() ||
                  !read_info.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const int64_t request_cnt = read_info.get_request_count();
    if (OB_FAIL(do_init(block_data, request_cnt))) {
    } else if (OB_FAIL(prepare(request_cnt))) {
    } else if (typeid(ObRowkeyReadInfo) == typeid(read_info)) {
      for (int64_t idx = 0; idx < request_cnt; ++idx) {
        store_id_array_[idx] = idx < column_count_ ? static_cast<int32_t>(idx) : -1;
      }
    } else {
      const ObColumnIndexArray &cols_index = read_info.get_columns_index();
      for (int64_t idx = 0; idx < request_cnt; ++idx) {
        const int64_t store_idx = cols_index.at(idx);
        store_id_array_[idx] = store_idx >= 0 && store_idx < column_count_
            ? static_cast<int32_t>(store_idx) : -1;
      }
    }
  }
  return ret;
}

int ObEncodeBlockGetReader::get_row(
    const ObMicroBlockData &block_data,
    const ObDatumRowkey &rowkey,
    const ObITableReadInfo &read_info,
    ObDatumRow &row)
{
  int ret = OB_SUCCESS;
  bool found = false;
  int64_t row_id = -1;

  reuse();
  if (OB_FAIL(init_by_read_info(block_data, read_info))) {
  } else if (OB_FAIL(locate_row(rowkey, read_info, row_id, found))) {
  } else {
    row.row_flag_.reset();
    row.mvcc_row_flag_.reset();
    if (found) {
      if (OB_FAIL(get_all_columns(row_id, row))) {
      } else {
        row.count_ = request_cnt_;
        row.row_flag_.set_flag(ObDmlFlag::DF_INSERT);
      }
    } else {
      // not found
      row.row_flag_.set_flag(ObDmlFlag::DF_NOT_EXIST);
      ret = OB_BEYOND_THE_RANGE;
    }
  }
  return ret;
}

int ObEncodeBlockGetReader::get_all_columns(
    const int64_t row_id,
    ObDatumRow &row)
{
  if (OB_UNLIKELY(row.get_capacity() < request_cnt_)) {
    return OB_BUF_NOT_ENOUGH;
  }
  if (row_id < 0 || row_id >= row_count_) {
    return OB_INVALID_ARGUMENT;
  }
  const rust::Slice<const uint8_t> block(
      reinterpret_cast<const uint8_t *>(block_data_), static_cast<std::size_t>(block_size_));
  const rust::Slice<const int32_t> projection(store_id_array_, request_cnt_);
  int ret = OB_SUCCESS;
  const auto result = micro_block::read_row(pax_reader_.get(), {block, {}, micro_block::ReaderFormat::Pax}, row_id,
      {micro_block::ProjectionKind::Explicit, projection}, {});
  if (OB_FAIL(pax_reader_code_to_ret(result.code))) {
    return ret;
  }
  std::size_t cell_idx = 0;
  for (int64_t i = 0; OB_SUCC(ret) && i < request_cnt_; ++i) {
    auto &datum = row.storage_datums_[i];
    if (store_id_array_[i] < 0) {
      datum.set_nop();
    } else if (cell_idx >= result.cells.size() || result.cells[cell_idx].obj_type >= ObMaxType) {
      ret = OB_INVALID_DATA;
    } else {
      const auto &cell = result.cells[cell_idx++];
      const auto obj_type = static_cast<ObObjType>(cell.obj_type);
      const int64_t integer_mask = ObIntTC == ob_obj_type_class(obj_type)
          ? ~INTEGER_MASK_TABLE[get_type_size_map()[obj_type]] : 0;
      datum.reuse();
      if (micro_block::CellKind::Nop == cell.kind) {
        datum.set_nop();
      } else {
        ret = materialize_rust_cell(cell, result.data, block_data_, block_size_, obj_type,
                                   integer_mask, 0, RustNopMode::AS_NULL, &decoder_allocator_, datum);
      }
    }
  }
  if (OB_SUCC(ret) && cell_idx != result.cells.size()) {
    ret = OB_INVALID_DATA;
  }
  return ret;
}

int ObEncodeBlockGetReader::locate_row(
    const ObDatumRowkey &rowkey,
    const ObITableReadInfo &read_info,
    int64_t &row_id,
    bool &found)
{
  found = false;
  if (OB_ISNULL(block_data_)) {
    return OB_NOT_INIT;
  }
  return search_encoded_rowkey(
      *pax_reader_, block_data_, block_size_, rowkey, read_info.get_datum_utils(),
      true, true, 0, row_count_, row_id, found);
}

int ObEncodeBlockGetReader::exist_row(
    const ObMicroBlockData &block_data,
    const ObDatumRowkey &rowkey,
    const ObITableReadInfo &read_info,
    bool &exist,
    bool &found)
{
  int ret = OB_SUCCESS;
  found = false;
  exist = false;
  int64_t row_id = -1;
  const int64_t rowkey_cnt = rowkey.get_datum_cnt();

  reuse();
  if (OB_UNLIKELY(!read_info.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(do_init(block_data, rowkey_cnt))) {
  } else if (OB_FAIL(locate_row(rowkey, read_info, row_id, found))) {
  } else if (found) {
    exist = true;
  }
  return ret;
}

int ObEncodeBlockGetReader::get_row(
    const ObMicroBlockData &block_data,
    const ObITableReadInfo &read_info,
    const uint32_t row_idx,
    ObDatumRow &row)
{
  int ret = OB_SUCCESS;

  reuse();
  if (OB_FAIL(init_by_read_info(block_data, read_info))) {
  } else {
    row.row_flag_.reset();
    row.mvcc_row_flag_.reset();
    if (OB_FAIL(get_all_columns(row_idx, row))) {
    } else {
      row.count_ = request_cnt_;
      row.row_flag_.set_flag(ObDmlFlag::DF_INSERT);
    }
  }
  return ret;
}

int ObEncodeBlockGetReader::get_row_id(
    const ObMicroBlockData &block_data,
    const ObDatumRowkey &rowkey,
    const ObITableReadInfo &read_info,
    int64_t &row_id)
{
  int ret = OB_SUCCESS;
  bool found = false;

  reuse();
  if (OB_UNLIKELY(!read_info.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(do_init(block_data, rowkey.get_datum_cnt()))) {
  } else if (OB_FAIL(locate_row(rowkey, read_info, row_id, found))) {
  } else if (!found) {
    ret = OB_BEYOND_THE_RANGE;
  }
  return ret;
}

////////////////////////// ObMicroBlockDecoderV2 ////////////////////////////////

ObMicroBlockDecoder::ObMicroBlockDecoder()
  : column_count_(0),
    rowkey_column_count_(0),
    has_lob_out_row_(false),
    request_cnt_(0),
    block_data_(nullptr),
    block_size_(0),
    pax_reader_(),
    columns_(nullptr),
    decoder_allocator_(ObModIds::OB_DECODER_CTX),
    buf_allocator_(ObMemAttr("OB_MICB_DECODER"), OB_MALLOC_NORMAL_BLOCK_SIZE),
    column_buf_(nullptr),
    column_buf_size_(0)
{
  reader_type_ = Decoder;
}

ObMicroBlockDecoder::~ObMicroBlockDecoder()
{
  reset();
}

void ObMicroBlockDecoder::inner_reset()
{
  column_count_ = 0;
  rowkey_column_count_ = 0;
  has_lob_out_row_ = false;
  block_data_ = nullptr;
  block_size_ = 0;
  ObIMicroBlockReader::reset();
  decoder_allocator_.reuse();
  columns_ = nullptr;
}

void ObMicroBlockDecoder::reset()
{
  inner_reset();
  pax_reader_.reset();
  request_cnt_ = 0;
  buf_allocator_.reset();
  decoder_allocator_.reset();
  column_buf_ = nullptr;
  column_buf_size_ = 0;
}

int ObMicroBlockDecoder::init_columns()
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(nullptr == block_data_
      || (nullptr != read_info_ && !read_info_->is_valid()))) {
    ret = OB_INNER_STAT_ERROR;
  } else {
    const int64_t size = request_cnt_ * sizeof(ColumnReadInfo);
    if (size > column_buf_size_) {
      buf_allocator_.reuse();
      column_buf_ = nullptr;
      column_buf_size_ = 0;
      if (OB_ISNULL(column_buf_ = static_cast<char *>(buf_allocator_.alloc(size)))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else {
        column_buf_size_ = size;
      }
    }
    columns_ = reinterpret_cast<ColumnReadInfo *>(column_buf_);
  }
  if (OB_FAIL(ret)) {
  } else if (nullptr == read_info_ || typeid(ObRowkeyReadInfo) == typeid(*read_info_)) {
    if (OB_UNLIKELY((column_count_ < request_cnt_ && nullptr == read_info_)
        || column_count_ > request_cnt_)) {
      ret = OB_ERR_UNEXPECTED;
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < request_cnt_; ++i) {
      columns_[i].store_idx_ = i < column_count_ ? i : -1;
      columns_[i].col_param_ = nullptr;
    }
  } else {
    const ObColumnIndexArray &cols_index = read_info_->get_columns_index();
    const ObColumnParamIArray *cols_param = read_info_->get_columns();
    const bool has_params = nullptr != cols_param && cols_param->count() > 0;
    for (int64_t i = 0; i < request_cnt_; ++i) {
      const int64_t store_idx = cols_index.at(i);
      columns_[i].store_idx_ = -1;
      columns_[i].col_param_ = nullptr;
      if (store_idx < 0) {
      } else if (store_idx >= column_count_) {
        columns_[i].col_param_ = has_params ? cols_param->at(i) : nullptr;
      } else {
        columns_[i].store_idx_ = store_idx;
      }
    }
  }
  return ret;
}


int ObMicroBlockDecoder::init(
    const ObMicroBlockData &block_data,
    const ObITableReadInfo &read_info)
{
  int ret = OB_SUCCESS;
  // can be init twice
  if (OB_UNLIKELY(block_data.get_buf_size() <= 0 || !read_info.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    if (is_inited_) {
      inner_reset();
    }
    read_info_ = &read_info;
    datum_utils_ = &(read_info_->get_datum_utils());
    request_cnt_ = read_info.get_request_count();
    if (OB_FAIL(do_init(block_data))) {
    }
  }
  return ret;
}

int ObMicroBlockDecoder::init(
    const ObMicroBlockData &block_data,
    const ObStorageDatumUtils *datum_utils)
{
  int ret = OB_SUCCESS;
  // can be init twice
  if (OB_UNLIKELY(block_data.get_buf_size() <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    if (is_inited_) {
      inner_reset();
    }
    read_info_ = nullptr;
    datum_utils_ = datum_utils;
    if (OB_FAIL(do_init(block_data))) {
    }
  }
  return ret;
}


int ObMicroBlockDecoder::do_init(const ObMicroBlockData &block_data)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!block_data.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const rust::Slice<const uint8_t> block(
        reinterpret_cast<const uint8_t *>(block_data.get_buf()), block_data.get_buf_size());
    const auto *layout = block_data.get_pax_layout();
    const auto proof = nullptr == layout ? rust::Slice<const uint32_t>()
        : rust::Slice<const uint32_t>(layout->data(), layout->size());
    if (!pax_reader_) {
      pax_reader_.reset(micro_block::new_reader().into_raw());
    }
    ObSEArray<int32_t, 16> row_columns;
    const bool all_columns = nullptr == read_info_ || typeid(ObRowkeyReadInfo) == typeid(*read_info_);
    if (!all_columns) {
      const auto &indexes = read_info_->get_columns_index();
      for (int64_t i = 0; OB_SUCC(ret) && i < read_info_->get_request_count(); ++i) {
        ret = row_columns.push_back(static_cast<int32_t>(indexes.at(i)));
      }
    }
    if (OB_SUCC(ret)) {
      const rust::Slice<const int32_t> columns(row_columns.get_data(), row_columns.count());
      const auto result = micro_block::bind_reader(pax_reader_.get(), {block, proof, micro_block::ReaderFormat::Pax},
          {all_columns ? micro_block::ProjectionKind::All : micro_block::ProjectionKind::Explicit, columns});
      if (OB_FAIL(pax_reader_code_to_ret(result.code))) {
      } else {
        column_count_ = result.column_count;
        rowkey_column_count_ = result.rowkey_column_count;
        has_lob_out_row_ = result.has_lob_out_row;
        request_cnt_ = nullptr == read_info_ ? column_count_ : read_info_->get_request_count();
        row_count_ = result.row_count;
        original_data_length_ = result.original_length;
        block_data_ = block_data.get_buf();
        block_size_ = block_data.get_buf_size();
        if (OB_SUCC(ret = init_columns())) {
          is_inited_ = true;
        }
      }
    }
  }
  if (OB_FAIL(ret)) {
    reset();
  }
  return ret;
}

int ObMicroBlockDecoder::get_row(const int64_t index, ObDatumRow &row)
{
  int ret = OB_SUCCESS;
  decoder_allocator_.reuse();
  if (OB_FAIL(get_row_impl(index, row))) {
  }
  return ret;
}

OB_INLINE int ObMicroBlockDecoder::get_row_impl(int64_t index, ObDatumRow &row)
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(index < 0 || index >= row_count_ || !row.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (row.get_capacity() < request_cnt_) {
    ret = OB_BUF_NOT_ENOUGH;
  } else {
    const rust::Slice<const uint8_t> block(
        reinterpret_cast<const uint8_t *>(block_data_), static_cast<std::size_t>(block_size_));
    const auto result = micro_block::read_row(pax_reader_.get(), {block, {}, micro_block::ReaderFormat::Pax}, index,
        {micro_block::ProjectionKind::Bound, {}}, {});
    if (OB_FAIL(pax_reader_code_to_ret(result.code))) {
    } else {
      auto &allocator = decoder_allocator_.get_inner_allocator();
      std::size_t cell_idx = 0;
      for (int64_t i = 0; OB_SUCC(ret) && i < request_cnt_; ++i) {
        auto &datum = row.storage_datums_[i];
        datum.reuse();
        const ColumnReadInfo &column = columns_[i];
        if (column.store_idx_ < 0) {
          if (nullptr != column.col_param_) {
            ret = ObNewColumnCommonDecoder().decode(column.col_param_, &allocator, datum);
          } else {
            datum.set_ext();
            const_cast<ObObj *>(datum.extend_obj_)->set_ext(ObActionFlag::OP_NOP);
          }
        } else if (cell_idx >= result.cells.size() || result.cells[cell_idx].obj_type >= ObMaxType) {
          ret = OB_INVALID_DATA;
        } else {
          const auto &cell = result.cells[cell_idx++];
          const auto obj_type = static_cast<ObObjType>(cell.obj_type);
          const int64_t integer_mask = ObIntTC == ob_obj_type_class(obj_type)
              ? ~INTEGER_MASK_TABLE[get_type_size_map()[obj_type]] : 0;
          ret = materialize_rust_cell(
              cell, result.data, block_data_, block_size_, obj_type, integer_mask, integer_mask,
              RustNopMode::AS_EXTENDED, &allocator, datum);
        }
      }
      if (OB_SUCC(ret) && cell_idx != result.cells.size()) {
        ret = OB_INVALID_DATA;
      }
    }
    if (OB_SUCC(ret)) {
      row.row_flag_.reset();
      row.row_flag_.set_flag(ObDmlFlag::DF_INSERT);
      row.count_ = request_cnt_;
      row.mvcc_row_flag_.reset();
      row.fast_filter_skipped_ = false;
    }
  }
  return ret;
}

int ObMicroBlockDecoder::compare_rowkey(const ObDatumRowkey &rowkey, const int64_t index, int32_t &compare_result)
{
  int ret = OB_SUCCESS;
  compare_result = 0;
  if (OB_UNLIKELY(index < 0 || index >= row_count_ || nullptr == datum_utils_)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const ObStorageDatumUtils &datum_utils = *datum_utils_;
    const int64_t compare_column_count = rowkey.get_datum_cnt();
    if (OB_UNLIKELY(datum_utils.get_rowkey_count() < compare_column_count)) {
      ret = OB_ERR_UNEXPECTED;
      STORAGE_LOG(WARN, "Unexpected datum utils to compare rowkey", K(ret), K(compare_column_count), K(datum_utils));
    } else {
      ObSEArray<int32_t, 16> cols;
      ObSEArray<ObStorageDatum, 16> store_datums;
      ObSEArray<ObSqlDatumInfo, 16> datum_infos;
      const int32_t row_id = static_cast<int32_t>(index);
      if (OB_FAIL(store_datums.prepare_allocate(compare_column_count))) {
      }
      for (int64_t i = 0; OB_SUCC(ret) && i < compare_column_count; ++i) {
        if (OB_FAIL(cols.push_back(static_cast<int32_t>(i)))) {
        } else {
          ret = datum_infos.push_back(ObSqlDatumInfo(&store_datums.at(i), nullptr));
        }
      }
      if (OB_FAIL(ret)) {
      } else {
        ret = try_get_rows_rust(cols, &row_id, 1, datum_infos, 0);
      }
      for (int64_t i = 0; OB_SUCC(ret) && i < compare_column_count && 0 == compare_result; ++i) {
        if (OB_FAIL(datum_utils.get_cmp_funcs().at(i).compare(
                store_datums.at(i), rowkey.datums_[i], compare_result))) {
        }
      }
    }
  }
  return ret;
}

int ObMicroBlockDecoder::find_bound(
    const ObDatumRowkey &key,
    const bool lower_bound,
    const int64_t begin_idx,
    int64_t &row_idx,
    bool &equal)
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(begin_idx >= row_count_ || nullptr == datum_utils_)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ret = find_bound(key, lower_bound, begin_idx, row_count_, row_idx, equal);
  }
  return ret;
}

int ObMicroBlockDecoder::find_bound(
    const ObDatumRowkey &key,
    const bool lower_bound,
    const int64_t begin_idx,
    const int64_t end_idx,
    int64_t &row_idx,
    bool &equal)
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(nullptr == datum_utils_)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ret = search_encoded_rowkey(
        *pax_reader_, block_data_, block_size_, key, *datum_utils_,
        false, lower_bound, begin_idx, end_idx, row_idx, equal);
  }
  return ret;
}

int ObMicroBlockDecoder::find_bound(
    const ObDatumRange &range,
    const int64_t begin_idx,
    int64_t &row_idx,
    bool &equal,
    int64_t &end_key_begin_idx,
    int64_t &end_key_end_idx)
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(nullptr == datum_utils_ || !range.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(search_encoded_rowkey(
          *pax_reader_, block_data_, block_size_, range.get_start_key(), *datum_utils_,
          false, true, begin_idx, row_count_, row_idx, equal))) {
  } else {
    end_key_begin_idx = row_idx;
    end_key_end_idx = row_count_;
  }
  return ret;
}

int ObMicroBlockDecoder::get_row_metadata(
    const int64_t row_idx,
    MicroBlockRowMeta &row_meta)
{
  UNUSEDx(row_idx);
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else {
    row_meta = MicroBlockRowMeta{};
    row_meta.row_flag_.set_flag(ObDmlFlag::DF_INSERT);
  }
  return ret;
}

int ObMicroBlockDecoder::get_row_count(int64_t &row_count)
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else {
    row_count = row_count_;
  }
  return ret;
}

int ObMicroBlockDecoder::get_multi_version_info(
    const int64_t row_idx,
    const int64_t schema_rowkey_cnt,
    MicroBlockRowMeta &row_meta,
    int64_t &trans_version,
    int64_t &sql_sequence)
{
  UNUSEDx(row_idx, schema_rowkey_cnt, row_meta, trans_version, sql_sequence);
  return OB_NOT_SUPPORTED;
}

int ObMicroBlockDecoder::filter_truncate_evaluator(
    storage::ObTruncateFilterEvaluator &evaluator,
    const int64_t start,
    const int64_t count,
    const common::ObBitmap *candidate_rows,
    common::ObBitmap &result_bitmap)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(start < 0 || count <= 0 || start + count > row_count_ ||
                  !evaluator.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_UNLIKELY(nullptr == block_data_ || nullptr == columns_)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    const int64_t column_count = evaluator.referenced_column_count();
    ObArenaAllocator &allocator = decoder_allocator_.get_inner_allocator();
    int32_t *row_ids = nullptr;
    int32_t *result_offsets = nullptr;
    ObDatum *column_datums = nullptr;
    char *datum_payloads = nullptr;
    ObStorageDatum *projected_row = nullptr;
    decoder_allocator_.reuse();
    if (OB_UNLIKELY(column_count <= 0) ||
        OB_ISNULL(row_ids = static_cast<int32_t *>(allocator.alloc(sizeof(int32_t) * count))) ||
        OB_ISNULL(result_offsets = static_cast<int32_t *>(allocator.alloc(sizeof(int32_t) * count))) ||
        OB_ISNULL(column_datums = static_cast<ObDatum *>(
            allocator.alloc(sizeof(ObDatum) * column_count * count))) ||
        OB_ISNULL(datum_payloads = static_cast<char *>(
            allocator.alloc(OBJ_DATUM_DECIMALINT_MAX_RES_SIZE * column_count * count))) ||
        OB_ISNULL(projected_row = static_cast<ObStorageDatum *>(
            allocator.alloc(sizeof(ObStorageDatum) * column_count)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else {
      for (int64_t i = 0; i < column_count * count; ++i) {
        new (column_datums + i) ObDatum();
        column_datums[i].ptr_ = datum_payloads + i * OBJ_DATUM_DECIMALINT_MAX_RES_SIZE;
        column_datums[i].pack_ = 0;
      }
      for (int64_t i = 0; i < column_count; ++i) {
        new (projected_row + i) ObStorageDatum();
      }
    }

    int64_t active_count = 0;
    for (int64_t offset = 0; OB_SUCC(ret) && offset < count; ++offset) {
      if (nullptr != candidate_rows && !candidate_rows->test(offset)) {
      } else {
        row_ids[active_count] = static_cast<int32_t>(start + offset);
        result_offsets[active_count] = static_cast<int32_t>(offset);
        ++active_count;
      }
    }
    for (int64_t column = 0; OB_SUCC(ret) && column < column_count && active_count > 0; ++column) {
      const int64_t column_index = evaluator.referenced_column(column);
      ObDatum *datums = column_datums + column * count;
      if (OB_UNLIKELY(column_index < 0 || column_index >= column_count_)) {
        ret = OB_INDEX_OUT_OF_RANGE;
      } else if (OB_FAIL(get_col_datums(
                     column_index, row_ids, active_count, datums))) {
      }
    }
    for (int64_t row = 0; OB_SUCC(ret) && row < active_count; ++row) {
      for (int64_t column = 0; column < column_count; ++column) {
        projected_row[column].reuse();
        projected_row[column].shallow_copy_from_datum(column_datums[column * count + row]);
      }
      if (OB_SUCC(ret)) {
        bool filtered = false;
        if (OB_FAIL(evaluator.filter_projected(projected_row, column_count, filtered))) {
        } else if (!filtered) {
          if (OB_FAIL(result_bitmap.set(result_offsets[row]))) {
          }
        }
      }
    }
    LOG_TRACE("[TRUNCATE INFO] encoded micro block truncate filter", K(ret), K(start), K(count),
              K(result_bitmap.popcnt()), K(result_bitmap), K_(row_count), K_(column_count));
  }
  return ret;
}

int ObMicroBlockDecoder::get_rows(
    const common::ObIArray<int32_t> &cols,
    const common::ObIArray<const share::schema::ObColumnParam *> &col_params,
    const bool is_padding_mode,
    const int32_t *row_ids,
    const int64_t row_cap,
    common::ObIArray<ObSqlDatumInfo> &datum_infos,
    const int64_t datum_offset)
{
  int ret = OB_SUCCESS;
  decoder_allocator_.reuse();
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(nullptr == row_ids || cols.count() != datum_infos.count())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ret = try_get_rows_rust(cols, row_ids, row_cap, datum_infos, datum_offset,
                            false, true);
    for (int64_t i = 0; OB_SUCC(ret) && i < cols.count(); i++) {
      common::ObDatum *col_datums = datum_infos.at(i).datum_ptr_ + datum_offset;
      if (nullptr != col_params.at(i) && need_padding(is_padding_mode, col_params.at(i)->get_meta_type())) {
        // need padding
        if (OB_FAIL(storage::pad_on_datums(
                    col_params.at(i)->get_accuracy(),
                    col_params.at(i)->get_meta_type().get_collation_type(),
                    decoder_allocator_.get_inner_allocator(),
                    row_cap,
                    col_datums))) {
        }
      }
    }
  }
  return ret;
}

int ObMicroBlockDecoder::try_get_rows_rust(
    const common::ObIArray<int32_t> &cols,
    const int32_t *row_ids,
    const int64_t row_cap,
    common::ObIArray<ObSqlDatumInfo> &datum_infos,
    const int64_t datum_offset,
    const bool preserve_nop,
    const bool reverse_trans_version)
{
  int ret = OB_SUCCESS;
  if (row_cap < 0 || row_cap > UINT32_MAX || block_size_ <= 0 || nullptr == block_data_) {
    return OB_INVALID_ARGUMENT;
  }
  if (0 == cols.count()) {
    return OB_SUCCESS;
  }
  std::vector<uint32_t> rust_rows;
  std::vector<uint32_t> rust_columns;
  std::vector<uint32_t> rust_result_columns(cols.count(), UINT32_MAX);
  rust_rows.reserve(row_cap);
  rust_columns.reserve(cols.count());
  for (int64_t i = 0; i < row_cap; ++i) {
    if (row_ids[i] < 0 || row_ids[i] >= row_count_) {
      return OB_INVALID_ARGUMENT;
    }
    rust_rows.push_back(static_cast<uint32_t>(row_ids[i]));
  }
  for (int64_t i = 0; i < cols.count(); ++i) {
    const int32_t col_id = cols.at(i);
    if (col_id < 0 || col_id >= request_cnt_) {
      return OB_INVALID_ARGUMENT;
    }
    const int64_t store_idx = columns_[col_id].store_idx_;
    if (store_idx < 0) {
      continue;
    }
    rust_result_columns[i] = rust_columns.size();
    rust_columns.push_back(static_cast<uint32_t>(store_idx));
  }
  if (!rust_columns.empty()) {
    const rust::Slice<const uint8_t> block(
        reinterpret_cast<const uint8_t *>(block_data_), static_cast<std::size_t>(block_size_));
    const rust::Slice<const uint32_t> rows(rust_rows.data(), rust_rows.size());
    const rust::Slice<const uint32_t> columns(rust_columns.data(), rust_columns.size());
    micro_block::BatchResult result = micro_block::read_batch(
        pax_reader_.get(), {block, {}, micro_block::ReaderFormat::Pax}, rows, columns);
    if (OB_FAIL(pax_reader_code_to_ret(result.code))) {
      return ret;
    }
    if (result.cells.size() != rust_rows.size() * rust_columns.size()) {
      return OB_INVALID_DATA;
    }
    for (int64_t col_idx = 0; OB_SUCC(ret) && col_idx < cols.count(); ++col_idx) {
      if (UINT32_MAX == rust_result_columns[col_idx]) {
        continue;
      }
      common::ObDatum *datums = datum_infos.at(col_idx).datum_ptr_ + datum_offset;
      for (int64_t row_idx = 0; OB_SUCC(ret) && row_idx < row_cap; ++row_idx) {
        const micro_block::CellDesc &cell =
            result.cells[row_idx * rust_columns.size() + rust_result_columns[col_idx]];
        if (cell.obj_type >= ObMaxType) {
          return OB_INVALID_DATA;
        }
        const auto obj_type = static_cast<ObObjType>(cell.obj_type);
        const int64_t integer_mask = ObIntTC == ob_obj_type_class(obj_type)
            ? ~INTEGER_MASK_TABLE[get_type_size_map()[obj_type]] : 0;
        common::ObDatum &datum = datums[row_idx];
        ret = materialize_rust_cell(
            cell, rust::Slice<const uint8_t>(result.data.data(), result.data.size()),
            block_data_, block_size_, obj_type, integer_mask, integer_mask,
            preserve_nop ? RustNopMode::AS_EXTENDED : RustNopMode::AS_NULL,
            &decoder_allocator_.get_inner_allocator(), datum);
      }
      if (OB_SUCC(ret) && reverse_trans_version && rowkey_column_count_ > 0 &&
          rust_columns[rust_result_columns[col_idx]] ==
              rowkey_column_count_ - ObMultiVersionRowkeyHelpper::get_extra_rowkey_col_cnt()) {
        ret = storage::reverse_trans_version_val(datums, row_cap);
      }
    }
  }
  for (int64_t col_idx = 0; OB_SUCC(ret) && col_idx < cols.count(); ++col_idx) {
    if (UINT32_MAX == rust_result_columns[col_idx]) {
      const ObColumnParam *new_col_param = columns_[cols.at(col_idx)].col_param_;
      common::ObDatum *datums = datum_infos.at(col_idx).datum_ptr_ + datum_offset;
      if (nullptr != new_col_param) {
        ObNewColumnCommonDecoder decoder;
        ret = decoder.batch_decode(
            new_col_param, &decoder_allocator_.get_inner_allocator(), row_cap, datums);
      } else {
        for (int64_t row_idx = 0; row_idx < row_cap; ++row_idx) {
          if (preserve_nop) {
            datums[row_idx].set_ext();
            const_cast<ObObj *>(datums[row_idx].extend_obj_)->set_ext(ObActionFlag::OP_NOP);
          } else {
            datums[row_idx].set_null();
          }
        }
      }
    }
  }
  return ret;
}

int ObMicroBlockDecoder::get_row_count(
    int32_t col_id,
    const int32_t *row_ids,
    const int64_t row_cap,
    const bool contains_null,
    const share::schema::ObColumnParam *col_param,
    int64_t &count)
{
  UNUSED(col_param);
  int ret = OB_SUCCESS;
  decoder_allocator_.reuse();
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(col_id < 0 || col_id >= request_cnt_ || row_cap < 0
             || (row_cap > 0 && nullptr == row_ids))) {
    ret = OB_INVALID_ARGUMENT;
  } else if (contains_null || 0 == row_cap) {
    count = row_cap;
  } else {
    const int64_t store_idx = columns_[col_id].store_idx_;
    std::vector<uint32_t> rust_rows;
    rust_rows.reserve(row_cap);
    for (int64_t i = 0; i < row_cap; ++i) {
      if (row_ids[i] < 0 || row_ids[i] >= row_count_) {
        return OB_INVALID_ARGUMENT;
      }
      rust_rows.push_back(static_cast<uint32_t>(row_ids[i]));
    }
    if (store_idx < 0) {
      const ObColumnParam *new_col_param = columns_[col_id].col_param_;
      if (nullptr != new_col_param) {
        int64_t null_count = 0;
        ObNewColumnCommonDecoder decoder;
        if (OB_FAIL(decoder.get_null_count(new_col_param, row_cap, null_count))) {
        } else {
          count = row_cap - null_count;
        }
      } else {
        count = 0;
      }
    } else {
      if (store_idx < 0 || store_idx >= column_count_) {
        return OB_INVALID_DATA;
      }
      const rust::Slice<const uint8_t> block(
          reinterpret_cast<const uint8_t *>(block_data_), static_cast<std::size_t>(block_size_));
      const rust::Slice<const uint32_t> rows(rust_rows.data(), rust_rows.size());
      const micro_block::CountResult result = micro_block::count_non_null(
          *pax_reader_, block, rows, static_cast<uint32_t>(store_idx));
      if (OB_FAIL(pax_reader_code_to_ret(result.code))) {
      } else {
        count = static_cast<int64_t>(result.count);
      }
    }
  }
  return ret;
}

int ObMicroBlockDecoder::get_aggregate_result(
    const ObTableIterParam &iter_param,
    const ObTableAccessContext &context,
    const int32_t col_offset,
    const share::schema::ObColumnParam &col_param,
    const int32_t *row_ids,
    const int64_t row_cap,
    storage::ObAggDatumBuf &agg_datum_buf,
    storage::ObAggCell &agg_cell)
{
  int ret = OB_SUCCESS;
  decoder_allocator_.reuse();
  ObDatum *datum_buf = agg_datum_buf.get_datums();
  if (OB_FAIL(get_col_datums(col_offset, row_ids, row_cap, datum_buf))) {
  } else if (agg_cell.need_padding() && OB_FAIL(storage::pad_on_datums(
                                          col_param.get_accuracy(),
                                          col_param.get_meta_type().get_collation_type(),
                                          decoder_allocator_.get_inner_allocator(),
                                          row_cap,
                                          datum_buf))) {
  } else if (col_param.get_meta_type().is_lob_storage() && has_lob_out_row_ &&
        OB_FAIL(fill_datums_lob_locator(iter_param, context, col_param, row_cap, datum_buf))) {
  } else if (OB_FAIL(agg_cell.eval_batch(datum_buf, row_cap))) {
  }
  return ret;
}

int ObMicroBlockDecoder::get_col_datums(
    int32_t col_id,
    const int32_t *row_ids,
    const int64_t row_cap,
    common::ObDatum *col_datums)
{
  int ret = OB_SUCCESS;
  ObSEArray<int32_t, 1> rust_cols;
  ObSEArray<ObSqlDatumInfo, 1> rust_infos;
  if (OB_FAIL(rust_cols.push_back(col_id))) {
  } else if (OB_FAIL(rust_infos.push_back(ObSqlDatumInfo(col_datums, nullptr)))) {
  } else {
    ret = try_get_rows_rust(rust_cols, row_ids, row_cap, rust_infos, 0, false, true);
  }
  return ret;
}

int ObMicroBlockDecoder::get_column_datum(
    const ObTableIterParam &iter_param,
    const ObTableAccessContext &context,
    const share::schema::ObColumnParam &col_param,
    const int32_t col_offset,
    const int64_t row_index,
    ObStorageDatum &datum)
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_UNLIKELY(col_offset < 0 || col_offset >= column_count_
             || row_index < 0 || row_index >= row_count_ || row_index > INT32_MAX)) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const int32_t row_id = static_cast<int32_t>(row_index);
    datum.reuse();
    if (OB_FAIL(get_col_datums(col_offset, &row_id, 1, &datum))) {
    } else if (col_param.get_meta_type().is_lob_storage() && !datum.is_null() && !datum.get_lob_data().in_row_) {
      if (OB_FAIL(context.lob_locator_helper_->fill_lob_locator_v2(datum, col_param, iter_param, context))) {
      }
    }
  }
  return ret;
}

} // namespace blocksstable
} // namespace oceanbase
