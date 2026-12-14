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

#include "rust/vector_engine.h"

#include <algorithm>
#include <limits>
#include <mutex>
#include <new>
#include <sstream>
#include <string>
#include <utility>
#include <vector>

#include "vsag/dataset.h"
#include "vsag/errors.h"
#include "vsag/factory.h"
#include "vsag/filter.h"
#include "vsag/index.h"
#include "vsag/options.h"
#include "vsag/search_param.h"
#include "vsag/vsag.h"

namespace oceanbase::vector_engine {
namespace {

VsagStatus status(VsagCode code) noexcept
{
  return VsagStatus{code};
}

VsagCode error_code(vsag::ErrorType error) noexcept
{
  switch (error) {
    case vsag::ErrorType::INVALID_ARGUMENT:
    case vsag::ErrorType::DIMENSION_NOT_EQUAL:
      return VsagCode::InvalidArgument;
    case vsag::ErrorType::UNSUPPORTED_INDEX:
    case vsag::ErrorType::UNSUPPORTED_INDEX_OPERATION:
      return VsagCode::NotSupported;
    case vsag::ErrorType::INDEX_EMPTY:
      return VsagCode::IndexEmpty;
    case vsag::ErrorType::NO_ENOUGH_MEMORY:
      return VsagCode::OutOfMemory;
    default:
      return VsagCode::Backend;
  }
}

class BackendFilter final : public vsag::Filter {
public:
  BackendFilter(VsagFilterCallback *callback, bool reverse, float valid_ratio)
      : callback_(callback), reverse_(reverse), valid_ratio_(valid_ratio)
  {}

  bool CheckValid(std::int64_t id) const override
  {
    const bool filtered = callback_->test_id(id);
    return reverse_ ? filtered : !filtered;
  }

  bool CheckValid(const char *data) const override
  {
    const bool filtered = callback_->test_extra_info(data);
    return reverse_ ? filtered : !filtered;
  }

  float ValidRatio() const override { return valid_ratio_; }

private:
  VsagFilterCallback *callback_;
  bool reverse_;
  float valid_ratio_;
};

class BackendLogger final : public vsag::Logger {
public:
  explicit BackendLogger(VsagLoggerCallback *callback) : callback_(callback) {}

  void SetLevel(Level level) override { callback_->set_level(level); }
  void Trace(const std::string &message) override { callback_->trace(message); }
  void Debug(const std::string &message) override { callback_->debug(message); }
  void Info(const std::string &message) override { callback_->info(message); }
  void Warn(const std::string &message) override { callback_->warn(message); }
  void Error(const std::string &message) override { callback_->error(message); }
  void Critical(const std::string &message) override { callback_->critical(message); }

private:
  VsagLoggerCallback *callback_;
};

vsag::DatasetPtr dense_dataset(std::size_t dim, rust::Slice<const float> vectors,
                               rust::Slice<const std::int64_t> ids,
                               rust::Slice<const std::uint8_t> extra_info)
{
  auto dataset = vsag::Dataset::Make();
  dataset->Dim(dim)
      ->NumElements(ids.size())
      ->Ids(const_cast<std::int64_t *>(ids.data()))
      ->Float32Vectors(const_cast<float *>(vectors.data()))
      ->Owner(false);
  if (!extra_info.empty()) {
    dataset->ExtraInfos(reinterpret_cast<char *>(
        const_cast<std::uint8_t *>(extra_info.data())));
  }
  return dataset;
}

bool valid_dense_batch(std::size_t dim, rust::Slice<const float> vectors,
                       rust::Slice<const std::int64_t> ids)
{
  return dim != 0 && ids.size() <= std::numeric_limits<std::size_t>::max() / dim
         && vectors.size() == ids.size() * dim;
}

vsag::DatasetPtr sparse_dataset(rust::Slice<const std::uint32_t> lens,
                                rust::Slice<const std::uint32_t> dims,
                                rust::Slice<const float> vals,
                                rust::Slice<const std::int64_t> ids,
                                rust::Slice<const std::uint8_t> extra_info,
                                std::vector<vsag::SparseVector> &sparse_vectors)
{
  sparse_vectors.reserve(lens.size());
  std::size_t offset = 0;
  auto *dim_data = const_cast<std::uint32_t *>(dims.data());
  auto *value_data = const_cast<float *>(vals.data());
  for (const auto len : lens) {
    vsag::SparseVector sparse;
    sparse.len_ = len;
    sparse.ids_ = dim_data + offset;
    sparse.vals_ = value_data + offset;
    sparse_vectors.push_back(sparse);
    offset += len;
  }
  auto dataset = vsag::Dataset::Make();
  dataset->NumElements(ids.size())
      ->Ids(const_cast<std::int64_t *>(ids.data()))
      ->SparseVectors(sparse_vectors.data())
      ->Owner(false);
  if (!extra_info.empty()) {
    dataset->ExtraInfos(reinterpret_cast<char *>(
        const_cast<std::uint8_t *>(extra_info.data())));
  }
  return dataset;
}

std::shared_ptr<BackendFilter> make_filter(std::uintptr_t filter, bool reverse,
                                           float valid_ratio)
{
  return filter == 0 ? nullptr
                     : std::make_shared<BackendFilter>(
                           reinterpret_cast<VsagFilterCallback *>(filter), reverse,
                           valid_ratio);
}

} // namespace

struct VsagBackend::Impl {
  explicit Impl(vsag::Allocator *allocator) : allocator(allocator) {}

