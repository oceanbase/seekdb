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

#include "storage/tablet/ob_tablet_create_mds_helper.h"
#include "common/mysqlclient/ob_mysql_proxy.h"
#include "share/rc/ob_server_runtime.h"
#include "common/ob_tablet_id.h"
#include "share/scn.h"
#include "share/ob_rpc_struct.h"
#include "query/session/ob_inner_sql_connection_access.h"
#include "storage/multi_data_source/buffer_ctx.h"
#include "storage/multi_data_source/mds_ctx.h"
#include "storage/tx_storage/ob_ls_service.h"
#include "storage/tablet/ob_tablet_ddl_complete_mds_helper.h"
#include "storage/ddl/ob_direct_load_struct.h"
#include "storage/compaction/ob_schedule_dag_func.h"
#include "lib/utility/ob_unify_serialize.h"
#include "storage/tablet/ob_tablet_ddl_complete_mds_data.h"
#include "storage/multi_data_source/ob_transaction_data_source.h"
#include "storage/tablet/ob_tablet_ddl_complete_replay_executor.h"
#include "storage/ddl/ob_ddl_direct_load_utils.h"
#include "storage/ddl/ob_ddl_storage_util.h"
#include "share/ob_structured_event_logger.h"
#define USING_LOG_PREFIX MDS

using namespace oceanbase::transaction;

