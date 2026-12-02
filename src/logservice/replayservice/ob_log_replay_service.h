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

#pragma once

#include <atomic>
#include "lib/thread/threads.h"
#include "rust/wal.h"
#include "share/log/types/lsn.h"
#include "share/scn.h"

namespace oceanbase
{
namespace logservice
{
class ObILogStorage;

// The threads supply the storage runtime context for business redo.
class ReplayExecutor final : private lib::Threads
{
public:
  ReplayExecutor(::rust::Box<wal::wal_rs::ReplayHandle> runtime, ObILogStorage &storage,
                 int64_t threads);
  ~ReplayExecutor() override;
  int start() override;
  void stop() override;
  void wait() override { lib::Threads::wait(); }

  void set_paused(bool paused);
  int raise_limit(const share::SCN &scn);
  int wait_through(const wal::LSN &target, int64_t deadline_us);
  int seal_through(const wal::LSN &target);
  wal::wal_rs::ReplayProgress progress() const;

private:
  void run1() override;

  ::rust::Box<wal::wal_rs::ReplayHandle> runtime_;
  ObILogStorage &storage_;
  std::atomic<bool> started_{false};
};
}
}
