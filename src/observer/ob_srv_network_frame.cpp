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

#define USING_LOG_PREFIX SERVER
#include "rust/config.h"
#include "observer/ob_srv_network_frame.h"
#include "rpc/obmysql/ob_sql_nio_server.h"
#if defined(__linux__) && !defined(__ANDROID__)
#include "lib/ob_running_mode.h"
#else
#include "observer/mysql/obsm_conn_callback.h"
#endif


using namespace oceanbase::rpc::frame;
using namespace oceanbase::common;
using namespace oceanbase::observer;
using namespace oceanbase::share;
using namespace oceanbase::obmysql;

ObSrvNetworkFrame::ObSrvNetworkFrame(oceanbase::share::ObGlobalContext &gctx)
    : gctx_(gctx),
      xlator_(gctx)
#if !defined(__linux__) || defined(__ANDROID__)
      , request_qhandler_(xlator_),
        deliver_(request_qhandler_)
#endif
{}

ObSrvNetworkFrame::~ObSrvNetworkFrame()
{
  // empty
}

static int update_tcp_keepalive_parameters_for_sql_nio_server(int tcp_keepalive_enabled, int64_t tcp_keepidle, int64_t tcp_keepintvl, int64_t tcp_keepcnt)
{
  int ret = OB_SUCCESS;
  tcp_keepidle = max(tcp_keepidle / static_cast<int64_t>(1000000), static_cast<int64_t>(1));
  tcp_keepintvl = max(tcp_keepintvl / static_cast<int64_t>(1000000), static_cast<int64_t>(1));
  if (tcp_keepidle > static_cast<int64_t>(UINT32_MAX)
      || tcp_keepintvl > static_cast<int64_t>(UINT32_MAX)
      || tcp_keepcnt <= 0
      || tcp_keepcnt > static_cast<int64_t>(UINT32_MAX)) {
    ret = OB_INVALID_CONFIG;
  } else {
#if defined(__linux__) && !defined(__ANDROID__)
    oceanbase::nio::configure_native_keepalive(tcp_keepalive_enabled != 0,
        static_cast<uint32_t>(tcp_keepidle), static_cast<uint32_t>(tcp_keepintvl),
        static_cast<uint32_t>(tcp_keepcnt));
#else
    if (nullptr != global_sql_nio_server) {
      global_sql_nio_server->update_tcp_keepalive_params(
          tcp_keepalive_enabled, static_cast<uint32_t>(tcp_keepidle),
          static_cast<uint32_t>(tcp_keepintvl),
          static_cast<uint32_t>(tcp_keepcnt));
    }
#endif
  }
  return ret;
}

#if !defined(__linux__) || defined(__ANDROID__)
int ObSrvNetworkFrame::init()
{
  int ret = OB_SUCCESS;

  if (OB_FAIL(request_qhandler_.init())) {
  } else {
    LOG_INFO("init network frame successfully");
  }
  return ret;
}
#endif

void ObSrvNetworkFrame::destroy()
{
#if defined(__linux__) && !defined(__ANDROID__)
  oceanbase::nio::stop_native_listener();
#else
  if (NULL != obmysql::global_sql_nio_server) {
    obmysql::global_sql_nio_server->destroy();
  }
#endif
}

