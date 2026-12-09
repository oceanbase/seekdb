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
#include "observer/vector_index/ob_plugin_vector_index_service.h"
#include "rust/config.h"
#include "share/rc/ob_server_runtime.h"
#include "observer/vector_index/ob_plugin_vector_index_utils.h"
#include "sql/engine/expr/ob_expr_lob_utils.h"
#include "sql/resolver/ddl/ob_vec_index_builder_util.h"
#include "storage/allocator/ob_shared_memory_allocator_mgr.h"
#include "storage/access/ob_table_scan_iterator.h"
#include "storage/ls/ob_ls.h"
#include "storage/tx_storage/ob_access_service.h"
#include "storage/tx_storage/ob_ls_service.h"
#include "storage/vector_type/ob_vector_common_util.h"
#include "observer/vector_index/ob_vector_index_util.h"

namespace oceanbase
{
namespace vector_engine
{
void release_vector_adapter(size_t adapter)
{
  int ret = OB_SUCCESS;
  auto *instance = reinterpret_cast<share::ObPluginVectorIndexAdaptor *>(adapter);
  if (OB_ISNULL(instance)) {
    LOG_WARN("invalid null vector index adapter");
  } else if (OB_ISNULL(instance->get_allocator())) {
    LOG_WARN("null vector index adapter allocator", KPC(instance));
  } else {
    ObIAllocator *allocator = instance->get_allocator();
    LOG_INFO("adapter released", KPC(instance));
    instance->~ObPluginVectorIndexAdaptor();
    allocator->free(instance);
  }
}

void release_vector_build_helper(size_t helper)
{
  int ret = OB_SUCCESS;
  auto *instance = reinterpret_cast<share::ObIvfBuildHelper *>(helper);
  if (OB_ISNULL(instance)) {
    LOG_WARN("invalid null vector index build helper");
  } else if (OB_ISNULL(instance->get_allocator())) {
    LOG_WARN("null vector index build helper allocator", KPC(instance));
  } else {
    ObIAllocator *allocator = instance->get_allocator();
    instance->~ObIvfBuildHelper();
    allocator->free(instance);
  }
}

void release_vector_async_task(size_t task)
{
  int ret = OB_SUCCESS;
  auto *instance = reinterpret_cast<share::ObVecIndexAsyncTaskCtx *>(task);
  if (OB_ISNULL(instance)) {
    LOG_WARN("invalid null vector index async task");
  } else {
    instance->~ObVecIndexAsyncTaskCtx();
    ob_free(instance);
  }
}

void release_ivf_cache_manager(size_t cache_manager)
{
  int ret = OB_SUCCESS;
  auto *instance = reinterpret_cast<share::ObIvfCacheMgr *>(cache_manager);
  if (OB_ISNULL(instance)) {
    LOG_WARN("invalid null vector index cache manager");
  } else {
    LOG_INFO("ivf cache mgr released", KPC(instance));
    OB_DELETE(ObIvfCacheMgr, "IvfCacheMgr", instance);
  }
}
}

namespace share
{

ObPluginVectorIndexMgr::~ObPluginVectorIndexMgr()
{
  destroy();
}

void ObPluginVectorIndexMgr::destroy()
{
  if (IS_INIT) {
    LOG_INFO("vector index manager destroy");
    is_inited_ = false;
    release_all_adapters();
    async_task_opt_.destroy();
  }
}

void ObPluginVectorIndexMgr::release_all_adapters()
{
  WLockGuard lock_guard(adapter_map_rwlock_);
  runtime_->clear_adapters();
  runtime_->clear_build_helpers();
  runtime_->clear_ivf_caches();
}

int ObPluginVectorIndexMgr::init(lib::MemoryContext &memory_context,
                                 uint64_t *all_vsag_use_mem)
{
  int ret = OB_SUCCESS;
  int64_t hash_capacity = common::hash::cal_next_prime(DEFAULT_ADAPTER_HASH_SIZE);
  if (OB_FAIL(async_task_opt_.init(hash_capacity))) {
  } else {

    memory_context_ = memory_context;
    all_vsag_use_mem_ = all_vsag_use_mem;
    is_inited_ = true;
  }
  return ret;
}

int ObPluginVectorIndexMgr::set_complete_adapter_(ObTabletID tablet_id,
                                                  ObPluginVectorIndexAdaptor *adapter_inst,
                                                  int overwrite)
{
  return set_adapter_(tablet_id, adapter_inst, false, overwrite);
}

int ObPluginVectorIndexMgr::erase_complete_adapter(ObTabletID tablet_id)
{
  int ret = OB_SUCCESS;
  if (!runtime_->remove_adapter(tablet_id.id(), false)) {
    ret = OB_HASH_NOT_EXIST;
  }
  return ret;
}

int ObPluginVectorIndexMgr::set_partial_adapter_(ObTabletID tablet_id,
                                                 ObPluginVectorIndexAdaptor *adapter_inst,
                                                 int overwrite)
{
  return set_adapter_(tablet_id, adapter_inst, true, overwrite);
}

int ObPluginVectorIndexMgr::erase_partial_adapter_(ObTabletID tablet_id)
{
  int ret = OB_SUCCESS;
  if (!runtime_->remove_adapter(tablet_id.id(), true)) {
    ret = OB_HASH_NOT_EXIST;
  }
  return ret;
}

int ObPluginVectorIndexMgr::set_adapter_(ObTabletID tablet_id,
                                         ObPluginVectorIndexAdaptor *adapter_inst,
                                         bool partial,
                                         int overwrite)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(adapter_inst)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    const vector_engine::RegistryCode code =
        runtime_->put_adapter(tablet_id.id(), partial,
                              reinterpret_cast<uintptr_t>(adapter_inst), overwrite != 0);
    if (code == vector_engine::RegistryCode::AlreadyExists) {
      ret = OB_HASH_EXIST;
    }
  }
  return ret;
}

int ObPluginVectorIndexMgr::set_adapter_guard_(
    ObPluginVectorIndexAdaptor *adapter,
    ObPluginVectorIndexAdapterGuard &adapter_guard)
{
  int ret = OB_SUCCESS;
  auto lease = runtime_->get_adapter_lease(reinterpret_cast<uintptr_t>(adapter));
  if (lease->adapter() == 0) {
    ret = OB_HASH_NOT_EXIST;
  } else {
    ret = adapter_guard.set_lease(std::move(lease));
  }
  return ret;
}

int ObPluginVectorIndexMgr::erase_partial_adapter(ObTabletID tablet_id)
{
  return erase_partial_adapter_(tablet_id);
}

int ObPluginVectorIndexMgr::erase_ivf_build_helper(const ObIvfHelperKey &key)
{
  int ret = OB_SUCCESS;
  if (!runtime_->remove_build_helper(key.tablet_id_.id(), static_cast<uint64_t>(key.context_id_))) {
    ret = OB_HASH_NOT_EXIST;
  }
  return ret;
}

int ObPluginVectorIndexMgr::get_adapter_inst_guard(ObTabletID tablet_id, ObPluginVectorIndexAdapterGuard &adpt_guard)
{
  int ret = OB_SUCCESS;
  RLockGuard lock_guard(adapter_map_rwlock_);
  auto lease = runtime_->get_adapter(tablet_id.id());
  ObPluginVectorIndexAdaptor *adapter =
      reinterpret_cast<ObPluginVectorIndexAdaptor *>(lease->adapter());
  if (OB_ISNULL(adapter)) {
    ret = OB_HASH_NOT_EXIST;
  } else {
    ret = adpt_guard.set_lease(std::move(lease));
  }
  return ret;
}

int ObPluginVectorIndexMgr::get_adapter_inst_guard_in_lock(ObTabletID tablet_id, ObPluginVectorIndexAdapterGuard &adpt_guard)
{
  int ret = OB_SUCCESS;
  auto lease = runtime_->get_adapter(tablet_id.id());
  ObPluginVectorIndexAdaptor *adapter =
      reinterpret_cast<ObPluginVectorIndexAdaptor *>(lease->adapter());
  if (OB_ISNULL(adapter)) {
    ret = OB_HASH_NOT_EXIST;
  } else {
    ret = adpt_guard.set_lease(std::move(lease));
  }
  return ret;
}

