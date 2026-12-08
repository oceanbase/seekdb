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

#define USING_LOG_PREFIX STORAGE

#include "storage/ls/transaction_row_batch.h"
#include "rust/tablet_storage.h"

#include "data_plane/access/ob_table_read_info.h"
#include "data_plane/blocksstable/ob_datum_row.h"
#include "data_plane/ob_order_perserving_encoder.h"
#include "data_plane/transaction/ob_tx_control.h"
#include "lib/utility/serialization.h"
#include "share/ob_lob_access_utils.h"
#include "share/ob_server_struct.h"
#include "share/schema/ob_col_desc.h"
#include "storage/blocksstable/ob_datum_rowkey.h"
#include "storage/lob/ob_lob_manager.h"

#include <algorithm>
#include <bit>
#include <cmath>
#include <cstring>

namespace
{
enum class KeyEncoding
{
  UNSUPPORTED,
  SIGNED,
  UNSIGNED,
  DATE,
  YEAR,
  FLOAT,
  DOUBLE,
  DECIMAL_INT,
  NUMBER,
  BINARY,
  UTF8_BINARY,
  PAD_SPACE,
};

KeyEncoding key_encoding(const oceanbase::common::ObObjMeta &meta)
{
  using namespace oceanbase::common;
  const auto type = meta.get_type();
  if (ob_is_uint_tc(type) || ob_is_bit_tc(type) || ob_is_enum_or_set_type(type)) {
    return KeyEncoding::UNSIGNED;
  } else if (ob_is_integer_type(type) || type == ObTimestampType || type == ObTimeType
             || ob_is_datetime_or_mysql_datetime(type)) {
    return KeyEncoding::SIGNED;
  } else if (ob_is_date_or_mysql_date(type)) {
    return KeyEncoding::DATE;
  } else if (type == ObYearType) {
    return KeyEncoding::YEAR;
  } else if (ob_is_float_type(type)) {
    return KeyEncoding::FLOAT;
  } else if (ob_is_double_type(type)) {
    return KeyEncoding::DOUBLE;
  } else if (type == ObDecimalIntType) {
    return KeyEncoding::DECIMAL_INT;
  } else if (ob_is_number_tc(type)) {
    return KeyEncoding::NUMBER;
  } else if (type == ObVarcharType || type == ObCharType || ob_is_text_tc(type)) {
    switch (meta.get_collation_type()) {
      case CS_TYPE_BINARY: return KeyEncoding::BINARY;
      case CS_TYPE_UTF8MB4_BIN: return KeyEncoding::UTF8_BINARY;
      case CS_TYPE_UTF8MB4_GENERAL_CI:
      case CS_TYPE_UTF8MB4_UNICODE_CI: return KeyEncoding::PAD_SPACE;
      default: break;
    }
  }
  return KeyEncoding::UNSUPPORTED;
}
}

bool oceanbase::data_plane::supports_local_transaction_key_type(const common::ObObjMeta &meta)
{
  return key_encoding(meta) != KeyEncoding::UNSUPPORTED;
}

