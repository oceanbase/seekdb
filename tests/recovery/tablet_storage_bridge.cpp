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

#include <array>
#include <cstdlib>
#include <filesystem>
#include <iostream>
#include <string_view>
#include <vector>

#include "rust/tablet_storage.h"
#include "rust/transaction.h"
#include "rust/wal.h"

namespace tablet = oceanbase::storage::tablet_storage_rs;
namespace tx = oceanbase::transaction::transaction_rs;
namespace wal = oceanbase::wal::wal_rs;

static void require(bool ok, const char *operation)
{
  if (!ok) {
    std::cerr << "tablet storage integration failed at " << operation << '\n';
    std::exit(1);
  }
}

namespace oceanbase::wal::wal_rs
{
void publish_flush_ffi(uint8_t *, uint64_t, uint64_t)
{
  require(false, "WAL callback without a subscriber");
}

void report_fatal_ffi(rust::Str, rust::Str, int32_t error, Code code)
{
  std::cerr << "WAL error " << error << ", code " << static_cast<int>(code) << '\n';
  require(false, "WAL reported an I/O failure");
}
}

static std::string_view value(const tablet::Rows &batch, size_t index)
{
  const auto &range = batch.rows[index].value;
  return {reinterpret_cast<const char *>(batch.bytes.data() + range.offset), range.len};
}