int ObPluginVectorIndexMgr::create_partial_adapter(ObTabletID idx_tablet_id,
                                                   ObTabletID data_tablet_id,
                                                   ObIndexType type,
                                                   ObIAllocator &allocator,
                                                   int64_t index_table_id,
                                                  int64_t data_table_id,
                                                   ObString *vec_index_param,
                                                   int64_t dim)
{
  int ret = OB_SUCCESS;
  ObPluginVectorIndexAdaptor *tmp_vec_idx_adpt = nullptr;

  void *adpt_buff = allocator.alloc(sizeof(ObPluginVectorIndexAdaptor));
  if (OB_ISNULL(adpt_buff)) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    tmp_vec_idx_adpt = new(adpt_buff)ObPluginVectorIndexAdaptor(&allocator, memory_context_);
    ObVectorIndexRecordType record_type = ObPluginVectorIndexUtils::index_type_to_record_type(type);
    if (record_type >= VIRT_MAX) {
      ret = OB_ERR_UNEXPECTED;
      // always init after construct
    } else if ((OB_ISNULL(vec_index_param) || vec_index_param->empty())
               && OB_FAIL(tmp_vec_idx_adpt->init(memory_context_, all_vsag_use_mem_))) {
      // need to handle dim and type
    } else if ((OB_NOT_NULL(vec_index_param) && !vec_index_param->empty())
               && OB_FAIL(tmp_vec_idx_adpt->init(*vec_index_param, dim, memory_context_, all_vsag_use_mem_))) {
    } else if (OB_FAIL(tmp_vec_idx_adpt->set_tablet_id(record_type, idx_tablet_id))) {
    } else if (data_tablet_id.is_valid() // tmp adapter may not have data_tablet id
               && OB_FAIL(tmp_vec_idx_adpt->set_tablet_id(VIRT_DATA, data_tablet_id))) {
    } else if (OB_FAIL(tmp_vec_idx_adpt->set_table_id(record_type, index_table_id))) {
    } else if (OB_INVALID_ID != data_table_id
               && OB_FAIL(tmp_vec_idx_adpt->set_table_id(VIRT_DATA, data_table_id))) {
    } else {
      tmp_vec_idx_adpt->set_create_type(ObPluginVectorIndexUtils::index_type_to_create_type(type));
    }
    if (OB_SUCC(ret)) {
      WLockGuard lock_guard(adapter_map_rwlock_);
      if (OB_FAIL(set_partial_adapter_(idx_tablet_id, tmp_vec_idx_adpt))) {
      } // other thread set already, need get again ?
      tmp_vec_idx_adpt = nullptr;
      adpt_buff = nullptr;
    }
    if (OB_FAIL(ret) && OB_NOT_NULL(tmp_vec_idx_adpt)) {
      tmp_vec_idx_adpt->~ObPluginVectorIndexAdaptor();
      allocator.free(adpt_buff);
      tmp_vec_idx_adpt = nullptr;
      adpt_buff = nullptr;
    }
  }

  return ret;
}

int ObPluginVectorIndexMgr::get_build_helper_inst_guard(const ObIvfHelperKey &key, ObIvfBuildHelperGuard &helper_guard)
{
  int ret = OB_SUCCESS;
  auto lease = runtime_->get_build_helper(key.tablet_id_.id(), static_cast<uint64_t>(key.context_id_));
  if (lease->helper() == 0) {
    ret = OB_HASH_NOT_EXIST;
  } else if (OB_FAIL(helper_guard.set_lease(std::move(lease)))) {
  }
  return ret;
}

int ObPluginVectorIndexMgr::create_ivf_build_helper(
    const ObIvfHelperKey &key,
    ObIndexType type,
    ObString &vec_index_param,
    ObIAllocator &allocator)
{
  int ret = OB_SUCCESS;
  ObIvfBuildHelper *tmp_ivf_build_helper = nullptr;
  void *helper_buff = nullptr;
  if (OB_ISNULL(helper_buff = allocator.alloc(sizeof(ObIvfBuildHelper)))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    tmp_ivf_build_helper = new(helper_buff)ObIvfBuildHelper(&allocator);
    if (OB_FAIL(tmp_ivf_build_helper->init(
            type, vec_index_param, memory_context_, all_vsag_use_mem_))) {
    }
  }
  if (OB_SUCC(ret)) {
    if (OB_FAIL(set_ivf_build_helper_(key, tmp_ivf_build_helper))) {
    }
    tmp_ivf_build_helper = nullptr;
    helper_buff = nullptr;
  }
  if (OB_FAIL(ret) && OB_NOT_NULL(tmp_ivf_build_helper)) {
    tmp_ivf_build_helper->~ObIvfBuildHelper();
    allocator.free(helper_buff);
    tmp_ivf_build_helper = nullptr;
    helper_buff = nullptr;
  }
  return ret;
}

int ObPluginVectorIndexMgr::set_ivf_build_helper_(const ObIvfHelperKey &key, ObIvfBuildHelper *helper_inst)
{
  int ret = OB_SUCCESS;
  if (OB_ISNULL(helper_inst)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    const vector_engine::RegistryCode code = runtime_->put_build_helper(
        key.tablet_id_.id(), static_cast<uint64_t>(key.context_id_),
        reinterpret_cast<uintptr_t>(helper_inst), false);
    if (code == vector_engine::RegistryCode::AlreadyExists) {
      ret = OB_HASH_EXIST;
    }
  }
  return ret;
}

int ObPluginVectorIndexMgr::get_or_create_partial_adapter_(ObTabletID tablet_id,
                                                           ObIndexType type,
                                                           ObPluginVectorIndexAdapterGuard &adapter_guard,
                                                           ObString *vec_index_param,
                                                           int64_t dim,
                                                           ObIAllocator &allocator)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(get_adapter_inst_guard(tablet_id, adapter_guard))) {
    if (OB_HASH_NOT_EXIST != ret) {
    } else { // not exist create new
      if (OB_FAIL(create_partial_adapter(tablet_id, ObTabletID(), type, allocator, OB_INVALID_ID, OB_INVALID_ID, vec_index_param, dim))) {
      }
      if (OB_FAIL(ret) && (OB_HASH_EXIST != ret)) {
      } else if (OB_FAIL(get_adapter_inst_guard(tablet_id, adapter_guard))) {
      } else {
        LOG_INFO("create partial index adapter success", K(ret), KPC(adapter_guard.get_adatper()));
      }
    }
  }
  return ret;
}

int ObPluginVectorIndexMgr::get_adapter_inst_by_ctx(ObVectorIndexAcquireCtx &ctx,
                                                    bool &need_merge,
                                                    ObIAllocator &allocator,
                                                    ObPluginVectorIndexAdapterGuard &adapter_guard,
                                                    ObVectorIndexAdapterCandiate &candidate,
                                                    ObString *vec_index_param,
                                                    int64_t dim)
{
  int ret = OB_SUCCESS;
  need_merge = true;

  if (!ctx.inc_tablet_id_.is_valid()
      || !ctx.snapshot_tablet_id_.is_valid()
      || !ctx.vbitmap_tablet_id_.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    ObPluginVectorIndexAdaptor *adapter = nullptr;
    bool is_hybrid = ctx.embedded_tablet_id_.is_valid();
    // fast return if get complete adapter
    if (OB_FAIL(get_or_create_partial_adapter_(ctx.inc_tablet_id_,
                                               is_hybrid ? INDEX_TYPE_HYBRID_INDEX_LOG_LOCAL : INDEX_TYPE_VEC_DELTA_BUFFER_LOCAL,
                                               candidate.inc_adatper_guard_,
                                               vec_index_param,
                                               dim,
                                               allocator))) {
    } else if (FALSE_IT(adapter = candidate.inc_adatper_guard_.get_adatper())) {
    } else if (adapter->get_create_type() == CreateTypeFullPartial
               || adapter->get_create_type() == CreateTypeComplete) {
      if (OB_FAIL(set_adapter_guard_(adapter, adapter_guard))) {
      } else {
        need_merge = false;
      }
    }

    if (OB_FAIL(ret) || need_merge == false) {
      // do nothing
    } else if (OB_FAIL(get_or_create_partial_adapter_(ctx.vbitmap_tablet_id_,
                                                      INDEX_TYPE_VEC_INDEX_ID_LOCAL,
                                                      candidate.bitmp_adatper_guard_,
                                                      vec_index_param,
                                                      dim,
                                                      allocator))) {
    } else if (FALSE_IT(adapter = candidate.bitmp_adatper_guard_.get_adatper())) {
    } else if (adapter->get_create_type() == CreateTypeFullPartial
               || adapter->get_create_type() == CreateTypeComplete) {
      if (OB_FAIL(set_adapter_guard_(adapter, adapter_guard))) {
      } else {
        need_merge = false;
      }
    }

    if (OB_FAIL(ret) || need_merge == false) {
      // do nothing
    } else if (OB_FAIL(get_or_create_partial_adapter_(ctx.snapshot_tablet_id_,
                                                      INDEX_TYPE_VEC_INDEX_SNAPSHOT_DATA_LOCAL,
                                                      candidate.sn_adatper_guard_,
                                                      vec_index_param,
                                                      dim,
                                                      allocator))) {
    } else if (FALSE_IT(adapter = candidate.sn_adatper_guard_.get_adatper())) {
    } else if (adapter->get_create_type() == CreateTypeFullPartial
               || adapter->get_create_type() == CreateTypeComplete) {
      if (OB_FAIL(set_adapter_guard_(adapter, adapter_guard))) {
      } else {
        need_merge = false;
      }
    }

    if ((OB_FAIL(ret) || need_merge == false)) {
      // do nothing
    } else if (!is_hybrid) {
      // do nothing
    } else if (OB_FAIL(get_or_create_partial_adapter_(ctx.embedded_tablet_id_,
                                                      INDEX_TYPE_HYBRID_INDEX_EMBEDDED_LOCAL,
                                                      candidate.embedded_adatper_guard_,
                                                      vec_index_param,
                                                      dim,
                                                      allocator))) {
    } else if (FALSE_IT(adapter = candidate.embedded_adatper_guard_.get_adatper())) {
    } else if (adapter->get_create_type() == CreateTypeFullPartial
               || adapter->get_create_type() == CreateTypeComplete) {
      if (OB_FAIL(set_adapter_guard_(adapter, adapter_guard))) {
      } else {
        need_merge = false;
      }
    }
  }
  return ret;
}