namespace oceanbase::storage
{
using namespace common;
using blocksstable::ObDatumRow;
using blocksstable::ObStorageDatum;
using share::schema::ObColDesc;

namespace
{
constexpr char KEY_DATUM_VALUE = 0x02;

namespace native_tx = transaction::transaction_rs;

constexpr int32_t COLUMN_ID_ROW = -1;
constexpr int32_t LOB_TAG = int32_t{1} << 30;
constexpr int32_t MAX_DATUM_LENGTH = (int32_t{1} << 29) - 1;

int append_binary_key(const ObString &value, ObSqlString &out)
{
  int ret = OB_SUCCESS;
  int64_t start = 0;
  for (int64_t i = 0; OB_SUCC(ret) && i < value.length(); ++i) {
    if (value[i] == '\0') {
      if (i > start && OB_FAIL(out.append(value.ptr() + start, i - start))) {
      } else if (OB_FAIL(out.append("\0\xff", 2))) {
      } else {
        start = i + 1;
      }
    }
  }
  if (OB_SUCC(ret) && value.length() > start) {
    ret = out.append(value.ptr() + start, value.length() - start);
  }
  if (OB_SUCC(ret)) {
    ret = out.append("\0\0", 2);
  }
  return ret;
}

int append_utf8mb4_bin_key(const ObString &value, ObSqlString &out)
{
  int ret = OB_SUCCESS;
  if (value.length() > OB_MAX_ROW_KEY_LENGTH) {
    ret = OB_SIZE_OVERFLOW;
  } else {
    const int64_t start = out.length();
    // The shared sort encoder requires room for expansion and its terminator.
    const int64_t capacity = 7 * value.length() + 20;
    int64_t len = 0;
    share::ObEncParam param;
    param.cs_type_ = CS_TYPE_UTF8MB4_BIN;
    param.is_memcmp_ = false;
    if (OB_FAIL(out.reserve(start + capacity))) {
    } else if (OB_FAIL(share::ObOrderPerservingEncoder::encode_from_string_varlen(
        value, reinterpret_cast<unsigned char *>(out.ptr() + start), capacity, len, param))) {
    } else {
      ret = out.set_length(start + len);
    }
  }
  return ret;
}

int append_pad_space_key(const ObString &value, ObCollationType collation, ObSqlString &out)
{
  int ret = OB_SUCCESS;
  if (value.length() > OB_MAX_ROW_KEY_LENGTH) {
    ret = OB_SIZE_OVERFLOW;
  } else {
    const int64_t start = out.length();
    // UCA may expand a single character into multiple weights. General CI
    // keeps its existing four-byte space runs and variable-width weights.
    const int64_t capacity = collation == CS_TYPE_UTF8MB4_UNICODE_CI
        ? 32 * value.length() + 1
        : 4 * value.length() + 2;
    if (OB_FAIL(out.reserve(start + capacity))) {
    } else {
      bool valid = false;
      const size_t len = ObCharset::sortkey_var_len(
          collation, value.empty() ? "" : value.ptr(), value.length(),
          out.ptr() + start, capacity, false /*space comparison*/, valid);
      if (len > static_cast<size_t>(capacity)) {
        ret = OB_INVALID_ARGUMENT;
      } else {
        // Match the storage range encoder: invalid Unicode has no sortkey
        // payload. A valid key already includes its field terminator.
        ret = out.set_length(start + (valid ? static_cast<int64_t>(len) : 0));
      }
    }
  }
  return ret;
}

template <typename T>
int512_t widen_decimal_key(const ObStorageDatum &datum)
{
  T value;
  if constexpr (wide::IsWideInteger<T>::value) {
    std::memcpy(value.items_, datum.ptr_, sizeof(value.items_));
  } else {
    std::memcpy(&value, datum.ptr_, sizeof(T));
  }
  return int512_t(value);
}

int append_decimal_int_key(const ObStorageDatum &datum, ObSqlString &out)
{
  // The column fixes the scale. Sign extension keeps the key identical even
  // when the producer uses a smaller integer width for the same value.
  int512_t value;
  switch (datum.len_) {
    case sizeof(int32_t): value = widen_decimal_key<int32_t>(datum); break;
    case sizeof(int64_t): value = widen_decimal_key<int64_t>(datum); break;
    case sizeof(int128_t): value = widen_decimal_key<int128_t>(datum); break;
    case sizeof(int256_t): value = widen_decimal_key<int256_t>(datum); break;
    case sizeof(int512_t): value = widen_decimal_key<int512_t>(datum); break;
    default: return OB_INVALID_ARGUMENT;
  }
  unsigned char bytes[sizeof(value)];
  int64_t len = 0;
  const int ret = share::ObOrderPerservingEncoder::encode_from_decint(
      reinterpret_cast<const ObDecimalInt *>(&value), sizeof(value), bytes, len);
  return ret == OB_SUCCESS ? out.append(reinterpret_cast<const char *>(bytes), len) : ret;
}

int append_number_key(const ObStorageDatum &datum, ObSqlString &out)
{
  using number::ObNumber;
  uint32_t storage[1 + ObNumber::MAX_STORE_LEN];
  if (datum.len_ < sizeof(uint32_t) || datum.len_ > sizeof(storage)) {
    return OB_INVALID_ARGUMENT;
  }
  std::memcpy(storage, datum.ptr_, datum.len_);
  const ObNumber number(storage[0], storage + 1);
  if (datum.len_ != sizeof(uint32_t) * (1 + number.d_.len_)) {
    return OB_INVALID_ARGUMENT;
  }
  unsigned char bytes[sizeof(storage) + 1 + sizeof(int32_t)];
  int64_t len = 0;
  const int ret = share::ObOrderPerservingEncoder::encode_from_number(number, bytes, sizeof(bytes), len);
  return ret == OB_SUCCESS ? out.append(reinterpret_cast<const char *>(bytes), len) : ret;
}

int append_key_datum(const ObStorageDatum &datum, const ObColDesc &column, ObSqlString &out)
{
  const ObObjType type = column.col_type_.get_type();
  const auto encoding = key_encoding(column.col_type_);
  const bool integer = encoding == KeyEncoding::SIGNED || encoding == KeyEncoding::UNSIGNED;
  if (encoding == KeyEncoding::UNSUPPORTED) {
    return OB_NOT_SUPPORTED;
  } else if (datum.is_min()) {
    return out.append("\x00", 1);
  } else if (datum.is_null()) {
    return out.append("\x01", 1);
  } else if (datum.is_max()) {
    return out.append("\x03", 1);
  } else if (datum.is_ext() || datum.is_outrow()
             || (datum.has_lob_header() && !ob_is_text_tc(type))
             || (datum.len_ > 0 && datum.ptr_ == nullptr)
             || (integer && datum.len_ != sizeof(uint64_t))
             || (encoding == KeyEncoding::FLOAT && datum.len_ != sizeof(float))
             || (encoding == KeyEncoding::DOUBLE && datum.len_ != sizeof(double))
             || (encoding == KeyEncoding::YEAR && datum.len_ != sizeof(uint8_t))
             || (encoding == KeyEncoding::DATE && datum.len_ != sizeof(int32_t))) {
    return OB_INVALID_ARGUMENT;
  }

  int ret = OB_SUCCESS;
  if (OB_FAIL(out.append(&KEY_DATUM_VALUE, 1))) {
  } else if (integer) {
    uint64_t value;
    std::memcpy(&value, datum.ptr_, sizeof(value));
    unsigned char bytes[sizeof(uint64_t)];
    int64_t len = 0;
    if (encoding == KeyEncoding::UNSIGNED) {
      ret = share::ObOrderPerservingEncoder::encode_from_uint(value, bytes, len);
    } else {
      ret = share::ObOrderPerservingEncoder::encode_from_int(
          std::bit_cast<int64_t>(value), bytes, len);
    }
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(out.append(reinterpret_cast<const char *>(bytes), len))) {
    }
  } else if (encoding == KeyEncoding::YEAR) {
    ret = out.append(datum.ptr_, sizeof(uint8_t));
  } else if (encoding == KeyEncoding::FLOAT || encoding == KeyEncoding::DOUBLE) {
    double value;
    if (encoding == KeyEncoding::FLOAT) {
      float single_precision;
      std::memcpy(&single_precision, datum.ptr_, sizeof(single_precision));
      value = single_precision;
    } else {
      std::memcpy(&value, datum.ptr_, sizeof(value));
    }
    // The storage comparator treats all NaN encodings as the same key.
    if (std::isnan(value)) {
      value = std::bit_cast<double>(UINT64_C(0x7ff8000000000000));
    }
    unsigned char bytes[sizeof(value)];
    int64_t len = 0;
    if (OB_FAIL(share::ObOrderPerservingEncoder::encode_from_double(value, bytes, len))) {
    } else {
      ret = out.append(reinterpret_cast<const char *>(bytes), len);
    }
  } else if (encoding == KeyEncoding::DATE) {
    int32_t value;
    std::memcpy(&value, datum.ptr_, sizeof(value));
    unsigned char bytes[sizeof(value)];
    int64_t len = 0;
    if (OB_FAIL(share::ObOrderPerservingEncoder::encode_from_int32(value, bytes, len))) {
    } else {
      ret = out.append(reinterpret_cast<const char *>(bytes), len);
    }
  } else if (encoding == KeyEncoding::DECIMAL_INT) {
    ret = append_decimal_int_key(datum, out);
  } else if (encoding == KeyEncoding::NUMBER) {
    ret = append_number_key(datum, out);
  } else {
    ObString value = datum.get_string();
    // A rowkey converted from an ObObj can carry a LOB header without the
    // datum flag. The schema type determines how the stored key compares.
    if (ob_is_text_tc(type) && !value.empty()) {
      const ObString locator = ObDatumRowkey::inrow_lob_locator(datum);
      if (locator.empty()) {
        return OB_NOT_SUPPORTED;
      }
      ObLobCommon header;
      std::memcpy(&header, locator.ptr(), sizeof(header));
      const int64_t offset = sizeof(header) + (header.is_init_ ? sizeof(ObLobData) : 0);
      value.assign_ptr(locator.ptr() + offset, locator.length() - offset);
    }
    if (encoding == KeyEncoding::BINARY) {
      ret = append_binary_key(value, out);
    } else if (encoding == KeyEncoding::UTF8_BINARY) {
      ret = append_utf8mb4_bin_key(value, out);
    } else {
      ret = append_pad_space_key(value, column.col_type_.get_collation_type(), out);
    }
  }
  return ret;
}

int append_i32(ObSqlString &out, const int32_t value)
{
  char bytes[sizeof(value)];
  int64_t pos = 0;
  const int ret = serialization::encode_i32(bytes, sizeof(bytes), pos, value);
  return OB_SUCCESS == ret ? out.append(bytes, pos) : ret;
}

int append_lob_payload(const ObString &payload, ObSqlString &out)
{
  const ObLobCommon header;
  if (payload.length() > MAX_DATUM_LENGTH - sizeof(header)) {
    return OB_SIZE_OVERFLOW;
  }
  int ret = append_i32(out, (static_cast<int32_t>(payload.length()) + sizeof(header) + 1) | LOB_TAG);
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(out.append(reinterpret_cast<const char *>(&header), sizeof(header)))) {
  } else if (!payload.empty()) {
    ret = out.append(payload.ptr(), payload.length());
  }
  return ret;
}