int ObSrvNetworkFrame::start()
{
  int ret = OB_SUCCESS;
  int mysql_port = static_cast<int>(config::mysql_port());
  const rust::String port_mode_value = config::mysql_port_mode();
#if !defined(__linux__) || defined(__ANDROID__)
  const ObString port_mode(static_cast<int32_t>(port_mode_value.size()), port_mode_value.data());
  if (0 == port_mode.case_compare("random")) {
    mysql_port = 0;
  } else if (0 == port_mode.case_compare("disabled")) {
    mysql_port = -1;
  } else if (0 != port_mode.case_compare("specified")) {
    ret = OB_INVALID_CONFIG;
    LOG_ERROR("invalid mysql_port_mode", KR(ret), K(port_mode));
  }
  obmysql::global_sql_nio_server =
      OB_NEW(obmysql::ObSqlNioServer, "SqlNio",
              obmysql::global_sm_conn_callback);
#endif
  if (OB_FAIL(ret)) {
#if !defined(__linux__) || defined(__ANDROID__)
  } else if (NULL == obmysql::global_sql_nio_server) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
    LOG_ERROR("allocate memory for global_sql_nio_server failed", K(ret));
#endif
  } else {
    int sql_net_thread_count = (int)config::sql_net_thread_count();
    if (sql_net_thread_count == 0) {
      if (config::net_thread_count() == 0) {
        sql_net_thread_count = get_default_net_thread_count();
      } else {
        sql_net_thread_count = config::net_thread_count();
      }
    }
    rust::String tls_version = config::sql_protocol_min_tls_version();
    const rust::String invited_names = config::ob_ssl_invited_common_names();
#if defined(__linux__) && !defined(__ANDROID__)
    const rust::String error = oceanbase::nio::start_native_listener(
        mysql_port, rust::Str(port_mode_value.data(), port_mode_value.size()),
        oceanbase::lib::use_ipv6(), max(1, sql_net_thread_count),
        config::ssl_client_authentication(),
        rust::Str(tls_version.data(), tls_version.size()),
        rust::Slice<const uint8_t>(
            reinterpret_cast<const uint8_t *>(invited_names.data()), invited_names.size()));
    if (!error.empty()) {
      ret = OB_ERR_UNEXPECTED;
      LOG_ERROR("failed to start SQL listener", K(ret), K(mysql_port),
          K(sql_net_thread_count), "error", ObString(error.size(), error.data()));
    } else {
      const uint16_t bound_tcp_port = oceanbase::nio::native_listener_port();
      LOG_INFO("seekdb_nio (rust) started", K(mysql_port), K(bound_tcp_port), K(sql_net_thread_count));
    }
#else
    if (OB_FAIL(obmysql::global_sql_nio_server->start(
            mysql_port, &deliver_, sql_net_thread_count,
            config::ssl_client_authentication(),
            tls_version.c_str(),
            rust::Slice<const uint8_t>(
                reinterpret_cast<const uint8_t *>(invited_names.data()), invited_names.size())))) {
      LOG_ERROR("failed to start SQL listener", K(ret), K(mysql_port), K(sql_net_thread_count));
    }
#endif
    if (OB_SUCC(ret) && OB_FAIL(reload_config())) {
    }
  }
  return ret;
}


int ObSrvNetworkFrame::reload_config()
{
  int ret = common::OB_SUCCESS;
  int enable_tcp_keepalive  = 0;
  int64_t tcp_keepidle      = config::tcp_keepidle();
  int64_t tcp_keepintvl     = config::tcp_keepintvl();
  int64_t tcp_keepcnt       = config::tcp_keepcnt();

  if (config::enable_tcp_keepalive()) {
    enable_tcp_keepalive = 1;
    LOG_INFO("tcp keepalive enabled.");
  } else {
    LOG_INFO("tcp keepalive disabled.");
  }

  if (OB_FAIL(update_tcp_keepalive_parameters_for_sql_nio_server(enable_tcp_keepalive,
                                                                        tcp_keepidle, tcp_keepintvl,
                                                                        tcp_keepcnt))) {
  }
  return ret;
}

void ObSrvNetworkFrame::wait()
{
#if !defined(__linux__) || defined(__ANDROID__)
  obmysql::global_sql_nio_server->wait();
#endif
}

void ObSrvNetworkFrame::sql_nio_stop()
{
#if defined(__linux__) && !defined(__ANDROID__)
  oceanbase::nio::stop_native_listener();
#else
  if (NULL != obmysql::global_sql_nio_server) {
    obmysql::global_sql_nio_server->stop();
  }
#endif
}
