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
#include <chrono>
#include <fstream>
#include <iostream>
#include <numeric>
#include <random>
#include <vsag/dataset.h>
#include <vsag/factory.h>
#include <vsag/index.h>
#include <vsag/vsag.h>
using Clock = std::chrono::steady_clock;
int main(int argc, char **argv) {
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
  auto created = vsag::Factory::CreateIndex(
      "hnsw",
      R"({"dim":768,"metric_type":"l2","dtype":"float32","use_old_serial_format":true,"hnsw":{"max_degree":16,"ef_construction":100}})");
  if (!created)
    throw std::runtime_error(created.error().message);
  auto index = created.value();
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
