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
#define USING_LOG_PREFIX MDS
#include "storage/truncate_info/ob_truncate_info_mds_helper.h"
#include "share/rc/ob_server_runtime.h"
#include "storage/truncate_info/ob_truncate_info.h"
#include "storage/truncate_info/ob_truncate_tablet_arg.h"
#include "storage/tablet/ob_tablet_replay_executor.h"
#include "storage/tx_storage/ob_ls_service.h"
#include "storage/ls/ob_ls.h"
#include "storage/ls/rust_transaction_runtime.h"
#include "storage/ls/transaction_sstable_writer.h"
#include "share/schema/ob_schema_getter_guard.h"
namespace oceanbase
{
namespace storage
{
using namespace mds;
class ObTruncateInfoClogReplayExecutor final : public storage::ObTabletReplayExecutor
{
public:
  ObTruncateInfoClogReplayExecutor(ObTruncateTabletArg &truncate_arg);
  int init(mds::BufferCtx &user_ctx, const share::SCN &scn);
protected:
  bool is_replay_update_tablet_status_() const override
  {
    return false;
  }
  int do_replay_(ObTabletHandle &tablet_handle) override;
  virtual bool is_replay_update_mds_table_() const override
  {
    return true;
  }
private:
  mds::BufferCtx *user_ctx_;
  ObTruncateTabletArg &truncate_arg_;
  share::SCN scn_;
};

namespace
{
int decode_truncate_argument(const char *buf, int64_t len, common::ObIAllocator &allocator,
                              ObTruncateTabletArg &arg)
{
  int ret = OB_SUCCESS;
  int64_t pos = 0;
  if (buf == nullptr || len <= 0) {
    ret = common::OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(arg.deserialize(allocator, buf, len, pos))) {
  } else if (pos != len || !arg.is_valid() || arg.index_tablet_id_.is_ls_inner_tablet()) {
    ret = common::OB_INVALID_ARGUMENT;
  }
  return ret;
}
}

int ObTruncateInfoMdsHelper::prepare_truncate_effect(const char *buf, const int64_t len,
                                                      std::vector<uint8_t> &payload)
{
  int ret = OB_SUCCESS;
  common::ObArenaAllocator allocator("TruncateEffect");
  ObTruncateTabletArg arg;
  ObLS *ls = nullptr;
  ObTabletHandle tablet;
  share::schema::ObSchemaGetterGuard guard;
  const share::schema::ObTableSchema *table = nullptr;
  int64_t physical_version = 0;
  if (OB_FAIL(decode_truncate_argument(buf, len, allocator, arg))) {
  } else if (OB_FAIL(share::server_service<ObLSService>()->get_ls(ls))) {
  } else if (OB_FAIL(ls->get_tablet(arg.index_tablet_id_, tablet))) {
  } else if (OB_FAIL(prepare_transaction_effect_schema(*tablet.get_obj(), guard, table, physical_version))) {
  } else if (!table->is_global_index_table()) {
    ret = common::OB_INVALID_DATA;
  } else {
    int64_t pos = 0;
    payload.resize(2 * sizeof(int64_t) + len + table->get_serialize_size());
    auto *bytes = reinterpret_cast<char *>(payload.data());
    if (OB_FAIL(common::serialization::encode_i64(bytes, payload.size(), pos, physical_version))) {
    } else if (OB_FAIL(common::serialization::encode_i64(bytes, payload.size(), pos, len))) {
    } else {
      MEMCPY(bytes + pos, buf, len);
      pos += len;
      if (OB_FAIL(table->serialize(bytes, payload.size(), pos))) {
      } else {
        payload.resize(pos);
      }
    }
  }
  return ret;
}

int ObTruncateInfoMdsHelper::install_committed_truncate(ObLS &ls, const ObTruncateTabletArg &arg,
                                                        const share::SCN &scn)
{
  int ret = OB_SUCCESS;
  ObTabletHandle tablet;
  if (OB_FAIL(ls.get_tablet(arg.index_tablet_id_, tablet, 0, ObMDSGetTabletMode::READ_WITHOUT_CHECK))) {
    if (ret == common::OB_TABLET_NOT_EXIST && ls.get_tablet_change_checkpoint_scn() >= scn) {
      ret = OB_SUCCESS;
    }
  } else if (!tablet.get_obj()->is_empty_shell() && tablet.get_obj()->get_tablet_meta().mds_checkpoint_scn_ <= scn) {
    MdsCtx ctx{MdsWriter(WriterType::DDL_COMPLETE)};
    if (OB_FAIL(tablet.get_obj()->replay_set_truncate_info(
        scn, arg.truncate_info_.key_, arg.truncate_info_, ctx))) {
    } else {
      ctx.single_log_commit(scn, scn);
    }
  }
  return ret;
}

int ObTruncateInfoMdsHelper::install_truncate_effect(const char *buf, const int64_t len,
                                                    const share::SCN &scn, const TransactionEffectSource &source)
{
  int ret = OB_SUCCESS;
  common::ObArenaAllocator allocator("TruncateEffect");
  ObTruncateTabletArg arg;
  share::schema::ObTableSchema table;
  ObLS *ls = nullptr;
  int64_t pos = 0;
  int64_t physical_version = 0;
  int64_t argument_size = 0;
  uint64_t cutoff = 0;
  if (OB_FAIL(common::serialization::decode_i64(buf, len, pos, &physical_version))) {
  } else if (OB_FAIL(common::serialization::decode_i64(buf, len, pos, &argument_size))) {
  } else if (physical_version <= 0 || argument_size <= 0 || argument_size >= len - pos) {
    ret = common::OB_INVALID_DATA;
  } else if (OB_FAIL(decode_truncate_argument(buf + pos, argument_size, allocator, arg))) {
  } else {
    pos += argument_size;
    if (OB_FAIL(table.deserialize(buf, len, pos))) {
    } else if (pos != len || !table.is_valid() || !table.is_global_index_table()) {
      ret = common::OB_INVALID_DATA;
    } else if (OB_FAIL(share::server_service<ObLSService>()->get_ls(ls))) {
    } else if (OB_FAIL(source.source_version(cutoff))) {
    } else if (cutoff != 0 && OB_FAIL(ls->materialize_effect_source(
        arg.index_tablet_id_, cutoff, source, table, physical_version, true))) {
    } else {
      ret = install_committed_truncate(*ls, arg, scn);
    }
  }
  return ret;
}

int ObTruncateInfoMdsHelper::on_register(
  const char* buf,
  const int64_t len,
  BufferCtx &ctx)
{
  MDS_TG(1_s);
  int ret = OB_SUCCESS;
  ObArenaAllocator tmp_allocator;
  ObTruncateTabletArg arg;
  int64_t pos = 0;
  ObLS *tenant_ls = nullptr;
  ObTabletHandle tablet_handle;
  mds::MdsCtx &user_ctx = static_cast<mds::MdsCtx &>(ctx);

  if (OB_UNLIKELY(nullptr == buf || len <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (CLICK_FAIL(arg.deserialize(tmp_allocator, buf, len, pos))) {
  } else if (OB_UNLIKELY(!arg.is_valid())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(::oceanbase::share::server_service<::oceanbase::storage::ObLSService>()->get_ls(tenant_ls))) {
  } else if (OB_FAIL(tenant_ls->get_tablet(arg.index_tablet_id_, tablet_handle))) {
  } else if (OB_FAIL(tablet_handle.get_obj()->set_truncate_info(
      arg.truncate_info_.key_,
      arg.truncate_info_,
      user_ctx,
      0/*lock_timeout_us*/))) {
  } else {
    LOG_INFO("[TRUNCATE INFO] on_register for ObTruncateTabletArg", K(ret), K(arg), K(user_ctx.get_writer()));
  }
  return ret;
}

int ObTruncateInfoMdsHelper::on_replay(
    const char* buf,
    const int64_t len,
    const share::SCN &scn,
    BufferCtx &ctx)
{
  MDS_TG(1_s);
  int ret = OB_SUCCESS;
  ObArenaAllocator tmp_allocator;
  ObTruncateTabletArg arg;
  int64_t pos = 0;

  if (OB_ISNULL(buf) || OB_UNLIKELY(len <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (CLICK_FAIL(arg.deserialize(tmp_allocator, buf, len, pos))) {
  } else if (OB_UNLIKELY(!arg.is_valid())) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    ObTruncateInfoClogReplayExecutor executor(arg);
    if (OB_FAIL(executor.init(ctx, scn))) {
    } else if (OB_FAIL(executor.execute(scn, arg.index_tablet_id_))) {
    } else {
      LOG_INFO("[TRUNCATE INFO] on_replay for ObTruncateTabletArg", K(ret), K(arg));
    }
  }
  return ret;
}

ObTruncateInfoClogReplayExecutor::ObTruncateInfoClogReplayExecutor(
    ObTruncateTabletArg &truncate_arg)
    : user_ctx_(nullptr),
      truncate_arg_(truncate_arg),
      scn_()
{
}

int ObTruncateInfoClogReplayExecutor::init(
  mds::BufferCtx &user_ctx, 
  const share::SCN &scn)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(is_inited_)) {
    ret = OB_INIT_TWICE;
  } else if (OB_UNLIKELY(!truncate_arg_.is_valid() || !scn.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    user_ctx_ = &user_ctx;
    scn_ = scn;
    is_inited_ = true;
  }
  return ret;
}

int ObTruncateInfoClogReplayExecutor::do_replay_(ObTabletHandle &tablet_handle)
{
  int ret = OB_SUCCESS;
  mds::MdsCtx &user_ctx = static_cast<mds::MdsCtx&>(*user_ctx_);
  if (OB_FAIL(tablet_handle.get_obj()->replay_set_truncate_info(
      scn_,
      truncate_arg_.truncate_info_.key_,
      truncate_arg_.truncate_info_,
      user_ctx))) {
  }
  return ret;
}

} // namespace storage
} // namespace oceanbase
