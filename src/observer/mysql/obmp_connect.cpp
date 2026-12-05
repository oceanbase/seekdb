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
#include "lib/encrypt/ob_encrypted_helper.h"
#include "lib/net/ob_net_util.h"
#include "rust/config.h"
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
using namespace oceanbase::share::schema;

namespace oceanbase
{
namespace observer
{
ObString extract_user_name(const ObString &in)
{
  ObString user_name = in;
  // Keep the historical @sys spelling as a login alias while tenant routing
  // is no longer supported. Other suffixes are authenticated as-is.
  static const char *const SYS_TENANT_SUFFIX = "@sys";
  if (user_name.suffix_match(SYS_TENANT_SUFFIX)) {
    user_name.assign_ptr(user_name.ptr(),
                         user_name.length() - static_cast<int32_t>(STRLEN(SYS_TENANT_SUFFIX)));
  }
  if (user_name.length() > 1 && '\'' == user_name[0] && '\'' == user_name[user_name.length() - 1]) {
    user_name.assign_ptr(user_name.ptr() + 1, user_name.length() - 2);
  }
  return user_name;
}

namespace
{

common::ObString tls_string(const char *data, const int64_t len)
{
  if (NULL == data || len <= 0) {
    return common::ObString();
  } else {
    return common::ObString(len, data);
  }
}

bool contains_string(const common::ObString &haystack, const common::ObString &needle)
{
  bool found = false;
  if (needle.empty()) {
    found = true;
  } else if (!haystack.empty() && needle.length() <= haystack.length()) {
    for (int64_t i = 0; !found && i <= haystack.length() - needle.length(); ++i) {
      found = (0 == MEMCMP(haystack.ptr() + i, needle.ptr(), needle.length()));
    }
  }
  return found;
}

ObString credential_string(const rust::Vec<uint8_t> &value)
{
  return ObString(static_cast<int32_t>(value.size()), reinterpret_cast<const char *>(value.data()));
}

int check_ssl_access(
    const sql::binding::LoginCredential &user_info, const common::ObSqlTlsInfo *tls_info)
{
  int ret = OB_SUCCESS;
  switch (static_cast<ObSSLType>(user_info.tls_type)) {
    case ObSSLType::SSL_TYPE_NOT_SPECIFIED:
    case ObSSLType::SSL_TYPE_NONE: {
      //do nothing
      break;
    }
    case ObSSLType::SSL_TYPE_ANY: {
      if (NULL == tls_info || !tls_info->tls_active_) {
        ret = OB_PASSWORD_WRONG;
        LOG_WARN("not use ssl", KR(ret));
      }
      break;
    }
    case ObSSLType::SSL_TYPE_X509: {
      if (NULL == tls_info || !tls_info->tls_active_
          || !tls_info->peer_cert_present_ || !tls_info->peer_cert_verified_) {
        ret = OB_PASSWORD_WRONG;
        LOG_WARN("X509 check failed", KP(tls_info), KR(ret));
      }
      break;
    }
    case ObSSLType::SSL_TYPE_SPECIFIED: {
      const common::ObString cipher_name = NULL == tls_info
          ? common::ObString()
          : tls_string(tls_info->cipher_name_, tls_info->cipher_name_len_);
      const common::ObString x509_issuer = NULL == tls_info
          ? common::ObString()
          : tls_string(tls_info->peer_cert_issuer_, tls_info->peer_cert_issuer_len_);
      const common::ObString x509_subject = NULL == tls_info
          ? common::ObString()
          : tls_string(tls_info->peer_cert_subject_, tls_info->peer_cert_subject_len_);
      if (NULL == tls_info || !tls_info->tls_active_
          || !tls_info->peer_cert_present_ || !tls_info->peer_cert_verified_) {
        ret = OB_PASSWORD_WRONG;
        LOG_WARN("X509 check failed", KP(tls_info), KR(ret));
      }

      if (OB_SUCC(ret)
          && !credential_string(user_info.cipher).empty()
          && credential_string(user_info.cipher).compare(cipher_name) != 0) {
        ret = OB_PASSWORD_WRONG;
        LOG_WARN("X509 cipher check failed", "expect", credential_string(user_info.cipher),
                 "receive", cipher_name, KR(ret));
      }

      if (OB_SUCC(ret) && !credential_string(user_info.issuer).empty()) {
        if (!tls_info->peer_cert_info_valid_
            || credential_string(user_info.issuer).compare(x509_issuer) != 0) {
          ret = OB_PASSWORD_WRONG;
          LOG_WARN("x509 issue check failed", "expect", credential_string(user_info.issuer),
                   "receive", x509_issuer, KR(ret));
        }
      }

      if (OB_SUCC(ret) && !credential_string(user_info.subject).empty()) {
        if (!tls_info->peer_cert_info_valid_
            || credential_string(user_info.subject).compare(x509_subject) != 0) {
          ret = OB_PASSWORD_WRONG;
          LOG_WARN("x509 subject check failed", "expect", credential_string(user_info.subject),
                   "receive", x509_subject, KR(ret));
        }
      }
      break;
    }
    default: {
      ret = OB_PASSWORD_WRONG;
      LOG_WARN("unknown SSL requirement type", "ssl_type", user_info.tls_type, KR(ret));
      break;
    }
  }

  return ret;
}


int check_ssl_invited_cn(
    const common::ObSqlTlsInfo *tls_info)
{
  int ret = OB_SUCCESS;
  if (NULL == tls_info || !tls_info->tls_active_) {
  } else {
    const rust::String invited_names = config::ob_ssl_invited_common_names();
    ObString ob_ssl_invited_common_names(static_cast<int32_t>(invited_names.size()), invited_names.data());
    if (ob_ssl_invited_common_names.empty()) {
      ret = OB_PASSWORD_WRONG;
      LOG_WARN("ob_ssl_invited_common_names not match", "expect", ob_ssl_invited_common_names, KR(ret));
    } else if (!tls_info->peer_cert_present_) {
      // Keep the historical behavior for a TLS connection without a client
      // certificate: the CN allowlist only constrains presented certificates.
    } else if (!tls_info->peer_cert_verified_ || !tls_info->peer_cert_info_valid_) {
      ret = OB_PASSWORD_WRONG;
      LOG_WARN("X509 check failed", KR(ret));
    } else {
      const common::ObString cn_used = tls_string(
          tls_info->peer_cert_common_name_, tls_info->peer_cert_common_name_len_);
      if (cn_used.empty()) {
        ret = OB_PASSWORD_WRONG;
        LOG_WARN("failed to found cn", KR(ret));
      } else if (!contains_string(ob_ssl_invited_common_names, cn_used)) {
        ret = OB_PASSWORD_WRONG;
        LOG_WARN("ob_ssl_invited_common_names not match", "expect", ob_ssl_invited_common_names,
                 "curr", cn_used, KR(ret));
      } else {
      }
    }
  }
  return ret;
}

int check_challenge(const ObString &response, const ObString &scramble,
                    const ObString &verifier, bool &matched)
{
  matched = false;
  if (response.empty() || verifier.empty()) {
    matched = response.empty() && verifier.empty();
    return matched ? OB_SUCCESS : OB_PASSWORD_WRONG;
  }
  if (verifier.length() != 2 * SCRAMBLE_LENGTH + 1 || verifier[0] != '*') {
    return OB_NOT_IMPLEMENT;
  }
  char digest[SCRAMBLE_LENGTH] = {};
  ObString decoded(sizeof(digest), sizeof(digest), digest);
  const ObString encoded(verifier.length() - 1, verifier.ptr() + 1);
  int ret = OB_SUCCESS;
  if (OB_FAIL(ObEncryptedHelper::displayable_to_hex(encoded, decoded))) {
  } else if (OB_FAIL(ObEncryptedHelper::check_login(response, scramble, decoded, matched))) {
  }
  return ret;
}

int authenticate_account(sql::binding::NativeCatalog &catalog, int64_t version, const ObString &name,
                         const ObString &peer, const ObString &response, const ObString &scramble,
                         const ObSqlTlsInfo &tls, uint64_t &user_id, int64_t &changed_at)
{
  rust::Vec<sql::binding::NativeLoginKey> candidates;
  const rust::Slice<const uint8_t> username(reinterpret_cast<const uint8_t *>(name.ptr()), name.length());
  int ret = native_connection_error(sql::binding::native_login_candidates(catalog, version, username, candidates));
  if (ret != OB_SUCCESS) {
    return ret;
  }
  bool last_locked = false;
  for (const auto &key : candidates) {
    sql::binding::LoginCredential account;
    bool matched = false;
    if (OB_FAIL(catalog.login_credential(key.id, key.version, account))) {
      return ret;
    }
    if (!obsys::ObNetUtil::is_match(peer, credential_string(account.host))) {
      continue;
    }
    last_locked = account.locked;
    if (OB_FAIL(check_challenge(response, scramble, credential_string(account.verifier), matched))) {
      return ret;
    }
    if (matched) {
      if (account.locked) {
        ret = OB_ERR_USER_IS_LOCKED;
      } else if (account.role) {
        ret = OB_PASSWORD_WRONG;
      } else if (OB_FAIL(check_ssl_access(account, &tls))) {
      } else if (OB_FAIL(check_ssl_invited_cn(&tls))) {
      } else {
        user_id = key.id;
        changed_at = account.changed_at;
      }
      return ret;
    }
  }
  return last_locked ? OB_ERR_USER_IS_LOCKED : OB_PASSWORD_WRONG;
}

} // namespace
}  // namespace observer
}  // namespace oceanbase