int ObPluginVectorIndexMgr::get_and_merge_adapter(ObVectorIndexAcquireCtx &ctx,
                                                  ObIAllocator &allocator,
                                                  ObPluginVectorIndexAdapterGuard &adapter_guard,
                                                  ObString *vec_index_param,
                                                  int64_t dim)
{
  int ret = OB_SUCCESS;
  bool need_merge = false;
  ObVectorIndexAdapterCandiate candidate;
  if (OB_FAIL(get_adapter_inst_by_ctx(ctx, need_merge, allocator, adapter_guard,
                                      candidate, vec_index_param, dim))) {
  }
  if (OB_SUCC(ret)
      && need_merge
      && OB_FAIL(replace_with_full_partial_adapter(ctx, allocator, adapter_guard,
                                                   vec_index_param, dim, &candidate))) {
  }

  return ret;
}

int ObPluginVectorIndexMgr::check_need_mem_data_sync_task(bool &need_sync)
{
  need_sync = false;
  need_sync = runtime_->check_memdata_sync();
  LOG_INFO("memdata sync check", K(need_sync), K(get_schedule_task_id()), K(get_schedule_state()));
  // both map empty, do nothing
  return OB_SUCCESS;
}

int ObPluginVectorIndexService::acquire_adapter_guard(ObVectorIndexAcquireCtx &ctx,
                                                      ObPluginVectorIndexAdapterGuard &adapter_guard,
                                                      ObString *vec_index_param,
                                                      int64_t dim)
{
  int ret = OB_SUCCESS;
  ObPluginVectorIndexMgr *index_mgr = single_index_mgr_;

  if (OB_FAIL(index_mgr->get_and_merge_adapter(ctx, allocator_, adapter_guard,
                                                         vec_index_param, dim))) {
  } else {
    share::ObPluginVectorIndexAdaptor* adaptor = adapter_guard.get_adatper();
    if (OB_NOT_NULL(adaptor) && !adaptor->validate_tablet_ids(ctx)) {
      ret = OB_INVALID_ARGUMENT;
    }
  }

  return ret;
}

int ObPluginVectorIndexService::acquire_ivf_build_helper_guard(
    const ObIvfHelperKey &key,
    ObIndexType type,
    ObIvfBuildHelperGuard &helper_guard,
    ObString &vec_index_param)
{
  int ret = OB_SUCCESS;
  ObPluginVectorIndexMgr *index_mgr = single_index_mgr_;
  if (OB_FAIL(index_mgr->get_build_helper_inst_guard(key, helper_guard))) {
    if (OB_HASH_NOT_EXIST != ret) {
    } else { // not exist create new
      if (OB_FAIL(index_mgr->create_ivf_build_helper(key, type, vec_index_param, allocator_))) {
      }
      if (OB_FAIL(ret) && (OB_HASH_EXIST != ret)) {
      } else if (OB_FAIL(index_mgr->get_build_helper_inst_guard(key, helper_guard))) {
      } else {
        LOG_INFO("create partial index adapter success", K(ret), K(key), KPC(helper_guard.get_helper()));
      }
    }
  } else {
    // get from existed ls index mgr
  }

  return ret;
}

int ObPluginVectorIndexService::acquire_adapter_guard(ObTabletID tablet_id,
                                                      ObIndexType type,
                                                      ObPluginVectorIndexAdapterGuard &adapter_guard,
                                                      ObString *vec_index_param,
                                                      int64_t dim)
{
  int ret = OB_SUCCESS;
  ObPluginVectorIndexMgr *index_mgr = single_index_mgr_;
  if (OB_FAIL(index_mgr->get_adapter_inst_guard(tablet_id, adapter_guard))) {
    if (OB_HASH_NOT_EXIST != ret) {
    } else { // not exist create new
      if (OB_FAIL(index_mgr->create_partial_adapter(tablet_id, ObTabletID(), type, allocator_, OB_INVALID_ID, OB_INVALID_ID, vec_index_param, dim))) {
      }
      if (OB_FAIL(ret) && (OB_HASH_EXIST != ret)) {
      } else if (OB_FAIL(index_mgr->get_adapter_inst_guard(tablet_id, adapter_guard))) {
      } else {
        LOG_INFO("create partial index adapter success", K(ret), KP(adapter_guard.get_adatper()), KPC(adapter_guard.get_adatper()));
      }
    }
  } else {
    // get from existed ls index mgr
  }
  if (OB_SUCC(ret)
      && OB_NOT_NULL(adapter_guard.get_adatper())
      && adapter_guard.get_adatper()->get_index_type() >= ObVectorIndexAlgorithmType::VIAT_MAX) {
    // check index param, if it is emtpy, may get partial adapter during maintenance
    if (OB_NOT_NULL(vec_index_param)
        && !vec_index_param->empty()
        && OB_FAIL(adapter_guard.get_adatper()->set_param(*vec_index_param, dim))) {
    }
    LOG_INFO("may get get partial adapter during maintenance", KPC(adapter_guard.get_adatper()));
  }

  return ret;
}

int ObPluginVectorIndexMgr::check_and_merge_partial_inner(ObVecIdxSharedTableInfoMap &info_map,
                                                          ObIAllocator &allocator)
{
  int ret = OB_SUCCESS;
  typedef common::hash::ObHashMap<ObPluginVectorIndexIdentity, ObVectorIndexAdapterCandiate*> VectorIndexIdentityMap;
  VectorIndexIdentityMap data_tablet_id_map;
  ObArenaAllocator tmp_allocator("VectorAdptCandi", OB_MALLOC_NORMAL_BLOCK_SIZE);
  if (OB_FAIL(data_tablet_id_map.create(DEFAULT_CANDIDATE_ADAPTER_HASH_SIZE, "VecIdxDataTID"))) {
  } else {
    // build candidate and save to data_tablet_id_map
    // query process may merge adapters and delete partial adapters from hashmap,
    // use lock here to avoid merge race condition for simple
    RLockGuard lock_guard(adapter_map_rwlock_);

    ObVectorIndexAdapterSnapshot partial_snapshot = get_partial_adapter_snapshot();
    for (int64_t i = 0; OB_SUCC(ret) && i < partial_snapshot.size(); ++i) {
      ObTabletID index_tablet_id;
      ObPluginVectorIndexAdapterGuard partial_guard;
      if (OB_FAIL(partial_snapshot.get(i, index_tablet_id, partial_guard))) {
        break;
      }
      ObPluginVectorIndexAdaptor *partial_adpt = partial_guard.get_adatper();
      ObTabletID data_tablet_id = partial_adpt->get_data_tablet_id();
      ObVectorIndexAdapterCandiate *candidate = nullptr;
      char *buff = nullptr;
      ObPluginVectorIndexIdentity index_identity(data_tablet_id, partial_adpt->get_index_identity());
      if (!index_identity.is_valid()) {
        // skip, wait for next round
      } else {
        if (OB_FAIL(data_tablet_id_map.get_refactored(index_identity, candidate))) {
          if (OB_HASH_NOT_EXIST != ret) {
          } else {
            buff = static_cast<char *>(tmp_allocator.alloc(sizeof(ObVectorIndexAdapterCandiate)));
            if (OB_ISNULL(buff)) {
              ret = OB_ALLOCATE_MEMORY_FAILED;
            } else {
              candidate = new(buff)ObVectorIndexAdapterCandiate();
              if (OB_FAIL(data_tablet_id_map.set_refactored(index_identity, candidate))) {
              }
            }
          }
        }

        if (OB_FAIL(ret)) {
        } else if (OB_ISNULL(candidate)) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          if (index_tablet_id == partial_adpt->get_inc_tablet_id()) {
            if (candidate->inc_adatper_guard_.is_valid()) { // conflict maybe during rebuild
              candidate->is_valid_ = false;
            } else {
              set_adapter_guard_(partial_adpt, candidate->inc_adatper_guard_);
            }
          } else if (index_tablet_id == partial_adpt->get_vbitmap_tablet_id()) {
            if (candidate->bitmp_adatper_guard_.is_valid()) { // conflict maybe during rebuild
              candidate->is_valid_ = false;
            } else {
              set_adapter_guard_(partial_adpt, candidate->bitmp_adatper_guard_);
            }
          } else if (index_tablet_id == partial_adpt->get_snap_tablet_id()) {
            if (candidate->sn_adatper_guard_.is_valid()) { // conflict maybe during rebuild
              candidate->is_valid_ = false;
            } else {
              set_adapter_guard_(partial_adpt, candidate->sn_adatper_guard_);
            }
          } else if (index_tablet_id == partial_adpt->get_embedded_tablet_id()) {
            candidate->is_hybrid_ = true;
            if (candidate->embedded_adatper_guard_.is_valid()) { // conflict maybe during rebuild
              candidate->is_valid_ = false;
            } else {
              set_adapter_guard_(partial_adpt, candidate->embedded_adatper_guard_);
            }
          }
        }
      }
    }
  }

  ret = OB_SUCCESS; // continue handle valid candidates
  FOREACH_X(candidate_adpt_lt, data_tablet_id_map, OB_SUCC(ret)) {
    ObVectorIndexAdapterCandiate *candidate = candidate_adpt_lt->second;
    if (OB_ISNULL(candidate)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (candidate->is_valid_ == false || (!candidate->is_complete())) {
      // do nothing
    } else if (OB_FAIL(replace_with_complete_adapter(candidate, info_map, allocator))) {
    }
  }
  // do clean up
  FOREACH(candidate_adpt_lt, data_tablet_id_map) {
    ObVectorIndexAdapterCandiate *candidate = candidate_adpt_lt->second;
    if (OB_ISNULL(candidate)) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      candidate->~ObVectorIndexAdapterCandiate();
    }
  }

  data_tablet_id_map.reuse();
  tmp_allocator.reset();

  return ret;
}

