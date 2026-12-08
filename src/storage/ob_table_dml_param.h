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

#ifndef OB_TABLE_DML_PARAM_H_
#define OB_TABLE_DML_PARAM_H_

#include "data_plane/fts/ob_fts_parser_config.h"
#include "share/schema/ob_schema_struct.h"
#include "share/schema/ob_table_schema.h"
#include "storage/access/ob_table_param.h"
#include "storage/access/ob_table_read_info.h"

namespace oceanbase
{
namespace share
{
namespace schema
{
class ObColumnParam;
class ObTableSchemaParam
{
  OB_UNIS_VERSION_V(1);
public:
  typedef common::ObFixedArray<common::ObRowkeyInfo *, common::ObIAllocator> RowKeys;
  typedef common::ObFixedArray<ObColumnParam *, common::ObIAllocator> Columns;
  typedef common::ObFixedArray<int32_t, common::ObIAllocator> Projector;
  typedef common::ObFixedArray<int32_t, common::ObIAllocator> ColumnsIndex;
  typedef common::ObFixedArray<ObColDesc, common::ObIAllocator> ObColDescArray;

  explicit ObTableSchemaParam(common::ObIAllocator &allocator);
  virtual ~ObTableSchemaParam();
  void reset();
  int convert(const ObTableSchema *schema);
  int init_bound_table(uint64_t table_id, int64_t table_version, const storage::ObITableReadInfo &read_info,
      bool local_index);
  OB_INLINE bool is_valid() const { return common::OB_INVALID_ID != table_id_; }
  OB_INLINE bool is_global_index_table() const
  {
    return ObSimpleTableSchemaV2::is_global_index_table(index_type_);
  }
  OB_INLINE uint64_t get_table_id() const { return table_id_; }
  OB_INLINE int64_t get_schema_version() const { return schema_version_; }
  OB_INLINE ObTableType get_table_type() const { return table_type_; }
  OB_INLINE ObIndexType get_index_type() const { return index_type_; }
  OB_INLINE ObIndexStatus get_index_status() const { return index_status_; }
  OB_INLINE int64_t get_rowkey_column_num() const { return read_info_.get_schema_rowkey_count(); }
  OB_INLINE int64_t get_shadow_rowkey_column_num() const { return shadow_rowkey_column_num_; }
  OB_INLINE int64_t get_data_table_rowkey_column_num() const { return data_table_rowkey_column_num_; }
  OB_INLINE void set_data_table_rowkey_column_num(int64_t cnt) { data_table_rowkey_column_num_ = cnt; }
  OB_INLINE int64_t get_doc_id_col_id() const { return get_specialized_index_metadata().doc_id_col_id_; }
  int get_typed_doc_id_col_id(uint64_t &doc_id_col_id, ObDocIDType &type) const;
  OB_INLINE int64_t get_fulltext_col_id() const { return get_specialized_index_metadata().fulltext_col_id_; }
  OB_INLINE const common::ObString &get_fts_parser_name() const
  {
    static const common::ObString empty;
    const auto *config = get_specialized_index_metadata().fts_parser_config_;
    return config == nullptr ? empty : config->name_;
  }
  OB_INLINE const common::ObString &get_fts_parser_property() const
  {
    static const common::ObString empty;
    const auto *config = get_specialized_index_metadata().fts_parser_config_;
    return config == nullptr ? empty : config->properties_;
  }
  OB_INLINE uint64_t get_spatial_geo_col_id() const { return get_specialized_index_metadata().spatial_geo_col_id_; }
  OB_INLINE uint64_t get_spatial_cellid_col_id() const { return get_specialized_index_metadata().spatial_cellid_col_id_; }
  OB_INLINE uint64_t get_spatial_mbr_col_id() const { return get_specialized_index_metadata().spatial_mbr_col_id_; }
  OB_INLINE int64_t get_multivalue_col_id() const { return get_specialized_index_metadata().multivalue_col_id_; }
  OB_INLINE int64_t get_multivalue_array_col_id() const { return get_specialized_index_metadata().multivalue_arr_col_id_; }
  OB_INLINE int64_t get_vec_id_col_id() const { return get_specialized_index_metadata().vec_id_col_id_; }
  OB_INLINE int64_t get_vec_chunk_col_id() const { return get_specialized_index_metadata().vec_chunk_col_id_; }
  OB_INLINE int64_t get_embedded_vec_col_id() const { return get_specialized_index_metadata().vec_embedded_col_id_; }
  OB_INLINE int64_t get_vec_vector_col_id() const { return get_specialized_index_metadata().vec_vector_col_id_; }
  OB_INLINE ObString get_vec_index_param() const { return get_specialized_index_metadata().vec_index_param_; }
  OB_INLINE int64_t get_vec_dim() const { return get_specialized_index_metadata().vec_dim_; }
  OB_INLINE int64_t get_lob_inrow_threshold() const { return lob_inrow_threshold_; }
  OB_INLINE int64_t get_column_count() const { return columns_.count(); }
  OB_INLINE const Columns &get_columns() const { return columns_; }
  OB_INLINE const ColumnMap &get_col_map() const { return col_map_; }
  OB_INLINE bool is_index_table() const { return share::schema::is_index_table(table_type_); }
  OB_INLINE bool is_lob_meta_table() const { return share::schema::is_aux_lob_meta_table(table_type_); }
  OB_INLINE bool is_storage_index_table() const
  { return is_index_table(); }
  OB_INLINE bool can_read_index() const { return ObTableSchema::can_read_index(index_status_); }
  OB_INLINE bool is_unique_index() const { return ObTableSchema::is_unique_index(index_type_); }
  OB_INLINE bool is_domain_index() const { return ObTableSchema::is_domain_index(index_type_); }
  OB_INLINE bool is_spatial_index() const { return ObTableSchema::is_spatial_index(index_type_); }
  OB_INLINE bool is_fts_index() const { return share::schema::is_fts_index(index_type_); }
  OB_INLINE bool is_doc_rowkey() const { return share::schema::is_doc_rowkey_aux(index_type_); }
  OB_INLINE bool is_fts_index_aux() const { return share::schema::is_fts_index_aux(index_type_); }
  OB_INLINE bool is_fts_doc_word_aux() const { return share::schema::is_fts_doc_word_aux(index_type_); }
  OB_INLINE bool is_multivalue_index() const { return share::schema::is_multivalue_index(index_type_); }
  OB_INLINE bool is_multivalue_index_aux() const { return share::schema::is_multivalue_index_aux(index_type_); }
  OB_INLINE bool is_vector_delta_buffer() const { return share::schema::is_vec_delta_buffer_type(index_type_); }
  OB_INLINE bool is_vector_index_id() const { return share::schema::is_vec_index_id_type(index_type_); }
  OB_INLINE bool is_vector_index_snapshot() const { return share::schema::is_vec_index_snapshot_data_type(index_type_); }
  OB_INLINE bool is_index_local_storage() const { return share::schema::is_index_local_storage(index_type_); }
  OB_INLINE bool is_vector_index() const { return share::schema::is_vec_index(index_type_); }
  OB_INLINE bool is_sparse_vector_index() const { return share::schema::is_vec_spiv_index(index_type_); }
  OB_INLINE bool is_ivf_vector_index() const { return share::schema::is_vec_ivf_index(index_type_); }
  OB_INLINE bool is_hybrid_vector_index() const { return share::schema::is_local_hybrid_vec_index(index_type_); }
  OB_INLINE bool is_hybrid_vector_index_log() const { return share::schema::is_hybrid_vec_index_log_type(index_type_); }
  OB_INLINE bool is_hybrid_vector_index_embedded() const { return share::schema::is_hybrid_vec_index_embedded_type(index_type_); }
  OB_INLINE bool is_no_need_update_vector_index() const
  {
    return share::schema::is_vec_index_id_type(index_type_) ||
           share::schema::is_vec_index_snapshot_data_type(index_type_) ||
           share::schema::is_vec_ivfflat_centroid_index(index_type_) ||
           share::schema::is_vec_ivfsq8_centroid_index(index_type_) ||
           share::schema::is_vec_ivfsq8_meta_index(index_type_) ||
           share::schema::is_vec_ivfpq_centroid_index(index_type_) ||
           share::schema::is_vec_ivfpq_pq_centroid_index(index_type_);
  }
  int is_rowkey_column(const uint64_t column_id, bool &is_rowkey) const;
  int is_column_nullable_for_write(const uint64_t column_id, bool &is_nullable_for_write) const;
  OB_INLINE const common::ObString &get_index_name() const { return index_name_; }