bool is_disk_outrow(const char *bytes, int64_t size)
{
  if (size != ObLobLocatorV2::DISK_LOB_OUTROW_FULL_SIZE &&
      size != ObLobLocatorV2::DISK_LOB_OUTROW_FULL_SIZE - sizeof(uint64_t)) {
    return false;
  }
  ObLobCommon header;
  std::memcpy(&header, bytes, sizeof(header));
  ObLobData data;
  std::memcpy(&data, bytes + sizeof(header), sizeof(data));
  return header.is_valid() && !header.in_row_ && !header.is_mem_loc_ && data.id_.is_valid();
}

int append_lob_datum(const ObStorageDatum &datum, const ObObjMeta &meta,
                     const int64_t deadline_us, ObSqlString &out, bool owns_lobs)
{
  int ret = OB_SUCCESS;
  const ObString inline_locator = ObDatumRowkey::inrow_lob_locator(datum);
  const ObString disk = owns_lobs
      ? TransactionRowBatch::outrow_locator(datum) : ObString{};
  if (!disk.empty()) {
    if (OB_FAIL(append_i32(out, (disk.length() + 1) | LOB_TAG))) {
    } else {
      ret = out.append(disk.ptr(), disk.length());
    }
  } else if (!inline_locator.empty()) {
    if (OB_FAIL(append_i32(out, (inline_locator.length() + 1) | LOB_TAG))) {
    } else {
      ret = out.append(inline_locator.ptr(), inline_locator.length());
    }
  } else {
    ObString payload = datum.get_string();
    ObLobLocatorV2 locator(payload, true);
    int64_t logical_length = 0;
    auto *manager = share::server_service<ObLobManager>();
    if (!locator.is_valid() || !locator.is_persist_lob() || locator.has_inrow_data()) {
      ret = OB_NOT_SUPPORTED;
    } else if (OB_ISNULL(manager)) {
      ret = OB_NOT_INIT;
    } else if (OB_FAIL(locator.get_lob_data_byte_len(logical_length))) {
    } else if (logical_length > MAX_DATUM_LENGTH - sizeof(ObLobCommon)) {
      ret = OB_SIZE_OVERFLOW;
    } else {
      // WAL and the row image own the bytes independently of the DDL
      // Tablet's LOB metadata and of the locator's statement lifetime.
      ObArenaAllocator allocator("TxLobPayload");
      const ObLobReadOptions options(*manager, deadline_us);
      if (OB_FAIL(lob_helper::read_real_string_data(&allocator, meta.get_type(),
                  meta.get_collation_type(), true, payload, &options))) {
      } else if (payload.length() != logical_length) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        ret = append_lob_payload(payload, out);
      }
    }
  }
  return ret;
}