namespace oceanbase
{
namespace storage
{
ObTabletDDLCompleteArg::ObTabletDDLCompleteArg():
  has_complete_(false), tablet_id_(), direct_load_type_(ObDirectLoadType::DIRECT_LOAD_INVALID),
  rec_scn_(share::SCN::min_scn()), start_scn_(share::SCN::min_scn()),data_format_version_(0), snapshot_version_(0), table_key_(),
  storage_schema_(), allocator_()
{ }

ObTabletDDLCompleteArg::~ObTabletDDLCompleteArg()
{
  storage_schema_ = nullptr;
  allocator_.reset();
}

void ObTabletDDLCompleteArg::reset()
{
  has_complete_ = false;
  tablet_id_.reset();
  direct_load_type_ = ObDirectLoadType::DIRECT_LOAD_INVALID;
  rec_scn_ = share::SCN::min_scn();
  start_scn_ = share::SCN::min_scn();
  data_format_version_ = 0;
  snapshot_version_ = 0;
  table_key_.reset();
  write_stat_.reset();
  storage_schema_ = nullptr;
  allocator_.reset();
}
bool ObTabletDDLCompleteArg::is_valid() const
{
  return (!has_complete_ && tablet_id_.is_valid()) ||
         (has_complete_ && tablet_id_.is_valid() && table_key_.is_valid()
                        && is_valid_direct_load(direct_load_type_)
                        && nullptr != storage_schema_ && storage_schema_->is_valid() && write_stat_.is_valid());
}
int ObTabletDDLCompleteArg::set_storage_schema(const ObStorageSchema &other)
{
  int ret = OB_SUCCESS;
  char *buf = nullptr;
  if (!other.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if ( nullptr != storage_schema_) {
  } else if (OB_ISNULL(buf = static_cast<char*>(allocator_.alloc(sizeof(ObStorageSchema))))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    storage_schema_ = new (buf) ObStorageSchema();
  }
  
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(storage_schema_->assign(allocator_, other))) {
  } else{
    for (int64_t i = 0; OB_SUCC(ret) && i < storage_schema_->column_array_.count(); ++i) {
      ObStorageColumnSchema &cs = storage_schema_->column_array_.at(i);
      cs.orig_default_value_.reset();
    }
  }
  return ret;
}

int ObTabletDDLCompleteArg::assign(const ObTabletDDLCompleteArg &other)
{
  int ret = OB_SUCCESS;
  if (!other.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (other.has_complete_ && OB_FAIL(set_storage_schema(*other.storage_schema_))) {
  } else if (other.has_complete_ && OB_FAIL(write_stat_.assign(other.write_stat_))) {
  }else {
    has_complete_ = other.has_complete_;
    tablet_id_ = other.tablet_id_;
    direct_load_type_ = other.direct_load_type_;
    rec_scn_ = other.rec_scn_;
    start_scn_ = other.start_scn_;
    data_format_version_ = other.data_format_version_;
    snapshot_version_ = other.snapshot_version_;
    table_key_ = other.table_key_;
    trans_id_ = other.trans_id_;
  }
  return ret;
}

int64_t ObTabletDDLCompleteArg::get_serialize_size() const
{
  int64_t len = 0;
  LST_DO_CODE(OB_UNIS_ADD_LEN,
              has_complete_, tablet_id_,
              direct_load_type_, rec_scn_, start_scn_,
              data_format_version_, snapshot_version_,
              table_key_, write_stat_, trans_id_);
  if (nullptr != storage_schema_) {
    len += storage_schema_->get_serialize_size();
  }
  return len;
}

int ObTabletDDLCompleteArg::serialize(char *buf, const int64_t buf_len, int64_t &pos) const
{
  int ret = OB_SUCCESS;
  LST_DO_CODE(OB_UNIS_ENCODE,
              has_complete_, tablet_id_, direct_load_type_, rec_scn_, start_scn_,
              data_format_version_, snapshot_version_, table_key_, write_stat_, trans_id_);
  if (OB_FAIL(ret)) {
  } else if (has_complete_) {
    if (nullptr == storage_schema_) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(storage_schema_->serialize(buf, buf_len, pos))) {
    }
  }
  return ret;
}

int ObTabletDDLCompleteArg::deserialize(const char *buf, const int64_t data_len, int64_t &pos)
{
  int ret = OB_SUCCESS;
  LST_DO_CODE(OB_UNIS_DECODE, has_complete_, tablet_id_, direct_load_type_, rec_scn_, start_scn_,
              data_format_version_, snapshot_version_, table_key_, write_stat_, trans_id_);
  if (OB_FAIL(ret)) {
  } else if (has_complete_) {
    if (nullptr == storage_schema_) {
      char *buf = nullptr;
      if (OB_ISNULL(buf = static_cast<char*>(allocator_.alloc(sizeof(ObStorageSchema))))) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else {
        storage_schema_ = new (buf) ObStorageSchema();
      }
    }
  } 
  if (OB_FAIL(ret)) {
  } else if (!has_complete_) {
  } else if (OB_FAIL(storage_schema_->deserialize(allocator_, buf, data_len, pos))) {
  }
  return ret;
}

int ObTabletDDLCompleteArg::from_mds_user_data(const ObTabletDDLCompleteMdsUserData &user_data)
{
  int ret = OB_SUCCESS;
  if (!user_data.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(set_storage_schema(user_data.storage_schema_))) {
  } else if (OB_FAIL(write_stat_.assign(user_data.write_stat_))) {
  } else {
    has_complete_ = user_data.has_complete_;
    direct_load_type_ = user_data.direct_load_type_;
    data_format_version_ = user_data.data_format_version_;
    snapshot_version_ = user_data.snapshot_version_;
    table_key_ = user_data.table_key_;
  }
  return ret;
}

int ObTabletDDLCompleteMdsHelper::process(const char* buf, const int64_t len, const share::SCN &scn,
                                          mds::BufferCtx &ctx, bool for_replay)
{
  int ret = OB_SUCCESS;
  int64_t pos = 0;
  ObTabletDDLCompleteArg arg;
  if (nullptr == buf || len <= 0 || (for_replay && !scn.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(arg.deserialize(buf,len, pos))) {
  } else if (!arg.is_valid()) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObLS *tenant_ls = nullptr;
    ObLSService *ls_service = ::oceanbase::share::server_service<::oceanbase::storage::ObLSService>();
    common::ObArenaAllocator allocator(ObMemAttr("Ddl_Com_MdsH"));
    ObTabletDDLCompleteMdsUserData data;
    /* set flag */
    if (OB_ISNULL(ls_service)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(ls_service->get_ls(tenant_ls))) {
    } else if (OB_FAIL(data.set_with_merge_arg(arg, allocator))) {
    } else {
      if (OB_FAIL(process_ddl(ctx, tenant_ls, arg.tablet_id_, data, scn, for_replay))) {
      }
    }
    FLOG_INFO("[DDL_REPLAY] schedule merge task on mds", K(ret), K(arg), K(for_replay));
  }
  return ret;
}

int ObTabletDDLCompleteMdsHelper::process_ddl(
    mds::BufferCtx &ctx,
    ObLS *tenant_ls,
    const ObTabletID &tablet_id,
    const ObTabletDDLCompleteMdsUserData &data,
    const share::SCN &scn,
    const bool for_replay)
{
  int ret = OB_SUCCESS;
  MDS_TG(1_s);
  mds::MdsCtx &user_ctx = static_cast<mds::MdsCtx&>(ctx);
  ObTabletHandle tablet_handle;
  if (OB_UNLIKELY(!tablet_id.is_valid() || !data.is_valid())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (!for_replay) {
    if (OB_FAIL(ObDDLStorageUtil::ddl_get_tablet(tenant_ls, tablet_id, tablet_handle, ObMDSGetTabletMode::READ_ALL_COMMITED))) {
    } else if (OB_FAIL(ObTabletDDLCompleteReplayExecutor::freeze_ddl_kv(*tablet_handle.get_obj(), data))) {
    } else if (OB_FAIL(ObTabletDDLCompleteReplayExecutor::update_tablet_table_store(*tablet_handle.get_obj(), data))) {
    } else if (CLICK_FAIL(tenant_ls->get_tablet_svr()->set_ddl_complete(
            tablet_id, mds::DummyKey(), data, user_ctx, 0/*lock_timeout_us*/))) {
      if (OB_ERR_EXCLUSIVE_LOCK_CONFLICT == ret) {
        ret = OB_EAGAIN;
      } else {
        LOG_ERROR("failed to set ddl complete info", K(ret), K(tablet_id), K(data));
      }
    } else {
      int tmp_ret = OB_SUCCESS;
      if (OB_TMP_FAIL(ObTabletDDLCompleteReplayExecutor::schedule_merge(*tablet_handle.get_obj(), data))) {
      }
    }
  } else {
    ObTabletDDLCompleteReplayExecutor replay_executor;
    if (CLICK_FAIL(replay_executor.init(ctx, scn, data))) {
      LOG_ERROR("failed to inti replay executor", K(ret));
    } else if (CLICK_FAIL(replay_executor.execute(scn, tablet_id))) {
      LOG_ERROR("failed to execute replay ddl complete mds data", K(ret));
    }
  }
  return ret;
}

int ObTabletDDLCompleteMdsHelper::decode_complete_effect(
    const char *buf, const int64_t len, ObTabletDDLCompleteArg &arg)
{
  int ret = OB_SUCCESS;
  int64_t pos = 0;
  if (buf == nullptr || len <= 0) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(arg.deserialize(buf, len, pos))) {
  } else if (pos != len || !arg.has_complete_ || !arg.is_valid()
             || arg.tablet_id_.is_inner_tablet() || arg.table_key_.tablet_id_ != arg.tablet_id_) {
    ret = OB_INVALID_ARGUMENT;
  }
  return ret;
}

int ObTabletDDLCompleteMdsHelper::install_complete_effect(
    const char *buf, const int64_t len, const share::SCN &scn)
{
  int ret = OB_SUCCESS;
  ObTabletDDLCompleteArg arg;
  ObArenaAllocator allocator(ObMemAttr("DdlComplete"));
  ObTabletDDLCompleteMdsUserData data;
  ObTabletDDLCompleteReplayExecutor executor;
  // The Rust WAL decision is durable. This context only installs its committed MDS value.
  mds::MdsCtx context{mds::MdsWriter(mds::WriterType::DDL_COMPLETE)};
  if (OB_FAIL(decode_complete_effect(buf, len, arg))) {
  } else if (OB_FAIL(data.set_with_merge_arg(arg, allocator))) {
  } else if (OB_FAIL(executor.init(context, scn, data, true /*committed*/))) {
  } else if (OB_FAIL(executor.execute(scn, arg.tablet_id_))) {
  }
  return ret;
}

int ObTabletDDLCompleteMdsHelper::on_replay(const char* buf, const int64_t len, share::SCN scn, mds::BufferCtx &ctx)
{
  return process(buf, len, scn, ctx, true /* for replay*/);
}

int ObTabletDDLCompleteMdsHelper::on_register(const char* buf, const int64_t len,  mds::BufferCtx &ctx)
{
  return process(buf, len, share::SCN(), ctx, false /* not for replay*/);
}

int ObTabletDDLCompleteMdsHelper::record_ddl_complete_arg_to_mds(
  const ObTabletDDLCompleteArg &complete_arg,
  common::ObIAllocator &allocator)
{
  int ret = OB_SUCCESS;
  char *buf = nullptr;
  int64_t buf_len = 0;
  int64_t pos = 0;
  
  ObMySQLProxy *sql_proxy = GCTX.sql_proxy_;
  if (OB_UNLIKELY(!complete_arg.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (FALSE_IT(buf_len = complete_arg.get_serialize_size())) {
  } else if (OB_ISNULL(buf = static_cast<char*>(allocator.alloc(buf_len)))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (OB_FAIL(complete_arg.serialize(buf, buf_len, pos))) {
  } else if (OB_ISNULL(sql_proxy)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObMySQLTransaction trans;
    common::sqlclient::ObISQLConnection *conn = nullptr;
    if (OB_FAIL(trans.start(sql_proxy))) {
    } else if (OB_ISNULL(conn = trans.get_connection())) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(query::ObInnerSQLConnectionAccess::register_multi_data_source(
                   conn, ObTxDataSourceType::DDL_COMPLETE_MDS, buf, buf_len))) {
    } else if (OB_FAIL(trans.end(OB_SUCC(ret)))) {
    } else {
      SERVER_EVENT_ADD("ddl", "ddl write complete mds",
                       "ret", ret,
                       "trace_id", *ObCurTraceId::get_trace_id(),
                       "tablet_id", complete_arg.tablet_id_);
    }
  }
  return ret;
}

}
}