int main()
{
  const auto *tmp = std::getenv("TEST_TMPDIR");
  require(tmp != nullptr, "test working directory");
  const auto wal_dir = (std::filesystem::path(tmp) / "wal").string();
  const auto tablet_dir = (std::filesystem::path(tmp) / "tablets").string();
  require(std::filesystem::create_directory(wal_dir), "create WAL directory");
  auto env = wal::create_env(wal_dir, 0);
  require(wal::start_env_ffi(*env) == wal::Code::Ok, "start WAL");
  auto stream = wal::create_env_stream_ffi(*env, {0, 0, 0, 0, 0}, 0);
  require(wal::status_ffi(*stream) == wal::Code::Ok, "create WAL stream");
  auto recovery = tx::open_transaction_recovery(*stream, {});
  require(recovery->status() == tx::Code::Ok, "open transaction recovery");
  require(recovery->seal(0) == tx::Code::Ok, "seal initial recovery");
  auto engine = tx::promote_transaction_recovery(std::move(recovery), 0);
  require(engine->status() == tx::Code::Ok, "promote initial recovery");
  constexpr uint64_t id = 42;

  const std::array<uint8_t, 4> input = {'a', 'A', 'b', 'B'};
  const std::array<tx::Write, 2> writes = {{
      {{0, 1}, {1, 1}, {}, tx::WriteKind::Insert},
      {{2, 1}, {3, 1}, {}, tx::WriteKind::Insert},
  }};
  const auto version = [&] {
    auto store = tablet::open_tablet_store(tablet_dir);
    require(store->open_status().storage == tablet::StorageCode::Ok, "open tablet store");
    require(store->check_empty().storage == tablet::StorageCode::Ok, "new store is empty");
    require(store->tablet_root(id).status.storage == tablet::StorageCode::NotRegistered,
        "unregistered tablet");
    require(store->register_tablet(id).storage == tablet::StorageCode::Ok, "register tablet");
    require(store->advance_tablet_sequence(*engine, id, 40, 60'000'000).storage == tablet::StorageCode::Ok,
        "advance sequence past imported row IDs");
    require(store->advance_tablet_sequence(*engine, id, 3, 60'000'000).storage == tablet::StorageCode::Ok,
        "repeat an older sequence transfer");
    const auto version = [&] {
      auto txn = engine->begin(false, false, 60'000'000, 0, true);
      auto statement = engine->begin_statement(*txn);
      const auto inserted = store->insert_rows(*engine, *txn, *statement, {id, 0},
          {writes.data(), writes.size()}, {input.data(), input.size()});
      require(inserted.status.storage == tablet::StorageCode::Ok && inserted.applied_rows == 2, "insert rows");
      require(engine->end_statement(*txn, *statement, false) == tx::Code::Ok, "end statement");
      auto committed = engine->commit_with_storage(*txn);
      require(committed->status() == tx::Code::Ok && committed->version() != 0, "commit rows");
      return committed->version();
    }();
    const auto expired = store->flush_tablet(*engine, id, 0, 0);
    require(expired.status.storage == tablet::StorageCode::TimedOut && store->tablet_root(id).through == 0,
        "expired flush leaves the previous root in place");
    const auto coverage = store->flush_tablet(*engine, id, 0, 60'000'000);
    require(coverage.status.storage == tablet::StorageCode::Ok && coverage.published_through >= version,
        "flush tablet");
    require(store->resume_reclamation(*engine, id, 60'000'000).storage == tablet::StorageCode::Ok,
        "resume reclamation from the installed root");
    return version;
  }();

  auto reopened = tablet::open_tablet_store(tablet_dir);
  require(reopened->check_empty().storage == tablet::StorageCode::StaleRoot,
      "persisted tablet prevents bootstrap");
  require(reopened->tablet_root(id).through >= version, "reopen root");
  uint64_t sequence = 0;
  require(reopened->tablet_sequence_upper_bound(id, sequence).storage == tablet::StorageCode::Ok &&
      sequence == 40, "reopen the advanced sequence");
  const auto reservation = reopened->reserve_tablet_sequence(*engine, id, 2, 60'000'000);
  require(reservation.status.storage == tablet::StorageCode::Ok &&
      reservation.start == 40 && reservation.end_exclusive == 42, "reserve after the transferred sequence");
  auto snapshot = engine->read_current();
  const std::array<tablet::ByteRange, 2> keys = {{{2, 1}, {0, 1}}};
  auto read = reopened->pin_read(*snapshot, id);
  require(read->read_status().storage == tablet::StorageCode::Ok, "pin read");
  size_t rows = 0;
  require(read->count_rows(2, rows).storage == tablet::StorageCode::Ok && rows == 2,
      "count visible rows after reopening the root");
  require(read->count_rows(1, rows).storage == tablet::StorageCode::Unsupported && rows == 2,
      "a count over budget leaves the output untouched");
  const auto point = read->get_many({input.data(), input.size()},
      {keys.data(), keys.size()});
  require(point.status.storage == tablet::StorageCode::Ok && point.rows.size() == 2 &&
      point.rows[0].version == version && value(point, 0) == "B" && value(point, 1) == "A",
      "read physical rows in request order");
  const auto scan = read->scan_page(tablet::BoundKind::Unbounded, {},
      tablet::BoundKind::Unbounded, {}, true, 1, tablet::ScanScope::All);
  require(scan.status.storage == tablet::StorageCode::Ok && scan.rows.size() == 1 &&
      value(scan, 0) == "B", "reverse range with limit");
  const auto next = read->scan_page(tablet::BoundKind::Unbounded, {},
      tablet::BoundKind::Excluded, {input.data() + 2, 1}, true, 1, tablet::ScanScope::All);
  require(next.status.storage == tablet::StorageCode::Ok && next.rows.size() == 1 &&
      value(next, 0) == "A", "reverse range resumes after the prior page");

  // Two large writes split into different redo batches. The second key is
  // already on disk and the first belongs to this statement until rollback.
  constexpr size_t row_bytes = 2 * 1024 * 1024;
  std::vector<uint8_t> wide(2 + 2 * row_bytes, 'X');
  wide[0] = 'c';
  wide[1] = 'a';
  const std::array<tx::Write, 2> inserts = {{
      {{0, 1}, {2, row_bytes}, {}, tx::WriteKind::Insert},
      {{1, 1}, {2 + row_bytes, row_bytes}, {}, tx::WriteKind::Insert},
  }};
  auto txn = engine->begin(false, false, 60'000'000, 0, true);
  auto statement = engine->begin_statement(*txn);
  const auto duplicate = reopened->insert_rows(*engine, *txn, *statement, {id, 0},
      {inserts.data(), inserts.size()}, {wide.data(), wide.size()});
  require(duplicate.status.storage == tablet::StorageCode::Transaction &&
      duplicate.status.transaction == tx::Code::DuplicateKey &&
      duplicate.duplicate_row == 1 && duplicate.applied_rows == 1, "disk duplicate after applied prefix");
  require(engine->end_statement(*txn, *statement, true) == tx::Code::Ok, "rollback insert statement");
  auto committed = engine->commit_with_storage(*txn);
  require(committed->status() == tx::Code::Ok, "commit after statement rollback");
  const auto after = engine->read_current();
  auto current = reopened->pin_read(*after, id);
  const tablet::ByteRange absent_key{0, 1};
  const auto rolled_back = current->get_many({wide.data(), wide.size()}, {&absent_key, 1});
  require(rolled_back.status.storage == tablet::StorageCode::Ok &&
      rolled_back.rows.size() == 1 && !rolled_back.rows[0].found, "rolled back prefix is absent");

  const auto checkpoint = engine->checkpoint(UINT64_MAX);
  require(checkpoint->status() == tx::Code::Ok, "transaction checkpoint");
  auto restored = tx::open_transaction_recovery(*stream, checkpoint->bytes());
  require(restored->status() == tx::Code::Ok, "reopen checkpoint");
  const auto required = restored->required_physical_tablets();
  require(required.size() == 1 && required[0] == id, "checkpoint depends on the evicted tablet");
  require(restored->validate_physical_coverage({}) == tx::Code::PhysicalMergeRequired,
      "checkpoint refuses an absent physical root");
  const auto root = reopened->tablet_root(id);
  const tx::TabletCoverage proof{id, 0, root.through, root.replay_lsn};
  require(root.status.storage == tablet::StorageCode::Ok &&
      restored->validate_physical_coverage({&proof, 1}) == tx::Code::Ok,
      "checkpoint accepts coverage from the reopened Rust root");
  return 0;
}