int append_row_value(const ObDatumRow &row, const ObIArray<ObColDesc> &columns,
                     const ObIArray<int64_t> &order, const int64_t column_limit,
                     const bool before_image, const int64_t deadline_us, ObSqlString &out, bool owns_lobs,
                     int32_t *encoded_columns = nullptr)
{
  const auto is_empty_lob = [&](const ObStorageDatum &datum, const int64_t i) {
    return datum.has_lob_header() && !datum.is_null() && datum.len_ == 0
        && columns.at(i).col_type_.is_lob_storage();
  };
  const auto includes_column = [&](const int64_t i) {
    if (i >= column_limit) {
      return false;
    }
    const ObStorageDatum &datum = row.storage_datums_[i];
    return !before_image || (!datum.is_ext() && !datum.is_outrow());
  };
  int32_t count = std::min(column_limit, order.count());
  if (before_image) {
    count = 0;
    for (int64_t index = 0; index < order.count(); ++index) {
      count += includes_column(order.at(index));
    }
  }
  if (encoded_columns != nullptr) {
    *encoded_columns = count;
  }
  int ret = append_i32(out, COLUMN_ID_ROW);
  if (OB_SUCC(ret)) {
    ret = append_i32(out, count);
  }
  for (int64_t index = 0; OB_SUCC(ret) && index < order.count(); ++index) {
    const int64_t i = order.at(index);
    if (!includes_column(i)) {
      continue;
    }
    const ObStorageDatum &datum = row.storage_datums_[i];
    if (OB_FAIL(append_i32(out, std::bit_cast<int32_t>(columns.at(i).col_id_)))) {
    } else if (datum.is_null()) {
      ret = append_i32(out, 0);
    } else if (is_empty_lob(datum, i)) {
      ret = append_lob_payload(ObString{}, out);
    } else if (datum.is_ext() || datum.is_outrow()) {
      ret = OB_NOT_SUPPORTED;
    } else if (datum.has_lob_header()) {
      ret = columns.at(i).col_type_.is_lob_storage()
          ? append_lob_datum(datum, columns.at(i).col_type_, deadline_us, out, owns_lobs) : OB_NOT_SUPPORTED;
    } else if (datum.len_ > MAX_DATUM_LENGTH || (datum.len_ > 0 && datum.ptr_ == nullptr)) {
      ret = OB_INVALID_ARGUMENT;
    } else if (columns.at(i).col_type_.is_lob_storage()) {
      // Storage-generated values may still contain the raw bytes. The row
      // image carries the same inline locator as a preformatted LOB datum.
      ret = append_lob_payload(datum.get_string(), out);
    } else if (OB_FAIL(append_i32(out, static_cast<int32_t>(datum.len_) + 1))) {
    } else if (datum.len_ > 0) {
      ret = out.append(datum.ptr_, datum.len_);
    }
  }
  return ret;
}

::rust::Slice<const uint8_t> as_bytes(const ObSqlString &bytes)
{
  return {reinterpret_cast<const uint8_t *>(bytes.ptr()), static_cast<size_t>(bytes.length())};
}

}

