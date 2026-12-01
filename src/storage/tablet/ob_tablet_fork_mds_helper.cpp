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

#define USING_LOG_PREFIX STORAGE

#include "ob_tablet_fork_mds_helper.h"
#include "share/rc/ob_server_runtime.h"
#include "query/session/ob_inner_sql_connection_access.h"
#include "storage/ob_tablet_autoinc_seq_service.h"
#include "storage/tx_storage/ob_ls_service.h"
#include "common/mysqlclient/ob_isql_connection.h"
#include "storage/multi_data_source/ob_transaction_data_source.h"

using namespace oceanbase::common;
using namespace oceanbase::share;
using namespace oceanbase::transaction;
using oceanbase::sqlclient::ObISQLConnection;

namespace oceanbase
{
namespace storage
{

ObTabletForkMdsArg::ObTabletForkMdsArg()
  : autoinc_seq_arg_(),
    truncate_arg_(),
    allocator_("ForkMdsArg")
{
}

ObTabletForkMdsArg::~ObTabletForkMdsArg()
{
  reset();
}

int ObTabletForkMdsArg::serialize(char *buf, const int64_t buf_len, int64_t &pos) const
{
  int ret = OB_SUCCESS;
  LST_DO_CODE(OB_UNIS_ENCODE, autoinc_seq_arg_);
  if (OB_SUCC(ret)) {
    bool has_truncate_arg = truncate_arg_.is_valid();
    if (OB_FAIL(serialization::encode_bool(buf, buf_len, pos, has_truncate_arg))) {
    } else if (has_truncate_arg) {
      if (OB_FAIL(truncate_arg_.serialize(buf, buf_len, pos))) {
      }
    }
  }
  return ret;
}

int ObTabletForkMdsArg::deserialize(const char *buf, const int64_t data_len, int64_t &pos)
{
  int ret = OB_SUCCESS;
  LST_DO_CODE(OB_UNIS_DECODE, autoinc_seq_arg_);
  if (OB_SUCC(ret)) {
    bool has_truncate_arg = false;
    if (OB_FAIL(serialization::decode_bool(buf, data_len, pos, &has_truncate_arg))) {
    } else if (has_truncate_arg) {
      truncate_arg_.destroy();
      allocator_.reset();
      if (OB_FAIL(truncate_arg_.deserialize(allocator_, buf, data_len, pos))) {
      }
    } else {
      truncate_arg_.destroy();
      allocator_.reset();
    }
  }
  return ret;
}

int64_t ObTabletForkMdsArg::get_serialize_size() const
{
  int64_t len = 0;
  LST_DO_CODE(OB_UNIS_ADD_LEN, autoinc_seq_arg_);
  len += serialization::encoded_length_bool(true); // has_truncate_arg flag
  if (truncate_arg_.is_valid()) {
    len += truncate_arg_.get_serialize_size();
  }
  return len;
}

bool ObTabletForkMdsArg::is_valid() const
{
  return autoinc_seq_arg_.is_valid() || truncate_arg_.is_valid();
}

void ObTabletForkMdsArg::reset()
{
  
  autoinc_seq_arg_.reset();
  truncate_arg_.destroy();
  allocator_.reset();
}

int ObTabletForkMdsArg::set_autoinc_seq_arg(const obcall::ObBatchSetTabletAutoincSeqArg &arg)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!arg.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    autoinc_seq_arg_ = arg;
  }
  return ret;
}

