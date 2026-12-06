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

#include "observer/ob_server_runtime_access.h"
#include "share/rc/ob_server_runtime.h"
#include "observer/mysql/obmp_connect.h"
#include "observer/mysql/obmp_native.h"
#include "rpc/obmysql/packet/ompk_ok.h"
#include "rust/config.h"
#include "rust/sql_nio.h"
#include "rpc/ob_sql_request_operator.h"
#include "observer/ob_server.h"
#include "observer/omt/ob_server_runtime.h"
#include "lib/time/ob_clock_generator.h"
#include "share/ob_version_parser.h"

using namespace oceanbase::share;
using namespace oceanbase::common;
using namespace oceanbase::sql;
using namespace oceanbase::obmysql;
using namespace oceanbase::observer;

namespace
{
rust::Slice<const uint8_t> login_bytes(const char *data, int64_t len)
{
  if (nullptr == data || len <= 0) {
    return {};
  }
  return {reinterpret_cast<const uint8_t *>(data), static_cast<size_t>(len)};
}

rust::Slice<const uint8_t> login_bytes(const ObString &value)
{
  return login_bytes(value.ptr(), value.length());
}
} // namespace

ObMPConnect::ObMPConnect(const oceanbase::share::ObGlobalContext &gctx)
    : ObMPBase(gctx),
      client_ip_(),
      db_name_(),
      deser_ret_(OB_SUCCESS),
      allocator_(ObModIds::OB_SQL_REQUEST)
{
  client_ip_buf_[0] = '\0';
}

ObMPConnect::~ObMPConnect()
{

}

int ObMPConnect::deserialize()
{
  int ret = OB_SUCCESS;

  ObSMConnection *conn = get_conn();
  //OB_ASSERT(conn);
  if (OB_ISNULL(conn)) {
    ret = OB_ERR_UNEXPECTED;
    LOG_ERROR("invalid conn", K(ret), K(conn));
  } else if (OB_ISNULL(req_)) {
    ret = OB_ERR_UNEXPECTED;
    LOG_ERROR("invalid req_", K(ret), K(req_));
  } else {
    // Rust owns the login parse now; the request carries the raw login body and
    // the view maps Rust's offsets onto it (server_handle_context is the session
    // handle the nio_login_* getters are keyed by).
    const obmysql::ObMySQLRawPacket &login_pkt =
        reinterpret_cast<const obmysql::ObMySQLRawPacket&>(req_->get_packet());
    const uint64_t generation = req_->get_nio_request_generation();
    if (OB_FAIL(hsr_.load(req_->get_server_handle_context(), generation,
                          login_pkt.get_cdata(), login_pkt.get_clen()))) {
    } else {
      conn->cap_flags_ = hsr_.get_capability_flags();
      conn->client_cs_type_ = hsr_.get_char_set();
      db_name_ = hsr_.get_database();
      LOG_DEBUG("database name", K(hsr_.get_database()));
    }
    // get_user_tenant() is an earlier consumer of the same Rust login view and
    // ObMPConnect is the final one, but neither releases it: oceanbase::nio::commit_request
    // frees unclaimed login metadata when the request completes, making commit
    // the single owner instead of a comment-enforced "last consumer releases"
    // protocol spread across three files.

    deser_ret_ = ret;  // record deserialize ret code.
    ret = OB_SUCCESS;  // return OB_SUCCESS anyway.
  }
  return ret;
}

int ObMPConnect::process()
{
  int ret = deser_ret_;
  ObSMConnection *conn = get_conn();
  THIS_WORKER.set_timeout_ts(INT64_MAX);
  if (THE_TRACE != nullptr) {
    THE_TRACE->reset();
  }
  if (OB_FAIL(ret)) {
  } else if (OB_ISNULL(req_) || OB_ISNULL(conn)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(conn->ret_)) {
  } else if (SS_STOPPING == GCTX.status_) {
    ret = OB_SERVER_IS_STOPPING;
  } else if (OB_FAIL(share::check_server_runtime_ready())) {
  } else if (OB_FAIL(check_client_property(*conn))) {
  } else {
    return process_native_login(*conn);
  }
  (void)send_error_packet(ret, nullptr);
  disconnect();
  return ret;
}