ObString TransactionRowBatch::outrow_locator(const ObStorageDatum &datum)
{
  if (!datum.has_lob_header() || datum.is_null() || datum.len_ < sizeof(ObLobCommon)) return {};
  const ObString input = datum.get_string();
  if (is_disk_outrow(input.ptr(), input.length())) return input;
  if (input.length() < sizeof(ObMemLobCommon)) return {};
  ObLobLocatorV2 locator(input);
  ObString disk;
  if (!locator.is_valid() || locator.is_lob_disk_locator() || !locator.is_persist_lob()
      || locator.get_disk_locator(disk) != OB_SUCCESS || disk.ptr() < input.ptr()
      || disk.length() > input.length() - (disk.ptr() - input.ptr())
      || !is_disk_outrow(disk.ptr(), disk.length())) return {};
  return disk;
}

int TransactionRowBatch::encode_key(const ObStorageDatum *datums, const int64_t count,
                                    const ObIArray<ObColDesc> &columns, ObSqlString &key)
{
  int ret = OB_SUCCESS;
  key.reuse();
  if (datums == nullptr || count <= 0 || count > columns.count()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < count; ++i) {
      ret = append_key_datum(datums[i], columns.at(i), key);
    }
  }
  if (OB_FAIL(ret)) {
    key.reuse();
  }
  return ret;
}

int TransactionRowBatch::encode_key(const blocksstable::ObDatumRowkey &rowkey,
                                    const ObITableReadInfo &read_info, ObSqlString &key)
{
  const auto &columns = read_info.get_columns_desc();
  const int64_t key_count = read_info.get_schema_rowkey_count();
  if (key_count <= 0 || key_count > columns.count() || rowkey.get_datum_cnt() != key_count) {
    return OB_NOT_SUPPORTED;
  }
  for (int64_t i = 0; i < key_count; ++i) {
    if (columns.at(i).col_order_ != ObOrderType::ASC) {
      return OB_NOT_SUPPORTED;
    }
  }
  return encode_key(rowkey.get_datum_ptr(), key_count, columns, key);
}

int TransactionRowBatch::decode_heap_row_id(const ObString &key, int64_t &id)
{
  if (key.length() != 1 + sizeof(uint64_t) || key.ptr() == nullptr
      || key.ptr()[0] != KEY_DATUM_VALUE) {
    return OB_INVALID_DATA;
  }
  int64_t pos = 1;
  return serialization::decode_i64(key.ptr(), key.length(), pos, &id);
}

int TransactionRowBatch::prepare_value_columns()
{
  int ret = OB_SUCCESS;
  if (value_columns_.empty()) {
    for (int64_t i = 0; OB_SUCC(ret) && i < columns_.count(); ++i) {
      ret = value_columns_.push_back(i);
    }
    if (OB_SUCC(ret)) {
      std::sort(value_columns_.begin(), value_columns_.end(), [&](int64_t lhs, int64_t rhs) {
        return columns_.at(lhs).col_id_ < columns_.at(rhs).col_id_;
      });
      uint32_t previous = 0;
      for (int64_t i = 0; OB_SUCC(ret) && i < value_columns_.count(); ++i) {
        const uint32_t id = columns_.at(value_columns_.at(i)).col_id_;
        if (id == previous) {
          ret = OB_INVALID_ARGUMENT;
        }
        previous = id;
      }
    }
    if (OB_FAIL(ret)) {
      value_columns_.reuse();
    }
  }
  return ret;
}

int TransactionRowBatch::prepare_update_columns(const ObIArray<uint64_t> &ids)
{
  int ret = prepare_value_columns();
  const auto column_id = [&](int64_t index) { return columns_.at(index).col_id_; };
  // UpdatePatch carries the logical rowkey fields as well as assigned
  // columns. The canonical storage key is intentionally not decoded here.
  if (OB_SUCC(ret) && mode_ == WriteKind::UpdatePatch) {
    for (int64_t i = 0; OB_SUCC(ret) && i < key_count_; ++i) {
      if (!has_exist_in_array(update_columns_, i)) {
        ret = update_columns_.push_back(i);
      }
    }
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < ids.count(); ++i) {
    const uint64_t id = ids.at(i);
    auto pos = std::lower_bound(value_columns_.begin(), value_columns_.end(), id,
        [&](int64_t index, uint64_t target) { return column_id(index) < target; });
    if (pos == value_columns_.end() || column_id(*pos) != id) {
      ret = OB_INVALID_ARGUMENT;
    } else if (!has_exist_in_array(update_columns_, *pos)) {
      ret = update_columns_.push_back(*pos);
    }
  }
  if (OB_SUCC(ret) && update_columns_.count() > 1) {
    std::sort(update_columns_.begin(), update_columns_.end(),
        [&](int64_t left, int64_t right) { return column_id(left) < column_id(right); });
  }
  return ret;
}

