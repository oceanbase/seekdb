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

#include <cstddef>
#include <cstdint>
#include <istream>
#include <memory>
#include <ostream>
#include <string>

#include "rust/cxx.h"

namespace oceanbase::vector_engine {

struct VsagStatus;

class VsagFilterCallback {
public:
  virtual ~VsagFilterCallback() = default;
  virtual bool test_id(std::int64_t id) = 0;
  virtual bool test_extra_info(const char *data) = 0;
};

class VsagLoggerCallback {
public:
  virtual ~VsagLoggerCallback() = default;
  virtual void set_level(std::int32_t level) = 0;
  virtual void trace(const std::string &message) = 0;
  virtual void debug(const std::string &message) = 0;
  virtual void info(const std::string &message) = 0;
  virtual void warn(const std::string &message) = 0;
  virtual void error(const std::string &message) = 0;
  virtual void critical(const std::string &message) = 0;
};

class VsagStream {
public:
  explicit VsagStream(std::istream &input) : input_(&input) {}
  explicit VsagStream(std::ostream &output) : output_(&output) {}

  std::istream &input() const { return *input_; }
  std::ostream &output() const { return *output_; }

private:
  std::istream *input_ = nullptr;
  std::ostream *output_ = nullptr;
};

class VsagBackend {
public:
  ~VsagBackend();
  VsagBackend(const VsagBackend &) = delete;
  VsagBackend &operator=(const VsagBackend &) = delete;

  VsagStatus build_dense(std::size_t dim, rust::Slice<const float> vectors,
                         rust::Slice<const std::int64_t> ids,
                         rust::Slice<const std::uint8_t> extra_info) noexcept;
  VsagStatus add_dense(std::size_t dim, rust::Slice<const float> vectors,
                       rust::Slice<const std::int64_t> ids,
                       rust::Slice<const std::uint8_t> extra_info) noexcept;
  VsagStatus build_sparse(rust::Slice<const std::uint32_t> lens,
                          rust::Slice<const std::uint32_t> dims,
                          rust::Slice<const float> vals,
                          rust::Slice<const std::int64_t> ids,
                          rust::Slice<const std::uint8_t> extra_info) noexcept;
  VsagStatus add_sparse(rust::Slice<const std::uint32_t> lens,
                        rust::Slice<const std::uint32_t> dims,
                        rust::Slice<const float> vals,
                        rust::Slice<const std::int64_t> ids,
                        rust::Slice<const std::uint8_t> extra_info) noexcept;
  std::int64_t element_count() const noexcept;
  std::uint64_t estimate_memory(std::uint64_t rows) const noexcept;
  VsagStatus search_dense(rust::Slice<const float> query, std::int64_t topk,
                          rust::Str parameters, std::uintptr_t filter,
                          bool reverse_filter, float valid_ratio,
                          bool need_extra_info, std::uintptr_t result_allocator,
                          std::uintptr_t iterator, std::uintptr_t &result_iterator,
                          bool iterative, bool last_search) noexcept;
  VsagStatus search_sparse(std::uint32_t len,
                           rust::Slice<const std::uint32_t> dims,
                           rust::Slice<const float> vals, std::int64_t topk,
                           rust::Str parameters, std::uintptr_t filter,
                           bool reverse_filter, float valid_ratio,
                           bool need_extra_info) noexcept;
  VsagStatus clear_search_result() noexcept;
  VsagStatus calculate_distances(rust::Slice<const float> query,
                                 rust::Slice<const std::int64_t> ids) noexcept;
  VsagStatus calculate_sparse_distances(
      std::uint32_t len, rust::Slice<const std::uint32_t> dims,
      rust::Slice<const float> vals, std::size_t count) noexcept;
  VsagStatus get_extra_info(rust::Slice<const std::int64_t> ids,
                            rust::Slice<std::uint8_t> output) const noexcept;
  VsagStatus vid_bound(std::int64_t &minimum, std::int64_t &maximum) const noexcept;
  VsagStatus set_immutable() noexcept;
  VsagStatus serialize(VsagStream &stream) const noexcept;
  VsagStatus deserialize(VsagStream &stream) noexcept;
  VsagStatus serialize_to_bytes() const noexcept;
  VsagStatus deserialize_from_bytes(rust::Slice<const std::uint8_t> bytes) noexcept;
  rust::Slice<const std::uint8_t> serialized_bytes() const noexcept;

  rust::Slice<const float> search_distances() const noexcept;
  rust::Slice<const std::int64_t> search_ids() const noexcept;
  rust::Slice<const std::uint8_t> search_extra_info(std::size_t bytes) const noexcept;
  std::int64_t search_size() const noexcept;
  rust::Slice<const float> calculated_distances() const noexcept;
  rust::String error_message() const noexcept;

private:
  struct Impl;
  std::unique_ptr<Impl> impl_;

  explicit VsagBackend(std::unique_ptr<Impl> impl);
  friend std::unique_ptr<VsagBackend> new_vsag_backend(
      rust::Str name, rust::Str parameters, std::uintptr_t allocator,
      VsagStatus &status) noexcept;
};

std::unique_ptr<VsagBackend> new_vsag_backend(
    rust::Str name, rust::Str parameters, std::uintptr_t allocator,
    VsagStatus &status) noexcept;
bool initialize_vsag(std::uintptr_t logger, std::int32_t level) noexcept;
void delete_vsag_iterator(std::uintptr_t iterator) noexcept;

} // namespace oceanbase::vector_engine