ObMPConnect::ObMPConnect(const oceanbase::share::ObGlobalContext &gctx)
    : ObMPBase(gctx),
      user_name_(),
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
      user_name_ = extract_user_name(hsr_.get_username());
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
  sql::binding::NativeLoginPolicy policy{};
  rust::Vec<uint64_t> roles;
  uint64_t user_id = OB_INVALID_ID;
  int64_t changed_at = -1;
  ObSqlTlsInfo tls;
  const ObString scramble(sizeof(conn.scramble_buf_), conn.scramble_buf_);
  catalog = sql::binding::open_native_catalog(stamp, ret);
  if (OB_FAIL(ret)) {
  } else if (OB_ISNULL(catalog.get()) || !conn.greeting_id_) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(native_connection_error(sql::binding::native_login_policy(*catalog, stamp.version, policy)))) {
  } else if (OB_FAIL(verify_connection(credential_string(policy.invited_nodes)))) {
  } else if (conn.autocommit_snapshot_ != 1 ||
      conn.client_cs_type_ != CS_TYPE_UTF8MB4_GENERAL_CI ||
      0 != hsr_.get_auth_plugin_name().compare("mysql_native_password")) {
    ret = OB_NOT_SUPPORTED;
  } else if (OB_FAIL(SQL_REQ_OP.get_sql_tls_info(req_, tls))) {
  } else if (OB_FAIL(authenticate_account(*catalog, stamp.version, user_name_, client_ip_,
                                          hsr_.get_auth_response(), scramble, tls, user_id, changed_at))) {
  } else if (OB_FAIL(native_connection_error(sql::binding::complete_native_login(
                 *catalog, stamp.version, user_id, policy, changed_at, ObClockGenerator::getClock(), roles)))) {
  } else {
    auto connection = sql::binding::new_native_connection(
        stamp.tenant_id, rust::Box<sql::binding::ConnectionId>::from_raw(conn.greeting_id_.release()), user_id,
        rust::Slice<const uint64_t>(roles.data(), roles.size()));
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
      conn.native_connection_ = ObSMConnection::NativeConnectionOwner(
          connection.into_raw(), [](sql::binding::NativeConnection *ptr) {
            (void)rust::Box<sql::binding::NativeConnection>::from_raw(ptr);
          });
      conn.set_auth_phase();
      conn.set_logined(true);
      OMPKOK ok;
      ok.set_capability(conn.cap_flags_);
      ok.set_server_status(native_connection_status(*conn.native_connection_));
      ret = response_packet(ok);
    }
  }
  if (OB_FAIL(ret)) {
    (void)send_error_packet(ret, nullptr);
    disconnect();
  }
  LOG_INFO("native MySQL login", K(conn.sessid_), K(user_id), K(ret));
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

int ObMPConnect::verify_connection(ObString invited_nodes) const
{
  // Local administrator access is needed to recover invalid network settings.
  if (user_name_ == OB_SYS_USER_NAME && (client_ip_ == "127.0.0.1" || client_ip_ == "::1")) {
    return OB_SUCCESS;
  }
  if (GCTX.status_ == SS_INIT || GCTX.status_ == SS_STARTING || client_ip_ == UNIX_SOCKET_CLIENT_IP) {
    return OB_SUCCESS;
  }
  if (client_ip_.empty()) {
    return OB_ERR_UNEXPECTED;
  }
  return obsys::ObNetUtil::is_in_white_list(client_ip_, invited_nodes) ? OB_SUCCESS : OB_ERR_NO_PRIVILEGE;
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