int TransactionRowBatch::append(const ObDatumRow &row, const ObDatumRow *old_row,
                                 const int64_t deadline_us)
{
  const bool is_delete = mode_ == WriteKind::Delete;
  const bool is_lock = mode_ == WriteKind::Lock;
  const bool is_patch = mode_ == WriteKind::UpdatePatch;
  const bool writes_value = !is_delete && !is_lock;
  if (!row.is_valid() || key_count_ <= 0 || key_count_ > columns_.count() ||
      key_count_ > row.get_column_count() || key_count_ > OB_ROW_MAX_COLUMNS_COUNT ||
      row.get_column_count() > row.get_capacity() ||
      (!is_lock && columns_.count() > OB_ROW_MAX_COLUMNS_COUNT) ||
      (writes_value && row.get_column_count() != columns_.count()) ||
      ((mode_ == WriteKind::Update || is_patch) && (old_row == nullptr || !old_row->is_valid() ||
                                    old_row->get_column_count() < key_count_ ||
                                    old_row->get_column_count() > old_row->get_capacity()))) {
    return OB_INVALID_ARGUMENT;
  }

  int ret = OB_SUCCESS;
  const int64_t start = bytes_.length();
  if (writes_value && has_lob_key_) {
    int64_t key_bytes = 0;
    for (int64_t i = 0; i < key_count_; ++i) {
      const auto &datum = row.storage_datums_[i];
      const bool is_lob_key = ob_is_text_tc(columns_.at(i).col_type_.get_type());
      const auto locator = is_lob_key && !datum.is_null()
          ? ObDatumRowkey::inrow_lob_locator(datum) : ObString{};
      key_bytes += locator.empty() ? datum.len_ : locator.length();
      if (is_lob_key && index_lob_inrow_threshold_ >= 0 && !inherited_keys_[i]
          && !datum.is_null() && datum.len_ > 0
          && !ObDatumRowkey::fits_inline_lob(locator, index_lob_inrow_threshold_)) {
        LOG_USER_ERROR(OB_NOT_SUPPORTED, "outrow lob in index table");
        return OB_NOT_SUPPORTED;
      }
    }
    ret = ObDatumRowkey::check_lob_key_size(key_bytes);
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < key_count_; ++i) {
    const auto &datum = row.storage_datums_[i];
    ret = datum.is_ext() ? OB_INVALID_ARGUMENT : append_key_datum(datum, columns_.at(i), bytes_);
  }
  const int64_t before_start = bytes_.length();
  const ObDatumRow *before = is_delete ? &row : ((mode_ == WriteKind::Update || is_patch) ? old_row : nullptr);
  int32_t before_columns = 0;
  bool patch_ready = is_patch;
  if (patch_ready) {
    // Do not hand Rust a partial before image. Ext/outrow values are kept on
    // the existing FULL path because their statement-local representation is
    // not a stable patch payload.
    for (int64_t i = 0; OB_SUCC(ret) && i < update_columns_.count(); ++i) {
      const int64_t column = update_columns_.at(i);
      if (before == nullptr || column >= before->get_column_count()
          || before->storage_datums_[column].is_ext() || before->storage_datums_[column].is_outrow()
          || row.storage_datums_[column].is_ext() || row.storage_datums_[column].is_outrow()) {
        patch_ready = false;
      }
    }
  }
  if (OB_SUCC(ret) && !is_lock) {
    if (OB_FAIL(prepare_value_columns())) {
    } else if (before != nullptr) {
      if (patch_ready) {
        ret = append_row_value(*before, columns_, update_columns_, columns_.count(), false,
                               deadline_us, bytes_, owns_lobs_, &before_columns);
      } else {
        ret = append_row_value(*before, columns_, value_columns_,
                               std::min(before->get_column_count(), columns_.count()), true,
                               deadline_us, bytes_, owns_lobs_, &before_columns);
      }
    }
  }
  const int64_t value_start = bytes_.length();
  const bool write_column_image = !is_patch && !update_columns_.empty() && before_columns == columns_.count();
  if (OB_SUCC(ret) && !is_lock) {
    ret = append_row_value(row, columns_, patch_ready || write_column_image ? update_columns_ : value_columns_,
                           is_delete ? key_count_ : columns_.count(), false, deadline_us, bytes_, owns_lobs_);
  }
  if (OB_SUCC(ret)) {
    ret = writes_.push_back({{static_cast<size_t>(start), static_cast<size_t>(before_start - start)},
                             {static_cast<size_t>(value_start),
                              static_cast<size_t>(bytes_.length() - value_start)},
                             {static_cast<size_t>(before_start),
                              static_cast<size_t>(value_start - before_start)},
                             patch_ready ? WriteKind::UpdatePatch
                                 : write_column_image ? WriteKind::UpdateColumns
                                 : is_patch ? WriteKind::Update : mode_});
  }
  if (OB_FAIL(ret)) {
    (void)bytes_.set_length(start);
  }
  return ret;
}

native_tx::InsertResult TransactionRowBatch::insert_with_base(
    const native_tx::EngineHandle &engine, const native_tx::TransactionHandle &tx,
    const native_tx::StatementHandle &statement, const native_tx::InsertProbe probe,
    const ::rust::Slice<const uint8_t> present) const
{
  if (writes_.empty() || mode_ != WriteKind::Insert) {
    return {native_tx::Code::InvalidBatch, 0, 0};
  }
  return engine.insert_statement_batches(tx, statement, probe,
      {&writes_.at(0), static_cast<size_t>(writes_.count())},
      as_bytes(bytes_), present);
}

