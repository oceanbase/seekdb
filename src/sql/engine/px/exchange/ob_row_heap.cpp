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

#define USING_LOG_PREFIX SQL_ENG
#include "sql/engine/px/exchange/ob_row_heap.h"

using namespace oceanbase::common;
using namespace oceanbase::sql;




/************************************* ObDatumRowCompare *********************************/
ObDatumRowCompare::ObDatumRowCompare()
  : ret_(OB_SUCCESS), sort_collations_(nullptr), sort_cmp_funs_(nullptr),
    rows_(nullptr), datum_access_ctx_(nullptr)
{
}

template <typename Compare, typename Row>
static int init_datum_row_compare(
    Compare &compare,
    const ObIArray<ObSortFieldCollation> *sort_collations,
    const ObIArray<ObSortCmpFunc> *sort_cmp_funs,
    const ObIArray<const Row *> &rows,
    const ObDatumAccessContext *datum_access_ctx)
{
  int ret = OB_SUCCESS;
  if (nullptr == sort_collations || nullptr == sort_cmp_funs) {
    ret = OB_INVALID_ARGUMENT;
  } else if (sort_cmp_funs->count() != sort_cmp_funs->count()) {
    ret = OB_INVALID_ARGUMENT;
  } else {
    compare.sort_collations_ = sort_collations;
    compare.sort_cmp_funs_ = sort_cmp_funs;
    compare.rows_ = &rows;
    compare.datum_access_ctx_ = datum_access_ctx;
  }
  return ret;
}

int ObDatumRowCompare::init(
    const ObIArray<ObSortFieldCollation> *sort_collations,
    const ObIArray<ObSortCmpFunc> *sort_cmp_funs,
    const common::ObIArray<const ObChunkDatumStore::StoredRow*> &rows,
    const common::ObDatumAccessContext *datum_access_ctx)
{
  return init_datum_row_compare(*this, sort_collations, sort_cmp_funs, rows, datum_access_ctx);
}

template <typename Compare>
static bool compare_datum_rows(Compare &compare, const ObChunkDatumStore::StoredRow *l,
                               const ObChunkDatumStore::StoredRow *r)
{
  bool cmp_ret = false;
  int &ret = compare.ret_;
  if (OB_UNLIKELY(OB_SUCCESS != ret)) {
    // already fail
  } else if (!compare.is_inited() || OB_ISNULL(l) || OB_ISNULL(r)) {
    ret = !compare.is_inited() ? OB_NOT_INIT : OB_INVALID_ARGUMENT;
  } else {
    const ObDatum *lcells = l->cells();
    const ObDatum *rcells = r->cells();
    int cmp = 0;
    for (int64_t i = 0; OB_SUCC(ret) && 0 == cmp && i < compare.sort_cmp_funs_->count(); i++) {
      const int64_t idx = compare.sort_collations_->at(i).field_idx_;
      if (OB_FAIL(compare.sort_cmp_funs_->at(i).cmp_func_(
              lcells[idx], rcells[idx], cmp, compare.datum_access_ctx_))) {
      } else if (cmp < 0) {
        cmp_ret = !compare.sort_collations_->at(i).is_ascending_;
      } else if (cmp > 0) {
        cmp_ret = compare.sort_collations_->at(i).is_ascending_;
      }
    }
  }
  return cmp_ret;
}

bool ObDatumRowCompare::operator()(
  int64_t l_idx,
  int64_t r_idx)
{
  const ObChunkDatumStore::StoredRow *l = rows_->at(l_idx);
  const ObChunkDatumStore::StoredRow *r = rows_->at(r_idx);
  return compare_datum_rows(*this, l, r);
}

/************************************* ObMaxDatumRowCompare *********************************/
ObMaxDatumRowCompare::ObMaxDatumRowCompare()
  : ret_(OB_SUCCESS), sort_collations_(nullptr), sort_cmp_funs_(nullptr),
    rows_(nullptr), datum_access_ctx_(nullptr)
{
}

int ObMaxDatumRowCompare::init(
    const ObIArray<ObSortFieldCollation> *sort_collations,
    const ObIArray<ObSortCmpFunc> *sort_cmp_funs,
    const common::ObIArray<const ObChunkDatumStore::LastStoredRow*> &rows,
    const common::ObDatumAccessContext *datum_access_ctx)
{
  return init_datum_row_compare(*this, sort_collations, sort_cmp_funs, rows, datum_access_ctx);
}

bool ObMaxDatumRowCompare::operator()(
  int64_t l_idx,
  int64_t r_idx)
{
  const ObChunkDatumStore::StoredRow *l = rows_->at(l_idx)->store_row_;
  const ObChunkDatumStore::StoredRow *r = rows_->at(r_idx)->store_row_;
  return compare_datum_rows(*this, l, r);
}
