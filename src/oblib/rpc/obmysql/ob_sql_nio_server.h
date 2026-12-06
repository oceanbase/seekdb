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

#ifndef OCEANBASE_OBMYSQL_OB_SQL_NIO_SERVER_H_
#define OCEANBASE_OBMYSQL_OB_SQL_NIO_SERVER_H_
#include "rust/sql_nio.h"
#include "lib/lock/ob_mutex.h"
#include "rpc/obmysql/ob_sql_sock_handler.h"

namespace oceanbase
{
namespace obmysql
{
class ObSqlNioServer
{
public:
#if defined(__linux__) && !defined(__ANDROID__)
  ObSqlNioServer() = default;
#else
  ObSqlNioServer(ObISMConnectionCallback &conn_cb)
      : io_handler_(conn_cb) {}
#endif
  virtual ~ObSqlNioServer() {}
  int get_thread_count() const { return n_thread_; }
  int64_t get_bound_tcp_port()
  {
    lib::ObMutexGuard guard(reactor_lock_);
    return nullptr == reactor_ ? 0 : static_cast<int64_t>(oceanbase::nio::get_bound_tcp_port(reactor_));
  }
  int start(int port, rpc::frame::ObReqDeliver* deliver, int n_thread,
            bool use_tls, const char *min_tls_version, rust::Slice<const uint8_t> invited_common_names);
  int set_thread_count(const int thread_num);
  void stop();
  void wait();
  void destroy();
#ifdef __EMSCRIPTEN__
  bool set_external_tcp_port(uint16_t port)
  {
    lib::ObMutexGuard guard(reactor_lock_);
    if (nullptr == reactor_ || oceanbase::nio::get_bound_tcp_port(reactor_) != 0) {
      return false;
    }
    external_tcp_port_ = port;
    return true;
  }
  int64_t get_advertised_tcp_port()
  {
    lib::ObMutexGuard guard(reactor_lock_);
    return nullptr == reactor_ ? 0 : external_tcp_port_ != 0
        ? external_tcp_port_ : static_cast<int64_t>(oceanbase::nio::get_bound_tcp_port(reactor_));
  }
  // The caller owns the returned client and must close it exactly once.
  nio::MemoryClient *connect_memory(size_t capacity);
#endif
  void update_tcp_keepalive_params(int keepalive_enabled, uint32_t tcp_keepidle, uint32_t tcp_keepintvl, uint32_t tcp_keepcnt);

private:
#if !defined(__linux__) || defined(__ANDROID__)
  ObSqlSockHandler io_handler_; // for io thread
#endif
  lib::ObMutex reactor_lock_;
  oceanbase::nio::NioReactor* reactor_ = nullptr;
  int n_thread_ = 1;
#ifdef __EMSCRIPTEN__
  uint16_t external_tcp_port_ = 0;
#endif
};
extern ObSqlNioServer* global_sql_nio_server;
int64_t get_sql_nio_bound_tcp_port();
int64_t get_sql_nio_advertised_tcp_port();
}; // end namespace obmysql
}; // end namespace oceanbase

#endif /* OCEANBASE_OBMYSQL_OB_SQL_NIO_SERVER_H_ */
