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
#define USING_LOG_PREFIX SQL_ENG
#include "sql/engine/basic/ob_parquet_reader.h"

#include <algorithm>
#include <cctype>
#include <cstdint>
#include <cerrno>
#include <cmath>
#include <cstring>
#include <fcntl.h>
#include <limits>
#include <new>
#include <optional>
#include "rust/file_sql.h"

#ifndef _WIN32
#include <unistd.h>
#endif

#include "lib/utility/ob_platform_io.h"
#include "lib/oblog/ob_log.h"
#include "lib/worker.h"
#include "share/ob_errno.h"

namespace oceanbase
{
namespace sql
{
namespace
{
enum CompactType : uint8_t
{
  CT_STOP = 0, CT_TRUE = 1, CT_FALSE = 2, CT_BYTE = 3, CT_I16 = 4,
  CT_I32 = 5, CT_I64 = 6, CT_DOUBLE = 7, CT_BINARY = 8, CT_LIST = 9,
  CT_SET = 10, CT_MAP = 11, CT_STRUCT = 12
};

enum ParquetType : int32_t
{
  PT_BOOLEAN = 0, PT_INT32 = 1, PT_INT64 = 2, PT_INT96 = 3,
  PT_FLOAT = 4, PT_DOUBLE = 5, PT_BYTE_ARRAY = 6, PT_FIXED_LEN_BYTE_ARRAY = 7
};
enum LogicalAnnotation : int32_t
{
  LA_NONE = 0, LA_STRING, LA_DATE, LA_TIMESTAMP_MILLIS, LA_TIMESTAMP_MICROS,
  LA_TIMESTAMP_NANOS, LA_INTEGER, LA_UNSUPPORTED
};

struct CompactCursor
{
  CompactCursor(const uint8_t *data, const size_t size) : data_(data), size_(size), pos_(0), skip_steps_(0) {}
  bool read_byte(uint8_t &value)
  {
    const bool ok = pos_ < size_;
    if (ok) value = data_[pos_++];
    return ok;
  }
  bool read_var_uint(uint64_t &value)
  {
    value = 0;
    int shift = 0;
    uint8_t byte = 0;
    bool ok = true;
    do {
      ok = shift < 64 && read_byte(byte);
      if (ok) {
        value |= static_cast<uint64_t>(byte & 0x7f) << shift;
        shift += 7;
      }
    } while (ok && 0 != (byte & 0x80));
    return ok;
  }
  bool read_i64(int64_t &value)
  {
    uint64_t encoded = 0;
    const bool ok = read_var_uint(encoded);
    if (ok) value = static_cast<int64_t>((encoded >> 1) ^ (~(encoded & 1) + 1));
    return ok;
  }
  bool read_i32(int32_t &value)
  {
    int64_t wide = 0;
    const bool ok = read_i64(wide) && wide >= std::numeric_limits<int32_t>::min()
                                      && wide <= std::numeric_limits<int32_t>::max();
    if (ok) value = static_cast<int32_t>(wide);
    return ok;
  }