native_tx::InsertResult TransactionRowBatch::insert_with_base(
    native_tx::WriteBranchHandle &writer, const native_tx::InsertProbe probe,
    const ::rust::Slice<const uint8_t> present) const
{
  if (writes_.empty() || mode_ != WriteKind::Insert) {
    return {native_tx::Code::InvalidBatch, 0, 0};
  }
  return writer.insert_parallel_batches(probe,
      {&writes_.at(0), static_cast<size_t>(writes_.count())}, as_bytes(bytes_), present);
}

tablet_storage_rs::Status TransactionRowBatch::append_backfill(const tablet_storage_rs::BackfillBuildHandle &build, uint64_t tablet) const
{
  const ::rust::Slice<const native_tx::Write> writes{
      writes_.empty() ? nullptr : &writes_.at(0), static_cast<size_t>(writes_.count())};
  return build.append_backfill_rows(tablet, writes, as_bytes(bytes_));
}

tablet_storage_rs::InsertResult TransactionRowBatch::insert_in_row_store(
    const tablet_storage_rs::StoreHandle &store,
    const native_tx::EngineHandle &engine, const native_tx::TransactionHandle &tx,
    const native_tx::StatementHandle &statement, const native_tx::WriteTarget target) const
{
  const ::rust::Slice<const native_tx::Write> writes{
      writes_.empty() ? nullptr : &writes_.at(0), static_cast<size_t>(writes_.count())};
  return store.insert_rows(engine, tx, statement, target, writes, as_bytes(bytes_));
}

tablet_storage_rs::InsertResult TransactionRowBatch::insert_in_row_store(
    const tablet_storage_rs::StoreHandle &store, native_tx::WriteBranchHandle &writer,
    const native_tx::WriteTarget target) const
{
  const ::rust::Slice<const native_tx::Write> writes{
      writes_.empty() ? nullptr : &writes_.at(0), static_cast<size_t>(writes_.count())};
  return store.insert_parallel_rows(writer, target, writes, as_bytes(bytes_));
}

native_tx::Code TransactionRowBatch::lock_statement_keys(
    native_tx::WriteBranchHandle &writer, const native_tx::WriteTarget target, int64_t wait_us) const
{
  if (writes_.empty()) {
    return native_tx::Code::InvalidBatch;
  }
  return writer.lock_parallel_keys(target,
      {&writes_.at(0), static_cast<size_t>(writes_.count())}, as_bytes(bytes_), wait_us);
}

native_tx::Code TransactionRowBatch::lock_statement_keys(
    const native_tx::EngineHandle &engine, const native_tx::TransactionHandle &tx,
    const native_tx::StatementHandle &statement, const native_tx::WriteTarget target) const
{
  if (writes_.empty()) {
    return native_tx::Code::InvalidBatch;
  }
  return engine.lock_statement_batch(tx, statement, target,
      {&writes_.at(0), static_cast<size_t>(writes_.count())}, as_bytes(bytes_));
}

native_tx::Code TransactionRowBatch::write_statement(
    native_tx::WriteBranchHandle &writer, const native_tx::WriteTarget target, int64_t wait_us,
    int64_t *affected_rows) const
{
  if (writes_.empty() || mode_ == WriteKind::Insert) {
    return native_tx::Code::InvalidBatch;
  }
  if (mode_ == WriteKind::Lock) {
    return lock_statement_keys(writer, target, wait_us);
  }
  const auto result = writer.write_parallel_batches(target,
      {&writes_.at(0), static_cast<size_t>(writes_.count())}, as_bytes(bytes_), affected_rows != nullptr);
  if (result.code == native_tx::Code::Ok && affected_rows != nullptr) {
    *affected_rows = static_cast<int64_t>(result.affected_rows);
  }
  return result.code;
}

native_tx::Code TransactionRowBatch::write_statement(
    const native_tx::EngineHandle &engine, const native_tx::TransactionHandle &tx,
    const native_tx::StatementHandle &statement, const native_tx::WriteTarget target,
    int64_t *affected_rows) const
{
  if (writes_.empty() || mode_ == WriteKind::Insert) {
    return native_tx::Code::InvalidBatch;
  }
  if (mode_ == WriteKind::Lock) {
    return lock_statement_keys(engine, tx, statement, target);
  }
  const auto result = engine.write_statement_batches(tx, statement, target,
      {&writes_.at(0), static_cast<size_t>(writes_.count())}, as_bytes(bytes_), affected_rows != nullptr);
  if (result.code == native_tx::Code::Ok && affected_rows != nullptr) {
    *affected_rows = static_cast<int64_t>(result.affected_rows);
  }
  return result.code;
}

::rust::Box<native_tx::LockReleaseHandle> TransactionRowBatch::watch_write_blocker(
    const native_tx::EngineHandle &engine, const native_tx::TransactionHandle &tx,
    const native_tx::StatementHandle &statement, const native_tx::WriteTarget target) const
{
  return engine.watch_write_blocker(tx, statement, target,
      {writes_.empty() ? nullptr : &writes_.at(0), static_cast<size_t>(writes_.count())},
      as_bytes(bytes_));
}