int ObPluginVectorIndexService::check_and_merge_adapter(ObVecIdxSharedTableInfoMap &info_map)
{
  int ret = OB_SUCCESS;
  if (single_index_mgr_->get_partial_adapter_count() > 0) {
    if (OB_FAIL(single_index_mgr_->check_and_merge_partial_inner(info_map, allocator_))) {
    }

  }

  return ret;
}

int ObPluginVectorIndexService::get_adapter_inst_guard(ObTabletID tablet_id,
                                                       ObPluginVectorIndexAdapterGuard &adpt_guard)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(single_index_mgr_->get_adapter_inst_guard(tablet_id, adpt_guard))) {
  }
  return ret;
}

int ObPluginVectorIndexService::get_build_helper_inst_guard(
    const ObIvfHelperKey &key,
    ObIvfBuildHelperGuard &helper_guard)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(single_index_mgr_->get_build_helper_inst_guard(key, helper_guard))) {
  }
  return ret;
}

int ObPluginVectorIndexService::create_partial_adapter(ObTabletID idx_tablet_id,
                                                       ObTabletID data_tablet_id,
                                                       ObIndexType type,
                                                       int64_t index_table_id,
                                                       int64_t data_table_id,
                                                       ObString *vec_index_param,
                                                       int64_t dim)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(single_index_mgr_->create_partial_adapter(idx_tablet_id,
                                                          data_tablet_id,
                                                          type,
                                                          allocator_,
                                                          index_table_id,
                                                          data_table_id,
                                                          vec_index_param,
                                                          dim))) {
  }

  return ret;
}

int ObPluginVectorIndexService::create_ivf_build_helper(
    const ObIvfHelperKey &key,
    ObIndexType type,
    ObString &vec_index_param)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(single_index_mgr_->create_ivf_build_helper(key,
                                                           type,
                                                           vec_index_param,
                                                           allocator_))) {
  }

  return ret;
}

int ObPluginVectorIndexService::erase_ivf_build_helper(const ObIvfHelperKey &key)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(single_index_mgr_->erase_ivf_build_helper(key))) {
  }

  return ret;
}

ObPluginVectorIndexService::~ObPluginVectorIndexService()
{
  destroy();
}

void ObPluginVectorIndexService::destroy()
{
  if (IS_INIT) {
    FLOG_INFO("destroy vector index service");
    is_inited_ = false;
    schema_service_ = NULL;
    ls_service_ = NULL;
    sql_proxy_ = NULL;

    single_index_mgr_->~ObPluginVectorIndexMgr();
    allocator_.free(single_index_mgr_);
    single_index_mgr_ = nullptr;
    allocator_.reset();
    if (memory_context_ != nullptr) {
      DESTROY_CONTEXT(memory_context_);
      memory_context_ = nullptr;
    }

    // destroy vec async task
    if (OB_NOT_NULL(vec_async_task_sched_)) {
      vec_async_task_sched_->destroy();
      ob_free(vec_async_task_sched_);
      vec_async_task_sched_ = nullptr;
    }

  }
}

int ObPluginVectorIndexService::init(schema::ObMultiVersionSchemaService *schema_service,
                                     storage::ObLSService *ls_service,
                                     common::ObILobReadService *lob_read_service)
{
  int ret = OB_SUCCESS;
  lib::ObMemAttr mem_attr("VecIdxSrv");
  if (IS_INIT) {
    ret = OB_INIT_TWICE;
  } else if (OB_ISNULL(schema_service)
      || OB_ISNULL(ls_service)
      || OB_ISNULL(lob_read_service)) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(allocator_.init(nullptr, OB_MALLOC_MIDDLE_BLOCK_SIZE, mem_attr))) {
  } else {
    ObSharedMemAllocMgr *shared_mem_mgr = ::oceanbase::share::server_service<::oceanbase::share::ObSharedMemAllocMgr>();
    memory_context_ = shared_mem_mgr->vector_allocator().get_mem_context();
    all_vsag_use_mem_ = shared_mem_mgr->vector_allocator().get_used_mem_ptr();

    void *mgr_buf = allocator_.alloc(sizeof(ObPluginVectorIndexMgr));
    if (OB_ISNULL(mgr_buf)) {
      ret = OB_ALLOCATE_MEMORY_FAILED;
    } else if (FALSE_IT(single_index_mgr_ = new(mgr_buf) ObPluginVectorIndexMgr(memory_context_))) {
    } else if (OB_FAIL(single_index_mgr_->init(memory_context_, all_vsag_use_mem_))) {
    } else {
      schema_service_ = schema_service;
      ls_service_ = ls_service;
      lob_read_service_ = lob_read_service;
      sql_proxy_ = GCTX.sql_proxy_;
      is_inited_ = true;
      LOG_INFO("plugin vector index service: init", KR(ret));
    }
    if (OB_FAIL(ret) && OB_NOT_NULL(single_index_mgr_)) {
      single_index_mgr_->~ObPluginVectorIndexMgr();
      allocator_.free(single_index_mgr_);
      single_index_mgr_ = nullptr;
    }
  }
  return ret;
}

int ObPluginVectorIndexService::activate()
{
  int ret = OB_SUCCESS;
  int64_t start_time_us = ObTimeUtility::current_time();
  FLOG_INFO("ObPluginVectorIndexService: start to switch_to_leader", K(start_time_us));
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else {
    if (OB_ISNULL(vec_async_task_sched_)) {
      if (OB_FAIL(alloc_vec_async_task_sched())) {
      }
    }
    if (OB_SUCC(ret)) {
      if (!is_vec_async_task_started_) {
        if (OB_FAIL(vec_async_task_sched_->start())) {
        } else {
          is_vec_async_task_started_ = true;
        }
      } else {
        vec_async_task_sched_->resume();
      }
    }
  }
  const int64_t cost_us = ObTimeUtility::current_time() - start_time_us;
  FLOG_INFO("ObPluginVectorIndexService: finish switch_to_leader", KR(ret), K(cost_us), KP(vec_async_task_sched_));
  return ret;
}

void ObPluginVectorIndexService::deactivate()
{
  inner_switch_to_follower();
}

void ObPluginVectorIndexService::inner_switch_to_follower()
{
  FLOG_INFO("ObPluginVectorIndexService: switch_to_follower");
  const int64_t start_time_us = ObTimeUtility::current_time();
  if (OB_NOT_NULL(vec_async_task_sched_)) {
    vec_async_task_sched_->pause();
  }
  const int64_t cost_us = ObTimeUtility::current_time() - start_time_us;
  FLOG_INFO("ObPluginVectorIndexService: switch_to_follower", K(cost_us), KP(vec_async_task_sched_));
}

int ObPluginVectorIndexService::alloc_vec_async_task_sched()
{
  int ret = OB_SUCCESS;
  void *buf = nullptr;
  ObMemAttr attr("VecIdxAsyncTask");

  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_NOT_NULL(vec_async_task_sched_)) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_ISNULL(buf = ob_malloc(sizeof(ObVecAsyncTaskScheduler), attr))) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else if (FALSE_IT(vec_async_task_sched_ = new(buf) ObVecAsyncTaskScheduler())) {
  } else if (OB_FAIL(vec_async_task_sched_->init())) {
  }
  if (OB_FAIL(ret)) {
    if (OB_NOT_NULL(vec_async_task_sched_)) {
      vec_async_task_sched_->destroy();
      ob_free(vec_async_task_sched_);
      vec_async_task_sched_ = nullptr;
    }
  }
  return ret;
}

int ObPluginVectorIndexService::server_module_init(
    ObPluginVectorIndexService *&service,
    common::ObILobReadService *lob_read_service)
{
  int ret = OB_SUCCESS;
  schema::ObMultiVersionSchemaService *schema_service = &GSCHEMASERVICE;
  storage::ObLSService *ls_service = ::oceanbase::share::server_service<::oceanbase::storage::ObLSService>();

  if (OB_FAIL(service->init(schema_service, ls_service, lob_read_service))) {
  }
  return ret;
}

int ObPluginVectorIndexService::start()
{
  int ret = OB_SUCCESS;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  }
  return ret;
}

