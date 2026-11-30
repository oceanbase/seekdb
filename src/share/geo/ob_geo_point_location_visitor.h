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

#ifndef OCEANBASE_LIB_GEO_OB_GEO_POINT_LOCATION_VISITOR_
#define OCEANBASE_LIB_GEO_OB_GEO_POINT_LOCATION_VISITOR_
#include "share/geo/ob_geo_visitor.h"
#include "share/geo/ob_geo_cache.h"

namespace oceanbase
{
namespace common
{
class ObGeoPointLocationVisitor : public ObEmptyGeoVisitor
{
public:
  ObGeoPointLocationVisitor(ObPoint2d &test_point)
  : test_point_(test_point),
    point_location_(ObPointLocation::INVALID) {}
  virtual ~ObGeoPointLocationVisitor() {}
  bool prepare(ObGeometry *geo);  
  int visit(ObIWkbGeomPolygon *geo);
  int visit(ObIWkbGeogPolygon *geo);
  int visit(ObIWkbPoint *geo);
  int visit(ObIWkbGeogMultiPoint *geo);
  int visit(ObIWkbGeomMultiPoint *geo);
  int visit(ObIWkbGeomLineString *geo);
  int visit(ObIWkbGeogLineString *geo);
  int visit(ObIWkbGeomMultiLineString *geo);
  int visit(ObIWkbGeogMultiLineString *geo);
  
  int visit(ObIWkbGeometry *geo) { UNUSED(geo); return OB_SUCCESS; }
  bool is_end(ObIWkbGeogLinearRing *geo) { UNUSED(geo); return true; }
  bool is_end(ObIWkbGeomLinearRing *geo) { UNUSED(geo); return true; }
  bool is_end(ObGeometry *geo) { UNUSED(geo); return (point_location_ == ObPointLocation::INTERIOR
                                                      || point_location_ == ObPointLocation::BOUNDARY); }
  inline ObPointLocation get_point_location() { return point_location_; }
  bool set_after_visitor() { return false; }

private:
  template<typename T>
  int calculate_ring_intersects_cnt(T &ext, uint32_t &intersects_cnt, bool &is_on_boundary);

  template <typename T_BIN, typename T_RINGS>
  int calculate_point_location_in_polygon(T_BIN *poly);
  template<typename T_IBIN>
  int calculate_point_location_in_linestring(T_IBIN *line);
  ObPoint2d &test_point_;
  int set_exterior_if_unknown();

  ObPointLocation point_location_;
  DISALLOW_COPY_AND_ASSIGN(ObGeoPointLocationVisitor);
};

} // namespace common
} // namespace oceanbase

#endif