  bool read_field(int16_t &last_id, int16_t &field_id, uint8_t &type)
  {
    uint8_t header = 0;
    bool ok = read_byte(header);
    type = header & 0x0f;
    if (ok && CT_STOP != type) {
      const int16_t delta = static_cast<int16_t>(header >> 4);
      if (0 != delta) {
        field_id = last_id + delta;
      } else {
        int64_t id = 0;
        ok = read_i64(id) && id > 0 && id <= std::numeric_limits<int16_t>::max();
        field_id = static_cast<int16_t>(id);
      }
      if (ok) last_id = field_id;
    }
    return ok;
  }
  bool read_list_header(uint8_t &element_type, uint64_t &size)
  {
    uint8_t header = 0;
    bool ok = read_byte(header);
    element_type = header & 0x0f;
    size = header >> 4;
    if (ok && 15 == size) ok = read_var_uint(size);
    return ok;
  }
  bool skip(uint8_t type, unsigned depth = 0, bool collection_value = false)
  {
    if (depth > 64 || ++skip_steps_ > 1024U * 1024U) return false;
    bool ok = true;
    uint8_t byte = 0;
    uint64_t size = 0;
    switch (type) {
      case CT_TRUE: case CT_FALSE:
        // Field booleans are inlined in their header. Collection values occupy a byte.
        ok = !collection_value || (read_byte(byte) && (CT_TRUE == byte || CT_FALSE == byte));
        break;
      case CT_BYTE: ok = read_byte(byte); break;
      case CT_I16: case CT_I32: case CT_I64: ok = read_var_uint(size); break;
      case CT_DOUBLE:
        ok = size_ - pos_ >= sizeof(double); if (ok) pos_ += sizeof(double); break;
      case CT_BINARY:
        ok = read_var_uint(size) && size <= size_ - pos_;
        if (ok) pos_ += static_cast<size_t>(size);
        break;
      case CT_LIST: case CT_SET: {
        uint8_t element_type = 0;
        ok = read_list_header(element_type, size) && size <= size_ - pos_;
        for (uint64_t i = 0; ok && i < size; ++i) ok = skip(element_type, depth + 1, true);
        break;
      }
      case CT_MAP: {
        ok = read_var_uint(size);
        uint8_t types = 0;
        if (ok && size > 0) ok = read_byte(types) && size <= (size_ - pos_) / 2;
        for (uint64_t i = 0; ok && i < size; ++i) {
          ok = skip(types >> 4, depth + 1, true) && skip(types & 0x0f, depth + 1, true);
        }
        break;
      }
      case CT_STRUCT: {
        int16_t last = 0, id = 0;
        uint8_t field_type = 0;
        do {
          ok = read_field(last, id, field_type);
          if (ok && CT_STOP != field_type) ok = skip(field_type, depth + 1);
        } while (ok && CT_STOP != field_type);
        break;
      }
      default: ok = false; break;
    }
    return ok;
  }
  const uint8_t *data_;
  size_t size_;
  size_t pos_;
  size_t skip_steps_;
};

bool read_integer(CompactCursor &cursor, const uint8_t type, int64_t &value)
{
  return (CT_I16 == type || CT_I32 == type || CT_I64 == type) && cursor.read_i64(value);
}

struct SchemaElement
{
  int32_t physical_type_{-1};
  int32_t type_length_{0};
  int32_t repetition_{0};
  std::string name_;
  int32_t converted_type_{-1};
  int32_t logical_annotation_{LA_NONE};
  int32_t integer_bit_width_{0};
  bool integer_signed_{true};
};

struct ColumnMeta
{
  int64_t num_values_{0};
  int64_t total_compressed_size_{0};
  int64_t data_page_offset_{-1};
  int64_t dictionary_page_offset_{-1};
};

struct RowGroupMeta
{
  RowGroupMeta() : columns_(), num_rows_(0) {}
  std::vector<ColumnMeta> columns_;
  int64_t num_rows_;
};

struct FileMeta
{
  std::vector<SchemaElement> schema_;
  std::vector<RowGroupMeta> row_groups_;
  int64_t num_rows_ = 0;
};

uint32_t load_u32(const uint8_t *data)
{
  return static_cast<uint32_t>(data[0]) | (static_cast<uint32_t>(data[1]) << 8)
       | (static_cast<uint32_t>(data[2]) << 16) | (static_cast<uint32_t>(data[3]) << 24);
}
int pread_all(const int fd, const int64_t offset, uint8_t *data, const size_t size)
{
  int ret = OB_SUCCESS;
  size_t done = 0;
  while (OB_SUCC(ret) && done < size) {
    const int64_t count = common::ob_pread_fd(fd, data + done, static_cast<int64_t>(size - done),
                                              offset + static_cast<int64_t>(done));
    if (count > 0) done += static_cast<size_t>(count);
    else ret = OB_IO_ERROR;
  }
  return ret;
}

int read_file_metadata(const int fd, const int64_t file_size, FileMeta &meta,
                       std::optional<rust::Box<file_sql::ParquetSource>> &source)
{
  int ret = OB_SUCCESS;
  uint8_t magic[4];
  uint8_t trailer[8];
  if (file_size < 12 || OB_FAIL(pread_all(fd, 0, magic, sizeof(magic)))
      || OB_FAIL(pread_all(fd, file_size - 8, trailer, sizeof(trailer)))) {
    if (OB_SUCC(ret)) ret = OB_INVALID_DATA;
  } else if (0 != memcmp(magic, "PAR1", 4) || 0 != memcmp(trailer + 4, "PAR1", 4)) {
    ret = OB_INVALID_DATA;
  } else {
    const uint32_t metadata_size = load_u32(trailer);
    if (metadata_size > 64U * 1024U * 1024U
        || static_cast<int64_t>(metadata_size) > file_size - 12) {
      ret = OB_SIZE_OVERFLOW;
    } else {
      source.emplace(file_sql::new_parquet_source(fd));
      const auto parsed = (*source)->metadata();
      if (!parsed.supported) return OB_NOT_SUPPORTED;
      if (!parsed.valid || parsed.rows < 0) return OB_INVALID_DATA;
      meta.num_rows_ = parsed.rows;
      for (const auto &col : parsed.columns) {
        auto &element = meta.schema_.emplace_back();
        element.name_.assign(col.name.data(), col.name.size());
        element.physical_type_ = col.physical;
        element.type_length_ = col.length;
        element.converted_type_ = col.converted;
        element.logical_annotation_ = col.logical;
        element.integer_bit_width_ = col.width;
        element.integer_signed_ = col.is_signed;
        element.repetition_ = col.optional ? 1 : 0;
      }
      for (const auto &group : parsed.groups) {
        auto &dest = meta.row_groups_.emplace_back();
        dest.num_rows_ = group.rows;
        for (const auto &chunk : group.chunks) {
          auto &column = dest.columns_.emplace_back();
          column.num_values_ = group.rows;
          column.data_page_offset_ = chunk.offset;
          column.dictionary_page_offset_ = chunk.dictionary;
          column.total_compressed_size_ = chunk.size;
        }
      }
    }
  }
  return ret;
}

bool ascii_equal_ci(const std::string &left, const std::string &right)
{
  bool equal = left.size() == right.size();
  for (size_t i = 0; equal && i < left.size(); ++i) {
    equal = std::tolower(static_cast<unsigned char>(left[i]))
         == std::tolower(static_cast<unsigned char>(right[i]));
  }
  return equal;
}

std::string unique_name(const std::string &source, const std::vector<ObFileColumnSchema> &columns)
{
  std::string base = source.empty() ? "_c" + std::to_string(columns.size() + 1) : source;
  std::string result = base;
  for (int64_t suffix = 2;; ++suffix) {
    bool duplicate = false;
    for (size_t i = 0; !duplicate && i < columns.size(); ++i) {
      duplicate = ascii_equal_ci(result, columns[i].column_name_);
    }
    if (!duplicate) break;
    result = base + "__" + std::to_string(suffix);
  }
  return result;
}

enum ConvertedType : int32_t
{
  CV_NONE = -1, CV_UTF8 = 0, CV_DATE = 6, CV_TIMESTAMP_MILLIS = 9, CV_TIMESTAMP_MICROS = 10,
  CV_UINT8 = 11, CV_UINT16 = 12, CV_UINT32 = 13, CV_INT8 = 15, CV_INT16 = 16,
  CV_INT32 = 17, CV_INT64 = 18
};

// Each supported annotation must match the physical representation and, when
// both annotations are present, its counterpart in the other representation.
bool supports_annotation(const SchemaElement &element)
{
  const int32_t physical = element.physical_type_;
  const int32_t converted = element.converted_type_;
  const int32_t logical = element.logical_annotation_;
  if (logical == LA_NONE) {
    switch (converted) {
      case CV_NONE: return true;
      case CV_UTF8: return physical == PT_BYTE_ARRAY;
      case CV_DATE: case CV_UINT8: case CV_UINT16: case CV_UINT32:
      case CV_INT8: case CV_INT16: case CV_INT32: return physical == PT_INT32;
      case CV_TIMESTAMP_MILLIS: case CV_TIMESTAMP_MICROS: case CV_INT64: return physical == PT_INT64;
      default: return false;
    }
  }
  int32_t expected = CV_NONE;
  int32_t expected_physical = PT_INT32;
  switch (logical) {
    case LA_STRING:
      expected_physical = PT_BYTE_ARRAY;
      expected = CV_UTF8;
      break;
    case LA_DATE:
      expected = CV_DATE;
      break;
    case LA_TIMESTAMP_MILLIS: case LA_TIMESTAMP_MICROS: case LA_TIMESTAMP_NANOS:
      expected_physical = PT_INT64;
      if (logical == LA_TIMESTAMP_MILLIS) expected = CV_TIMESTAMP_MILLIS;
      if (logical == LA_TIMESTAMP_MICROS) expected = CV_TIMESTAMP_MICROS;
      break;
    case LA_INTEGER:
      switch (element.integer_bit_width_) {
        case 8: expected = element.integer_signed_ ? CV_INT8 : CV_UINT8; break;
        case 16: expected = element.integer_signed_ ? CV_INT16 : CV_UINT16; break;
        case 32: expected = element.integer_signed_ ? CV_INT32 : CV_UINT32; break;
        case 64:
          if (!element.integer_signed_) return false;
          expected_physical = PT_INT64;
          expected = CV_INT64;
          break;
        default: return false;
      }
      break;
    default: return false;
  }
  return physical == expected_physical && (converted == CV_NONE || converted == expected);
}

int map_schema(const FileMeta &meta, std::vector<ObFileColumnSchema> &columns)
{
  int ret = OB_SUCCESS;
  columns.clear();
  if (meta.schema_.empty()) {
    ret = OB_NOT_SUPPORTED; // MVP supports a flat primitive schema.
  }
  for (size_t i = 0; OB_SUCC(ret) && i < meta.schema_.size(); ++i) {
    const SchemaElement &element = meta.schema_[i];
    ObFileColumnSchema column;
    if (!supports_annotation(element)) {
      ret = OB_NOT_SUPPORTED;
    } else if (PT_BOOLEAN == element.physical_type_) {
      column.type_ = ObFileColumnType::BOOLEAN;
      column.source_type_name_ = "BOOLEAN";
    } else if (PT_INT32 == element.physical_type_) {
      column.type_ = (CV_DATE == element.converted_type_ || LA_DATE == element.logical_annotation_)
                   ? ObFileColumnType::DATE : ObFileColumnType::BIGINT;
      column.source_type_name_ = ObFileColumnType::DATE == column.type_ ? "INT32/DATE" : "INT32";
    } else if (PT_INT64 == element.physical_type_) {
      column.type_ = (CV_TIMESTAMP_MILLIS == element.converted_type_ || CV_TIMESTAMP_MICROS == element.converted_type_
                      || LA_TIMESTAMP_MILLIS == element.logical_annotation_
                      || LA_TIMESTAMP_MICROS == element.logical_annotation_
                      || LA_TIMESTAMP_NANOS == element.logical_annotation_)
                   ? ObFileColumnType::DATETIME : ObFileColumnType::BIGINT;
      if (LA_TIMESTAMP_NANOS == element.logical_annotation_) {
        column.source_type_name_ = "INT64/TIMESTAMP_NANOS";
      } else if (CV_TIMESTAMP_MICROS == element.converted_type_ || LA_TIMESTAMP_MICROS == element.logical_annotation_) {
        column.source_type_name_ = "INT64/TIMESTAMP_MICROS";
      } else if (CV_TIMESTAMP_MILLIS == element.converted_type_ || LA_TIMESTAMP_MILLIS == element.logical_annotation_) {
        column.source_type_name_ = "INT64/TIMESTAMP_MILLIS";
      } else {
        column.source_type_name_ = "INT64";
      }
    } else if (PT_INT96 == element.physical_type_) {
      column.type_ = ObFileColumnType::DATETIME;
      column.source_type_name_ = "INT96";
    } else if (PT_FLOAT == element.physical_type_ || PT_DOUBLE == element.physical_type_) {
      column.type_ = ObFileColumnType::DOUBLE;
      column.source_type_name_ = PT_FLOAT == element.physical_type_ ? "FLOAT" : "DOUBLE";
    } else if (PT_BYTE_ARRAY == element.physical_type_
               || PT_FIXED_LEN_BYTE_ARRAY == element.physical_type_) {
      column.type_ = ObFileColumnType::VARCHAR;
      column.max_length_ = std::max<int32_t>(element.type_length_, 65535);
      if (PT_FIXED_LEN_BYTE_ARRAY == element.physical_type_) {
        column.source_type_name_ = "FIXED_LEN_BYTE_ARRAY(" + std::to_string(element.type_length_) + ")";
      } else if (CV_UTF8 == element.converted_type_ || LA_STRING == element.logical_annotation_) {
        column.source_type_name_ = "BYTE_ARRAY/UTF8";
      } else {
        column.source_type_name_ = "BYTE_ARRAY";
      }
    } else {
      ret = OB_NOT_SUPPORTED;
    }
    if (OB_SUCC(ret)) {
      column.source_name_ = element.name_;
      column.column_name_ = unique_name(element.name_, columns);
      column.nullable_ = 1 == element.repetition_;
      columns.push_back(column);
    }
  }
  for (size_t group_idx = 0; OB_SUCC(ret) && group_idx < meta.row_groups_.size(); ++group_idx) {
    const RowGroupMeta &group = meta.row_groups_[group_idx];
    if (group.columns_.size() != columns.size()
        || group.num_rows_ > 1024L * 1024L
        || (!columns.empty()
            && group.num_rows_ > 1024L * 1024L / static_cast<int64_t>(columns.size()))) {
      ret = OB_NOT_SUPPORTED;
    }
  }
  int64_t total_rows = 0;
  for (size_t i = 0; OB_SUCC(ret) && i < meta.row_groups_.size(); ++i) {
    if (meta.row_groups_[i].num_rows_ > meta.num_rows_ - total_rows) ret = OB_INVALID_DATA;
    else total_rows += meta.row_groups_[i].num_rows_;
  }
  if (OB_SUCC(ret) && total_rows != meta.num_rows_) ret = OB_INVALID_DATA;
  return ret;
}

int open_verified(const std::string &path, const uint64_t expected_device,
                  const uint64_t expected_inode, const int64_t expected_size,
                  const int64_t expected_mtime_ns, int &fd)
{
  int ret = OB_SUCCESS;
  common::ObPlatformFileStat st;
#ifdef _WIN32
  const int open_flags = O_RDONLY;
#else
  const int open_flags = O_RDONLY | O_CLOEXEC | O_NOFOLLOW;
#endif
  fd = common::ob_open_utf8(path.c_str(), open_flags, 0);
  if (fd < 0 || 0 != common::ob_fstat_utf8(fd, st)
      || !common::ob_stat_is_file(st.mode)) {
    if (fd >= 0) common::ob_close_fd(fd);
    fd = -1;
    ret = OB_FILE_NOT_OPENED;
  } else {
    const int64_t mtime_ns = st.mtime_sec * 1000000000L + st.mtime_nsec;
    if ((0 != expected_device && st.dev != expected_device)
        || (0 != expected_inode && st.inode != expected_inode)
        || (expected_size >= 0 && st.size != expected_size)
        || (expected_mtime_ns >= 0 && mtime_ns != expected_mtime_ns)) {
      common::ob_close_fd(fd); fd = -1; ret = OB_SCHEMA_EAGAIN;
    }
  }
  return ret;
}

struct PageHeader
{
  PageHeader()
    : type_(-1), uncompressed_size_(-1), compressed_size_(-1), num_values_(-1),
      encoding_(-1), definition_encoding_(-1), repetition_encoding_(-1),
      num_nulls_(0), num_rows_(-1), definition_length_(0), repetition_length_(0),
      is_compressed_(true)
  {}
  int32_t type_;
  int32_t uncompressed_size_;
  int32_t compressed_size_;
  int32_t num_values_;
  int32_t encoding_;
  int32_t definition_encoding_;
  int32_t repetition_encoding_;
  int32_t num_nulls_;
  int32_t num_rows_;
  int32_t definition_length_;
  int32_t repetition_length_;
  bool is_compressed_;
};

bool parse_data_page_header(CompactCursor &cursor, PageHeader &header)
{
  bool ok = true;
  int16_t last = 0, id = 0;
  uint8_t type = 0;
  do {
    ok = cursor.read_field(last, id, type);
    int64_t value = 0;
    if (!ok || CT_STOP == type) {
    } else if (1 == id && read_integer(cursor, type, value)) {
      header.num_values_ = static_cast<int32_t>(value);
    } else if (2 == id && read_integer(cursor, type, value)) {
      header.encoding_ = static_cast<int32_t>(value);
    } else if (3 == id && read_integer(cursor, type, value)) {
      header.definition_encoding_ = static_cast<int32_t>(value);
    } else if (4 == id && read_integer(cursor, type, value)) {
      header.repetition_encoding_ = static_cast<int32_t>(value);
    } else {
      ok = cursor.skip(type);
    }
  } while (ok && CT_STOP != type);
  return ok && header.num_values_ >= 0 && header.encoding_ >= 0;
}

bool parse_dictionary_page_header(CompactCursor &cursor, PageHeader &header)
{
  bool ok = true;
  int16_t last = 0, id = 0;
  uint8_t type = 0;
  do {
    ok = cursor.read_field(last, id, type);
    int64_t value = 0;
    if (!ok || CT_STOP == type) {
    } else if (1 == id && read_integer(cursor, type, value)) {
      header.num_values_ = static_cast<int32_t>(value);
    } else if (2 == id && read_integer(cursor, type, value)) {
      header.encoding_ = static_cast<int32_t>(value);
    } else {
      ok = cursor.skip(type);
    }
  } while (ok && CT_STOP != type);
  return ok && header.num_values_ >= 0 && header.encoding_ >= 0;
}

bool parse_data_page_v2_header(CompactCursor &cursor, PageHeader &header)
{
  bool ok = true;
  int16_t last = 0, id = 0;
  uint8_t type = 0;
  do {
    ok = cursor.read_field(last, id, type);
    int64_t value = 0;
    if (!ok || CT_STOP == type) {
    } else if (1 == id && read_integer(cursor, type, value)) {
      header.num_values_ = static_cast<int32_t>(value);
    } else if (2 == id && read_integer(cursor, type, value)) {
      header.num_nulls_ = static_cast<int32_t>(value);
    } else if (3 == id && read_integer(cursor, type, value)) {
      header.num_rows_ = static_cast<int32_t>(value);
    } else if (4 == id && read_integer(cursor, type, value)) {
      header.encoding_ = static_cast<int32_t>(value);
    } else if (5 == id && read_integer(cursor, type, value)) {
      header.definition_length_ = static_cast<int32_t>(value);
    } else if (6 == id && read_integer(cursor, type, value)) {
      header.repetition_length_ = static_cast<int32_t>(value);
    } else if (7 == id && (CT_TRUE == type || CT_FALSE == type)) {
      header.is_compressed_ = CT_TRUE == type;
    } else {
      ok = cursor.skip(type);
    }
  } while (ok && CT_STOP != type);
  return ok && header.num_values_ >= 0 && header.num_rows_ >= 0 && header.encoding_ >= 0
         && header.definition_length_ >= 0 && header.repetition_length_ >= 0;
}

bool parse_page_header(const uint8_t *data, const size_t size,
                       PageHeader &header, size_t &consumed)
{
  CompactCursor cursor(data, size);
  bool ok = true;
  int16_t last = 0, id = 0;
  uint8_t type = 0;
  do {
    ok = cursor.read_field(last, id, type);
    int64_t value = 0;
    if (!ok || CT_STOP == type) {
    } else if (1 == id && read_integer(cursor, type, value)) {
      header.type_ = static_cast<int32_t>(value);
    } else if (2 == id && read_integer(cursor, type, value)) {
      header.uncompressed_size_ = static_cast<int32_t>(value);
    } else if (3 == id && read_integer(cursor, type, value)) {
      header.compressed_size_ = static_cast<int32_t>(value);
    } else if (5 == id && CT_STRUCT == type) {
      ok = parse_data_page_header(cursor, header);
    } else if (7 == id && CT_STRUCT == type) {
      ok = parse_dictionary_page_header(cursor, header);
    } else if (8 == id && CT_STRUCT == type) {
      ok = parse_data_page_v2_header(cursor, header);
    } else {
      ok = cursor.skip(type);
    }
  } while (ok && CT_STOP != type);
  consumed = cursor.pos_;
  return ok && header.type_ >= 0 && header.uncompressed_size_ >= 0
         && header.compressed_size_ >= 0;
}

// Keep the probe for successive small pages. Refill from the current header
// only when it is outside the window or straddles the end of the window.
class PageHeaderWindow
{
public:
  int read(int fd, int64_t offset, int64_t chunk_end, PageHeader &header, size_t &size)
  {
    int ret = OB_SUCCESS;
    if (offset >= start_ && static_cast<uint64_t>(offset - start_) < bytes_.size()) {
      const size_t pos = static_cast<size_t>(offset - start_);
      if (parse_page_header(bytes_.data() + pos, bytes_.size() - pos, header, size)) {
        return ret;
      } else if (start_ + static_cast<int64_t>(bytes_.size()) == chunk_end) {
        return OB_INVALID_DATA;
      }
      header = PageHeader{};
    }
    start_ = offset;
    bytes_.resize(std::min<int64_t>(chunk_end - offset, 1024 * 1024));
    if (OB_FAIL(pread_all(fd, offset, bytes_.data(), bytes_.size()))) {
    } else if (!parse_page_header(bytes_.data(), bytes_.size(), header, size)) {
      ret = OB_INVALID_DATA;
    }
    return ret;
  }

private:
  int64_t start_ = 0;
  std::vector<uint8_t> bytes_;
};

} // namespace

class ObParquetReader::Impl
{
public:
  Impl() : fd_(-1), file_size_(0), meta_(), columns_(), projected_columns_(),
           row_group_idx_(0), row_idx_(0), decoded_() {}
  ~Impl() { close(); }
  void close()
  {
    source_.reset();
    if (fd_ >= 0) common::ob_close_fd(fd_);
    fd_ = -1;
    file_size_ = 0;
    meta_ = FileMeta();
    columns_.clear();
    projected_columns_.clear();
    decoded_.clear();
    row_group_idx_ = 0;
    row_idx_ = 0;
  }
  int load_row_group();
  int decode_column(const RowGroupMeta &group, const size_t column_idx,
                    std::vector<ObFileCell> &values, size_t &remaining_bytes);

