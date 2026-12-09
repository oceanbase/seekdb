// Copyright (c) 2026 OceanBase.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

#pragma once

#include <cstdint>
#include "rust/cxx.h"

namespace oceanbase::storage::tablet_storage_rs
{
class ITabletImageWriter
{
public:
  virtual ~ITabletImageWriter() = default;
  virtual bool write_image_bytes(rust::Slice<const uint8_t> bytes) = 0;
};

class ITabletImageReader
{
public:
  virtual ~ITabletImageReader() = default;
  // Zero indicates a complete stream. A negative result indicates a transport error.
  virtual int64_t read_image_bytes(rust::Slice<uint8_t> bytes) = 0;
};
} // namespace oceanbase::storage::tablet_storage_rs