int ObTabletForkMdsArg::set_truncate_arg(const ObTruncateTabletArg &arg)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(!arg.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObArenaAllocator tmp_allocator("ForkMdsSetArg");
    const int64_t buf_len = arg.get_serialize_size();
    int64_t pos = 0;
    char *buf = nullptr;
    
    if (OB_ISNULL(buf = static_cast<char *>(tmp_allocator.alloc(buf_len)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_FAIL(arg.serialize(buf, buf_len, pos))) {
    } else {
      truncate_arg_.destroy();
      allocator_.reset();
      pos = 0;
      if (OB_FAIL(truncate_arg_.deserialize(allocator_, buf, buf_len, pos))) {
      }
    }
  }
  return ret;
}

int ObTabletForkMdsHelper::register_mds(
    const ObTabletForkMdsArg &arg,
    const bool need_flush_redo,
    ObMySQLTransaction &trans)
{
  int ret = OB_SUCCESS;
  sqlclient::ObISQLConnection *isql_conn = nullptr;
  if (OB_UNLIKELY(!arg.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_ISNULL(isql_conn = trans.get_connection())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    const int64_t size = arg.get_serialize_size();
    ObArenaAllocator allocator;
    char *buf = nullptr;
    int64_t pos = 0;
    ObRegisterMdsFlag flag;
    flag.need_flush_redo_instantly_ = need_flush_redo;
    flag.mds_base_scn_.reset();
    if (OB_ISNULL(buf = static_cast<char *>(allocator.alloc(size)))) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (OB_FAIL(arg.serialize(buf, size, pos))) {
    } else if (OB_FAIL(query::ObInnerSQLConnectionAccess::register_multi_data_source(
                   isql_conn, ObTxDataSourceType::TABLET_FORK, buf, pos, flag))) {
    }
  }
  return ret;
}

int ObTabletForkMdsHelper::decode_fork_effect(const char *buf, int64_t len, ObTabletForkMdsArg &arg)
{
  int ret = OB_SUCCESS;
  int64_t pos = 0;
  if (buf == nullptr || len <= 0) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(arg.deserialize(buf, len, pos))) {
  } else if (pos != len || !arg.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const auto &params = arg.autoinc_seq_arg_.autoinc_params_;
    for (int64_t i = 0; OB_SUCC(ret) && i < params.count(); ++i) {
      const auto &param = params.at(i);
      if (!param.dest_tablet_id_.is_valid() || param.dest_tablet_id_.is_ls_inner_tablet()
          || !param.src_tablet_id_.is_valid() || param.src_tablet_id_.is_ls_inner_tablet()
          || param.dest_tablet_id_ == param.src_tablet_id_ || param.autoinc_seq_ == 0) {
        ret = OB_INVALID_ARGUMENT;
      }
    }
    if (OB_SUCC(ret) && arg.truncate_arg_.is_valid()
        && arg.truncate_arg_.index_tablet_id_.is_ls_inner_tablet()) {
      ret = OB_INVALID_ARGUMENT;
    }
  }
  return ret;
}

int ObTabletForkMdsHelper::install_fork_effect(const char *buf, int64_t len, const share::SCN &scn)
{
  int ret = OB_SUCCESS;
  ObTabletForkMdsArg arg;
  ObLS *ls = nullptr;
  if (OB_FAIL(decode_fork_effect(buf, len, arg))) {
  } else if (OB_FAIL(share::server_service<ObLSService>()->get_ls(ls))) {
  } else {
    const auto load_target = [&](const ObTabletID &id, ObTabletHandle &tablet) {
      int status = ls->get_tablet(id, tablet, 0, ObMDSGetTabletMode::READ_WITHOUT_CHECK);
      if (status == OB_TABLET_NOT_EXIST && ls->get_tablet_change_checkpoint_scn() >= scn) {
        status = OB_SUCCESS;
      }
      return status;
    };
    ObArenaAllocator allocator(ObMemAttr("ForkTabletMds"));
    const auto &params = arg.autoinc_seq_arg_.autoinc_params_;
    for (int64_t i = 0; OB_SUCC(ret) && i < params.count(); ++i) {
      allocator.reuse();
      const auto &param = params.at(i);
      ObTabletHandle handle;
      ObTabletAutoincSeq current;
      uint64_t sequence = 0;
      if (OB_FAIL(load_target(param.dest_tablet_id_, handle))) {
      } else if (!handle.is_valid() || handle.get_obj()->is_empty_shell()) {
      } else if (OB_FAIL(handle.get_obj()->get_autoinc_seq(current, allocator))) {
      } else if (OB_FAIL(current.get_autoinc_seq_value(sequence))) {
      } else if (sequence < param.autoinc_seq_) {
        ObTabletAutoincSeq value;
        mds::MdsCtx context{mds::MdsWriter(mds::WriterType::AUTO_INC_SEQ,
                                         static_cast<int64_t>(param.autoinc_seq_))};
        if (OB_FAIL(value.set_autoinc_seq_value(allocator, param.autoinc_seq_))) {
        } else if (OB_FAIL(handle.get_obj()->ObITabletMdsInterface::replay(value, context, scn))) {
        } else {
          context.single_log_commit(scn, scn);
        }
      }
    }
    if (OB_SUCC(ret) && arg.truncate_arg_.is_valid()) {
      const auto &truncate = arg.truncate_arg_;
      ObTabletHandle handle;
      if (OB_FAIL(load_target(truncate.index_tablet_id_, handle))) {
      } else if (handle.is_valid() && !handle.get_obj()->is_empty_shell()
                 && handle.get_obj()->get_tablet_meta().mds_checkpoint_scn_ <= scn) {
        mds::MdsCtx context{mds::MdsWriter(mds::WriterType::DDL_COMPLETE)};
        if (OB_FAIL(handle.get_obj()->replay_set_truncate_info(
                scn, truncate.truncate_info_.key_, truncate.truncate_info_, context))) {
        } else {
          context.single_log_commit(scn, scn);
        }
      }
    }
  }
  return ret;
}

int ObTabletForkMdsHelper::on_register(const char* buf, const int64_t len, mds::BufferCtx &ctx)
{
  int ret = OB_SUCCESS;
  int64_t pos = 0;
  ObTabletForkMdsArg arg;
  if (OB_FAIL(arg.deserialize(buf, len, pos))) {
  } else if (OB_FAIL(modify(arg, SCN::invalid_scn(), ctx))) {
  }
  return ret;
}

int ObTabletForkMdsHelper::on_replay(const char* buf, const int64_t len,
    const share::SCN &scn, mds::BufferCtx &ctx)
{
  int ret = OB_SUCCESS;
  int64_t pos = 0;
  ObTabletForkMdsArg arg;
  if (OB_FAIL(arg.deserialize(buf, len, pos))) {
  } else if (OB_FAIL(modify(arg, scn, ctx))) {
  }
  return ret;
}

int ObTabletForkMdsHelper::modify(
    const ObTabletForkMdsArg &arg,
    const share::SCN &scn,
    mds::BufferCtx &ctx)
{
  int ret = OB_SUCCESS;
  ObLS *tenant_ls = nullptr;

  if (OB_UNLIKELY(!arg.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(::oceanbase::share::server_service<::oceanbase::storage::ObLSService>()->get_ls(tenant_ls))) {
  }

  if (OB_SUCC(ret) && arg.autoinc_seq_arg_.is_valid()) {
    if (OB_FAIL(ObTabletAutoincSeqService::get_instance().batch_set_tablet_autoinc_seq_in_trans(
            *tenant_ls, arg.autoinc_seq_arg_.autoinc_params_, scn, ctx))) {
    } else {
      LOG_INFO("fork table: successfully set autoinc seq", K(scn),
          "param_cnt", arg.autoinc_seq_arg_.autoinc_params_.count());
    }
  }

  if (OB_SUCC(ret) && arg.truncate_arg_.is_valid()) {
    const ObTruncateTabletArg &truncate_arg = arg.truncate_arg_;
    ObTabletHandle tablet_handle;
    const ObTabletMapKey key(truncate_arg.index_tablet_id_);

    if (OB_FAIL(ObTabletCreateDeleteHelper::get_tablet(key, tablet_handle))) {
    } else if (OB_FAIL(tablet_handle.get_obj()->set_truncate_info(
        truncate_arg.truncate_info_.key_,
        truncate_arg.truncate_info_,
        static_cast<mds::MdsCtx &>(ctx),
        0/*lock_timeout_us*/))) {
    } else {
      LOG_INFO("fork table: successfully set truncate info", K(scn),
          K(truncate_arg.index_tablet_id_), K(truncate_arg.truncate_info_.key_));
    }
  }

  if (OB_FAIL(ret)) {
  } else {
    LOG_DEBUG("tablet fork mds applied", K(scn),
        "has_autoinc", arg.autoinc_seq_arg_.is_valid(),
        "autoinc_param_cnt", arg.autoinc_seq_arg_.is_valid() ? arg.autoinc_seq_arg_.autoinc_params_.count() : 0,
        "has_truncate", arg.truncate_arg_.is_valid());
  }
  return ret;
}

} // namespace storage
} // namespace oceanbase