  std::optional<rust::Box<file_sql::ParquetSource>> source_;
  int fd_;
  int64_t file_size_;
  FileMeta meta_;
  std::vector<ObFileColumnSchema> columns_;
  std::vector<bool> projected_columns_;
  size_t row_group_idx_;
  int64_t row_idx_;
  std::vector<std::vector<ObFileCell> > decoded_;
};

int ObParquetReader::Impl::load_row_group()
{
  int ret = OB_SUCCESS;
  row_idx_ = 0;
  decoded_.clear();
  decoded_.resize(columns_.size());
  size_t remaining_bytes = 64U * 1024U * 1024U;
  if (row_group_idx_ >= meta_.row_groups_.size()) {
    ret = OB_ITER_END;
  } else {
    const RowGroupMeta &group = meta_.row_groups_[row_group_idx_];
    for (size_t i = 0; OB_SUCC(ret) && i < columns_.size(); ++i) {
      if (!projected_columns_[i]) {
        // The row group cursor is driven by metadata; no bytes from this column
        // chunk are read when the column is not referenced by the SQL plan.
      } else if (OB_FAIL(decode_column(group, i, decoded_[i], remaining_bytes))) {
        LOG_WARN("failed to decode parquet column", K(ret), K(i), K(row_group_idx_));
      } else if (decoded_[i].size() != static_cast<size_t>(group.num_rows_)) {
        ret = OB_INVALID_DATA;
      }
    }
  }
  return ret;
}

int ObParquetReader::Impl::decode_column(const RowGroupMeta &group, const size_t column_idx,
                                         std::vector<ObFileCell> &values, size_t &remaining_bytes)
{
  int ret = OB_SUCCESS;
  values.clear();
  if (column_idx >= group.columns_.size() || column_idx >= meta_.schema_.size()) {
    ret = OB_INVALID_DATA;
  } else {
    const ColumnMeta &column = group.columns_[column_idx];
    const SchemaElement &schema = meta_.schema_[column_idx];
    int64_t offset = column.dictionary_page_offset_ >= 0
                   ? std::min(column.dictionary_page_offset_, column.data_page_offset_)
                   : column.data_page_offset_;
    if (offset < 4 || offset > file_size_ || column.total_compressed_size_ < 0
        || column.total_compressed_size_ > file_size_ - offset || column.num_values_ != group.num_rows_) {
      return OB_INVALID_DATA;
    }
    const int64_t chunk_end = offset + column.total_compressed_size_;
    if (static_cast<uint64_t>(group.num_rows_) > remaining_bytes / sizeof(ObFileCell)) {
      return OB_SIZE_OVERFLOW;
    }
    remaining_bytes -= group.num_rows_ * sizeof(ObFileCell);
    // Enforce the SQL scan limits before the format library allocates a page.
    PageHeaderWindow headers;
    while (OB_SUCC(ret) && offset < chunk_end) {
      PageHeader header;
      size_t header_size = 0;
      if (OB_FAIL(THIS_WORKER.check_status())) {
      } else if (OB_FAIL(headers.read(fd_, offset, chunk_end, header, header_size))) {
      } else if (header.compressed_size_ < 0 || header.uncompressed_size_ < 0
                 || header.compressed_size_ > 64 * 1024 * 1024
                 || header.uncompressed_size_ > 64 * 1024 * 1024
                 || header.num_values_ > 1024 * 1024
                 || header_size > static_cast<size_t>(chunk_end - offset)
                 || static_cast<size_t>(header.compressed_size_) > chunk_end - offset - header_size) {
        ret = OB_SIZE_OVERFLOW;
      } else {
        offset += header_size + header.compressed_size_;
      }
    }
    if (OB_SUCC(ret)) {
      const auto result = (*source_)->column(row_group_idx_, column_idx, group.num_rows_, remaining_bytes);
      if (!result.valid || result.cells.size() != static_cast<size_t>(group.num_rows_)) {
        return OB_INVALID_DATA;
      }
      values.reserve(result.cells.size());
      for (const auto &source : result.cells) {
        ObFileCell &cell = values.emplace_back();
        cell.is_null_ = !source.present;
        if (cell.is_null_) continue;
        switch (columns_[column_idx].type_) {
          case ObFileColumnType::BOOLEAN: cell.bool_value_ = source.integer != 0; break;
          case ObFileColumnType::BIGINT:
            cell.int_value_ = CV_UINT32 == schema.converted_type_
                || (LA_INTEGER == schema.logical_annotation_ && !schema.integer_signed_ && schema.integer_bit_width_ == 32)
                ? static_cast<int64_t>(static_cast<uint32_t>(source.integer)) : source.integer;
            break;
          case ObFileColumnType::DOUBLE: cell.double_value_ = source.real; break;
          case ObFileColumnType::DATE: cell.date_value_ = static_cast<int32_t>(source.integer); break;
          case ObFileColumnType::DATETIME:
            if (CV_TIMESTAMP_MILLIS == schema.converted_type_ || LA_TIMESTAMP_MILLIS == schema.logical_annotation_) {
              if (source.integer > std::numeric_limits<int64_t>::max() / 1000
                  || source.integer < std::numeric_limits<int64_t>::min() / 1000) return OB_SIZE_OVERFLOW;
              cell.datetime_value_ = source.integer * 1000;
            } else if (LA_TIMESTAMP_NANOS == schema.logical_annotation_) {
              cell.datetime_value_ = source.integer / 1000;
            } else {
              cell.datetime_value_ = source.integer;
            }
            break;
          case ObFileColumnType::VARCHAR:
            if (source.bytes.size() > remaining_bytes) return OB_SIZE_OVERFLOW;
            remaining_bytes -= source.bytes.size();
            cell.string_value_.assign(source.bytes.begin(), source.bytes.end());
            break;
          default: return OB_NOT_SUPPORTED;
        }
      }
    }
  }
  return ret;
}

ObParquetReader::ObParquetReader() : impl_(new (std::nothrow) Impl()) {}
ObParquetReader::~ObParquetReader() {}

int ObParquetReader::infer_schema(const std::string &path,
                                  std::vector<ObFileColumnSchema> &columns,
                                  int64_t &row_count)
{
  int ret = OB_SUCCESS;
  int fd = -1;
  common::ObPlatformFileStat st;
  FileMeta meta;
  std::optional<rust::Box<file_sql::ParquetSource>> source;
  if (OB_FAIL(open_verified(path, 0, 0, -1, -1, fd))) {
    LOG_WARN("failed to open parquet file", K(ret));
  } else if (0 != common::ob_fstat_utf8(fd, st)) {
    ret = OB_IO_ERROR;
  } else if (OB_FAIL(read_file_metadata(fd, st.size, meta, source))) {
    LOG_WARN("failed to read parquet metadata", K(ret));
  } else if (OB_FAIL(map_schema(meta, columns))) {
    LOG_WARN("unsupported parquet schema", K(ret));
  } else {
    row_count = meta.num_rows_;
  }
  if (fd >= 0) common::ob_close_fd(fd);
  return ret;
}

int ObParquetReader::open(const std::string &path,
                          const std::vector<ObFileColumnSchema> &columns,
                          const uint64_t expected_device,
                          const uint64_t expected_inode,
                          const int64_t expected_file_size,
                          const int64_t expected_modified_time_ns,
                          const std::vector<bool> &projected_columns)
{
  int ret = OB_SUCCESS;
  if (!impl_) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    impl_->close();
    impl_->columns_ = columns;
    impl_->projected_columns_ = projected_columns;
    if (projected_columns.size() != columns.size()) {
      ret = OB_INVALID_ARGUMENT;
    }
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(open_verified(path, expected_device, expected_inode, expected_file_size,
                              expected_modified_time_ns, impl_->fd_))) {
      LOG_WARN("failed to open verified parquet file", K(ret));
    } else {
      common::ObPlatformFileStat st;
      if (0 != common::ob_fstat_utf8(impl_->fd_, st)) {
        ret = OB_IO_ERROR;
      } else {
        impl_->file_size_ = st.size;
      }
    }
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(read_file_metadata(impl_->fd_, impl_->file_size_, impl_->meta_, impl_->source_))) {
      LOG_WARN("failed to read parquet metadata", K(ret));
    } else {
      std::vector<ObFileColumnSchema> actual_columns;
      if (OB_FAIL(map_schema(impl_->meta_, actual_columns))) {
      } else if (actual_columns.size() != columns.size()) {
        ret = OB_SCHEMA_EAGAIN;
      } else {
        for (size_t i = 0; OB_SUCC(ret) && i < columns.size(); ++i) {
          if (actual_columns[i].source_name_ != columns[i].source_name_
              || actual_columns[i].type_ != columns[i].type_) {
            ret = OB_SCHEMA_EAGAIN;
          }
        }
      }
    }
  }
  if (OB_FAIL(ret) && impl_) impl_->close();
  return ret;
}