void ObPluginVectorIndexService::stop()
{
  if (IS_INIT) {
    LOG_INFO("stop vector index service", K_(is_inited));
    if (OB_NOT_NULL(vec_async_task_sched_)) {
      vec_async_task_sched_->stop();
    }
    get_vec_async_task_handle().stop();
    vector_engine::cancel_training(reinterpret_cast<uintptr_t>(all_vsag_use_mem_));
    embedding_task_handler_.stop();
  }
}

void ObPluginVectorIndexService::wait()
{
  if (IS_INIT) {
    LOG_INFO("wait vector index service");
    if (OB_NOT_NULL(vec_async_task_sched_)) {
      vec_async_task_sched_->wait();
    }
    get_vec_async_task_handle().wait();
    embedding_task_handler_.wait();
  }
}

// for debug
void ObPluginVectorIndexMgr::dump_all_inst()
{
  int ret = OB_SUCCESS;
  RLockGuard lock_guard(adapter_map_rwlock_);
  ObVectorIndexAdapterSnapshot partial_snapshot = get_partial_adapter_snapshot();
  for (int64_t i = 0; OB_SUCC(ret) && i < partial_snapshot.size(); ++i) {
    ObTabletID tablet_id;
    ObPluginVectorIndexAdapterGuard guard;
    if (OB_FAIL(partial_snapshot.get(i, tablet_id, guard))) {
      break;
    }
    ObPluginVectorIndexAdaptor *adapter = guard.get_adatper();
    ObVectorIndexParam *hnsw_param = (adapter == nullptr)? nullptr : (ObVectorIndexParam *)(adapter->get_algo_data());
    LOG_INFO("dump partial index adapter", K(tablet_id), KP(adapter), KPC(adapter), KPC(hnsw_param));
  }
  ObVectorIndexAdapterSnapshot complete_snapshot = get_complete_adapter_snapshot();
  for (int64_t i = 0; OB_SUCC(ret) && i < complete_snapshot.size(); ++i) {
    ObTabletID tablet_id;
    ObPluginVectorIndexAdapterGuard guard;
    if (OB_FAIL(complete_snapshot.get(i, tablet_id, guard))) {
      break;
    }
    ObPluginVectorIndexAdaptor *adapter = guard.get_adatper();
    ObVectorIndexParam *hnsw_param = (adapter == nullptr)? nullptr : (ObVectorIndexParam *)(adapter->get_algo_data());
    LOG_INFO("dump complete index adapter", K(tablet_id), KP(adapter), KPC(adapter), KPC(hnsw_param));
  }
}

int ObPluginVectorIndexMgr::get_cache_tablet_ids(
    ObIArray<obcall::ObTabletPair> &cache_tablet_ids)
{
  int ret = OB_SUCCESS;
  obcall::ObTabletPair pair;
  const rust::Vec<uint64_t> tablet_ids = runtime_->ivf_cache_tablet_ids();
  for (const uint64_t tablet_id : tablet_ids) {
    pair.tablet_id_ = ObTabletID(tablet_id);
    if (OB_FAIL(cache_tablet_ids.push_back(pair))) {
      break;
    }
  }
  return ret;
}

int ObPluginVectorIndexMgr::get_snapshot_tablet_ids(
    ObIArray<obcall::ObTabletPair> &complete_tablet_ids,
    ObIArray<obcall::ObTabletPair> &partial_tablet_ids)
{
  int ret = OB_SUCCESS;
  obcall::ObTabletPair pair;
  RLockGuard lock_guard(adapter_map_rwlock_);
  ObVectorIndexAdapterSnapshot partial_snapshot = get_partial_adapter_snapshot();
  for (int64_t i = 0; OB_SUCC(ret) && i < partial_snapshot.size(); ++i) {
    const ObTabletID tablet_id = partial_snapshot.tablet_id(i);
    pair.tablet_id_ = tablet_id;
    if (OB_FAIL(partial_tablet_ids.push_back(pair))) {
    }
  }
  ObVectorIndexAdapterSnapshot complete_snapshot = get_complete_adapter_snapshot();
  for (int64_t i = 0; OB_SUCC(ret) && i < complete_snapshot.size(); ++i) {
    const ObTabletID tablet_id = complete_snapshot.tablet_id(i);
    pair.tablet_id_ = tablet_id;
    if (OB_FAIL(complete_tablet_ids.push_back(pair))) {
    }
  }
  return ret;
}

int ObPluginVectorIndexService::get_snapshot_ids(
    ObIArray<obcall::ObTabletPair> &complete_tablet_ids,
    ObIArray<obcall::ObTabletPair> &partial_tablet_ids)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(single_index_mgr_->get_snapshot_tablet_ids(complete_tablet_ids, partial_tablet_ids))) {
  }
  return ret;
}

int ObPluginVectorIndexService::get_cache_ids(
    ObIArray<obcall::ObTabletPair> &cache_tablet_ids)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(single_index_mgr_->get_cache_tablet_ids(cache_tablet_ids))) {
  }
  return ret;
}

// for complete
int ObPluginVectorIndexMgr::replace_with_complete_adapter(ObVectorIndexAdapterCandiate *candidate,
                                                          ObVecIdxSharedTableInfoMap &info_map,
                                                          ObIAllocator &allocator)
{
  int ret = OB_SUCCESS;
  ObPluginVectorIndexAdapterGuard &inc_adapter_guard = candidate->inc_adatper_guard_;
  ObPluginVectorIndexAdapterGuard &bitmap_adapter_guard = candidate->bitmp_adatper_guard_;
  ObPluginVectorIndexAdapterGuard &sn_adapter_guard = candidate->sn_adatper_guard_;
  ObPluginVectorIndexAdapterGuard &embedded_adapter_guard = candidate->embedded_adatper_guard_;
  bool is_hybrid = embedded_adapter_guard.is_valid();
  // create new adapter
  ObPluginVectorIndexAdaptor *new_adapter = nullptr;
  bool set_success = false;
  void *adpt_buff = allocator.alloc(sizeof(ObPluginVectorIndexAdaptor));
  if (OB_ISNULL(adpt_buff)) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    new_adapter = new(adpt_buff)ObPluginVectorIndexAdaptor(&allocator, memory_context_);
    new_adapter->set_create_type(CreateTypeComplete);
    if (OB_FAIL(new_adapter->merge_parital_index_adapter(inc_adapter_guard.get_adatper()))) {
    } else if (OB_FAIL(new_adapter->merge_parital_index_adapter(bitmap_adapter_guard.get_adatper()))) {
    } else if (OB_FAIL(new_adapter->merge_parital_index_adapter(sn_adapter_guard.get_adatper()))) {
    } else if (is_hybrid && OB_FAIL(new_adapter->merge_parital_index_adapter(embedded_adapter_guard.get_adatper()))) {
      // still call init to avoid not all 3 part of partial adapter called before merge
    } else if (OB_FAIL(new_adapter->init(memory_context_, all_vsag_use_mem_))) {
    } else if (!new_adapter->is_vid_rowkey_info_valid()) {
      ObVectorIndexSharedTableInfo info;
      if (OB_FAIL(info_map.get_refactored(new_adapter->get_data_tablet_id(), info))) {
      } else {
        if (info.rowkey_vid_table_id_ != OB_INVALID_ID) {
          new_adapter->set_is_need_vid(true);
          new_adapter->set_vid_rowkey_info(info);
        } else {
          new_adapter->set_is_need_vid(false);
          new_adapter->set_data_table_id(info);
        }
      }
    }
    if (OB_FAIL(ret)) {
    } else {
      WLockGuard lock_guard(adapter_map_rwlock_);
      int overwrite = 0;
      set_success = true;
      // should not fail in followring process
      if (OB_FAIL(set_complete_adapter_(new_adapter->get_inc_tablet_id(), new_adapter, overwrite))) {
      } else if (OB_FAIL(set_complete_adapter_(new_adapter->get_vbitmap_tablet_id(), new_adapter, overwrite))) {
        if (OB_FAIL(erase_complete_adapter(new_adapter->get_inc_tablet_id()))) {
        } else {
          new_adapter = nullptr;
        }
      } else if (OB_FAIL(set_complete_adapter_(new_adapter->get_snap_tablet_id(), new_adapter, overwrite))) {
        if (OB_FAIL(erase_complete_adapter(new_adapter->get_inc_tablet_id()))) {
        } else if (OB_FAIL(erase_complete_adapter(new_adapter->get_vbitmap_tablet_id()))) {
        } else {
          new_adapter = nullptr;
        }
      } else if (is_hybrid && OB_FAIL(set_complete_adapter_(new_adapter->get_embedded_tablet_id(), new_adapter, overwrite))) {
          if (OB_FAIL(erase_complete_adapter(new_adapter->get_inc_tablet_id()))) {
          } else if (OB_FAIL(erase_complete_adapter(new_adapter->get_vbitmap_tablet_id()))) {
          } else if (OB_FAIL(erase_complete_adapter(new_adapter->get_snap_tablet_id()))) {
          } else {
            new_adapter = nullptr;
          }
      } else {
        if (OB_FAIL(erase_partial_adapter_(new_adapter->get_inc_tablet_id()))) {
        } else if (OB_FAIL(erase_partial_adapter_(new_adapter->get_vbitmap_tablet_id()))) {
        } else if (OB_FAIL(erase_partial_adapter_(new_adapter->get_snap_tablet_id()))) {
        } else if (is_hybrid && OB_FAIL(erase_partial_adapter_(new_adapter->get_embedded_tablet_id()))) {
        }
      }
    }
  }
  if (OB_FAIL(ret) && OB_NOT_NULL(new_adapter) && set_success == false) {
    new_adapter->~ObPluginVectorIndexAdaptor();
    allocator.free(adpt_buff);
    new_adapter = nullptr;
    adpt_buff = nullptr;
  }
  return ret;
}

