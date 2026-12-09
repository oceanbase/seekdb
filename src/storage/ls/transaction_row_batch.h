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

#include <bitset>
#include "lib/container/ob_se_array.h"
#include "lib/string/ob_sql_string.h"
#include "rust/transaction.h"

namespace oceanbase
{
namespace blocksstable
{
struct ObDatumRow;
struct ObDatumRowkey;
struct ObStorageDatum;
}
namespace share::schema
{
struct ObColDesc;
}
namespace storage
{
class ObITableReadInfo;
namespace tablet_storage_rs { struct BackfillBuildHandle; struct StoreHandle; struct InsertResult; struct Status; }

// Row keys use storage ordering and row values contain only column data.
class TransactionRowBatch
{
public:
  using InheritedKeys = std::bitset<common::OB_INNER_MAX_ROWKEY_COLUMN_NUMBER>;
  using WriteKind = transaction::transaction_rs::WriteKind;

  TransactionRowBatch(const common::ObIArray<share::schema::ObColDesc> &columns,
                      int64_t key_count, WriteKind mode, bool has_lob_key,
                      int64_t index_lob_inrow_threshold, const InheritedKeys &inherited_keys, bool owns_lobs = false)
    : columns_(columns), key_count_(key_count), mode_(mode),
      has_lob_key_(has_lob_key), index_lob_inrow_threshold_(index_lob_inrow_threshold),
      inherited_keys_(inherited_keys), owns_lobs_(owns_lobs)
  {}

  int64_t count() const { return writes_.count(); }
  void keep_prefix(int64_t count) { while (writes_.count() > count) writes_.pop_back(); }
  void reuse() { writes_.reuse(); bytes_.reuse(); }
  tablet_storage_rs::Status append_backfill(const tablet_storage_rs::BackfillBuildHandle &build, uint64_t tablet) const;

  static common::ObString outrow_locator(const blocksstable::ObStorageDatum &datum);
  int prepare_update_columns(const common::ObIArray<uint64_t> &ids);
  int append(const blocksstable::ObDatumRow &row, const blocksstable::ObDatumRow *old_row,
             int64_t deadline_us);
  transaction::transaction_rs::InsertResult insert_with_base(
      const transaction::transaction_rs::EngineHandle &engine,
      const transaction::transaction_rs::TransactionHandle &tx,
      const transaction::transaction_rs::StatementHandle &statement,
      transaction::transaction_rs::InsertProbe probe,
      ::rust::Slice<const uint8_t> present) const;
  transaction::transaction_rs::InsertResult insert_with_base(
      transaction::transaction_rs::WriteBranchHandle &writer,
      transaction::transaction_rs::InsertProbe probe,
      ::rust::Slice<const uint8_t> present) const;
  tablet_storage_rs::InsertResult insert_in_row_store(
      const tablet_storage_rs::StoreHandle &store,
      const transaction::transaction_rs::EngineHandle &engine,
      const transaction::transaction_rs::TransactionHandle &tx,
      const transaction::transaction_rs::StatementHandle &statement,
      transaction::transaction_rs::WriteTarget target) const;
  tablet_storage_rs::InsertResult insert_in_row_store(
      const tablet_storage_rs::StoreHandle &store,
      transaction::transaction_rs::WriteBranchHandle &writer,
      transaction::transaction_rs::WriteTarget target) const;
  transaction::transaction_rs::Code lock_statement_keys(
      transaction::transaction_rs::WriteBranchHandle &writer,
      transaction::transaction_rs::WriteTarget target, int64_t wait_us = -1) const;
  transaction::transaction_rs::Code lock_statement_keys(
      const transaction::transaction_rs::EngineHandle &engine,
      const transaction::transaction_rs::TransactionHandle &tx,
      const transaction::transaction_rs::StatementHandle &statement,
      transaction::transaction_rs::WriteTarget target) const;
  transaction::transaction_rs::Code write_statement(
      transaction::transaction_rs::WriteBranchHandle &writer,
      transaction::transaction_rs::WriteTarget target, int64_t wait_us,
      int64_t *affected_rows) const;
  transaction::transaction_rs::Code write_statement(
      const transaction::transaction_rs::EngineHandle &engine,
      const transaction::transaction_rs::TransactionHandle &tx,
      const transaction::transaction_rs::StatementHandle &statement,
      transaction::transaction_rs::WriteTarget target, int64_t *affected_rows) const;
  ::rust::Box<transaction::transaction_rs::LockReleaseHandle> watch_write_blocker(
      const transaction::transaction_rs::EngineHandle &engine,
      const transaction::transaction_rs::TransactionHandle &tx,
      const transaction::transaction_rs::StatementHandle &statement,
      transaction::transaction_rs::WriteTarget target) const;

  // Bound rows can include the storage MIN/MAX sentinels.
  static int encode_key(const blocksstable::ObStorageDatum *datums, int64_t count,
                        const common::ObIArray<share::schema::ObColDesc> &columns,
                        common::ObSqlString &key);
  static int encode_key(const blocksstable::ObDatumRowkey &rowkey, const ObITableReadInfo &read_info,
                        common::ObSqlString &key);
  // Decode the single unsigned key of a heap table. The caller knows the table kind.
  static int decode_heap_row_id(const common::ObString &key, int64_t &id);
  // Project by column ID. Columns absent from the stored row remain NOP.
  static int decode_row(::rust::Slice<const uint8_t> bytes,
                        const common::ObIArray<share::schema::ObColDesc> &projection,
                        common::ObIAllocator &allocator,
                        blocksstable::ObDatumRow &row, bool require_full_projection = false);
  static int decode_row_borrowed(::rust::Slice<const uint8_t> bytes,
                                 const common::ObIArray<share::schema::ObColDesc> &projection,
                                 common::ObIAllocator &allocator,
                                 blocksstable::ObDatumRow &row);
  // Apply the assigned columns to a physical row, leaving absent columns intact.
  static int apply_columns(::rust::Slice<const uint8_t> bytes,
                           const common::ObIArray<share::schema::ObColDesc> &projection,
                           common::ObIAllocator &allocator, blocksstable::ObDatumRow &row);

private:
  enum class DecodeMode { COPY, BORROW, APPLY };
  static int decode_row_impl(::rust::Slice<const uint8_t> bytes,
                             const common::ObIArray<share::schema::ObColDesc> &projection,
                             common::ObIAllocator &allocator,
                             blocksstable::ObDatumRow &row, bool require_full_projection, DecodeMode mode);

  int prepare_value_columns();

  const common::ObIArray<share::schema::ObColDesc> &columns_;
  const int64_t key_count_;
  const WriteKind mode_;
  const bool has_lob_key_;
  const int64_t index_lob_inrow_threshold_;
  const InheritedKeys inherited_keys_;
  const bool owns_lobs_;
  common::ObSEArray<int64_t, 16> value_columns_;
  common::ObSEArray<int64_t, 16> update_columns_;
  common::ObSqlString bytes_;
  common::ObSEArray<transaction::transaction_rs::Write, 32> writes_;
};

}
}