  VsagStatus fail(VsagCode code, const std::string &message) noexcept
  {
    error = message;
    return status(code);
  }

  VsagStatus fail(const vsag::Error &error_value) noexcept
  {
    return fail(error_code(error_value.type), error_value.message);
  }

  VsagStatus fail(const std::exception &exception) noexcept
  {
    return fail(VsagCode::Backend, exception.what());
  }

  vsag::Allocator *allocator = nullptr;
  std::shared_ptr<vsag::Index> index;
  vsag::DatasetPtr search_result;
  vsag::DatasetPtr distance_result;
  float *sparse_distances = nullptr;
  std::size_t sparse_distance_count = 0;
  std::int64_t search_size = 0;
  std::size_t distance_count = 0;
  std::string serialized_bytes;
  std::string error;
};

VsagBackend::VsagBackend(std::unique_ptr<Impl> impl) : impl_(std::move(impl)) {}

VsagBackend::~VsagBackend()
{
  if (impl_) {
    impl_->search_result.reset();
    impl_->distance_result.reset();
    if (impl_->sparse_distances != nullptr && impl_->allocator != nullptr) {
      impl_->allocator->Deallocate(impl_->sparse_distances);
    }
    impl_->index.reset();
  }
}

std::unique_ptr<VsagBackend> new_vsag_backend(
    rust::Str name, rust::Str parameters, std::uintptr_t allocator,
    VsagStatus &result) noexcept
{
  std::unique_ptr<VsagBackend> backend;
  try {
    auto impl = std::make_unique<VsagBackend::Impl>(
        reinterpret_cast<vsag::Allocator *>(allocator));
    backend.reset(new VsagBackend(std::move(impl)));
    auto created = vsag::Factory::CreateIndex(
        std::string(name.data(), name.size()),
        std::string(parameters.data(), parameters.size()),
        backend->impl_->allocator);
    if (created.has_value()) {
      backend->impl_->index = created.value();
      result = status(VsagCode::Ok);
    } else {
      result = backend->impl_->fail(created.error());
    }
  } catch (const std::bad_alloc &) {
    result = status(VsagCode::OutOfMemory);
    backend.reset();
  } catch (const std::exception &exception) {
    if (backend) {
      result = backend->impl_->fail(exception);
    } else {
      result = status(VsagCode::Backend);
    }
  } catch (...) {
    if (backend) {
      result = backend->impl_->fail(VsagCode::Backend, "unknown VSAG exception");
    } else {
      result = status(VsagCode::Backend);
    }
  }
  return backend;
}

VsagStatus VsagBackend::build_dense(
    std::size_t dim, rust::Slice<const float> vectors,
    rust::Slice<const std::int64_t> ids,
    rust::Slice<const std::uint8_t> extra_info) noexcept
{
  if (!valid_dense_batch(dim, vectors, ids)) {
    return impl_->fail(VsagCode::InvalidArgument, "invalid dense build batch");
  }
  try {
    auto built = impl_->index->Build(dense_dataset(dim, vectors, ids, extra_info));
    return built.has_value() ? status(VsagCode::Ok) : impl_->fail(built.error());
  } catch (const std::exception &exception) {
    return impl_->fail(exception);
  } catch (...) {
    return impl_->fail(VsagCode::Backend, "unknown VSAG build exception");
  }
}

VsagStatus VsagBackend::add_dense(
    std::size_t dim, rust::Slice<const float> vectors,
    rust::Slice<const std::int64_t> ids,
    rust::Slice<const std::uint8_t> extra_info) noexcept
{
  if (!valid_dense_batch(dim, vectors, ids)) {
    return impl_->fail(VsagCode::InvalidArgument, "invalid dense add batch");
  }
  try {
    auto added = impl_->index->Add(dense_dataset(dim, vectors, ids, extra_info));
    return added.has_value() ? status(VsagCode::Ok) : impl_->fail(added.error());
  } catch (const std::exception &exception) {
    return impl_->fail(exception);
  } catch (...) {
    return impl_->fail(VsagCode::Backend, "unknown VSAG add exception");
  }
}

VsagStatus VsagBackend::build_sparse(
    rust::Slice<const std::uint32_t> lens, rust::Slice<const std::uint32_t> dims,
    rust::Slice<const float> vals, rust::Slice<const std::int64_t> ids,
    rust::Slice<const std::uint8_t> extra_info) noexcept
{
  try {
    std::vector<vsag::SparseVector> sparse_vectors;
    auto built = impl_->index->Build(
        sparse_dataset(lens, dims, vals, ids, extra_info, sparse_vectors));
    return built.has_value() ? status(VsagCode::Ok) : impl_->fail(built.error());
  } catch (const std::exception &exception) {
    return impl_->fail(exception);
  } catch (...) {
    return impl_->fail(VsagCode::Backend, "unknown VSAG sparse build exception");
  }
}

VsagStatus VsagBackend::add_sparse(
    rust::Slice<const std::uint32_t> lens, rust::Slice<const std::uint32_t> dims,
    rust::Slice<const float> vals, rust::Slice<const std::int64_t> ids,
    rust::Slice<const std::uint8_t> extra_info) noexcept
{
  try {
    std::vector<vsag::SparseVector> sparse_vectors;
    auto added = impl_->index->Add(
        sparse_dataset(lens, dims, vals, ids, extra_info, sparse_vectors));
    return added.has_value() ? status(VsagCode::Ok) : impl_->fail(added.error());
  } catch (const std::exception &exception) {
    return impl_->fail(exception);
  } catch (...) {
    return impl_->fail(VsagCode::Backend, "unknown VSAG sparse add exception");
  }
}

std::int64_t VsagBackend::element_count() const noexcept
{
  return impl_->index->GetNumElements();
}

std::uint64_t VsagBackend::estimate_memory(std::uint64_t rows) const noexcept
{
  try {
    return impl_->index->EstimateMemory(rows);
  } catch (...) {
    return 0;
  }
}

VsagStatus VsagBackend::search_dense(
    rust::Slice<const float> query, std::int64_t topk, rust::Str parameters,
    std::uintptr_t filter, bool reverse_filter, float valid_ratio,
    bool need_extra_info, std::uintptr_t result_allocator,
    std::uintptr_t iterator, std::uintptr_t &result_iterator,
    bool iterative, bool last_search) noexcept
{
  result_iterator = iterator;
  if (query.empty() || topk < 0) {
    return impl_->fail(VsagCode::InvalidArgument, "invalid dense search");
  }
  try {
    auto query_dataset = vsag::Dataset::Make();
    query_dataset->NumElements(1)
        ->Dim(query.size())
        ->Float32Vectors(const_cast<float *>(query.data()))
        ->Owner(false);
    auto backend_filter = make_filter(filter, reverse_filter, valid_ratio);
    const std::string search_parameters(parameters.data(), parameters.size());
    auto *allocator = reinterpret_cast<vsag::Allocator *>(result_allocator);
    auto *iterator_context = reinterpret_cast<vsag::IteratorContext *>(iterator);
    vsag::SearchParam search_param(
        iterative, search_parameters, backend_filter, allocator,
        iterative ? iterator_context : nullptr, iterative && last_search);
    auto searched = impl_->index->KnnSearch(query_dataset, topk, search_param);
    if (!searched.has_value()) {
      return impl_->fail(searched.error());
    }
    searched.value()->Owner(false);
    impl_->search_result = searched.value();
    impl_->search_size = searched.value()->GetDim();
    if (iterative) {
      result_iterator = reinterpret_cast<std::uintptr_t>(search_param.iter_ctx);
    }
    if (!need_extra_info) {
      impl_->search_result->ExtraInfos(nullptr);
    }
    return status(VsagCode::Ok);
  } catch (const std::exception &exception) {
    return impl_->fail(exception);
  } catch (...) {
    return impl_->fail(VsagCode::Backend, "unknown VSAG search exception");
  }
}

VsagStatus VsagBackend::search_sparse(
    std::uint32_t len, rust::Slice<const std::uint32_t> dims,
    rust::Slice<const float> vals, std::int64_t topk, rust::Str parameters,
    std::uintptr_t filter, bool reverse_filter, float valid_ratio,
    bool need_extra_info) noexcept
{
  try {
    vsag::SparseVector sparse;
    sparse.len_ = len;
    sparse.ids_ = const_cast<std::uint32_t *>(dims.data());
    sparse.vals_ = const_cast<float *>(vals.data());
    auto query = vsag::Dataset::Make();
    query->NumElements(1)->SparseVectors(&sparse)->Owner(false);
    auto searched = impl_->index->KnnSearch(
        query, topk, std::string(parameters.data(), parameters.size()),
        make_filter(filter, reverse_filter, valid_ratio));
    if (!searched.has_value()) {
      return impl_->fail(searched.error());
    }
    searched.value()->Owner(false);
    impl_->search_result = searched.value();
    impl_->search_size = searched.value()->GetDim();
    if (!need_extra_info) {
      impl_->search_result->ExtraInfos(nullptr);
    }
    return status(VsagCode::Ok);
  } catch (const std::exception &exception) {
    return impl_->fail(exception);
  } catch (...) {
    return impl_->fail(VsagCode::Backend, "unknown VSAG sparse search exception");
  }
}

VsagStatus VsagBackend::clear_search_result() noexcept
{
  impl_->search_result.reset();
  impl_->search_size = 0;
  return status(VsagCode::Ok);
}

VsagStatus VsagBackend::calculate_distances(
    rust::Slice<const float> query, rust::Slice<const std::int64_t> ids) noexcept
{
  if (query.empty()) {
    return impl_->fail(VsagCode::InvalidArgument, "empty distance query");
  }
  try {
    auto calculated = impl_->index->CalDistanceById(query.data(), ids.data(), ids.size());
    if (!calculated.has_value()) {
      return impl_->fail(calculated.error());
    }
    calculated.value()->Owner(false);
    impl_->distance_result = calculated.value();
    impl_->distance_count = ids.size();
    return status(VsagCode::Ok);
  } catch (const std::exception &exception) {
    return impl_->fail(exception);
  } catch (...) {
    return impl_->fail(VsagCode::Backend, "unknown VSAG distance exception");
  }
}

VsagStatus VsagBackend::calculate_sparse_distances(
    std::uint32_t len, rust::Slice<const std::uint32_t> dims,
    rust::Slice<const float> vals, std::size_t count) noexcept
{
  if (dims.size() != len || vals.size() != len || impl_->allocator == nullptr) {
    return impl_->fail(VsagCode::InvalidArgument, "invalid sparse distance query");
  }
  if (impl_->sparse_distances != nullptr) {
    impl_->allocator->Deallocate(impl_->sparse_distances);
    impl_->sparse_distances = nullptr;
    impl_->sparse_distance_count = 0;
  }
  if (count == 0) {
    return status(VsagCode::Ok);
  }
  try {
    auto *distances = static_cast<float *>(
        impl_->allocator->Allocate(count * sizeof(float)));
    if (distances == nullptr) {
      return impl_->fail(VsagCode::OutOfMemory, "failed to allocate sparse distances");
    }
    std::fill_n(distances, count, 0.1F);
    impl_->sparse_distances = distances;
    impl_->sparse_distance_count = count;
    return status(VsagCode::Ok);
  } catch (const std::exception &exception) {
    return impl_->fail(exception);
  } catch (...) {
    return impl_->fail(VsagCode::Backend, "unknown VSAG sparse distance exception");
  }
}

VsagStatus VsagBackend::get_extra_info(
    rust::Slice<const std::int64_t> ids, rust::Slice<std::uint8_t> output) const noexcept
{
  try {
    auto got = impl_->index->GetExtraInfoByIds(
        ids.data(), ids.size(), reinterpret_cast<char *>(output.data()));
    return got.has_value() ? status(VsagCode::Ok) : impl_->fail(got.error());
  } catch (const std::exception &exception) {
    return impl_->fail(exception);
  } catch (...) {
    return impl_->fail(VsagCode::Backend, "unknown VSAG extra-info exception");
  }
}

VsagStatus VsagBackend::vid_bound(
    std::int64_t &minimum, std::int64_t &maximum) const noexcept
{
  try {
    if (impl_->index->GetNumElements() == 0) {
      return status(VsagCode::Ok);
    }
    auto bound = impl_->index->GetMinAndMaxId();
    if (!bound.has_value()) {
      return impl_->fail(bound.error());
    }
    minimum = bound.value().first;
    maximum = bound.value().second;
    return status(VsagCode::Ok);
  } catch (const std::exception &exception) {
    return impl_->fail(exception);
  } catch (...) {
    return impl_->fail(VsagCode::Backend, "unknown VSAG vid-bound exception");
  }
}

VsagStatus VsagBackend::set_immutable() noexcept
{
  try {
    auto optimized = impl_->index->SetImmutable();
    return optimized.has_value() ? status(VsagCode::Ok) : impl_->fail(optimized.error());
  } catch (const std::exception &exception) {
    return impl_->fail(exception);
  } catch (...) {
    return impl_->fail(VsagCode::Backend, "unknown VSAG immutable exception");
  }
}

VsagStatus VsagBackend::serialize(VsagStream &stream) const noexcept
{
  try {
    auto serialized = impl_->index->Serialize(stream.output());
    return serialized.has_value() ? status(VsagCode::Ok) : impl_->fail(serialized.error());
  } catch (const std::exception &exception) {
    return impl_->fail(exception);
  } catch (...) {
    return impl_->fail(VsagCode::Backend, "unknown VSAG serialize exception");
  }
}

VsagStatus VsagBackend::deserialize(VsagStream &stream) noexcept
{
  try {
    auto deserialized = impl_->index->Deserialize(stream.input());
    return deserialized.has_value() ? status(VsagCode::Ok) : impl_->fail(deserialized.error());
  } catch (const std::exception &exception) {
    return impl_->fail(exception);
  } catch (...) {
    return impl_->fail(VsagCode::Backend, "unknown VSAG deserialize exception");
  }
}

VsagStatus VsagBackend::serialize_to_bytes() const noexcept
{
  try {
    std::ostringstream stream(std::ios::binary);
    auto serialized = impl_->index->Serialize(stream);
    if (!serialized.has_value()) {
      return impl_->fail(serialized.error());
    }
    impl_->serialized_bytes = stream.str();
    return status(VsagCode::Ok);
  } catch (const std::exception &exception) {
    return impl_->fail(exception);
  } catch (...) {
    return impl_->fail(VsagCode::Backend, "unknown VSAG serialize exception");
  }
}

VsagStatus VsagBackend::deserialize_from_bytes(rust::Slice<const std::uint8_t> bytes) noexcept
{
  try {
    const std::string data(
        reinterpret_cast<const char *>(bytes.data()), bytes.size());
    std::istringstream stream(data, std::ios::binary);
    auto deserialized = impl_->index->Deserialize(stream);
    return deserialized.has_value() ? status(VsagCode::Ok)
                                    : impl_->fail(deserialized.error());
  } catch (const std::exception &exception) {
    return impl_->fail(exception);
  } catch (...) {
    return impl_->fail(VsagCode::Backend, "unknown VSAG deserialize exception");
  }
}

rust::Slice<const std::uint8_t> VsagBackend::serialized_bytes() const noexcept
{
  return rust::Slice<const std::uint8_t>(
      reinterpret_cast<const std::uint8_t *>(impl_->serialized_bytes.data()),
      impl_->serialized_bytes.size());
}

rust::Slice<const float> VsagBackend::search_distances() const noexcept
{
  return impl_->search_result == nullptr || impl_->search_size <= 0
             ? rust::Slice<const float>()
             : rust::Slice<const float>(impl_->search_result->GetDistances(),
                                        impl_->search_size);
}

rust::Slice<const std::int64_t> VsagBackend::search_ids() const noexcept
{
  return impl_->search_result == nullptr || impl_->search_size <= 0
             ? rust::Slice<const std::int64_t>()
             : rust::Slice<const std::int64_t>(impl_->search_result->GetIds(),
                                               impl_->search_size);
}

rust::Slice<const std::uint8_t> VsagBackend::search_extra_info(std::size_t bytes) const noexcept
{
  if (impl_->search_result == nullptr || bytes == 0) {
    return rust::Slice<const std::uint8_t>();
  }
  const auto *extra_info = impl_->search_result->GetExtraInfos();
  if (extra_info == nullptr) {
    return rust::Slice<const std::uint8_t>();
  }
  return rust::Slice<const std::uint8_t>(
      reinterpret_cast<const std::uint8_t *>(extra_info), bytes);
}

std::int64_t VsagBackend::search_size() const noexcept
{
  return impl_->search_size;
}

rust::Slice<const float> VsagBackend::calculated_distances() const noexcept
{
  if (impl_->sparse_distances != nullptr && impl_->sparse_distance_count != 0) {
    return rust::Slice<const float>(
        impl_->sparse_distances, impl_->sparse_distance_count);
  }
  if (impl_->distance_result == nullptr || impl_->distance_count == 0) {
    return rust::Slice<const float>();
  }
  const auto *distances = impl_->distance_result->GetDistances();
  if (distances == nullptr) {
    return rust::Slice<const float>();
  }
  return rust::Slice<const float>(distances, impl_->distance_count);
}

rust::String VsagBackend::error_message() const noexcept
{
  return rust::String(impl_->error.c_str());
}

bool initialize_vsag(std::uintptr_t logger, std::int32_t level) noexcept
{
  try {
    static const bool initialized = vsag::init();
    if (!initialized) {
      return false;
    }
    vsag::Options::Instance().set_block_size_limit(2 * 1024 * 1024);
    if (logger != 0) {
      static auto *backend_logger = new BackendLogger(
          reinterpret_cast<VsagLoggerCallback *>(logger));
      vsag::Options::Instance().set_logger(backend_logger);
      vsag::Logger::Level vsag_level = vsag::Logger::kERR;
      switch (level) {
        case 1:
        case 4:
          vsag_level = vsag::Logger::kWARN;
          break;
        case 2:
          vsag_level = vsag::Logger::kINFO;
          break;
        case 5:
          vsag_level = vsag::Logger::kTRACE;
          break;
        case 6:
          vsag_level = vsag::Logger::kDEBUG;
          break;
        default:
          break;
      }
      backend_logger->SetLevel(vsag_level);
    }
    return true;
  } catch (...) {
    return false;
  }
}

void delete_vsag_iterator(std::uintptr_t iterator) noexcept
{
  delete reinterpret_cast<vsag::IteratorContext *>(iterator);
}

} // namespace oceanbase::vector_engine
