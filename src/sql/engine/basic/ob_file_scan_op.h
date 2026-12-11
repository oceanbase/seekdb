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

#include <vector>

#ifdef _WIN32
#include "lib/utility/ob_platform_io.h"
#else
#include <dirent.h>
#endif

#include "sql/engine/ob_operator.h"
#include "sql/engine/basic/ob_file_scan_utils.h"

namespace oceanbase
{
namespace sql
{
class ObFileScanSpec : public ObOpSpec
{
  OB_UNIS_VERSION_V(1);
public:
  ObFileScanSpec(common::ObIAllocator &alloc, const ObPhyOperatorType type)
    : ObOpSpec(alloc, type), kind_(static_cast<int32_t>(ObFileTableKind::INVALID)),
      file_path_(), file_pattern_(), secure_file_priv_(), file_format_(static_cast<int32_t>(ObFileFormat::INVALID)),
      csv_delimiter_(','), csv_quote_('"'), csv_escape_('"'), csv_header_(true),
      all_varchar_(false), nullstr_(),
      device_(0), inode_(0), file_size_(0), modified_time_ns_(0),
      file_column_names_(alloc), file_column_types_(alloc),
      source_column_names_(alloc), source_original_names_(alloc),
      source_type_names_(alloc), source_column_types_(alloc), source_column_nullable_(alloc),
      output_column_idxs_(alloc), column_exprs_(alloc)
  {}

  int32_t kind_;
  common::ObString file_path_;
  common::ObString file_pattern_;
  common::ObString secure_file_priv_;
  int32_t file_format_;
  char csv_delimiter_;
  char csv_quote_;
  char csv_escape_;
  bool csv_header_;
  bool all_varchar_;
  common::ObString nullstr_;
  uint64_t device_;
  uint64_t inode_;
  int64_t file_size_;
  int64_t modified_time_ns_;
  common::ObFixedArray<common::ObString, common::ObIAllocator> file_column_names_;
  common::ObFixedArray<int32_t, common::ObIAllocator> file_column_types_;
  common::ObFixedArray<common::ObString, common::ObIAllocator> source_column_names_;
  common::ObFixedArray<common::ObString, common::ObIAllocator> source_original_names_;
  common::ObFixedArray<common::ObString, common::ObIAllocator> source_type_names_;
  common::ObFixedArray<int32_t, common::ObIAllocator> source_column_types_;
  common::ObFixedArray<int8_t, common::ObIAllocator> source_column_nullable_;
  common::ObFixedArray<int64_t, common::ObIAllocator> output_column_idxs_;
  common::ObFixedArray<ObExpr *, common::ObIAllocator> column_exprs_;
};

class ObFileScanOp : public ObOperator
{
public:
  ObFileScanOp(ObExecContext &ctx, const ObOpSpec &spec, ObOpInput *input)
    : ObOperator(ctx, spec, input), reader_(), cells_(), batch_cells_(), directory_(nullptr),
      schema_row_idx_(0)
  {}
  virtual ~ObFileScanOp()
  {
    if (directory_ != nullptr) {
#ifdef _WIN32
      common::ob_closedir_utf8(directory_);
#else
      closedir(directory_);
#endif
    }
  }

  virtual int inner_open() override;
  virtual int inner_get_next_row() override;
  virtual int inner_get_next_batch(const int64_t max_row_cnt) override;
  virtual int inner_rescan() override;
  virtual int inner_close() override;
  virtual void destroy() override { this->~ObFileScanOp(); }

private:
  int open_scan();
  int open_directory();
  int verify_file_fingerprint();
  int get_next_scan_row();
  int get_next_schema_row();
  int get_next_list_row();
  int project_cells();
  int write_cell(const ObFileCell &cell, ObFileColumnType type, ObDatum &datum);
  const ObFileScanSpec &file_spec() const
  { return static_cast<const ObFileScanSpec &>(spec_); }

private:
  ObFileScanReader reader_;
  std::vector<ObFileCell> cells_;
  std::vector<std::vector<ObFileCell> > batch_cells_;
#ifdef _WIN32
  common::ObPlatformDir *directory_;
#else
  DIR *directory_;
#endif
  int64_t schema_row_idx_;
};
} // namespace sql
} // namespace oceanbase
