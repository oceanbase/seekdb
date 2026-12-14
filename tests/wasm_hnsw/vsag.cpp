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
#include <algorithm>
#include <array>
#include <chrono>
#include <fstream>
#include <iostream>
#include <numeric>
#include <pthread.h>
#include <random>
#include <thread>
#include <vsag/dataset.h>
#include <vsag/factory.h>
#include <vsag/index.h>
#include <vsag/vsag.h>
using Clock = std::chrono::steady_clock;
auto make_index() {
  auto created = vsag::Factory::CreateIndex(
      "hnsw",
      R"({"dim":768,"metric_type":"l2","dtype":"float32","use_old_serial_format":true,"hnsw":{"max_degree":16,"ef_construction":100}})");
  if (!created)
    throw std::runtime_error(created.error().message);
  auto index = created.value();
  return index;
}

void parallel_search(int workers) {
  auto index = make_index();
  {
    vsag::BinarySet blobs;
    for (std::string name : {"hnsw_data", "_meta"}) {
      std::ifstream input(name + ".bin", std::ios::binary | std::ios::ate);
      if (!input)
        throw std::runtime_error("missing graph");
      size_t size = input.tellg();
      vsag::Binary blob{std::shared_ptr<int8_t[]>(new int8_t[size]), size};
      input.seekg(0);
      if (!input.read(reinterpret_cast<char *>(blob.data.get()), size))
        throw std::runtime_error("short graph");
      blobs.Set(name, blob);
    }
    if (!index->Deserialize(blobs))
      throw std::runtime_error("cannot restore graph");
  }
  constexpr int nq = 256, dim = 768;
  std::vector<float> query(nq * dim);
  if (!std::ifstream("query.bin", std::ios::binary)
           .read(reinterpret_cast<char *>(query.data()), query.size() * 4))
    throw std::runtime_error("short queries");
  std::vector<std::array<int64_t, 10>> expected(nq);
  std::ifstream reference("native.txt");
  for (auto &row : expected) {
    int64_t ns;
    reference >> ns;
    for (auto &id : row)
      reference >> id;
    std::sort(row.begin(), row.end());
  }
  if (!reference)
    throw std::runtime_error("invalid reference");
  pthread_barrier_t gate;
  if (pthread_barrier_init(&gate, nullptr, workers + 1))
    throw std::runtime_error("barrier");
  std::vector<std::thread> threads;
  std::vector<int64_t> samples(workers * 5 * nq);
  for (int worker = 0; worker < workers; worker++) {
    threads.emplace_back([&, worker] {
      for (int round = -1; round < 5; round++) {
        if (round == 0) {
          pthread_barrier_wait(&gate);
          pthread_barrier_wait(&gate);
        }
        for (int j = 0; j < nq; j++) {
          int i = (j + worker * 37) % nq;
          auto start = Clock::now();
          auto q = vsag::Dataset::Make()
                       ->NumElements(1)
                       ->Dim(dim)
                       ->Float32Vectors(query.data() + dim * i)
                       ->Owner(false);
          auto result =
              index
                  ->KnnSearch(q, 10,
                              R"({"hnsw":{"ef_search":64,"skip_ratio":0.7}})")
                  .value();
          std::array<int64_t, 10> ids;
          if (result->GetDim() != 10)
            throw std::runtime_error("short result");
          std::copy_n(result->GetIds(), 10, ids.begin());
          if (round >= 0)
            samples[(worker * 5 + round) * nq + j] =
                std::chrono::duration_cast<std::chrono::nanoseconds>(
                    Clock::now() - start)
                    .count();
          std::sort(ids.begin(), ids.end());
          if (ids != expected[i])
            throw std::runtime_error("top10 mismatch");
        }
      }
      pthread_barrier_wait(&gate);
    });
  }
  pthread_barrier_wait(&gate);
  std::ifstream status("/proc/self/status");
  std::string key;
  while (status >> key && key != "VmRSS:") {
  }
  size_t kb = 0;
  status >> kb;
  auto start = Clock::now();
  pthread_barrier_wait(&gate);
  pthread_barrier_wait(&gate);
  double seconds = std::chrono::duration<double>(Clock::now() - start).count();
  for (auto &t : threads)
    t.join();
  pthread_barrier_destroy(&gate);
  std::sort(samples.begin(), samples.end());
  std::cout << "vsag," << workers << "," << kb / 1024 << ","
            << samples.size() / seconds << ","
            << samples[samples.size() / 2] / 1000. << ","
            << samples[samples.size() * 99 / 100] / 1000. << ",0" << std::endl;
}

int main(int argc, char **argv) {
  if (argc == 3 && std::string(argv[1]) == "--parallel") {
    int workers = std::stoi(argv[2]);
    if (workers < 1 || workers > 64)
      return 1;
    parallel_search(workers);
    return 0;
  }
  if (argc != 2 || std::stoi(argv[1]) < 64) {
    std::cerr << "Expected a vector count of at least 64\n";
    return 1;
  }
  const int n = std::stoi(argv[1]), dim = 768, nq = 256;
  std::mt19937 rng(17);
  std::normal_distribution<float> random;
  std::vector<float> base(size_t(n) * dim), query(nq * dim);
  std::vector<int64_t> ids(n);
  std::iota(ids.begin(), ids.end(), 0);
  for (auto *data : {&query, &base}) {
    for (auto &x : *data)
      x = random(rng);
    for (size_t i = 0; i < data->size() / dim; ++i) {
      for (int j = 0; j < dim; ++j)
        (*data)[i * dim + j] += 1.5f * std::sin(float((i % 128 + 1) * (j + 1)));
    }
  }
  auto index = make_index();
  auto data = vsag::Dataset::Make()
                  ->NumElements(n)
                  ->Dim(dim)
                  ->Ids(ids.data())
                  ->Float32Vectors(base.data())
                  ->Owner(false);
  auto start = Clock::now();
  auto built = index->Build(data);
  if (!built || !built.value().empty())
    throw std::runtime_error("build failed");
  std::cout << "build " << n << " "
            << std::chrono::duration<double>(Clock::now() - start).count()
            << std::endl;
  auto binary = index->Serialize().value();
  for (auto &key : binary.GetKeys()) {
    auto blob = binary.Get(key);
    std::cerr << key << " " << blob.size << std::endl;
    std::ofstream(key + ".bin", std::ios::binary)
        .write((char *)blob.data.get(), blob.size);
  }
  std::ofstream("query.bin", std::ios::binary)
      .write((char *)query.data(), query.size() * 4);
  std::ofstream out("native.txt");
  for (int round = -1; round < 5; round++) {
    for (int i = 0; i < nq; ++i) {
      auto q = vsag::Dataset::Make()
                   ->NumElements(1)
                   ->Dim(dim)
                   ->Float32Vectors(query.data() + dim * i)
                   ->Owner(false);
      start = Clock::now();
      auto result =
          index
              ->KnnSearch(q, 10,
                          R"({"hnsw":{"ef_search":64,"skip_ratio":0.7}})")
              .value();
      auto ns = std::chrono::duration_cast<std::chrono::nanoseconds>(
                    Clock::now() - start)
                    .count();
      if (result->GetDim() != 10)
        throw std::runtime_error("short result");
      if (round >= 0) {
        out << ns;
        for (int j = 0; j < 10; ++j)
          out << ' ' << result->GetIds()[j];
        out << '\n';
      }
    }
  }
}