int ObParquetReader::get_next_row(std::vector<ObFileCell> &cells)
{
  int ret = OB_SUCCESS;
  if (!impl_ || impl_->fd_ < 0) {
    ret = OB_NOT_INIT;
  } else {
    while (OB_SUCC(ret)
           && (impl_->decoded_.empty()
               || impl_->row_idx_ >= impl_->meta_.row_groups_[impl_->row_group_idx_].num_rows_)) {
      if (!impl_->decoded_.empty()) {
        ++impl_->row_group_idx_;
      }
      if (impl_->row_group_idx_ >= impl_->meta_.row_groups_.size()) {
        ret = OB_ITER_END;
      } else if (OB_FAIL(impl_->load_row_group())) {
        LOG_WARN("failed to load parquet row group", K(ret), K(impl_->row_group_idx_));
      }
    }
    if (OB_SUCC(ret)) {
      cells.assign(impl_->columns_.size(), ObFileCell());
      for (size_t i = 0; i < impl_->columns_.size(); ++i) {
        if (impl_->projected_columns_[i]) {
          cells[i] = impl_->decoded_[i][impl_->row_idx_];
        }
      }
      ++impl_->row_idx_;
    }
  }
  return ret;
}

int ObParquetReader::rescan()
{
  int ret = OB_SUCCESS;
  if (!impl_ || impl_->fd_ < 0) ret = OB_NOT_INIT;
  else {
    impl_->row_group_idx_ = 0;
    impl_->row_idx_ = 0;
    impl_->decoded_.clear();
  }
  return ret;
}

void ObParquetReader::close()
{
  if (impl_) impl_->close();
}

} // namespace sql
} // namespace oceanbase
