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
#include "storage/ddl/ob_ddl_direct_load_utils.h"
#include "share/rc/ob_server_runtime.h"
#include "storage/tx_storage/ob_ls_service.h"
#include "storage/ddl/ob_tablet_ddl_kv.h"
namespace oceanbase
{
namespace storage
{




ObDirectLoadType ObDDLDirectLoadUtil::ddl_get_direct_load_type()
{
  return ObDirectLoadType::IDEM_DIRECT_LOAD_DDL;
}

int ObDDLDirectLoadUtil::generate_merge_param(const ObTabletDDLCompleteArg &arg, ObDDLTableMergeDagParam &merge_param)
{
  int ret = OB_SUCCESS;
  if (!arg.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    merge_param.direct_load_type_ = arg.direct_load_type_;
    merge_param.tablet_id_ = arg.tablet_id_;
    merge_param.data_format_version_ = arg.data_format_version_;
    merge_param.snapshot_version_ = arg.snapshot_version_;
    merge_param.start_scn_ = arg.start_scn_;
    merge_param.table_key_ = arg.table_key_;
    merge_param.is_commit_ = true;
  }
  return ret;
}

int ObDDLDirectLoadUtil::generate_merge_param(const ObTabletDDLCompleteMdsUserData &data, ObTablet &tablet, ObDDLTableMergeDagParam &merge_param)
{
  int ret = OB_SUCCESS;
  share::SCN mock_scn;
  mock_scn.convert_for_tx(DDL_START_SCN_VAL);

  if (!data.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (data.has_complete_) {  /* generate param for major merge */
    merge_param.direct_load_type_ = data.direct_load_type_;
    merge_param.tablet_id_ = tablet.get_tablet_id();
    merge_param.data_format_version_ = data.data_format_version_;
    merge_param.snapshot_version_ =   data.snapshot_version_;
    merge_param.start_scn_ = mock_scn;
    merge_param.rec_scn_   = mock_scn;
    merge_param.table_key_ = data.table_key_; 
    merge_param.is_commit_ = true;

    if (OB_FAIL(merge_param.user_data_.assign(merge_param.arena_, data))) {
    }
  } else {  /* generate param for freeze */
    ObDDLKvMgrHandle ddl_kv_mgr_handle;
    ObArray<ObDDLKVHandle> ddl_kvs_handle;
    if (OB_FAIL(tablet.get_ddl_kv_mgr(ddl_kv_mgr_handle, false /*not create*/))) {
    } else if (OB_FAIL(ddl_kv_mgr_handle.get_obj()->get_ddl_kvs(false/*frozen_only*/, ddl_kvs_handle))) {
    } else if (OB_FAIL(ddl_kvs_handle.empty())) {
      ret = OB_ERR_UNEXPECTED;
    } else {
      merge_param.direct_load_type_    = ObDirectLoadType::IDEM_DIRECT_LOAD_DDL; // mock type
      merge_param.tablet_id_           = tablet.get_tablet_id();
      merge_param.data_format_version_ = ddl_kvs_handle.at(0).get_obj()->get_data_format_version();
      merge_param.snapshot_version_    = ddl_kvs_handle.at(0).get_obj()->get_snapshot_version();
      merge_param.start_scn_           = mock_scn;
      merge_param.is_commit_           = false;
      merge_param.table_key_.table_type_ = ObITable::TableType::DDL_DUMP_SSTABLE;
      merge_param.table_key_.tablet_id_ = tablet.get_tablet_id();
      merge_param.table_key_.scn_range_.start_scn_ = SCN::scn_dec(mock_scn);
      merge_param.table_key_.scn_range_.end_scn_ = mock_scn;
      merge_param.table_key_.version_range_.snapshot_version_ = ddl_kvs_handle.at(0).get_obj()->get_snapshot_version();
    }
  }
  return ret;
}

int ObDDLDirectLoadUtil::get_tablet_handle(const ObTabletID &tablet_id, ObTabletHandle &tablet_handle)
{
  int ret = OB_SUCCESS;
  ObLS *ls = nullptr;
  ObLSService * ls_service = nullptr;
  tablet_handle.reset();
  if (!tablet_id.is_valid()) {
    ret = OB_INVALID_ARGUMENT;
  } else if (OB_ISNULL(ls_service = ::oceanbase::share::server_service<::oceanbase::storage::ObLSService>())) {
    ret = OB_ERR_UNEXPECTED;
  } else if (OB_FAIL(ls_service->get_ls(ls))) {
  } else if (OB_FAIL(ObDDLStorageUtil::ddl_get_tablet(ls, tablet_id, tablet_handle, ObMDSGetTabletMode::READ_ALL_COMMITED))) {
  } else if (OB_UNLIKELY(!tablet_handle.is_valid())) {
    ret = OB_ERR_UNEXPECTED;
  }
  return ret;
}
} //namespace staroge
} //namespace oceanbase