  const ObColumnParam * get_column(const uint64_t column_id) const;
  const ObColumnParam * get_column_by_idx(const int64_t idx) const;
  ObColumnParam * get_column_by_idx(const int64_t idx);
  const ObColumnParam * get_rowkey_column_by_idx(const int64_t idx) const;
  int get_rowkey_column_ids(common::ObIArray<ObColDesc> &column_ids) const;
  int get_rowkey_column_ids(common::ObIArray<uint64_t> &column_ids) const;
  int get_index_name(common::ObString &index_name) const;
  const common::ObString &get_pk_name() const;
  const storage::ObTableReadInfo &get_read_info() const
  { return read_info_; }
  int has_udf_column(bool &has_udf) const;
  OB_INLINE bool has_async_index() const { return has_async_index_; }
  OB_INLINE void set_has_async_index(bool v) { has_async_index_ = v; }

  DECLARE_TO_STRING;
private:
  ObTableSchemaParam();
  DISALLOW_COPY_AND_ASSIGN(ObTableSchemaParam);

  struct SpecializedIndexMetadata
  {
    bool empty() const;

    uint64_t doc_id_col_id_ = common::OB_INVALID_ID;
    uint64_t fulltext_col_id_ = common::OB_INVALID_ID;
    uint64_t spatial_geo_col_id_ = common::OB_INVALID_ID;
    uint64_t spatial_cellid_col_id_ = common::OB_INVALID_ID;
    uint64_t spatial_mbr_col_id_ = common::OB_INVALID_ID;
    storage::FtsParserConfig *fts_parser_config_ = nullptr;
    uint64_t multivalue_col_id_ = common::OB_INVALID_ID;
    uint64_t multivalue_arr_col_id_ = common::OB_INVALID_ID;
    uint64_t vec_id_col_id_ = common::OB_INVALID_ID;
    ObString vec_index_param_;
    int64_t vec_dim_ = 0;
    uint64_t vec_vector_col_id_ = common::OB_INVALID_ID;
    uint64_t inc_pk_doc_id_col_id_ = common::OB_INVALID_ID;
    uint64_t vec_chunk_col_id_ = common::OB_INVALID_ID;
    uint64_t vec_embedded_col_id_ = common::OB_INVALID_ID;
  };