int ObPluginVectorIndexMgr::replace_old_adapter(ObPluginVectorIndexAdaptor *new_adapter)
{
  int ret = 0;
  if (OB_ISNULL(new_adapter)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    int overwrite = 0;
    ObPluginVectorIndexAdaptor *old_adapter = nullptr;
    auto old_lease = runtime_->get_complete_adapter(new_adapter->get_inc_tablet_id().id());
    old_adapter = reinterpret_cast<ObPluginVectorIndexAdaptor *>(old_lease->adapter());
    if (OB_NOT_NULL(old_adapter) && old_adapter != new_adapter &&
               OB_FAIL(new_adapter->inherit_index_id_watermarks_from(*old_adapter))) {
    }
    // should not fail in following process
    if (OB_FAIL(ret)) {
    } else if (OB_FAIL(erase_complete_adapter(new_adapter->get_inc_tablet_id()))) {
    } else if (OB_FAIL(erase_complete_adapter(new_adapter->get_vbitmap_tablet_id()))) {
    } else if (OB_FAIL(erase_complete_adapter(new_adapter->get_snap_tablet_id()))) {
    } else if (OB_FAIL(set_complete_adapter_(new_adapter->get_inc_tablet_id(), new_adapter, overwrite))) {
    } else if (OB_FAIL(set_complete_adapter_(new_adapter->get_vbitmap_tablet_id(), new_adapter, overwrite))) {
    } else if (OB_FAIL(set_complete_adapter_(new_adapter->get_snap_tablet_id(), new_adapter, overwrite))) {
    }

    if (OB_SUCC(ret) && new_adapter->is_embedded_tablet_valid()) {
      if (OB_FAIL(erase_complete_adapter(new_adapter->get_embedded_tablet_id()))) {
      } else if (OB_FAIL(set_complete_adapter_(new_adapter->get_embedded_tablet_id(), new_adapter, overwrite))) {
      }
    }
  }
  return ret;
}

// for full partial
int ObPluginVectorIndexMgr::replace_with_full_partial_adapter(ObVectorIndexAcquireCtx &ctx,
                                                              ObIAllocator &allocator,
                                                              ObPluginVectorIndexAdapterGuard &adapter_guard,
                                                              ObString *vec_index_param,
                                                              int64_t dim,
                                                              ObVectorIndexAdapterCandiate *candidate)
{
  int ret = OB_SUCCESS;
  ObPluginVectorIndexAdapterGuard &inc_adapter_guard = candidate->inc_adatper_guard_;
  ObPluginVectorIndexAdapterGuard &bitmap_adapter_guard = candidate->bitmp_adatper_guard_;
  ObPluginVectorIndexAdapterGuard &sn_adapter_guard = candidate->sn_adatper_guard_;
  ObPluginVectorIndexAdapterGuard &emdedded_adapter_guard = candidate->embedded_adatper_guard_;
  // create new adapter
  ObPluginVectorIndexAdaptor *new_adapter = nullptr;
  bool set_success = false;
  void *adpt_buff = allocator.alloc(sizeof(ObPluginVectorIndexAdaptor));
  if (OB_ISNULL(adpt_buff)) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    new_adapter = new(adpt_buff)ObPluginVectorIndexAdaptor(&allocator, memory_context_);
    new_adapter->set_create_type(CreateTypeFullPartial);
    if (OB_FAIL(new_adapter->set_tablet_id(VIRT_INC, ctx.inc_tablet_id_))) {
    } else if (OB_FAIL(new_adapter->set_tablet_id(VIRT_BITMAP, ctx.vbitmap_tablet_id_))) {
    } else if (OB_FAIL(new_adapter->set_tablet_id(VIRT_SNAP, ctx.snapshot_tablet_id_))) {
    } else if (OB_FAIL(new_adapter->set_tablet_id(VIRT_DATA, ctx.data_tablet_id_))) {
    } else if (ctx.embedded_tablet_id_.is_valid() && OB_FAIL(new_adapter->set_tablet_id(VIRT_EMBEDDED, ctx.embedded_tablet_id_))) {
    } else if (OB_FAIL(new_adapter->merge_parital_index_adapter(inc_adapter_guard.get_adatper()))) {
    } else if (OB_FAIL(new_adapter->merge_parital_index_adapter(bitmap_adapter_guard.get_adatper()))) {
    } else if (OB_FAIL(new_adapter->merge_parital_index_adapter(sn_adapter_guard.get_adatper()))) {
    } else if (ctx.embedded_tablet_id_.is_valid() && OB_FAIL(new_adapter->merge_parital_index_adapter(emdedded_adapter_guard.get_adatper()))) {
      // still call init to avoid not all 3 part of partial adapter called before merge
    } else if (new_adapter->get_vbitmap_table_id() == OB_INVALID_ID && ctx.vbitmap_table_id_ != OB_INVALID_ID
               && OB_FAIL(new_adapter->set_table_id(VIRT_BITMAP, ctx.vbitmap_table_id_))) {
    } else if (new_adapter->get_data_table_id() == OB_INVALID_ID
               && OB_FAIL(new_adapter->set_table_id(VIRT_DATA, ctx.data_table_id_))) {
    } else if ((OB_NOT_NULL(vec_index_param) && !vec_index_param->empty())
                && OB_FAIL(new_adapter->init(*vec_index_param, dim, memory_context_, all_vsag_use_mem_))) {
    } else {
      ObPluginVectorIndexAdapterGuard old_inc_adapter_guard;
      ObPluginVectorIndexAdapterGuard old_bitmap_adapter_guard;
      ObPluginVectorIndexAdapterGuard old_sn_adapter_guard;
      ObPluginVectorIndexAdapterGuard old_emdedded_adapter_guard;
      WLockGuard lock_guard(adapter_map_rwlock_);
      int overwrite = 1;
      // should not fail in followring process
      if (OB_FAIL(get_adapter_inst_guard_in_lock(ctx.inc_tablet_id_, old_inc_adapter_guard))) {
      } else if (OB_FAIL(get_adapter_inst_guard_in_lock(ctx.vbitmap_tablet_id_, old_bitmap_adapter_guard))) {
      } else if (OB_FAIL(get_adapter_inst_guard_in_lock(ctx.snapshot_tablet_id_, old_sn_adapter_guard))) {
      } else if (ctx.embedded_tablet_id_.is_valid() && OB_FAIL(get_adapter_inst_guard_in_lock(ctx.embedded_tablet_id_, old_emdedded_adapter_guard))) {
      } else if (FALSE_IT(set_success = true)) {
      } else if (OB_FAIL(set_partial_adapter_(ctx.inc_tablet_id_, new_adapter, overwrite))) {
      } else if (OB_FAIL(set_partial_adapter_(ctx.vbitmap_tablet_id_, new_adapter, overwrite))) {
      } else if (OB_FAIL(set_partial_adapter_(ctx.snapshot_tablet_id_, new_adapter, overwrite))) {
      } else if (OB_FAIL(ctx.embedded_tablet_id_.is_valid() && set_partial_adapter_(ctx.embedded_tablet_id_, new_adapter, overwrite))) {
      } else if (OB_FAIL(set_adapter_guard_(new_adapter, adapter_guard))) {
      }
    }
  }
  if (OB_FAIL(ret) && set_success == false && OB_NOT_NULL(new_adapter)) {
    new_adapter->~ObPluginVectorIndexAdaptor();
    allocator.free(adpt_buff);
    adpt_buff = nullptr;
    new_adapter = nullptr;
  }
  return ret;

}

int ObPluginVectorIndexMgr::erase_ivf_cache_mgr(const ObIvfCacheMgrKey &cachr_mgr_key)
{
  int ret = OB_SUCCESS;
  if (!runtime_->remove_ivf_cache(cachr_mgr_key.id())) {
    ret = OB_HASH_NOT_EXIST;
  }
  return ret;
}

int ObPluginVectorIndexMgr::get_ivf_cache_mgr_guard(const ObIvfCacheMgrKey& cachr_mgr_key, ObIvfCacheMgrGuard &cache_mgr_guard)
{
  int ret = OB_SUCCESS;
  rust::Box<vector_engine::VectorIvfCacheLease> lease =
      runtime_->get_ivf_cache(cachr_mgr_key.id());
  if (lease->cache_manager() == 0) {
    ret = OB_HASH_NOT_EXIST;
    LOG_INFO("cache mgr not exist", K(ret), K(cachr_mgr_key));
  } else if (OB_FAIL(cache_mgr_guard.set_lease(std::move(lease)))) {
  }
  return ret;
}

