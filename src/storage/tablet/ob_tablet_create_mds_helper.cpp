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

#include "rust/config.h"
#include "storage/tablet/ob_tablet_create_mds_helper.h"
#include "lib/alloc/alloc_func.h"
#include "share/rc/ob_server_runtime.h"
#include "share/schema/ob_schema_getter_guard.h"
#include "storage/ls/transaction_sstable_writer.h"
#include "storage/meta_store/storage_meta_service.h"
#include "storage/ls/rust_transaction_runtime.h"
#include "data_plane/transaction/ob_tx_control.h"
#include "storage/multi_data_source/ob_tablet_create_mds_ctx.h"
#include "storage/tablet/ob_batch_create_tablet_pretty_arg.h"
#include "storage/tablet/ob_tablet_create_replay_executor.h"
#include "storage/tx_storage/ob_ls_service.h"

#include <map>
#include <memory>

#define USING_LOG_PREFIX MDS
#define PRETTY_ARG(arg) (ObBatchCreateTabletPrettyArg(arg))

using namespace oceanbase::common;
using namespace oceanbase::share;
using namespace oceanbase::transaction;

namespace oceanbase
{
namespace storage
{
namespace
{
constexpr double MEMORY_BUDGET_PER_EFFECTIVE_GIB =
    static_cast<double>(4LL << 30) / 5;
}

ERRSIM_POINT_DEF(EN_CREATE_TABLET_FAILED);

int ObTabletCreateMdsHelper::register_process(
    const obcall::ObBatchCreateTabletArg &arg,
    mds::BufferCtx &ctx)
{
  MDS_TG(1_s);
  int ret = OB_SUCCESS;
  bool valid = false;
  common::ObSArray<ObTabletID> tablet_id_array;
  if (CLICK_FAIL(tablet_id_array.reserve(arg.get_tablet_count()))) {
  } else if (CLICK_FAIL(check_create_arg(arg, valid))) {
  } else if (OB_UNLIKELY(!valid)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (CLICK_FAIL(create_tablets(arg, false/*for_replay*/, share::SCN::invalid_scn(), ctx, tablet_id_array))) {
  } else if (!arg.set_binding_info_outside_create() && CLICK_FAIL(ObTabletBindingHelper::modify_tablet_binding_for_new_mds_create(arg, SCN::invalid_scn(), ctx))) {
  }

  if (OB_FAIL(ret)) {
    // roll back
    int tmp_ret = OB_SUCCESS;
    if (CLICK_TMP_FAIL(rollback_remove_tablets(tablet_id_array))) {
      LOG_ERROR("failed to roll back remove tablets", K(tmp_ret));
      ob_usleep(1 * 1000 * 1000);
      ob_abort();
    }
  } else if (CLICK_FAIL(ObTabletCreateDeleteMdsUserData::set_tablet_gc_trigger())) {
  }
  LOG_INFO("create tablet register", KR(ret), "arg", PRETTY_ARG(arg));
  return ret;
}

int ObTabletCreateMdsHelper::on_register(
    const char* buf,
    const int64_t len,
    mds::BufferCtx &ctx)
{
  MDS_TG(1_s);
  int ret = OB_SUCCESS;
  obcall::ObBatchCreateTabletArg arg;
  int64_t pos = 0;

  if (OB_ISNULL(buf) || OB_UNLIKELY(len <= 0)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (CLICK_FAIL(arg.deserialize(buf, len, pos))) {
  } else if (OB_UNLIKELY(!arg.is_valid())) {
    ret = OB_ERR_UNEXPECTED;
    LOG_WARN("arg is invalid", K(ret), "arg", PRETTY_ARG(arg));
  } else if (OB_FAIL(convert_schemas(arg))) {
  } else if (CLICK_FAIL(check_create_new_tablets(arg, false/*is_replay*/))) {
    LOG_WARN("failed to check crate new tablets", K(ret), "arg", PRETTY_ARG(arg));
  } else if (CLICK_FAIL(register_process(arg, ctx))) {
    LOG_WARN("fail to register_process", K(ret), "arg", PRETTY_ARG(arg));
  }
  return ret;
}

int ObTabletCreateMdsHelper::replay_process(
    const obcall::ObBatchCreateTabletArg &arg,
    const share::SCN &scn,
    mds::BufferCtx &ctx)
{
  MDS_TG(1_s);
  int ret = OB_SUCCESS;
  common::ObSArray<ObTabletID> tablet_id_array;
  ObLS *tenant_ls = nullptr;
  share::SCN tablet_change_checkpoint_scn;
  if (CLICK_FAIL(tablet_id_array.reserve(arg.get_tablet_count()))) {
  } else if (CLICK_FAIL(get_ls(tenant_ls))) {
  } else {
    tablet_change_checkpoint_scn = tenant_ls->get_tablet_change_checkpoint_scn();
    if (scn <= tablet_change_checkpoint_scn) {
      LOG_INFO("current scn is smaller than ls tablet change check point scn, log replaying can be skipped",
          K(ret), K(scn), K(tablet_change_checkpoint_scn));
    } else if (CLICK_FAIL(create_tablets(arg, true/*for_replay*/, scn, ctx, tablet_id_array))) {
    } else if (!arg.set_binding_info_outside_create()
               && CLICK_FAIL(ObTabletBindingHelper::modify_tablet_binding_for_new_mds_create(
                      arg, scn, ctx))) {
    } else if (CLICK_FAIL(ObTabletCreateDeleteMdsUserData::set_tablet_gc_trigger())) {
    }
  }

  if (CLICK_FAIL(ret)) {
    // roll back
    int tmp_ret = OB_SUCCESS;
    if (CLICK() && OB_TMP_FAIL(rollback_remove_tablets(tablet_id_array))) {
      LOG_ERROR("failed to roll back remove tablets", K(tmp_ret));
      ob_usleep(1 * 1000 * 1000);
      ob_abort();
    }
  }
  LOG_INFO("create tablet replay", KR(ret), K(scn), "arg", PRETTY_ARG(arg));
  return ret;
}

int ObTabletCreateMdsHelper::on_replay(
    const char* buf,
    const int64_t len,
    const share::SCN &scn,
    mds::BufferCtx &ctx)
{
  MDS_TG(1_s);
  int ret = OB_SUCCESS;
  obcall::ObBatchCreateTabletArg arg;
  int64_t pos = 0;

  if (OB_ISNULL(buf) || OB_UNLIKELY(len <= 0) || OB_UNLIKELY(!scn.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (CLICK_FAIL(arg.deserialize(buf, len, pos))) {
  } else if (OB_UNLIKELY(!arg.is_valid())) {
    ret = OB_ERR_UNEXPECTED;
    LOG_WARN("arg is invalid", K(ret), "arg", PRETTY_ARG(arg));
  } else if (OB_FAIL(convert_schemas(arg))) {
  } else if (CLICK_FAIL(check_create_new_tablets(arg, true/*is_replay*/))) {
  } else if (CLICK_FAIL(replay_process(arg, scn, ctx))) {
    LOG_WARN("fail to replay_process", K(ret), "arg", PRETTY_ARG(arg));
  }

  if (OB_FAIL(ret)) {
    handle_ret_for_replay(ret);
  }

  return ret;
}

static bool is_supported_auxiliary_index(share::schema::ObIndexType type)
{
  using namespace share::schema;
  return is_ordinary_local_storage_index(type) || type == INDEX_TYPE_SPATIAL_LOCAL
      || type == INDEX_TYPE_SPATIAL_GLOBAL_LOCAL_STORAGE
      || type == INDEX_TYPE_HEAP_ORGANIZED_TABLE_PRIMARY
      || is_local_fts_index(type) || is_multivalue_index_aux(type)
      || is_local_vec_hnsw_index(type) || is_local_vec_ivf_index(type);
}

int ObTabletCreateMdsHelper::decode_create_effect(
    const char *buf, const int64_t len, obcall::ObBatchCreateTabletArg &arg,
    ObIArray<LobTabletBinding> &bindings)
{
  int ret = OB_SUCCESS;
  int64_t pos = 0;
  if (OB_ISNULL(buf) || len <= 0) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(arg.deserialize(buf, len, pos))) {
  } else if (pos != len || !arg.is_valid() || arg.tablets_.empty()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (arg.create_type_ != ObTabletMdsUserDataType::CREATE_TABLET) {
    ret = OB_NOT_SUPPORTED;
  } else if (OB_FAIL(convert_schemas(arg))) {
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < arg.tablets_.count(); ++i) {
    const auto &info = arg.tablets_.at(i);
    LobTabletBinding binding;
    const bool existing_data_tablet = is_pure_aux_tablets(info);
    const bool has_fork = !info.fork_tablet_infos_.empty();
    if ((!is_mixed_tablets(info) && !existing_data_tablet)
        || (has_fork && info.fork_tablet_infos_.count() != info.tablet_ids_.count())
        || !info.create_commit_versions_.empty()) {
      ret = OB_NOT_SUPPORTED;
    }
    for (int64_t j = 0; OB_SUCC(ret) && j < info.tablet_ids_.count(); ++j) {
      const auto &id = info.tablet_ids_.at(j);
      const ObCreateTabletSchema *schema = nullptr;
      bool need_empty_major = false;
      bool micro_index_clustered = false;
      share::ObForkTabletInfo fork_info;
      if (id.is_ls_inner_tablet()) {
        ret = OB_INVALID_ARGUMENT;
      } else if (OB_FAIL(info.get_fork_tablet_info(j, fork_info))) {
      } else if (fork_info.is_valid() && (existing_data_tablet || fork_info.is_complete()
                 || fork_info.get_fork_src_tablet_id() == id
                 || fork_info.get_fork_src_tablet_id().is_ls_inner_tablet())) {
        ret = OB_INVALID_ARGUMENT;
      } else if (OB_FAIL(check_and_get_create_tablet_schema_info(
          arg.create_tablet_schemas_, arg.tablet_extra_infos_, info, j,
          schema, need_empty_major, micro_index_clustered))) {
      } else if (schema->is_aux_lob_meta_table()) {
        if (binding.meta_.is_valid()) {
          ret = OB_INVALID_ARGUMENT;
        } else {
          binding.meta_ = id;
        }
      } else if (schema->is_aux_lob_piece_table()) {
        if (binding.piece_.is_valid()) {
          ret = OB_INVALID_ARGUMENT;
        } else {
          binding.piece_ = id;
        }
      } else if ((existing_data_tablet || id != info.data_tablet_id_)
                 && !is_supported_auxiliary_index(schema->get_index_type())) {
        ret = OB_NOT_SUPPORTED;
      }
    }
    if (OB_SUCC(ret)) {
      if (!binding.is_empty() && !binding.is_valid_for(info.data_tablet_id_)) {
        ret = OB_INVALID_ARGUMENT;
      } else {
        ret = bindings.push_back(binding);
      }
    }
  }
  return ret;
}

namespace
{
struct ForkSourceSchema {
  uint64_t table_id;
  int64_t physical_schema_version;
};

int check_native_row_schema(const ObCreateTabletSchema &schema, bool &supported,
                            const bool rebuild_rows = false)
{
  using namespace share::schema;
  const auto index_type = schema.get_index_type();
  const bool data_tablet = schema.get_table_type() == SYSTEM_TABLE
      || (schema.is_user_data_table() && (!schema.is_user_hidden_table() || rebuild_rows));
  const bool vector_index = is_local_vec_ivf_index(index_type)
      || is_vec_rowkey_vid_type(index_type) || is_vec_vid_rowkey_type(index_type)
      || is_vec_delta_buffer_type(index_type) || is_vec_index_id_type(index_type)
      || is_vec_index_snapshot_data_type(index_type)
      || is_local_hybrid_vec_index(index_type);
  const bool supported_index = is_index_support_empty_table_opt(index_type)
      || index_type == INDEX_TYPE_HEAP_ORGANIZED_TABLE_PRIMARY
      || ObSimpleTableSchemaV2::is_spatial_index(index_type)
      || is_local_fts_index(index_type) || is_multivalue_index_aux(index_type)
      || vector_index;
  supported = data_tablet || schema.is_aux_lob_meta_table() || schema.is_aux_lob_piece_table()
      || (schema.is_index_table() && (schema.can_read_index() || schema.can_backfill_index())
          && supported_index);
  supported = supported && !schema.is_column_info_simplified();
  if (!supported) {
    return OB_SUCCESS;
  }
  ObSEArray<ObColDesc, 4> keys;
  const int ret = schema.get_rowkey_column_ids(keys);
  if (OB_SUCCESS != ret) {
    return ret;
  }
  supported = !keys.empty();
  for (int64_t i = 0; supported && i < keys.count(); ++i) {
    const auto &key = keys.at(i);
    supported = key.col_order_ == ObOrderType::ASC
        && data_plane::supports_local_transaction_key_type(key.col_type_);
  }
  const auto &columns = schema.get_store_column_schemas();
  for (int64_t i = 0; supported && i < columns.count(); ++i) {
    const auto &column = columns.at(i);
    const auto type = column.get_data_type();
    supported = !column.is_column_stored_in_sstable()
        || type == ObVarcharType || type == ObCharType
        || ((!ob_is_text_tc(type) || column.is_rowkey_column())
            && data_plane::supports_local_transaction_key_type(column.meta_type_))
        || ((data_tablet || vector_index) && column.meta_type_.is_lob_storage());
  }
  return ret;
}

int append_effect_i64(std::vector<uint8_t> &bytes, int64_t value)
{
  int64_t pos = bytes.size();
  bytes.resize(bytes.size() + sizeof(value));
  return serialization::encode_i64(reinterpret_cast<char *>(bytes.data()), bytes.size(), pos, value);
}

int decode_fork_source_schemas(const char *buf, int64_t len, int64_t &base_position, int64_t &base_size,
    std::map<uint64_t, ForkSourceSchema> &sources,
    std::map<uint64_t, std::unique_ptr<schema::ObTableSchema>> &schemas)
{
  int ret = OB_SUCCESS;
  int64_t pos = 0;
  int64_t count = 0;
  if (OB_FAIL(serialization::decode_i64(buf, len, pos, &base_size))) {
  } else if (base_size <= 0 || base_size > len - pos) {
    ret = OB_INVALID_DATA;
  } else {
    base_position = pos;
    pos += base_size;
    if (OB_FAIL(serialization::decode_i64(buf, len, pos, &count))) {
    } else if (count <= 0 || count > (len - pos) / (3 * sizeof(int64_t))) {
      ret = OB_INVALID_DATA;
    }
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < count; ++i) {
    int64_t tablet_id = 0;
    int64_t table_id = 0;
    int64_t version = 0;
    if (OB_FAIL(serialization::decode_i64(buf, len, pos, &tablet_id))) {
    } else if (OB_FAIL(serialization::decode_i64(buf, len, pos, &table_id))) {
    } else if (OB_FAIL(serialization::decode_i64(buf, len, pos, &version))) {
    } else if (tablet_id <= 0 || table_id <= 0 || version <= 0
        || !sources.emplace(tablet_id, ForkSourceSchema{static_cast<uint64_t>(table_id), version}).second) {
      ret = OB_INVALID_DATA;
    }
  }
  if (OB_SUCC(ret)) {
    if (OB_FAIL(serialization::decode_i64(buf, len, pos, &count))) {
    } else if (count <= 0 || static_cast<size_t>(count) > sources.size()) {
      ret = OB_INVALID_DATA;
    }
  }
  for (int64_t i = 0; OB_SUCC(ret) && i < count; ++i) {
    int64_t size = 0;
    int64_t schema_pos = 0;
    if (OB_FAIL(serialization::decode_i64(buf, len, pos, &size))) {
    } else if (size <= 0 || size > len - pos) {
      ret = OB_INVALID_DATA;
    } else {
      std::unique_ptr<schema::ObTableSchema> table(new (std::nothrow) schema::ObTableSchema());
      if (table == nullptr) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else if (OB_FAIL(table->deserialize(buf + pos, size, schema_pos))) {
      } else if (schema_pos != size || !table->is_valid()) {
        ret = OB_INVALID_DATA;
      } else {
        const uint64_t table_id = table->get_table_id();
        if (!schemas.emplace(table_id, std::move(table)).second) {
          ret = OB_INVALID_DATA;
        }
        pos += size;
      }
    }
  }
  if (OB_SUCC(ret) && pos != len) {
    ret = OB_INVALID_DATA;
  }
  return ret;
}
}

int ObTabletCreateMdsHelper::prepare_create_effect(
    const char *buf, const int64_t len, std::vector<uint8_t> &fork_effect, bool &native_storage)
{
  native_storage = false;
  obcall::ObBatchCreateTabletArg arg;
  ObSEArray<LobTabletBinding, 4> bindings;
  int ret = decode_create_effect(buf, len, arg, bindings);
  bool valid = false;
  if (OB_FAIL(ret)) {
  } else if (OB_FAIL(check_create_arg(arg, valid))) {
  } else if (!valid) {
    ret = OB_STATE_NOT_MATCH;
  } else if (OB_FAIL(check_create_new_tablets(arg, false))) {
  } else if ((config::_enable_rust_tablet_storage() || arg.rebuild_rows_) && is_native_create_group(arg)) {
    native_storage = true;
    for (int64_t tablet = 0; OB_SUCC(ret) && native_storage && tablet < arg.tablets_.count(); ++tablet) {
      const auto &info = arg.tablets_.at(tablet);
      const bool standalone_index = is_pure_aux_tablets(info);
      for (int64_t i = 0; OB_SUCC(ret) && native_storage && i < info.tablet_ids_.count(); ++i) {
        const ObCreateTabletSchema *schema = nullptr;
        bool need_empty_major = false;
        bool micro_index_clustered = false;
        if (OB_FAIL(check_and_get_create_tablet_schema_info(
            arg.create_tablet_schemas_, arg.tablet_extra_infos_, info, i, schema,
            need_empty_major, micro_index_clustered))) {
        } else if (standalone_index && !schema->is_index_table()) {
          native_storage = false;
        } else if (standalone_index && !need_empty_major && !schema->can_backfill_index()) {
          native_storage = false;
        } else if (OB_FAIL(check_native_row_schema(*schema, native_storage, arg.rebuild_rows_))) {
        } else if (native_storage && standalone_index && !need_empty_major) {
          const tablet_storage_rs::StoreHandle *source_store = nullptr;
          if (OB_FAIL(STORAGE_META_SERVICE.get_native_row_store(info.data_tablet_id_, source_store))) {
          } else {
            native_storage = source_store != nullptr;
          }
        }
      }
    }
  }
  ObLS *ls = nullptr;
  bool native_fork = false;
  std::map<uint64_t, ForkSourceSchema> sources;
  std::map<uint64_t, std::vector<uint8_t>> schemas;
  for (int64_t i = 0; OB_SUCC(ret) && i < arg.tablets_.count(); ++i) {
    const auto &fork_infos = arg.tablets_.at(i).fork_tablet_infos_;
    for (int64_t j = 0; OB_SUCC(ret) && j < fork_infos.count(); ++j) {
      const auto &fork = fork_infos.at(j);
      const auto &id = fork.get_fork_src_tablet_id();
      if (!fork.is_valid() || sources.find(id.id()) != sources.end()) {
        continue;
      }
      ObTabletHandle tablet;
      schema::ObSchemaGetterGuard guard;
      const schema::ObTableSchema *table = nullptr;
      const tablet_storage_rs::StoreHandle *native_source = nullptr;
      int64_t physical_schema_version = 0;
      if (ls == nullptr && OB_FAIL(get_ls(ls))) {
      } else if (OB_FAIL(ls->get_tablet(id, tablet))) {
      } else if (STORAGE_META_SERVICE.may_have_native_tablets()
          && OB_FAIL(STORAGE_META_SERVICE.get_native_row_store(id, native_source))) {
      } else if (native_source != nullptr) {
        native_fork = true;
      } else if (OB_FAIL(prepare_transaction_effect_schema(
          *tablet.get_obj(), guard, table, physical_schema_version))) {
      } else {
        const uint64_t table_id = table->get_table_id();
        sources.emplace(id.id(), ForkSourceSchema{table_id, physical_schema_version});
        auto [schema, inserted] = schemas.try_emplace(table_id);
        if (inserted) {
          auto &bytes = schema->second;
          bytes.resize(table->get_serialize_size());
          int64_t pos = 0;
          if (OB_FAIL(table->serialize(reinterpret_cast<char *>(bytes.data()), bytes.size(), pos))) {
          } else {
            bytes.resize(pos);
          }
        }
      }
    }
  }
  if (OB_SUCC(ret) && native_fork) {
    if (!sources.empty() || !is_native_create_group(arg, true)) {
      ret = OB_NOT_SUPPORTED;
      LOG_USER_ERROR(OB_NOT_SUPPORTED, "Fork with mixed tablet storage is");
    }
    for (int64_t i = 0; OB_SUCC(ret) && i < arg.tablets_.count(); ++i) {
      const auto &info = arg.tablets_.at(i);
      const auto &binding = bindings.at(i);
      ObForkTabletInfo data;
      ObForkTabletInfo meta;
      ObForkTabletInfo piece;
      for (int64_t j = 0; OB_SUCC(ret) && j < info.tablet_ids_.count(); ++j) {
        const auto &id = info.tablet_ids_.at(j);
        ObForkTabletInfo fork;
        if (OB_FAIL(info.get_fork_tablet_info(j, fork))) {
        } else if (!fork.is_valid()) {
          ret = OB_NOT_SUPPORTED;
        } else if (id == info.data_tablet_id_) {
          data = fork;
        } else if (id == binding.meta_) {
          meta = fork;
        } else if (id == binding.piece_) {
          piece = fork;
        }
      }
      if (OB_SUCC(ret) && !binding.is_empty()) {
        ObTabletHandle tablet;
        ObTabletBindingMdsUserData source_binding;
        if (!data.is_valid() || !meta.is_valid() || !piece.is_valid()
            || data.get_fork_snapshot_version() != meta.get_fork_snapshot_version()
            || data.get_fork_snapshot_version() != piece.get_fork_snapshot_version()) {
          ret = OB_STATE_NOT_MATCH;
        } else if (OB_FAIL(ls->get_tablet(data.get_fork_src_tablet_id(), tablet))) {
        } else if (OB_FAIL(tablet.get_obj()->ObITabletMdsInterface::get_ddl_data(
            SCN::max_scn(), source_binding))) {
        } else if (source_binding.lob_meta_tablet_id_ != meta.get_fork_src_tablet_id()
            || source_binding.lob_piece_tablet_id_ != piece.get_fork_src_tablet_id()) {
          ret = OB_STATE_NOT_MATCH;
        }
      }
    }
    native_storage = OB_SUCC(ret);
  }
  if (OB_SUCC(ret) && !sources.empty() && OB_SUCC(ret = append_effect_i64(fork_effect, len))) {
    fork_effect.insert(fork_effect.end(), buf, buf + len);
    if (OB_FAIL(append_effect_i64(fork_effect, sources.size()))) {
    } else {
      for (const auto &[tablet_id, source] : sources) {
        if (OB_FAIL(append_effect_i64(fork_effect, tablet_id))) {
        } else if (OB_FAIL(append_effect_i64(fork_effect, source.table_id))) {
        } else if (OB_FAIL(append_effect_i64(fork_effect, source.physical_schema_version))) {
        }
        if (OB_FAIL(ret)) {
          break;
        }
      }
    }
    if (OB_SUCC(ret) && OB_SUCC(ret = append_effect_i64(fork_effect, schemas.size()))) {
      for (const auto &entry : schemas) {
        const auto &bytes = entry.second;
        if (OB_FAIL(append_effect_i64(fork_effect, bytes.size()))) {
          break;
        }
        fork_effect.insert(fork_effect.end(), bytes.begin(), bytes.end());
      }
    }
  }
  return ret;
}

int ObTabletCreateMdsHelper::install_create_effect(
    const char *buf, const int64_t len, const share::SCN &scn,
    const TransactionEffectSource &source, const bool has_source_schemas, const bool native_storage)
{
  obcall::ObBatchCreateTabletArg arg;
  ObSEArray<LobTabletBinding, 4> bindings;
  std::map<uint64_t, ForkSourceSchema> sources;
  std::map<uint64_t, std::unique_ptr<schema::ObTableSchema>> schemas;
  int ret = OB_SUCCESS;
  int64_t base_position = 0;
  int64_t base_size = len;
  ObLS *ls = nullptr;
  if (OB_FAIL(get_ls(ls))) {
  } else if (scn <= ls->get_tablet_change_checkpoint_scn()) {
    // Its creation or subsequent deletion is covered by durable storage metadata.
  } else if (has_source_schemas && OB_FAIL(decode_fork_source_schemas(
      buf, len, base_position, base_size, sources, schemas))) {
  } else if (OB_FAIL(decode_create_effect(buf + base_position, base_size, arg, bindings))) {
  } else if (native_storage && (has_source_schemas || !is_native_create_group(arg, true))) {
    ret = OB_NOT_SUPPORTED;
  } else {
    const auto materialize_source = [&](const ObForkTabletInfo &fork) {
      const auto &source_tablet = fork.get_fork_src_tablet_id();
      const auto layout = sources.find(source_tablet.id());
      if (layout == sources.end()) {
        return OB_INVALID_DATA;
      }
      const auto schema = schemas.find(layout->second.table_id);
      return schema == schemas.end() ? OB_INVALID_DATA : ls->materialize_effect_source(
          source_tablet, fork.get_fork_snapshot_version(), source, *schema->second,
          layout->second.physical_schema_version);
    };
    for (int64_t i = 0; OB_SUCC(ret) && i < arg.tablets_.count(); ++i) {
      const auto &info = arg.tablets_.at(i);
      for (int64_t j = 0; OB_SUCC(ret) && j < info.tablet_ids_.count(); ++j) {
        const auto &id = info.tablet_ids_.at(j);
        const LobTabletBinding binding = id == info.data_tablet_id_
            ? bindings.at(i) : LobTabletBinding{};
        const ObCreateTabletSchema *schema = nullptr;
        bool need_empty_major = false;
        bool micro_index_clustered = false;
        bool exists = false;
        share::ObForkTabletInfo fork_info;
        if (OB_FAIL(info.get_fork_tablet_info(j, fork_info))) {
        } else if (fork_info.is_valid() && !native_storage && OB_FAIL(materialize_source(fork_info))) {
        } else if (fork_info.is_valid() && native_storage && OB_FAIL(ls->get_tablet_svr()->has_tablet(id, exists))) {
        } else if (fork_info.is_valid() && native_storage && !exists && OB_FAIL(source.fork_native_tablet(
            fork_info.get_fork_src_tablet_id(), id, fork_info.get_fork_snapshot_version()))) {
        } else if (OB_FAIL(check_and_get_create_tablet_schema_info(
            arg.create_tablet_schemas_, arg.tablet_extra_infos_, info, j,
            schema, need_empty_major, micro_index_clustered))) {
        } else {
          if (native_storage && fork_info.is_valid()) {
            fork_info.set_complete();
          }
          const bool index_empty_major = need_empty_major
              && share::schema::is_index_support_empty_table_opt(schema->get_index_type());
          const int64_t snapshot_version = is_pure_aux_tablets(info) || index_empty_major
              ? scn.get_val_for_tx() : arg.major_frozen_scn_.get_val_for_tx();
          ret = ls->get_tablet_svr()->install_committed_tablet(
              id, info.data_tablet_id_, binding, scn, snapshot_version, *schema,
              need_empty_major && !native_storage, arg.clog_checkpoint_scn_,
              micro_index_clustered && !native_storage,
              fork_info, native_storage, arg.rebuild_rows_);
        }
      }
    }
  }
  return ret;
}

int ObTabletCreateMdsHelper::check_create_new_tablets(
  const int64_t inc_tablet_cnt,
  const ObTabletCreateThrottlingLevel level)
{
  int ret = OB_SUCCESS;
  
  ObStorageMetaMemMgr *t3m = ::oceanbase::share::server_service<::oceanbase::storage::ObStorageMetaMemMgr>();
  int64_t tablet_cnt_per_gb = 20000; // default value

  tablet_cnt_per_gb = config::_max_tablet_cnt_per_gb();
  switch (level) {
    case ObTabletCreateThrottlingLevel::SOFT:
      tablet_cnt_per_gb = MAX(tablet_cnt_per_gb, 30000);
      break;
    case ObTabletCreateThrottlingLevel::FREE:
      tablet_cnt_per_gb = MAX(tablet_cnt_per_gb, 40000);
      break;
    default:
      // do nothing
      break;
    }

  if (OB_SUCC(ret)) {
    const double memory_budget = lib::get_memory_budget();
    const int64_t max_tablet_cnt = memory_budget
        / MEMORY_BUDGET_PER_EFFECTIVE_GIB * tablet_cnt_per_gb;
    const int64_t cur_tablet_cnt = t3m->get_total_tablet_cnt();

    if (OB_UNLIKELY(cur_tablet_cnt + inc_tablet_cnt > max_tablet_cnt)) {
      ret = OB_TOO_MANY_PARTITIONS_ERROR;
    }
  }
  return ret;
}

int ObTabletCreateMdsHelper::check_create_new_tablets(const obcall::ObBatchCreateTabletArg &arg, const bool is_replay)
{
  int ret = OB_SUCCESS;
  bool skip_check = !arg.need_check_tablet_cnt_;
  bool is_truncate = false;
  // skip hidden tablet creation
  for (int64_t i = 0; OB_SUCC(ret) && !skip_check && i < arg.create_tablet_schemas_.count(); ++i) {
    if (OB_ISNULL(arg.create_tablet_schemas_[i])) {
      ret = OB_INVALID_ARGUMENT;
    } else if (arg.create_tablet_schemas_[i]->is_user_hidden_table()) {
      skip_check = true;
    } else if (OB_INVALID_VERSION != arg.create_tablet_schemas_[i]->get_truncate_version()) {
      is_truncate = true;
    }
  }
  if (OB_FAIL(ret)) {
  } else if (skip_check) {
  } else if (is_truncate) {
    // for leader, we should use timeout from ddl request
    // for follower, quick failure to release replay thread and other resource like lock
    const int64_t timeout = is_replay ? 0 : THIS_WORKER.get_timeout_remain();
    const int64_t start_time = ObTimeUtility::fast_current_time();
    do {
      ret = check_create_new_tablets(arg.get_tablet_count(),
                  is_replay ? ObTabletCreateThrottlingLevel::FREE : ObTabletCreateThrottlingLevel::SOFT);
      if (OB_SUCC(ret)) {
        // do nothing
      } else if (OB_UNLIKELY(OB_TOO_MANY_PARTITIONS_ERROR == ret)) {
        if (ObTimeUtility::fast_current_time() - start_time >= timeout) {
          ret = OB_TIMEOUT;
        } else {
          ob_usleep(1000 * 1000L); // sleep 1s
        }
      } else {
      }
    } while (OB_TOO_MANY_PARTITIONS_ERROR == ret);
  } else if (OB_FAIL(check_create_new_tablets(arg.get_tablet_count(),
              is_replay ? ObTabletCreateThrottlingLevel::FREE : ObTabletCreateThrottlingLevel::STRICT))) {
  }
  return ret;
}

int ObTabletCreateMdsHelper::check_create_arg(
    const obcall::ObBatchCreateTabletArg &arg,
    bool &valid)
{
  int ret = OB_SUCCESS;
  valid = true;
  int64_t aux_info_idx = -1;
  ObSArray<int64_t> aux_info_idx_array;

  for (int64_t i = 0; OB_SUCC(ret) && valid && i < arg.tablets_.count(); ++i) {
    const obcall::ObCreateTabletInfo &info = arg.tablets_.at(i);
    const ObTabletID &data_tablet_id = info.data_tablet_id_;
    if (is_contain(aux_info_idx_array, i)) {
      // do nothing
    } else if (is_pure_data_tablets(info) || is_mixed_tablets(info)) {
      if (OB_FAIL(check_pure_data_or_mixed_tablets_info(info, valid))) {
      }
    } else if (is_pure_aux_tablets(info)) {
      if (OB_FAIL(check_pure_aux_tablets_info(info, valid))) {
      }
    } else if (info.is_bind_hidden_tablets()) {
      for (int64_t i = 0; OB_SUCC(ret) && i < info.tablet_ids_.count(); ++i) {
        const ObTabletID &tablet_id = info.tablet_ids_.at(i);
        bool has_related_aux_info = find_aux_info_for_hidden_tablets(arg, tablet_id, aux_info_idx);
        if (has_related_aux_info) {
          const obcall::ObCreateTabletInfo &aux_info = arg.tablets_.at(aux_info_idx);
          if (OB_FAIL(check_hidden_tablets_info(info, &aux_info, valid))) {
          } else if (OB_FAIL(aux_info_idx_array.push_back(aux_info_idx))) {
          }
        } else if (OB_FAIL(check_hidden_tablets_info(info, nullptr/*aux_info*/, valid))) {
        }
      }
    }
  }

  return ret;
}

int ObTabletCreateMdsHelper::create_tablets(
    const obcall::ObBatchCreateTabletArg &arg,
    const bool for_replay,
    const share::SCN &scn,
    mds::BufferCtx &ctx,
    common::ObIArray<common::ObTabletID> &tablet_id_array)
{
  MDS_TG(10_ms);
  int ret = OB_SUCCESS;

  for (int64_t i = 0; OB_SUCC(ret) && i < arg.tablets_.count(); ++i) {
    const obcall::ObCreateTabletInfo &info = arg.tablets_.at(i);
    if (is_pure_data_tablets(info)) {
      if (CLICK_FAIL(build_pure_data_tablet(arg, info, for_replay, scn, ctx, tablet_id_array))) {
        LOG_ERROR("failed to build pure data tablet", K(ret), K(info));
      }
    } else if (is_mixed_tablets(info)) {
      if (CLICK_FAIL(build_mixed_tablets(arg, info, for_replay, scn, ctx, tablet_id_array))) {
      }
    } else if (is_pure_aux_tablets(info)) {
      if (CLICK_FAIL(build_pure_aux_tablets(arg, info, for_replay, scn, ctx, tablet_id_array))) {
      }
    } else if (info.is_bind_hidden_tablets()) {
      if (CLICK_FAIL(build_bind_hidden_tablets(arg, info, for_replay, scn, ctx, tablet_id_array))) {
      }
    }
  }


  return ret;
}

int ObTabletCreateMdsHelper::get_table_schema_index(
    const common::ObTabletID &tablet_id,
    const common::ObIArray<common::ObTabletID> &tablet_ids,
    int64_t &index)
{
  int ret = OB_SUCCESS;
  bool match = false;

  for (int64_t i = 0; !match && i < tablet_ids.count(); ++i) {
    if (tablet_ids.at(i) == tablet_id) {
      index = i;
      match = true;
    }
  }

  if (OB_UNLIKELY(!match)) {
    ret = OB_ERR_UNEXPECTED;
  }

  return ret;
}

bool ObTabletCreateMdsHelper::is_pure_data_tablets(const obcall::ObCreateTabletInfo &info)
{
  const ObTabletID &data_tablet_id = info.data_tablet_id_;
  const ObSArray<ObTabletID> &tablet_ids = info.tablet_ids_;
  return tablet_ids.count() == 1 && is_contain(tablet_ids, data_tablet_id) && !info.is_create_bind_hidden_tablets_;
}

bool ObTabletCreateMdsHelper::is_native_create_group(const obcall::ObBatchCreateTabletArg &arg, bool allow_fork)
{
  if (arg.tablets_.empty()) {
    return false;
  }
  for (int64_t i = 0; i < arg.tablets_.count(); ++i) {
    const auto &info = arg.tablets_.at(i);
    if ((!is_mixed_tablets(info) && !is_pure_aux_tablets(info))
        || (!allow_fork && !info.fork_tablet_infos_.empty()) || info.data_tablet_id_.is_ls_inner_tablet()) {
      return false;
    }
  }
  return true;
}

bool ObTabletCreateMdsHelper::is_mixed_tablets(const obcall::ObCreateTabletInfo &info)
{
  const ObTabletID &data_tablet_id = info.data_tablet_id_;
  const ObSArray<ObTabletID> &tablet_ids = info.tablet_ids_;
  return tablet_ids.count() >= 1 && is_contain(tablet_ids, data_tablet_id) && !info.is_create_bind_hidden_tablets_;
}

bool ObTabletCreateMdsHelper::is_pure_aux_tablets(const obcall::ObCreateTabletInfo &info)
{
  const ObTabletID &data_tablet_id = info.data_tablet_id_;
  const ObSArray<ObTabletID> &tablet_ids = info.tablet_ids_;
  return tablet_ids.count() >= 1 && !is_contain(tablet_ids, data_tablet_id) && !info.is_create_bind_hidden_tablets_;
}

int ObTabletCreateMdsHelper::check_pure_data_or_mixed_tablets_info(
    const obcall::ObCreateTabletInfo &info,
    bool &valid)
{
  int ret = OB_SUCCESS;
  bool exist = false;
  ObStorageMetaMemMgr *t3m = ::oceanbase::share::server_service<::oceanbase::storage::ObStorageMetaMemMgr>();
  ObTabletMapKey key;

  for (int64_t i = 0; OB_SUCC(ret) && !exist && i < info.tablet_ids_.count(); ++i) {
    const ObTabletID &tablet_id = info.tablet_ids_[i];
    key.tablet_id_ = tablet_id;
    if (OB_FAIL(t3m->has_tablet(key, exist))) {
    } else if (OB_UNLIKELY(exist)) {
    }
  }

  if (OB_FAIL(ret)) {
  } else {
    valid = !exist;
  }

  return ret;
}

int ObTabletCreateMdsHelper::check_pure_aux_tablets_info(
    const obcall::ObCreateTabletInfo &info,
    bool &valid)
{
  int ret = OB_SUCCESS;
  bool exist = false;
  ObStorageMetaMemMgr *t3m = ::oceanbase::share::server_service<::oceanbase::storage::ObStorageMetaMemMgr>();
  ObTabletMapKey key;

  for (int64_t i = 0; OB_SUCC(ret) && !exist && i < info.tablet_ids_.count(); ++i) {
    const ObTabletID &tablet_id = info.tablet_ids_[i];
    key.tablet_id_ = tablet_id;
    if (OB_FAIL(t3m->has_tablet(key, exist))) {
    } else if (OB_UNLIKELY(exist)) {
    }
  }

  if (OB_FAIL(ret)) {
  } else if (OB_UNLIKELY(exist)) {
    valid = false;
  } else {
    key.tablet_id_ = info.data_tablet_id_;
    if (OB_FAIL(t3m->has_tablet(key, exist))) {
    } else if (OB_UNLIKELY(!exist)) {
      ret = OB_ERR_PARALLEL_DDL_CONFLICT;
    } else {
      valid = true;
    }
  }

  return ret;
}

int ObTabletCreateMdsHelper::check_hidden_tablets_info(
    const obcall::ObCreateTabletInfo &hidden_info,
    const obcall::ObCreateTabletInfo *aux_info,
    bool &valid)
{
  int ret = OB_SUCCESS;
  bool exist = false;
  ObStorageMetaMemMgr *t3m = ::oceanbase::share::server_service<::oceanbase::storage::ObStorageMetaMemMgr>();
  ObTabletMapKey key;

  for (int64_t i = 0; OB_SUCC(ret) && !exist && i < hidden_info.tablet_ids_.count(); ++i) {
    const ObTabletID &tablet_id = hidden_info.tablet_ids_[i];
    key.tablet_id_ = tablet_id;
    if (OB_FAIL(t3m->has_tablet(key, exist))) {
    } else if (OB_UNLIKELY(exist)) {
    }
  }

  if (OB_FAIL(ret)) {
  } else if (OB_UNLIKELY(exist)) {
    valid = false;
  } else {
    key.tablet_id_ = hidden_info.data_tablet_id_;
    if (OB_FAIL(t3m->has_tablet(key, exist))) {
    } else if (OB_UNLIKELY(!exist)) {
      valid = false;
    } else {
      valid = true;
    }
  }

  if (OB_FAIL(ret)) {
  } else if (!valid) {
  } else if (nullptr != aux_info) {
    exist = false;
    for (int64_t i = 0; OB_SUCC(ret) && !exist && i < aux_info->tablet_ids_.count(); ++i) {
      key.tablet_id_ = aux_info->tablet_ids_[i];
      if (OB_FAIL(t3m->has_tablet(key, exist))) {
      } else if (OB_UNLIKELY(exist)) {
      }
    }

    if (OB_FAIL(ret)) {
    } else {
      valid = !exist;
    }
  }

  return ret;
}

bool ObTabletCreateMdsHelper::find_aux_info_for_hidden_tablets(
    const obcall::ObBatchCreateTabletArg &arg,
    const common::ObTabletID &tablet_id,
    int64_t &aux_info_idx)
{
  bool found = false;

  for (int64_t i = 0; !found && i < arg.tablets_.count(); ++i) {
    const obcall::ObCreateTabletInfo &info = arg.tablets_.at(i);
    if (is_pure_aux_tablets(info) && tablet_id == info.data_tablet_id_) {
      aux_info_idx = i;
      found = true;
    }
  }

  return found;
}

int ObTabletCreateMdsHelper::convert_schemas(
    obcall::ObBatchCreateTabletArg &arg)
{
  int ret = OB_SUCCESS;
  if (arg.create_tablet_schemas_.count() > 0) {
  }
  else if (arg.tablets_.count() <= 0) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < arg.table_schemas_.count(); ++i) {
      ObTableSchema &table_schema = arg.table_schemas_[i];
      ObCreateTabletSchema *create_tablet_schema = NULL;
      void *create_tablet_schema_ptr = arg.allocator_.alloc(sizeof(ObCreateTabletSchema));
      if (OB_ISNULL(create_tablet_schema_ptr)) {
        ret = OB_ALLOCATE_MEMORY_FAILED;
      } else if (FALSE_IT(create_tablet_schema = new (create_tablet_schema_ptr)ObCreateTabletSchema())) {
      } else if (OB_FAIL(create_tablet_schema->init(arg.allocator_, table_schema,
           false/*skip_column_info*/))) {
      } else if (OB_FAIL(arg.create_tablet_schemas_.push_back(create_tablet_schema))) {
      }
    }
  }

  if (OB_SUCC(ret)) {
    // defensive check.
    if (OB_UNLIKELY(arg.tablet_extra_infos_.count() != arg.create_tablet_schemas_.count())) {
      ret = OB_ERR_UNEXPECTED;
    }
  }
  return ret;
}

int ObTabletCreateMdsHelper::check_and_get_create_tablet_schema_info(
    const ObSArray<ObCreateTabletSchema*> &create_tablet_schemas,
    const ObSArray<obcall::ObCreateTabletExtraInfo> &create_tablet_extra_infos,
    const obcall::ObCreateTabletInfo &info,
    const int64_t index,
    const ObCreateTabletSchema *&create_tablet_schema,
    bool &need_create_empty_major_sstable,
    bool &micro_index_clustered)
{
  int ret = OB_SUCCESS;
  create_tablet_schema = nullptr;
  need_create_empty_major_sstable = true;
  if (OB_UNLIKELY(create_tablet_extra_infos.count() != create_tablet_schemas.count()
        || index < 0
        || index >= info.table_schema_index_.count()
        || info.table_schema_index_[index] < 0
        || info.table_schema_index_[index] >= create_tablet_schemas.count())) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_ISNULL(create_tablet_schema = create_tablet_schemas[info.table_schema_index_[index]])) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const obcall::ObCreateTabletExtraInfo &extra_info = create_tablet_extra_infos[info.table_schema_index_[index]];
    micro_index_clustered = extra_info.micro_index_clustered_;
    need_create_empty_major_sstable = extra_info.need_create_empty_major_;
  }
  return ret;
}

int ObTabletCreateMdsHelper::build_pure_data_tablet(
    const obcall::ObBatchCreateTabletArg &arg,
    const obcall::ObCreateTabletInfo &info,
    const bool for_replay,
    const share::SCN &scn,
    mds::BufferCtx &ctx,
    common::ObIArray<common::ObTabletID> &tablet_id_array)
{
  MDS_TG(5_ms);
  int ret = OB_SUCCESS;
  const ObTabletID &data_tablet_id = info.data_tablet_id_;
  const ObCreateTabletSchema *create_tablet_schema = nullptr;
  const int64_t create_commit_version = info.create_commit_versions_.empty() ? ObTransVersion::INVALID_TRANS_VERSION
                                                                             : info.create_commit_versions_.at(0);
  const ObSArray<ObCreateTabletSchema*> &create_tablet_schemas = arg.create_tablet_schemas_;
  const ObSArray<obcall::ObCreateTabletExtraInfo> &create_tablet_extra_infos = arg.tablet_extra_infos_;
  const int64_t snapshot_version = arg.major_frozen_scn_.get_val_for_tx();
  const share::SCN &clog_checkpoint_scn = arg.clog_checkpoint_scn_;
  const share::SCN &mds_checkpoint_scn = arg.mds_checkpoint_scn_;
  ObTabletHandle tablet_handle;
  bool exist = false;
  int64_t index = -1;
  ObLS *tenant_ls = nullptr;
  bool need_create_empty_major_sstable = true;
  bool micro_index_clustered = false;
  share::ObForkTabletInfo fork_tablet_info;
  if (CLICK_FAIL(get_ls(tenant_ls))) {
  } else if (for_replay) {
    const ObTabletMapKey key(data_tablet_id);
    if (CLICK_FAIL(ObTabletCreateDeleteHelper::replay_mds_get_tablet(
            key, tenant_ls, tablet_handle))) {
      if (OB_TABLET_NOT_EXIST == ret) {
        exist = false;
        ret = OB_SUCCESS;
      } else {
      }
    } else {
      exist = true;
    }
  }
  uint64_t data_format_version = 0;
  if (CLICK_FAIL(ret)) {
  } else if (for_replay && exist) {
    LOG_INFO("create pure data tablet is already exist, skip it", K(ret), K(for_replay), K(exist),
        K(data_tablet_id));
  } else if (CLICK_FAIL(get_table_schema_index(data_tablet_id, info.tablet_ids_, index))) {
  } else if (OB_UNLIKELY(index < 0)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (CLICK_FAIL(tablet_id_array.push_back(data_tablet_id))) {
  } else if (OB_FAIL(check_and_get_create_tablet_schema_info(create_tablet_schemas, create_tablet_extra_infos, info, index,
      create_tablet_schema, need_create_empty_major_sstable, micro_index_clustered))) {
  } else if (FALSE_IT(data_format_version = create_tablet_extra_infos[info.table_schema_index_[index]].need_create_empty_major_ ? 0 : create_tablet_extra_infos[index].data_format_version_)) {
    // using need_create_empty_major_sstable to determine tablet build by the offline ddl 
  } else if (OB_FAIL(info.get_fork_tablet_info(index, fork_tablet_info))) {
  } else if (CLICK_FAIL(tenant_ls->get_tablet_svr()->create_tablet(data_tablet_id, data_tablet_id,
      scn, snapshot_version, *create_tablet_schema,
      need_create_empty_major_sstable, clog_checkpoint_scn, mds_checkpoint_scn, arg.create_type_,
      micro_index_clustered, data_format_version, tablet_handle,
      fork_tablet_info))) {
    LOG_ERROR("failed to do create tablet", K(ret), K(data_tablet_id), "arg", PRETTY_ARG(arg));
  }

  if (OB_FAIL(ret)) {
  } else if (CLICK_FAIL(set_tablet_status(tenant_ls->get_tablet_svr(), tablet_handle, for_replay, scn, ctx,
      arg.create_type_, create_commit_version))) {
  }

  return ret;
}

int ObTabletCreateMdsHelper::build_mixed_tablets(
    const obcall::ObBatchCreateTabletArg &arg,
    const obcall::ObCreateTabletInfo &info,
    const bool for_replay,
    const share::SCN &scn,
    mds::BufferCtx &ctx,
    common::ObIArray<common::ObTabletID> &tablet_id_array)
{
  MDS_TG(10_ms);
  int ret = OB_SUCCESS;
  const ObTabletID &data_tablet_id = info.data_tablet_id_;
  const ObSArray<ObTabletID> &tablet_ids = info.tablet_ids_;
  const ObIArray<int64_t> &create_commit_versions = info.create_commit_versions_;
  const ObSArray<ObCreateTabletSchema*> &create_tablet_schemas = arg.create_tablet_schemas_;
  const ObSArray<obcall::ObCreateTabletExtraInfo> &create_tablet_extra_infos = arg.tablet_extra_infos_;
  const int64_t snapshot_version = arg.major_frozen_scn_.get_val_for_tx();
  const share::SCN &clog_checkpoint_scn = arg.clog_checkpoint_scn_;
  const share::SCN &mds_checkpoint_scn = arg.mds_checkpoint_scn_;
  ObTabletHandle data_tablet_handle;
  ObTabletHandle tablet_handle;
  ObTabletID lob_meta_tablet_id;
  ObTabletID lob_piece_tablet_id;
  bool exist = false;
  ObLS *tenant_ls = nullptr;

  if (CLICK_FAIL(get_ls(tenant_ls))) {
  }

  for (int64_t i = 0; OB_SUCC(ret) && i < tablet_ids.count(); ++i) {
    MDS_TG(5_ms);
    exist = false;
    const ObTabletID &tablet_id = tablet_ids[i];
    const int64_t create_commit_version = i < create_commit_versions.count() ? create_commit_versions.at(i)
                                                                             : ObTransVersion::INVALID_TRANS_VERSION;
    const ObCreateTabletSchema *create_tablet_schema = nullptr;
    bool need_create_empty_major_sstable = true;
    bool micro_index_clustered = false;
    share::ObForkTabletInfo fork_tablet_info;
    if (OB_FAIL(check_and_get_create_tablet_schema_info(create_tablet_schemas, create_tablet_extra_infos, info, i,
        create_tablet_schema, need_create_empty_major_sstable, micro_index_clustered))) {
    } else if (create_tablet_schema->is_aux_lob_meta_table()) {
      lob_meta_tablet_id = tablet_id;
    } else if (create_tablet_schema->is_aux_lob_piece_table()) {
      lob_piece_tablet_id = tablet_id;
    }

    if (OB_FAIL(ret)) {
    } else if (for_replay) {
      const ObTabletMapKey key(tablet_id);
      if (CLICK_FAIL(ObTabletCreateDeleteHelper::replay_mds_get_tablet(
              key, tenant_ls, tablet_handle))) {
        if (OB_TABLET_NOT_EXIST == ret) {
          exist = false;
          ret = OB_SUCCESS;
        } else {
        }
      } else {
        exist = true;
      }
    }

    uint64_t data_format_version = 0;
    if (OB_FAIL(ret)) {
    } else if (for_replay && exist) {
      LOG_INFO("tablet already exists in replay procedure, skip it", K(ret), K(tablet_id));
    } else if (CLICK_FAIL(tablet_id_array.push_back(tablet_id))) {
    } else if (FALSE_IT(data_format_version = create_tablet_extra_infos[info.table_schema_index_[i]].need_create_empty_major_ ? 0 : create_tablet_extra_infos[i].data_format_version_)) {
      // using need_create_empty_major_sstable to determine tablet build by the offline ddl 
    } else if (OB_FAIL(info.get_fork_tablet_info(i, fork_tablet_info))) {
    } else if (CLICK_FAIL(tenant_ls->get_tablet_svr()->create_tablet(tablet_id, data_tablet_id,
        scn, snapshot_version, *create_tablet_schema,
        need_create_empty_major_sstable, clog_checkpoint_scn, mds_checkpoint_scn, arg.create_type_,
        micro_index_clustered, data_format_version, tablet_handle,
        fork_tablet_info))) {
      LOG_ERROR("failed to do create tablet", K(ret), K(tablet_id), K(data_tablet_id), "arg", PRETTY_ARG(arg));
    }

    if (OB_FAIL(ret)) {
    } else if (CLICK_FAIL(set_tablet_status(tenant_ls->get_tablet_svr(), tablet_handle, for_replay, scn, ctx,
        arg.create_type_, create_commit_version))) {
    }

    if (OB_FAIL(ret)) {
    } else if (tablet_id == data_tablet_id) {
      data_tablet_handle = tablet_handle;
    }
  }

  if (OB_FAIL(ret)) {
  } else if (lob_meta_tablet_id.is_valid() || lob_piece_tablet_id.is_valid()) {
    // process lob meta/piece tablet
    ObTablet *data_tablet = data_tablet_handle.get_obj();
    if (OB_ISNULL(data_tablet)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      // binding info
    }
  }

  return ret;
}

int ObTabletCreateMdsHelper::build_pure_aux_tablets(
    const obcall::ObBatchCreateTabletArg &arg,
    const obcall::ObCreateTabletInfo &info,
    const bool for_replay,
    const share::SCN &scn,
    mds::BufferCtx &ctx,
    common::ObIArray<common::ObTabletID> &tablet_id_array)
{
  MDS_TG(10_ms);
  int ret = OB_SUCCESS;
  const ObTabletID &data_tablet_id = info.data_tablet_id_;
  const ObSArray<ObTabletID> &tablet_ids = info.tablet_ids_;
  const ObIArray<int64_t> &create_commit_versions = info.create_commit_versions_;
  const ObSArray<ObCreateTabletSchema*> &create_tablet_schemas = arg.create_tablet_schemas_;
  const ObSArray<obcall::ObCreateTabletExtraInfo> &create_tablet_extra_infos = arg.tablet_extra_infos_;
  const int64_t snapshot_version = arg.major_frozen_scn_.get_val_for_tx();
  const share::SCN &clog_checkpoint_scn = arg.clog_checkpoint_scn_;
  const share::SCN &mds_checkpoint_scn = arg.mds_checkpoint_scn_;
  ObTabletHandle tablet_handle;
  bool exist = false;
  ObLS *tenant_ls = nullptr;

  if (CLICK_FAIL(get_ls(tenant_ls))) {
  }

  for (int64_t i = 0; OB_SUCC(ret) && i < tablet_ids.count(); ++i) {
    MDS_TG(5_ms);
    exist = false;
    const ObTabletID &tablet_id = tablet_ids[i];
    const int64_t create_commit_version = i < create_commit_versions.count() ? create_commit_versions.at(i)
                                                                             : ObTransVersion::INVALID_TRANS_VERSION;
    const ObCreateTabletSchema *create_tablet_schema = nullptr;
    bool need_create_empty_major_sstable = true;
    bool micro_index_clustered = false;
    share::ObForkTabletInfo fork_tablet_info;
    if (for_replay) {
      const ObTabletMapKey key(tablet_id);
      if (CLICK_FAIL(ObTabletCreateDeleteHelper::replay_mds_get_tablet(
              key, tenant_ls, tablet_handle))) {
        if (OB_TABLET_NOT_EXIST == ret) {
          exist = false;
          ret = OB_SUCCESS;
        } else {
        }
      } else {
        exist = true;
      }
    }
    uint64_t data_format_version = 0;
    if (OB_FAIL(ret)) {
    } else if (for_replay && exist) {
      LOG_INFO("create pure aux tablet is already exist, skip it", K(ret), K(for_replay), K(exist),
          K(data_tablet_id), K(tablet_id));
    } else if (CLICK_FAIL(tablet_id_array.push_back(tablet_id))) {
    } else if (OB_FAIL(check_and_get_create_tablet_schema_info(create_tablet_schemas, create_tablet_extra_infos, info, i,
        create_tablet_schema, need_create_empty_major_sstable, micro_index_clustered))) {
    } else if (FALSE_IT(data_format_version = create_tablet_extra_infos[info.table_schema_index_[i]].need_create_empty_major_ ? 0 : create_tablet_extra_infos[i].data_format_version_)) {
      // using need_create_empty_major_sstable to determine tablet build by the offline ddl 
    } else if (OB_FAIL(info.get_fork_tablet_info(i, fork_tablet_info))) {
    } else if (CLICK_FAIL(tenant_ls->get_tablet_svr()->create_tablet(tablet_id, data_tablet_id,
        scn, snapshot_version, *create_tablet_schema,
        need_create_empty_major_sstable, clog_checkpoint_scn, mds_checkpoint_scn, arg.create_type_,
        micro_index_clustered, data_format_version, tablet_handle,
        fork_tablet_info))) {
      LOG_ERROR("failed to do create tablet", K(ret), K(tablet_id), K(data_tablet_id), "arg", PRETTY_ARG(arg));
    }

    if (OB_FAIL(ret)) {
    } else if (CLICK_FAIL(set_tablet_status(tenant_ls->get_tablet_svr(), tablet_handle, for_replay, scn, ctx,
        arg.create_type_, create_commit_version))) {
    }
  }

  // process lob meta/piece tablet

  return ret;
}

int ObTabletCreateMdsHelper::build_bind_hidden_tablets(
    const obcall::ObBatchCreateTabletArg &arg,
    const obcall::ObCreateTabletInfo &info,
    const bool for_replay,
    const share::SCN &scn,
    mds::BufferCtx &ctx,
    common::ObIArray<common::ObTabletID> &tablet_id_array)
{
  MDS_TG(10_ms);
  int ret = OB_SUCCESS;
  const ObTabletID &orig_tablet_id = info.data_tablet_id_;
  const ObSArray<ObTabletID> &tablet_ids = info.tablet_ids_;
  const ObIArray<int64_t> &create_commit_versions = info.create_commit_versions_;
  const ObSArray<ObCreateTabletSchema*> &create_tablet_schemas = arg.create_tablet_schemas_;
  const ObSArray<obcall::ObCreateTabletExtraInfo> &create_tablet_extra_infos = arg.tablet_extra_infos_;
  const int64_t snapshot_version = arg.major_frozen_scn_.get_val_for_tx();
  const share::SCN &clog_checkpoint_scn = arg.clog_checkpoint_scn_;
  const share::SCN &mds_checkpoint_scn = arg.mds_checkpoint_scn_;
  ObTabletHandle tablet_handle;
  int64_t aux_info_idx = -1;
  ObTabletID lob_meta_tablet_id;
  ObTabletID lob_piece_tablet_id;
  bool exist = false;
  ObLS *tenant_ls = nullptr;

  if (CLICK_FAIL(get_ls(tenant_ls))) {
  }

  for (int64_t i = 0; OB_SUCC(ret) && i < tablet_ids.count(); ++i) {
    MDS_TG(5_ms);
    exist = false;
    lob_meta_tablet_id.reset();
    lob_piece_tablet_id.reset();
    const ObTabletID &tablet_id = tablet_ids[i];
    const int64_t create_commit_version = i < create_commit_versions.count() ? create_commit_versions.at(i)
                                                                             : ObTransVersion::INVALID_TRANS_VERSION;
    const ObCreateTabletSchema *create_tablet_schema = nullptr;
    bool has_related_aux_info = find_aux_info_for_hidden_tablets(arg, tablet_id, aux_info_idx);
    bool need_create_empty_major_sstable = true;
    bool micro_index_clustered = false;
    share::ObForkTabletInfo fork_tablet_info;
    if (OB_FAIL(check_and_get_create_tablet_schema_info(create_tablet_schemas, create_tablet_extra_infos, info, i,
        create_tablet_schema, need_create_empty_major_sstable, micro_index_clustered))) {
    } else if (has_related_aux_info) {
      const obcall::ObCreateTabletInfo &aux_info = arg.tablets_.at(aux_info_idx);
      for (int64_t j = 0; j < aux_info.tablet_ids_.count(); ++j) {
        const int64_t table_schema_index = aux_info.table_schema_index_.at(j);
        const ObCreateTabletSchema *aux_table_schema = create_tablet_schemas[table_schema_index];
        if (OB_ISNULL(aux_table_schema)) {
          ret = OB_INVALID_ARGUMENT;
        } else if (aux_table_schema->is_aux_lob_meta_table()) {
          lob_meta_tablet_id = aux_info.tablet_ids_.at(j);
        } else if (aux_table_schema->is_aux_lob_piece_table()) {
          lob_piece_tablet_id = aux_info.tablet_ids_.at(j);
        }
      }
    }

    if (OB_FAIL(ret)) {
    } else if (for_replay) {
      const ObTabletMapKey key(tablet_id);
      if (CLICK_FAIL(ObTabletCreateDeleteHelper::replay_mds_get_tablet(
              key, tenant_ls, tablet_handle))) {
        if (OB_TABLET_NOT_EXIST == ret) {
          exist = false;
          ret = OB_SUCCESS;
        } else {
        }
      } else {
        exist = true;
      }
    }
    uint64_t data_format_version = 0;
    if (OB_FAIL(ret)) {
    } else if (for_replay && exist) {
      LOG_INFO("create hidden tablet is already exist, skip it", K(ret), K(for_replay), K(exist),
          K(orig_tablet_id), K(tablet_id));
    } else if (CLICK_FAIL(tablet_id_array.push_back(tablet_id))) {
    } else if (FALSE_IT(data_format_version = create_tablet_extra_infos[info.table_schema_index_[i]].need_create_empty_major_ ? 0 : create_tablet_extra_infos[i].data_format_version_)) {
      // using need_create_empty_major_sstable to determine tablet build by the offline ddl 
    } else if (OB_FAIL(info.get_fork_tablet_info(i, fork_tablet_info))) {
    } else if (CLICK_FAIL(tenant_ls->get_tablet_svr()->create_tablet(tablet_id, tablet_id,
        scn, snapshot_version, *create_tablet_schema,
        need_create_empty_major_sstable, clog_checkpoint_scn, mds_checkpoint_scn, arg.create_type_,
        micro_index_clustered, data_format_version, tablet_handle,
        fork_tablet_info))) {
      LOG_ERROR("failed to do create tablet", K(ret), K(tablet_id), K(orig_tablet_id), "arg", PRETTY_ARG(arg));
    }

    if (OB_FAIL(ret)) {
    } else if (CLICK_FAIL(set_tablet_status(tenant_ls->get_tablet_svr(), tablet_handle, for_replay, scn, ctx,
        arg.create_type_, create_commit_version))) {
    }

    // process lob meta/piece tablet
  }

  return ret;
}

int ObTabletCreateMdsHelper::rollback_remove_tablets(
    const common::ObIArray<common::ObTabletID> &tablet_id_array)
{
  MDS_TG(100_ms);
  int ret = OB_SUCCESS;
  ObLS *tenant_ls = nullptr;
  if (CLICK_FAIL(get_ls(tenant_ls))) {
  } else if (OB_ISNULL(tenant_ls)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    for (int64_t i = 0; OB_SUCC(ret) && i < tablet_id_array.count(); ++i) {
      MDS_TG(10_ms);
      const common::ObTabletID &tablet_id = tablet_id_array.at(i);
      if (CLICK_FAIL(tenant_ls->get_tablet_svr()->rollback_remove_tablet(tablet_id))) {
        LOG_ERROR("failed to rollback remove tablet", K(ret), K(tablet_id));
      }
    }
  }

  return ret;
}

int ObTabletCreateMdsHelper::get_ls(ObLS *&tenant_ls)
{
  int ret = OB_SUCCESS;
  ObLSService *ls_service = ::oceanbase::share::server_service<::oceanbase::storage::ObLSService>();

  if (OB_FAIL(ls_service->get_ls(tenant_ls))) {
  }

  return ret;
}

int ObTabletCreateMdsHelper::set_tablet_status(
    ObLSTabletService *ls_tablet_service,
    ObTabletHandle &tablet_handle,
    const bool for_replay,
    const share::SCN &scn,
    mds::BufferCtx &ctx,
    const ObTabletMdsUserDataType &data_type,
    const int64_t create_commit_version)
{
  MDS_TG(5_ms);
  int ret = OB_SUCCESS;
  const ObTabletStatus status(ObTabletStatus::NORMAL);
  ObTablet *tablet = tablet_handle.get_obj();
  mds::MdsCtx &user_ctx = static_cast<mds::MdsCtx&>(ctx);
  const ObTabletCreateDeleteMdsUserData data(status, data_type, create_commit_version);

  if (OB_ISNULL(tablet)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_UNLIKELY(for_replay && !scn.is_valid())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (for_replay) {
    ObTabletCreateReplayExecutor replay_executor;
    const common::ObTabletID &tablet_id = tablet->get_tablet_meta().tablet_id_;
    if (CLICK_FAIL(replay_executor.init(ctx, scn, data))) {
      LOG_ERROR("failed to init replay executor", K(ret));
    } else if (CLICK_FAIL(replay_executor.execute(scn, tablet_id))) {
      LOG_ERROR("failed to replay mds data", K(ret));
    }
  } else if (CLICK_FAIL(ls_tablet_service->set_tablet_status(tablet->get_tablet_meta().tablet_id_, data, user_ctx))) {
  }

  return ret;
}

void ObTabletCreateMdsHelper::handle_ret_for_replay(int &ret)
{
  if (OB_TIMEOUT == ret || OB_TOO_MANY_PARTITIONS_ERROR == ret) {
    int origin_ret = ret;
    ret = OB_EAGAIN;
    LOG_INFO("rewrite failure to OB_EAGAIN to retry clog replay", K(ret), K(origin_ret));
  }
}
} // namespace storage
} // namespace oceanbase