int ObMPConnect::process_native_login(ObSMConnection &conn)
{
  int ret = OB_SUCCESS;
  sql::binding::NativeCatalogStamp stamp{};
  std::unique_ptr<sql::binding::NativeCatalog> catalog;
  sql::binding::AuthenticatedAccount account{OB_INVALID_ID, {}};
  ObSqlTlsInfo tls;
  catalog = sql::binding::open_native_catalog(stamp, ret);
  if (OB_FAIL(ret)) {
  } else if (OB_ISNULL(catalog.get()) || !conn.greeting_id_) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(SQL_REQ_OP.get_sql_tls_info(req_, tls))) {
  } else {
    const rust::String invited_names = config::ob_ssl_invited_common_names();
    const sql::binding::LoginRequest login{
        login_bytes(hsr_.get_username()),
        login_bytes(client_ip_),
        login_bytes(hsr_.get_auth_response()),
        login_bytes(conn.scramble_buf_, ObSMConnection::SCRAMBLE_BUF_SIZE),
        login_bytes(hsr_.get_auth_plugin_name()),
        login_bytes(tls.cipher_name_, tls.cipher_name_len_),
        login_bytes(tls.peer_cert_issuer_, tls.peer_cert_issuer_len_),
        login_bytes(tls.peer_cert_subject_, tls.peer_cert_subject_len_),
        login_bytes(tls.peer_cert_common_name_, tls.peer_cert_common_name_len_),
        login_bytes(invited_names.data(), invited_names.size()),
        ObClockGenerator::getClock(),
        static_cast<uint16_t>(conn.client_cs_type_),
        conn.autocommit_snapshot_ == 1,
        GCTX.status_ == SS_INIT || GCTX.status_ == SS_STARTING,
        tls.tls_active_,
        tls.peer_cert_present_,
        tls.peer_cert_verified_,
        tls.peer_cert_info_valid_,
    };
    ret = native_connection_error(sql::binding::authenticate(*catalog, stamp.version, login, account));
  }
  if (OB_SUCC(ret)) {
    auto connection = sql::binding::new_native_connection(
        stamp.tenant_id, rust::Box<sql::binding::ConnectionId>::from_raw(conn.greeting_id_.release()),
        account.user_id, rust::Slice<const uint64_t>(account.roles.data(), account.roles.size()));
    if (!db_name_.empty()) {
      ret = native_connection_error(connection->native_use_database(
          rust::Slice<const uint8_t>(reinterpret_cast<const uint8_t *>(db_name_.ptr()),
                                     db_name_.length())));
    }
    auto *controller = share::server_service<omt::ObServerRuntimeController>();
    if (OB_FAIL(ret)) {
    } else if (OB_ISNULL(controller)) {
      ret = OB_NOT_INIT;
    } else if (OB_FAIL(controller->lock_runtime(conn.runtime_))) {
    } else if (OB_ISNULL(conn.runtime_)) {
      ret = OB_SERVER_RUNTIME_NOT_READY;
    } else if (FALSE_IT(conn.is_runtime_locked_ = true)) {
    } else if (conn.runtime_->has_stopped()) {
      ret = OB_SERVER_RUNTIME_NOT_READY;
    } else {
      OMPKOK ok;
      ok.set_capability(conn.cap_flags_);
      ok.set_server_status(native_connection_status(*connection));
      if (nio::native_workers_enabled()) {
        if (!nio::install_native_session(
                SQL_REQ_OP.get_nio_connection_handle(req_), connection.into_raw())) {
          ret = OB_ERR_UNEXPECTED;
        }
      } else {
        conn.native_connection_ = ObSMConnection::NativeConnectionOwner(
            connection.into_raw(), [](sql::binding::NativeConnection *ptr) {
              (void)rust::Box<sql::binding::NativeConnection>::from_raw(ptr);
            });
      }
      if (OB_SUCC(ret)) {
        conn.set_auth_phase();
        conn.set_logined(true);
        ret = response_packet(ok);
      }
    }
  }
  if (OB_FAIL(ret)) {
    (void)send_error_packet(ret, nullptr);
    disconnect();
  }
  LOG_INFO("native MySQL login", K(conn.sessid_), K(account.user_id), K(ret));
  return ret;
}
int ObMPConnect::check_client_property(ObSMConnection &conn)
{
  int ret = OB_SUCCESS;
  ObMySQLCapabilityFlags client_cap = hsr_.get_capability_flags();
  if (OB_FAIL(set_client_version(conn))) {
  }

  if (OB_SUCC(ret)) {
    get_peer().ip_to_string(client_ip_buf_, common::MAX_IP_ADDR_LENGTH);
    const char *peer_ip = client_ip_buf_;
    client_ip_.assign_ptr(peer_ip, static_cast<int32_t>(STRLEN(peer_ip)));
    hsr_.set_capability_flags(client_cap);
    conn.cap_flags_ = client_cap;
  }
  return ret;
}

int ObMPConnect::set_client_version(ObSMConnection &conn)
{
  int ret = OB_SUCCESS;
  bool is_found = false;
  ObString key_str;
  const char *client_version_str = NULL;
  int64_t length = 0;
  key_str.assign_ptr(OB_MYSQL_CLIENT_VERSION,
                     static_cast<int32_t>(STRLEN(OB_MYSQL_CLIENT_VERSION)));
  for (int64_t i = 0; !is_found && i < hsr_.get_connect_attrs().count(); ++i) {
    const ObStringKV &kv =  hsr_.get_connect_attrs().at(i);
    if (key_str == kv.key_) {
      client_version_str = kv.value_.ptr();
      length = kv.value_.length();
      is_found = true;
    }
  }
  int64_t min_len = 5;//The shortest valid version string passed over is "1.1.1", with a length of at least 5
  if (!is_found || OB_ISNULL(client_version_str) || length < min_len) {
    conn.client_version_ = 0;
  } else {
    const int64_t VERSION_ITEM = 3;//The version number only needs the first three digits, for example, "1.7.6.1" only needs to take "1.7.6" to determine;
    char buff[OB_MAX_VERSION_LENGTH];
    memset(buff, 0, OB_MAX_VERSION_LENGTH);
    int64_t cur_item = 0;
    for (int64_t i = 0; OB_SUCC(ret) && cur_item != VERSION_ITEM && i < length; ++i) {
      if (client_version_str[i] == '.') {
        ++cur_item;
      }
      if (cur_item != VERSION_ITEM) {
        // Keep the parsed prefix terminated even when the peer sends an
        // oversized component. A suffix after the third dot is still ignored.
        if (i >= OB_MAX_VERSION_LENGTH - 1) {
          ret = OB_INVALID_ARGUMENT;
        } else {
          buff[i] = client_version_str[i];
        }
      }
    }
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(ObVersionParser::get_version(buff, conn.client_version_))) {
    } else {/*do nothing*/}
  }
  return ret;
}