int ObPluginVectorIndexMgr::get_or_create_ivf_cache_mgr_guard(const ObIvfCacheMgrKey &key,
                                                              const ObVectorIndexParam &vec_index_param,
                                                              int64_t dim,
                                                              int64_t table_id,
                                                              ObIvfCacheMgrGuard &cache_mgr_guard)
{
  int ret = OB_SUCCESS;
  if (OB_FAIL(get_ivf_cache_mgr_guard(key, cache_mgr_guard))) {
    if (ret == OB_HASH_NOT_EXIST) {
      if (OB_FAIL(create_ivf_cache_mgr(key, vec_index_param, dim, table_id))) {
      } else if (OB_FAIL(get_ivf_cache_mgr_guard(key, cache_mgr_guard))) {
      }
    } else {
    }
  }
  return ret;
}

int ObPluginVectorIndexMgr::create_ivf_cache_mgr(const ObIvfCacheMgrKey &key,
                                                 const ObVectorIndexParam &vec_index_param,
                                                 int64_t dim,
                                                 int64_t table_id)
{
  int ret = OB_SUCCESS;
  ObIvfCacheMgr *tmp_ivf_cache_mgr = OB_NEW(ObIvfCacheMgr, "IvfCacheMgr");
  if (OB_ISNULL(tmp_ivf_cache_mgr)) {
    ret = OB_ALLOCATE_MEMORY_FAILED;
  } else {
    if (OB_FAIL(tmp_ivf_cache_mgr->init(memory_context_, vec_index_param, key, dim, table_id, all_vsag_use_mem_))) {
      OB_DELETE(ObIvfCacheMgr, "IvfCacheMgr", tmp_ivf_cache_mgr);
    } else {
      const vector_engine::RegistryCode code = runtime_->put_ivf_cache(
          key.id(), reinterpret_cast<uintptr_t>(tmp_ivf_cache_mgr));
      if (code == vector_engine::RegistryCode::AlreadyExists) {
        LOG_INFO("vector index ivf cache mgr may created by other threads");
      }
    }
  }

  return ret;
}

int ObPluginVectorIndexService::process_ivf_aux_info(
    uint64_t table_id, ObTabletID tablet_id, ObIAllocator &allocator,
    const std::function<int(const ObString &, int64_t, float *)> &consume)
{
  int ret = OB_SUCCESS;
  ObSchemaGetterGuard guard;
  const ObTableSchema *table = nullptr;
  const ObTableSchema *base = nullptr;
  ObSEArray<ObTabletID, 4> tablets;
  ObSEArray<uint64_t, 2> columns;
  if (IS_NOT_INIT || OB_ISNULL(lob_read_service_)) {
    ret = OB_NOT_INIT;
  } else if (table_id == OB_INVALID_ID || !tablet_id.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(schema_service_->get_runtime_schema_guard(guard))) {
  } else if (OB_FAIL(guard.get_table_schema(table_id, table))) {
  } else if (OB_ISNULL(table)) {
    ret = OB_TABLE_NOT_EXIST;
  } else if (!table->is_vec_ivf_centroid_index() && !table->is_vec_ivfsq8_meta_index()
             && !table->is_vec_ivfpq_pq_centroid_index()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_FAIL(table->get_tablet_ids(tablets))) {
  } else if (!has_exist_in_array(tablets, tablet_id)) {
    ret = OB_TABLET_NOT_EXIST;
  } else if (OB_FAIL(guard.get_table_schema(table->get_data_table_id(), base))) {
  } else if (OB_ISNULL(base)) {
    ret = OB_TABLE_NOT_EXIST;
  } else {
    uint64_t key = OB_INVALID_ID;
    uint64_t payload = OB_INVALID_ID;
    for (auto iter = table->column_begin(); OB_SUCC(ret) && iter != table->column_end(); ++iter) {
      const auto *column = *iter;
      const auto *origin = column == nullptr ? nullptr : base->get_column_schema(column->get_column_id());
      if (OB_ISNULL(origin)) {
        ret = OB_ERR_UNEXPECTED;
      } else if (origin->is_vec_ivf_center_id_column() || origin->is_vec_ivf_meta_id_column() ||
                 origin->is_vec_ivf_pq_center_id_column()) {
        key = origin->get_column_id();
      } else if (origin->is_vec_ivf_center_vector_column() || origin->is_vec_ivf_meta_vector_column()) {
        payload = origin->get_column_id();
      }
    }
    if (OB_FAIL(ret)) {
    } else if (key == OB_INVALID_ID || payload == OB_INVALID_ID) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(columns.push_back(key)) || OB_FAIL(columns.push_back(payload))) {
    }
  }
  if (OB_FAIL(ret)) {
    return ret;
  }

  SCN snapshot;
  storage::ObLS *ls = nullptr;
  storage::ObTabletHandle tablet;
  auto *access = server_service<storage::ObAccessService>();
  if (OB_ISNULL(access) || OB_ISNULL(ls_service_)) {
    return OB_NOT_INIT;
  } else if (OB_FAIL(ObPluginVectorIndexUtils::get_task_read_snapshot(snapshot))) {
    return ret;
  } else if (OB_FAIL(ls_service_->get_ls(ls))) {
    return ret;
  } else if (OB_ISNULL(ls)) {
    return OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(ls->get_tablet_with_timeout(tablet_id, tablet, 0,
                 storage::ObMDSGetTabletMode::READ_READABLE_COMMITED, snapshot))) {
    return ret;
  }

  ObArenaAllocator scan_arena("IvfCacheScan");
  ObTableParam table_param(scan_arena);
  table_param.get_enable_lob_locator_v2() = true;
  storage::ObTableScanParam scan;
  scan.tablet_id_ = tablet_id;
  scan.index_id_ = table_id;
  scan.schema_version_ = tablet.get_obj()->get_tablet_meta().max_sync_storage_schema_version_;
  scan.timeout_ = ObTimeUtility::current_time() + config::rpc_timeout();
  scan.allocator_ = &scan_arena;
  scan.scan_allocator_ = &scan_arena;
  scan.table_param_ = &table_param;
  scan.reserved_cell_count_ = columns.count();
  scan.snapshot_.init_weak_read(snapshot);
  ObNewRange range;
  range.table_id_ = table_id;
  range.set_whole_range();
  ObNewRowIterator *iterator = nullptr;
  if (OB_FAIL(scan.column_ids_.assign(columns))) {
  } else if (OB_FAIL(scan.key_ranges_.push_back(range))) {
  } else if (OB_FAIL(table_param.convert(*table, columns))) {
  } else if (OB_FAIL(access->table_scan(scan, iterator))) {
  } else if (OB_ISNULL(iterator)) {
    ret = OB_ERR_UNEXPECTED;
  } else {
    auto *scan_iterator = static_cast<storage::ObTableScanIterator *>(iterator);
    const ObLobReadOptions lob_read_options(*lob_read_service_);
    while (OB_SUCC(ret)) {
      blocksstable::ObDatumRow *row = nullptr;
      if (OB_FAIL(scan_iterator->get_next_row(row))) {
        if (ret == OB_ITER_END) {
          ret = OB_SUCCESS;
        }
        break;
      } else if (OB_ISNULL(row) || row->get_column_count() != columns.count()
                 || row->storage_datums_[0].is_null() || row->storage_datums_[1].is_null()) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        const ObString center_id = row->storage_datums_[0].get_string();
        ObString payload = row->storage_datums_[1].get_string();
        if (OB_FAIL(sql::ObTextStringHelper::read_real_string_data(
                lob_read_options, &allocator, ObLongTextType, CS_TYPE_BINARY, true, payload))) {
        } else if (payload.length() % sizeof(float) != 0) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          ret = consume(center_id, payload.length() / sizeof(float),
                        reinterpret_cast<float *>(payload.ptr()));
        }
      }
    }
  }
  if (OB_NOT_NULL(iterator)) {
    const int reverted = access->revert_scan_iter(iterator);
    if (OB_SUCC(ret)) {
      ret = reverted;
    }
  }
  return ret;
}