int TransactionRowBatch::apply_columns(const ::rust::Slice<const uint8_t> bytes,
                                       const ObIArray<ObColDesc> &projection,
                                       ObIAllocator &allocator, ObDatumRow &row)
{
  if (!row.is_valid() || row.get_column_count() != projection.count()
      || row.get_column_count() > row.get_capacity()) {
    return OB_INVALID_ARGUMENT;
  }
  return decode_row_impl(bytes, projection, allocator, row, false, DecodeMode::APPLY);
}

int TransactionRowBatch::decode_row(const ::rust::Slice<const uint8_t> bytes,
                                    const ObIArray<ObColDesc> &projection, ObIAllocator &allocator,
                                    ObDatumRow &row, const bool require_full_projection)
{
  return decode_row_impl(bytes, projection, allocator, row, require_full_projection, DecodeMode::COPY);
}

int TransactionRowBatch::decode_row_borrowed(const ::rust::Slice<const uint8_t> bytes,
                                             const ObIArray<ObColDesc> &projection, ObIAllocator &allocator,
                                             ObDatumRow &row)
{
  return decode_row_impl(bytes, projection, allocator, row, false, DecodeMode::BORROW);
}

int TransactionRowBatch::decode_row_impl(const ::rust::Slice<const uint8_t> bytes,
                                         const ObIArray<ObColDesc> &projection, ObIAllocator &allocator,
                                         ObDatumRow &row, const bool require_full_projection, const DecodeMode mode)
{
  int ret = OB_SUCCESS;
  const char *data = reinterpret_cast<const char *>(bytes.data());
  ObSEArray<native_tx::EncodedColumn, 16> fields;
  native_tx::EncodedColumn local[16]{};
  native_tx::EncodedColumn *decoded = local;
  int32_t count = 0;
  if (projection.empty() || projection.count() > OB_ROW_MAX_COLUMNS_COUNT) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    count = native_tx::describe_column_row(bytes, OB_ROW_MAX_COLUMNS_COUNT, {local, 16});
    if (count > 16) {
      if (OB_FAIL(fields.prepare_allocate(count))) {
      } else {
        decoded = &fields.at(0);
        std::fill_n(decoded, count, native_tx::EncodedColumn{});
        count = native_tx::describe_column_row(bytes, OB_ROW_MAX_COLUMNS_COUNT,
                                               {decoded, static_cast<size_t>(count)});
      }
    }
    if (OB_SUCC(ret) && (count < 0 || (count == 0 && require_full_projection))) {
      ret = OB_DESERIALIZE_ERROR;
    }
    for (int32_t i = 0; OB_SUCC(ret) && i < count; ++i) {
      const auto &field = decoded[i];
      if ((field.tag & LOB_TAG) != 0) {
        const int64_t length = (field.tag & ~LOB_TAG) - 1;
        if (!ObDatumRowkey::is_inrow_lob_locator(data + field.offset, length)
            && !is_disk_outrow(data + field.offset, length)) {
          ret = OB_DESERIALIZE_ERROR;
        }
      }
    }
  }
  if (OB_FAIL(ret)) {
  } else if (!row.is_valid() && OB_FAIL(row.init(projection.count()))) {
  } else if (OB_FAIL(row.reserve(projection.count()))) {
  } else {
    if (mode != DecodeMode::APPLY) {
      row.reuse();
    }
    int64_t matched_fields = 0;
    for (int64_t i = 0; OB_SUCC(ret) && i < projection.count(); ++i) {
      const uint32_t id = projection.at(i).col_id_;
      const auto field = std::lower_bound(decoded, decoded + count, id,
          [](const native_tx::EncodedColumn &datum, uint32_t id) { return datum.column_id < id; });
      ObStorageDatum &datum = row.storage_datums_[i];
      if (field == decoded + count || field->column_id != id) {
        if (mode != DecodeMode::APPLY) {
          datum.set_nop();
        }
      } else if (FALSE_IT(++matched_fields)) {
      } else if (field->tag == 0) {
        datum.set_null();
      } else {
        const bool lob = (field->tag & LOB_TAG) != 0;
        ObDatum value;
        value.set_string(data + field->offset, (field->tag & ~LOB_TAG) - 1);
        if (lob && !projection.at(i).col_type_.is_lob_storage()) {
          ret = OB_DESERIALIZE_ERROR;
        } else if (mode == DecodeMode::BORROW) {
          datum.shallow_copy_from_datum(value);
          if (lob) {
            datum.set_has_lob_header();
          }
        } else if (OB_FAIL(datum.deep_copy_from_datum(value, allocator))) {
        } else if (lob) {
          datum.set_has_lob_header();
        }
      }
    }
    if (OB_SUCC(ret) && require_full_projection && matched_fields != count) {
      ret = OB_NOT_SUPPORTED;
    } else if (OB_SUCC(ret) && mode != DecodeMode::APPLY) {
      row.count_ = projection.count();
      row.row_flag_.set_flag(blocksstable::DF_INSERT);
    }
  }
  return ret;
}

}