  const SpecializedIndexMetadata &get_specialized_index_metadata() const
  {
    return specialized_index_metadata_ == nullptr
        ? EMPTY_SPECIALIZED_INDEX_METADATA : *specialized_index_metadata_;
  }
  int set_specialized_index_metadata(const SpecializedIndexMetadata &metadata,
                                     const common::ObString &parser_name,
                                     const common::ObString &parser_properties);
  void release_specialized_index_metadata();

  static const SpecializedIndexMetadata EMPTY_SPECIALIZED_INDEX_METADATA;

private:
  common::ObIAllocator &allocator_;
  uint64_t table_id_;
  int64_t schema_version_;
  ObTableType table_type_;
  ObIndexType index_type_;
  ObIndexStatus index_status_;
  int64_t shadow_rowkey_column_num_;
  common::ObString index_name_;
  //generated storage param from columns_ids_ in ObTableModify, for performance improvement
  Columns columns_;
  ColumnMap col_map_;
  common::ObString pk_name_; // used for printing primary-key error messages
  storage::ObTableReadInfo read_info_;
  int64_t lob_inrow_threshold_;
  int64_t data_table_rowkey_column_num_;
  SpecializedIndexMetadata *specialized_index_metadata_ = nullptr;
  bool has_async_index_;  // data table has vector/FTS async index → set HAS_ASYNC_INDEX in redo
};

class ObTableDMLParam
{
  OB_UNIS_VERSION_V(1);
public:
  typedef common::ObFixedArray<ObTableSchemaParam *, common::ObIAllocator> TableSchemas;
  typedef common::ObFixedArray<ObColDesc, common::ObIAllocator> ObColDescArray;

  explicit ObTableDMLParam(common::ObIAllocator &allocator,
                           bool needs_update_col_map = false,
                           const ObTableDMLParam *schema_source = nullptr);
  virtual ~ObTableDMLParam();
  void reset();
  int convert(const ObTableSchema *table_schema,
              const int64_t runtime_schema_version,
              const common::ObIArray<uint64_t> &column_ids);
  int init_bound_table(uint64_t table_id, int64_t table_version, int64_t runtime_version,
      const storage::ObITableReadInfo &read_info, const common::ObIArray<uint64_t> &column_ids,
      bool local_index);
  bool requires_current_schema() const { return requires_current_schema_; }
  int64_t get_runtime_schema_version() const { return runtime_schema_version_; }
  int set_data_table_rowkey_tags(share::schema::ObSchemaGetterGuard *guard,
                                 const ObTableSchema *index_schema);
  bool has_table_schema() const { return data_table_ != nullptr; }
  bool is_valid() const { return has_table_schema() && data_table_->is_valid(); }
  const ObTableSchemaParam &get_data_table() const { return *data_table_; }
  ObTableSchemaParam &get_data_table_ref()
  {
    OB_ASSERT(owns_data_table_ && data_table_ != nullptr);
    return *data_table_;
  }
  int build_shared_projection(const common::ObIArray<uint64_t> &column_ids);
  OB_INLINE const ObColDescArray & get_col_descs() const { return col_descs_; }
  OB_INLINE const ColumnMap *get_update_col_map() const { return update_col_map_; }
  DECLARE_TO_STRING;

private:
  ObTableDMLParam();
  DISALLOW_COPY_AND_ASSIGN(ObTableDMLParam);
  int prepare_storage_param(const common::ObIArray<uint64_t> &column_ids);
  int prepare_update_col_map();

private:
  common::ObIAllocator &allocator_;
  int64_t runtime_schema_version_;
  bool requires_current_schema_ = false;
  ObTableSchemaParam *data_table_;

  //generated storage param from columns_ids_ in ObTableModify, for performance improvement
  ObColDescArray col_descs_;
  ColumnMap *update_col_map_;
  const bool needs_update_col_map_;
  const bool owns_data_table_;
};
}//namespace oceanbase
}//namespace share
}//namespace schema
#endif /* OB_TABLE_DML_PARAM_H_ */