int ObPluginVectorIndexService::get_ivf_aux_info(
    const uint64_t table_id,
    const ObTabletID tablet_id,
    ObIAllocator &allocator,
    bool is_pq_type,
    ObIArray<float*> &aux_info,
    uint64_t &center_prefix)
{
  int ret = OB_SUCCESS;
  bool is_hidden_table = false;
  ObSqlString sql_string;
  center_prefix = 0;
  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_ISNULL(lob_read_service_)) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(generate_get_aux_info_sql(table_id, tablet_id, is_hidden_table, sql_string))) {
  } else {
    const common::ObLobReadOptions lob_read_options(*lob_read_service_);
    ObSessionParam session_param;
    session_param.sql_mode_ = nullptr;
    session_param.tz_info_wrap_ = nullptr;
    session_param.ddl_info_.set_is_dummy_ddl_for_inner_visibility(true);
    session_param.ddl_info_.set_source_table_hidden(is_hidden_table);
    session_param.ddl_info_.set_dest_table_hidden(false);
    SMART_VAR(ObMySQLProxy::MySQLResult, res) {
      sqlclient::ObMySQLResult *result = NULL;
      if (OB_FAIL(sql_proxy_->read(res, sql_string.ptr(), &session_param))) {
      } else if (NULL == (result = res.get_result())) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        while (OB_SUCC(ret) && OB_SUCC(result->next())) {
          const int64_t cid_col_idx = 0;
          const int64_t vec_col_idx = 1;
          ObObj cid_obj;
          ObObj vec_obj;
          ObString blob_data;
          uint64_t cid_prefix = 0;
          if (OB_FAIL(result->get_obj(cid_col_idx, cid_obj))) {
          } else if (OB_FAIL(result->get_obj(vec_col_idx, vec_obj))) {
          } else if (FALSE_IT(blob_data = vec_obj.get_string())) {
          } else if (OB_FAIL(sql::ObTextStringHelper::read_real_string_data(lob_read_options,
                                                                        &allocator,
                                                                        ObLongTextType,
                                                                        CS_TYPE_BINARY,
                                                                        true,
                                                                        blob_data))) {
          } else if (OB_FALSE_IT(cid_prefix = ObVectorKmeansClusterHelper::get_center_prefix(cid_obj.get_string(), is_pq_type))) {
          } else if (center_prefix == 0 && OB_FALSE_IT(center_prefix = cid_prefix)) {
          } else if (center_prefix != cid_prefix) {
            ret = OB_ERR_UNEXPECTED;
          } else {
            int64_t dim = blob_data.length() / sizeof(float);
            float *data = nullptr;
            if (OB_ISNULL(data = static_cast<float*>(allocator.alloc(sizeof(float) * dim)))) {
              ret = OB_ALLOCATE_MEMORY_FAILED;
            } else if (FALSE_IT(MEMCPY(data, reinterpret_cast<float*>(blob_data.ptr()), sizeof(float) * dim))) {
            } else if (OB_FAIL(aux_info.push_back(data))) {
            }
          }
        }
        if (OB_ITER_END == ret) {
          ret = OB_SUCCESS;
        }
      }
    }
  }
  return ret;
}

// need partition key
int ObPluginVectorIndexService::generate_get_aux_info_sql(
    const uint64_t table_id,
    const ObTabletID tablet_id,
    bool &is_hidden_table,
    ObSqlString &sql_string)
{
  int ret = OB_SUCCESS;
  if (OB_UNLIKELY(OB_INVALID_ID == table_id || !tablet_id.is_valid())) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    const ObTableSchema *table_schema = nullptr;
    const ObTableSchema *data_table_schema = nullptr;
    ObString database_name;
    schema::ObSchemaGetterGuard schema_guard;
    if (OB_ISNULL(schema_service_)) {
      ret = OB_ERR_UNEXPECTED;
    } else if (OB_FAIL(schema_service_->get_runtime_schema_guard(schema_guard))) {
    } else if (OB_FAIL(schema_guard.get_table_schema( table_id, table_schema))) {
    } else if (OB_ISNULL(table_schema)) {
      ret = OB_TABLE_NOT_EXIST;
    } else if (!table_schema->is_vec_ivf_centroid_index() &&
               !table_schema->is_vec_ivfsq8_meta_index() &&
               !table_schema->is_vec_ivfpq_pq_centroid_index()) {
      ret = OB_INVALID_ARGUMENT;
    } else if (OB_FAIL(schema_guard.get_table_schema( table_schema->get_data_table_id(), data_table_schema))) {
    } else if (OB_ISNULL(data_table_schema)) {
      ret = OB_TABLE_NOT_EXIST;
    } else {
      const uint64_t database_id = table_schema->get_database_id();
      const ObDatabaseSchema *db_schema = nullptr;
      is_hidden_table = table_schema->is_user_hidden_table();
      if (OB_FAIL(schema_guard.get_database_schema( database_id, db_schema))) {
      } else if (OB_ISNULL(db_schema)) {
        ret = OB_ERR_UNEXPECTED;
      } else {
        database_name = db_schema->get_database_name_str();
      }
    }
    const char* query_col = "";
    const char* filter_col = "";
    for (int64_t i = 0; OB_SUCC(ret) && i < table_schema->get_column_count(); ++i) {
      const ObColumnSchemaV2 *data_col_schema = nullptr;
      const ObColumnSchemaV2 *col_schema = nullptr;
      if (OB_ISNULL(col_schema = table_schema->get_column_schema_by_idx(i))) {
        ret = OB_ERR_UNEXPECTED;
      } else if (OB_ISNULL(data_col_schema = data_table_schema->get_column_schema(col_schema->get_column_id()))) {
        ret = OB_ERR_UNEXPECTED;
      } else if (data_col_schema->is_vec_ivf_center_id_column()
                  || data_col_schema->is_vec_ivf_meta_id_column()
                  || data_col_schema->is_vec_ivf_pq_center_id_column()) {
        filter_col = col_schema->get_column_name();
      } else if (data_col_schema->is_vec_ivf_center_vector_column()
                || data_col_schema->is_vec_ivf_meta_vector_column()) {
        query_col = col_schema->get_column_name();
      }
    }
    if (OB_SUCC(ret)) {
      // get partition name by tablet_id
      ObPartitionLevel part_level;
      ObString partition_name;
      if (OB_FAIL(ObVectorIndexUtil::get_partition_name_by_tablet(
              *table_schema, *data_table_schema, tablet_id, part_level, partition_name))) {
      } else {
        if (0 == strlen(query_col) || 0 == strlen(filter_col)) {
          ret = OB_ERR_UNEXPECTED;
        } else {
          const ObString &table_name = table_schema->get_table_name_str();
          if (PARTITION_LEVEL_ZERO == part_level) {
            // non-partitioned table, no PARTITION clause
            if (OB_FAIL(sql_string.assign_fmt("SELECT %.*s, %.*s FROM `%.*s`.`%.*s`",
                static_cast<int>(strlen(filter_col)), filter_col,
                static_cast<int>(strlen(query_col)), query_col,
                static_cast<int>(database_name.length()), database_name.ptr(),
                static_cast<int>(table_name.length()), table_name.ptr()))) {
            }
          } else {
            // partitioned table, use PARTITION clause
            if (OB_FAIL(sql_string.assign_fmt("SELECT %.*s, %.*s FROM `%.*s`.`%.*s` PARTITION (`%.*s`)",
                static_cast<int>(strlen(filter_col)), filter_col,
                static_cast<int>(strlen(query_col)), query_col,
                static_cast<int>(database_name.length()), database_name.ptr(),
                static_cast<int>(table_name.length()), table_name.ptr(),
                static_cast<int>(partition_name.length()), partition_name.ptr()))) {
            }
          }
          if (OB_SUCC(ret)) {
            LOG_INFO("success to generate sql string", K(ret), K(sql_string), K(table_id), K(tablet_id));
          }
        }
      }
    }
  }
  return ret;
}
int ObPluginVectorIndexService::acquire_ivf_cache_mgr_guard(
    const ObIvfCacheMgrKey &key, ObIvfCacheMgrGuard &cache_mgr_guard)
{
  int ret = OB_SUCCESS;
  ObPluginVectorIndexMgr *index_mgr = single_index_mgr_;

  if (OB_FAIL(index_mgr->get_ivf_cache_mgr_guard(key, cache_mgr_guard))) {
  }
  return ret;
}

int ObPluginVectorIndexService::acquire_ivf_cache_mgr_guard(const ObIvfCacheMgrKey &key,
                                                            const ObVectorIndexParam &vec_index_param,
                                                            int64_t dim,
                                                            int64_t table_id,
                                                            ObIvfCacheMgrGuard &cache_mgr_guard)
{
  int ret = OB_SUCCESS;
  ObPluginVectorIndexMgr *index_mgr = single_index_mgr_;

  if (IS_NOT_INIT) {
    ret = OB_NOT_INIT;
  } else if (OB_FAIL(index_mgr->get_or_create_ivf_cache_mgr_guard(key, vec_index_param, dim, table_id, cache_mgr_guard))) {
  } else {
    ObIvfCacheMgr* cache_mgr = cache_mgr_guard.get_ivf_cache_mgr();
    if (OB_ISNULL(cache_mgr)) {
      ret = OB_ERR_NULL_VALUE;
    }
  }

  return ret;
}

int ObPluginVectorIndexService::get_embedding_task_handler(ObEmbeddingTaskHandler *&handler)
{
  int ret = OB_SUCCESS;
  if (!embedding_task_handler_.is_inited() && OB_FAIL(embedding_task_handler_.init())) {
  } else {
    handler = &embedding_task_handler_;
  }
  return ret;
}

int ObPluginVectorIndexService::get_leader_flag(bool &is_leader)
{
  return ObPluginVectorIndexUtils::get_leader_flag(is_leader);
}

int ObPluginVectorIndexService::query_need_refresh_memdata(
    ObPluginVectorIndexAdaptor *adapter,
    const common::ObLobReadOptions &lob_read_options)
{
  return ObPluginVectorIndexUtils::query_need_refresh_memdata(adapter, lob_read_options);
}

}
}
