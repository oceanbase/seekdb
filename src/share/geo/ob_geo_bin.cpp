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

#define USING_LOG_PREFIX LIB
#include "ob_geo_bin.h"
namespace oceanbase {
namespace common {


static uint32_t read_wkb_element_count(const char *data)
{
  const ObGeoWkbByteOrder bo = static_cast<ObGeoWkbByteOrder>(*data);
  char *count = const_cast<char *>(data) + sizeof(uint8_t) + sizeof(uint32_t);
  return ObGeoWkbByteOrderUtil::read<uint32_t>(count, bo);
}

static ObGeoType read_wkb_geometry_type(const char *data)
{
  const ObGeoWkbByteOrder bo = static_cast<ObGeoWkbByteOrder>(*data);
  char *type = const_cast<char *>(data) + sizeof(uint8_t);
  return static_cast<ObGeoType>(ObGeoWkbByteOrderUtil::read<uint32_t>(type, bo));
}

static constexpr uint64_t WKB_POINT_LENGTH = WKB_GEO_BO_SIZE + WKB_GEO_TYPE_SIZE + WKB_POINT_DATA_SIZE;

template <typename Collection>
static typename Collection::size_type wkb_collection_length(const Collection &collection)
{
  typename Collection::size_type length = WKB_COMMON_WKB_HEADER_LEN;
  length += ObWkbUtils::sum_sub_size(collection);
  return length;
}

template <typename Polygon>
static uint64_t wkb_polygon_length(const Polygon &polygon, ObGeoWkbByteOrder byte_order)
{
  return WKB_COMMON_WKB_HEADER_LEN
      + (polygon.exterior_ring().length(byte_order) + polygon.inner_rings().length());
}

static double read_wkb_coordinate(const void *point, const size_t offset, ObGeoWkbByteOrder order)
{
  return ObGeoWkbByteOrderUtil::read<double>(static_cast<const char *>(point) + offset, order);
}

static void write_wkb_coordinate(void *point, const size_t offset, double value, ObGeoWkbByteOrder order)
{
  ObGeoWkbByteOrderUtil::write<double>(static_cast<char *>(point) + offset, value, order);
}

/* CartesianPoint */
uint64_t ObWkbGeomPoint::length() const
{
  return WKB_POINT_LENGTH;
}

ObGeoWkbByteOrder ObWkbGeomPoint::byteorder() const
{
  char* ptr = reinterpret_cast<char*>(const_cast<ObWkbGeomPoint*>(this));
  return static_cast<ObGeoWkbByteOrder>(*reinterpret_cast<uint8_t*>(ptr));
}

// only set byteorder for copy situation, no need to transform X,Y
void ObWkbGeomPoint::byteorder(ObGeoWkbByteOrder bo)
{
  char* ptr = reinterpret_cast<char*>(const_cast<ObWkbGeomPoint*>(this));
  *reinterpret_cast<uint8_t*>(ptr) = static_cast<uint8_t>(bo);
}

template<>
double ObWkbGeomPoint::get<0>() const
{
  return read_wkb_coordinate(this, EWKB_COMMON_WKB_HEADER_LEN, byteorder());
}

template<>
double ObWkbGeomPoint::get<1>() const
{
  return read_wkb_coordinate(this, EWKB_COMMON_WKB_HEADER_LEN + sizeof(double), byteorder());
}

template<>
void ObWkbGeomPoint::set<0>(double d)
{
  write_wkb_coordinate(this, EWKB_COMMON_WKB_HEADER_LEN, d, byteorder());
}

template<>
void ObWkbGeomPoint::set<1>(double d)
{
  write_wkb_coordinate(this, EWKB_COMMON_WKB_HEADER_LEN + sizeof(double), d, byteorder());
}

ObWkbGeomPoint::ObWkbGeomPoint(const ObWkbGeomPoint& p)
{
  byteorder(p.byteorder());
  refresh_type();
  set<0>(p.get<0>());
  set<1>(p.get<1>());
}


void ObWkbGeomPoint::refresh_type()
{
  ObGeoWkbByteOrder bo = byteorder();
  char* ptr = reinterpret_cast<char*>(const_cast<ObWkbGeomPoint*>(this));
  ptr += sizeof(uint8_t);
  uint32_t type = static_cast<uint32_t>(ObGeoType::POINT);
  ObGeoWkbByteOrderUtil::write<uint32_t>(ptr, type, bo);
}

// ObWkbGeomInnerPoint

template<>
double ObWkbGeomInnerPoint::get<0>(ObGeoWkbByteOrder bo/* = ObGeoWkbByteOrder::LittleEndian */) const
{
  return read_wkb_coordinate(this, 0, bo);
}

template<>
double ObWkbGeomInnerPoint::get<1>(ObGeoWkbByteOrder bo/* = ObGeoWkbByteOrder::LittleEndian */) const
{
  return read_wkb_coordinate(this, sizeof(double), bo);
}

double ObWkbGeomInnerPoint::get_x(ObGeoWkbByteOrder bo/* = ObGeoWkbByteOrder::LittleEndian */) const
{
  return get<0>(bo);
}

double ObWkbGeomInnerPoint::get_y(ObGeoWkbByteOrder bo/* = ObGeoWkbByteOrder::LittleEndian */) const
{
  return get<1>(bo);
}

double ObWkbGeogInnerPoint::get_x(ObGeoWkbByteOrder bo/* = ObGeoWkbByteOrder::LittleEndian */) const
{
  return get<0>(bo);
}

double ObWkbGeogInnerPoint::get_y(ObGeoWkbByteOrder bo/* = ObGeoWkbByteOrder::LittleEndian */) const
{
  return get<1>(bo);
}

template<>
void ObWkbGeomInnerPoint::set<0>(double d)
{
  write_wkb_coordinate(this, 0, d, ObGeoWkbByteOrder::LittleEndian);
}

template<>
void ObWkbGeomInnerPoint::set<1>(double d)
{
  write_wkb_coordinate(this, sizeof(double), d, ObGeoWkbByteOrder::LittleEndian);
}

ObWkbGeomInnerPoint& ObWkbGeomInnerPoint::operator=(const ObWkbGeomInnerPoint& p){
  // byte order
  this->set<0>(p.get<0>());
  this->set<1>(p.get<1>());
  return *this;
}

ObWkbGeomInnerPoint::ObWkbGeomInnerPoint(const ObWkbGeomInnerPoint& p)
{
  set<0>(p.get<0>());
  set<1>(p.get<1>());
}

bool ObWkbGeomInnerPoint::equals(const ObWkbGeomInnerPoint& p) const
{
  bool bret = false;
  if ((fabs(this->get<0>() - p.get<0>()) <= OB_GEO_TOLERANCE) && 
      (fabs(this->get<1>() - p.get<1>()) <= OB_GEO_TOLERANCE)) {
    bret = true;
  }
  return bret;
}


bool ObWkbGeomInnerPoint::operator!=(const ObWkbGeomInnerPoint& p) const {
  return !((fabs(x_ - p.get<0>()) <= OB_GEO_TOLERANCE) && (fabs(y_ - p.get<1>()) <= OB_GEO_TOLERANCE));
}

// Cartesian linestring
uint32_t ObWkbGeomLineString::size() const
{
  return read_wkb_element_count(reinterpret_cast<const char *>(this));
}

template <typename Count>
static uint64_t wkb_coordinate_bytes(const Count count)
{
  return count * (sizeof(double) * 2);
}

template <typename Point>
static Point wkb_coordinate_address(void *geometry, const uint64_t header_size, const ptrdiff_t index)
{
  const uint64_t offset = header_size + wkb_coordinate_bytes(index);
  return reinterpret_cast<Point>(static_cast<char *>(geometry) + offset);
}

static uint32_t read_wkb_ring_count(const void *ring, const ObGeoWkbByteOrder order)
{
  return ObGeoWkbByteOrderUtil::read<uint32_t>(static_cast<const char *>(ring), order);
}

ObWkbGeomLineString::size_type ObWkbGeomLineString::length() const
{
  return WKB_COMMON_WKB_HEADER_LEN + wkb_coordinate_bytes(size());
}

// iter adaptor
void ObWkbGeomLineString::get_sub_addr(const_pointer last_addr, index_type last_idx, index_type cur_idx,
  ObWkbIterOffsetArray*& offsets, pointer& data)
{
  UNUSED(last_addr);
  UNUSED(last_idx);
  UNUSED(offsets);
  data = wkb_coordinate_address<pointer>(this, WKB_COMMON_WKB_HEADER_LEN, cur_idx);
}

// Cartesian linearring
uint32_t ObWkbGeomLinearRing::size(ObGeoWkbByteOrder bo /*= ObGeoWkbByteOrder::LittleEndian*/) const
{
  return read_wkb_ring_count(this, bo);
}

ObWkbGeomLinearRing::size_type ObWkbGeomLinearRing::length(ObGeoWkbByteOrder bo /*= ObGeoWkbByteOrder::LittleEndian*/) const
{
  return sizeof(uint32_t) + wkb_coordinate_bytes(size(bo));
}

// iter adaptor
void ObWkbGeomLinearRing::get_sub_addr(const_pointer last_addr, index_type last_idx, index_type cur_idx,
  ObWkbIterOffsetArray*& offsets, pointer& data)
{
  UNUSED(last_addr);
  UNUSED(last_idx);
  UNUSED(offsets);
  data = wkb_coordinate_address<pointer>(this, sizeof(uint32_t), cur_idx);
}


// Cartesian InnerRings
// [bo][type][num][ex][inner_rings]
uint32_t ObWkbGeomPolygonInnerRings::size() const
{
  return read_wkb_element_count(reinterpret_cast<const char *>(this)) - 1;
}

ObWkbGeomPolygonInnerRings::size_type ObWkbGeomPolygonInnerRings::length() const
{
  return ObWkbUtils::sum_sub_size(*this);
}

// iter adaptor
void ObWkbGeomPolygonInnerRings::get_sub_addr(const_pointer last_addr, index_type last_idx, index_type cur_idx,
  ObWkbIterOffsetArray *&offsets, pointer& data)
{
  ObWkbUtils::get_sub_addr_common(*this, last_addr, last_idx, cur_idx, offsets, data);
}


// Cartesian Polygon
// [bo][type][num][ex][inner_rings]
uint32_t ObWkbGeomPolygon::size() const
{
  return read_wkb_element_count(reinterpret_cast<const char *>(this));
}

uint64_t ObWkbGeomPolygon::length() const
{
  return wkb_polygon_length(*this, static_cast<ObGeoWkbByteOrder>(bo_));
}

ObWkbGeomLinearRing& ObWkbGeomPolygon::exterior_ring()
{
  char *ptr = reinterpret_cast<char*>(const_cast<ObWkbGeomPolygon*>(this));
  ptr += WKB_COMMON_WKB_HEADER_LEN; // move [bo][type][num]
  return *reinterpret_cast<ObWkbGeomLinearRing*>(ptr);
}

const ObWkbGeomLinearRing& ObWkbGeomPolygon::exterior_ring() const
{
  const char *ptr = reinterpret_cast<const char*>(this);
  ptr += WKB_COMMON_WKB_HEADER_LEN; // move [bo][type][num]
  return *reinterpret_cast<const ObWkbGeomLinearRing*>(ptr);
}

ObWkbGeomPolygonInnerRings& ObWkbGeomPolygon::inner_rings()
{
  char *ptr = reinterpret_cast<char*>(const_cast<ObWkbGeomPolygon*>(this));
  return *reinterpret_cast<ObWkbGeomPolygonInnerRings*>(ptr);
}

const ObWkbGeomPolygonInnerRings& ObWkbGeomPolygon::inner_rings() const
{
  const char *ptr = reinterpret_cast<const char*>(this);
  return *reinterpret_cast<const ObWkbGeomPolygonInnerRings*>(ptr);
}


// Cartesian MultiPoint
uint32_t ObWkbGeomMultiPoint::size() const
{
  return read_wkb_element_count(reinterpret_cast<const char *>(this));
}

ObWkbGeomMultiPoint::size_type ObWkbGeomMultiPoint::length() const
{
  return WKB_COMMON_WKB_HEADER_LEN + size() * WKB_POINT_LENGTH;
}

// iter adaptor
void ObWkbGeomMultiPoint::get_sub_addr(const_pointer last_addr, index_type last_idx, index_type cur_idx,
  ObWkbIterOffsetArray*& offsets, pointer& data)
{
  UNUSED(last_addr);
  UNUSED(last_idx);
  UNUSED(offsets);
  char *ptr = reinterpret_cast<char*>(const_cast<ObWkbGeomMultiPoint*>(this));
  uint64_t offset = WKB_COMMON_WKB_HEADER_LEN;
  ObWkbGeomPoint p;
  offset += cur_idx * p.length();
  offset += sizeof(uint8_t) + sizeof(uint32_t);
  data = reinterpret_cast<pointer>(ptr + offset);
}


// Cartesian MultiLineString
uint32_t ObWkbGeomMultiLineString::size() const
{
  return read_wkb_element_count(reinterpret_cast<const char *>(this));
}

ObWkbGeomMultiLineString::size_type ObWkbGeomMultiLineString::length() const
{
  return wkb_collection_length(*this);
}

// iter adaptor
void ObWkbGeomMultiLineString::get_sub_addr(const_pointer last_addr, index_type last_idx, index_type cur_idx,
  ObWkbIterOffsetArray*& offsets, pointer& data)
{
  ObWkbUtils::get_sub_addr_common(*this, last_addr, last_idx, cur_idx, offsets, data);
}


// Cartesian MultiPolygon
uint32_t ObWkbGeomMultiPolygon::size() const
{
  return read_wkb_element_count(reinterpret_cast<const char *>(this));
}

ObWkbGeomMultiPolygon::size_type ObWkbGeomMultiPolygon::length() const
{
  return wkb_collection_length(*this);
}

// iter adaptor
void ObWkbGeomMultiPolygon::get_sub_addr(const_pointer last_addr, index_type last_idx, index_type cur_idx,
  ObWkbIterOffsetArray*& offsets, pointer& data)
{
  ObWkbUtils::get_sub_addr_common(*this, last_addr, last_idx, cur_idx, offsets, data);
}


// Cartesian GeometryCollection
uint32_t ObWkbGeomCollection::size() const
{
  return read_wkb_element_count(reinterpret_cast<const char *>(this));
}

ObWkbGeomCollection::size_type ObWkbGeomCollection::length() const
{
  return wkb_collection_length(*this);
}

// iter adaptor
void ObWkbGeomCollection::get_sub_addr(const_pointer last_addr, index_type last_idx, index_type cur_idx,
  ObWkbIterOffsetArray*& offsets, pointer& data)
{
  ObWkbUtils::get_sub_addr_common(*this, last_addr, last_idx, cur_idx, offsets, data);
}

template <typename Point, typename LineString, typename Polygon, typename MultiPoint,
          typename MultiLineString, typename MultiPolygon, typename Collection>
static uint64_t wkb_collection_child_size(const char *data)
{
  uint64_t s = 0;
  const ObGeoType type = read_wkb_geometry_type(data);
  switch (type) {
    case ObGeoType::POINT: {
      const Point* sub_geo = reinterpret_cast<const Point*>(data);
      s = sub_geo->length();
      break;
    }
    case ObGeoType::LINESTRING: {
      const LineString* sub_geo = reinterpret_cast<const LineString*>(data);
      s = sub_geo->length();
      break;
    }
    case ObGeoType::POLYGON: {
      const Polygon* sub_geo = reinterpret_cast<const Polygon*>(data);
      s = sub_geo->length();
      break;
    }
    case ObGeoType::MULTIPOINT: {
      const MultiPoint* sub_geo = reinterpret_cast<const MultiPoint*>(data);
      s = sub_geo->length();
      break;
    }
    case ObGeoType::MULTILINESTRING: {
      const MultiLineString* sub_geo = reinterpret_cast<const MultiLineString*>(data);
      s = sub_geo->length();
      break;
    }
    case ObGeoType::MULTIPOLYGON: {
      const MultiPolygon* sub_geo = reinterpret_cast<const MultiPolygon*>(data);
      s = sub_geo->length();
      break;
    }
    case ObGeoType::GEOMETRYCOLLECTION: {
      const Collection* sub_geo = reinterpret_cast<const Collection*>(data);
      s = sub_geo->length();
      break;
    }
    default: {
      LOG_WARN_RET(OB_INVALID_ARGUMENT, "Invalid geo type.", K(type));
    }
  }
  return s;
}

ObWkbGeomCollection::size_type ObWkbGeomCollection::get_sub_size(const_pointer data) const
{
  return wkb_collection_child_size<ObWkbGeomPoint, ObWkbGeomLineString, ObWkbGeomPolygon,
      ObWkbGeomMultiPoint, ObWkbGeomMultiLineString, ObWkbGeomMultiPolygon, ObWkbGeomCollection>(data);
}

ObGeoType ObWkbGeomCollection::get_sub_type(const_pointer data) const
{
  return read_wkb_geometry_type(data);
}


/* GeographicPoint */
uint64_t ObWkbGeogPoint::length() const {
  return WKB_POINT_LENGTH;
}

ObGeoWkbByteOrder ObWkbGeogPoint::byteorder() const {
  char* ptr = reinterpret_cast<char*>(const_cast<ObWkbGeogPoint*>(this));
  return static_cast<ObGeoWkbByteOrder>(*reinterpret_cast<uint8_t*>(ptr));
}

// only set byteorder for copy situation, no need to transform X,Y
void ObWkbGeogPoint::byteorder(ObGeoWkbByteOrder bo) {
  char* ptr = reinterpret_cast<char*>(const_cast<ObWkbGeogPoint*>(this));
  *reinterpret_cast<uint8_t*>(ptr) = static_cast<uint8_t>(bo);
}

template<>
double ObWkbGeogPoint::get<0>() const
{
  return read_wkb_coordinate(this, EWKB_COMMON_WKB_HEADER_LEN, byteorder());
}

template<>
double ObWkbGeogPoint::get<1>() const
{
  return read_wkb_coordinate(this, EWKB_COMMON_WKB_HEADER_LEN + sizeof(double), byteorder());
}

template<>
void ObWkbGeogPoint::set<0>(double d)
{
  write_wkb_coordinate(this, EWKB_COMMON_WKB_HEADER_LEN, d, byteorder());
}

template<>
void ObWkbGeogPoint::set<1>(double d)
{
  write_wkb_coordinate(this, EWKB_COMMON_WKB_HEADER_LEN + sizeof(double), d, byteorder());
}


void ObWkbGeogPoint::refresh_type() {
  ObGeoWkbByteOrder bo = byteorder();
  char* ptr = reinterpret_cast<char*>(const_cast<ObWkbGeogPoint*>(this));
  ptr += sizeof(uint8_t);
  uint32_t type = static_cast<uint32_t>(ObGeoType::POINT);
  ObGeoWkbByteOrderUtil::write<uint32_t>(ptr, type, bo);
}

ObWkbGeogPoint::ObWkbGeogPoint(const ObWkbGeogPoint& p) {
  byteorder(p.byteorder());
  refresh_type();
  set<0>(p.get<0>());
  set<1>(p.get<1>());
}

// ObWkbGeogInnerPoint

template<>
double ObWkbGeogInnerPoint::get<0>(ObGeoWkbByteOrder bo/* = ObGeoWkbByteOrder::LittleEndian */) const
{
  return read_wkb_coordinate(this, 0, bo);
}

template<>
double ObWkbGeogInnerPoint::get<1>(ObGeoWkbByteOrder bo/* = ObGeoWkbByteOrder::LittleEndian */) const
{
  return read_wkb_coordinate(this, sizeof(double), bo);
}

template<>
void ObWkbGeogInnerPoint::set<0>(double d, ObGeoWkbByteOrder bo /*= ObGeoWkbByteOrder::LittleEndian*/)
{
  write_wkb_coordinate(this, 0, d, bo);
}

template<>
void ObWkbGeogInnerPoint::set<1>(double d, ObGeoWkbByteOrder bo /*= ObGeoWkbByteOrder::LittleEndian*/)
{
  write_wkb_coordinate(this, sizeof(double), d, bo);
}

ObWkbGeogInnerPoint::ObWkbGeogInnerPoint(const ObWkbGeogInnerPoint& p) {
  // byte order
  this->set<0>(p.get<0>());
  this->set<1>(p.get<1>());
}

ObWkbGeogInnerPoint& ObWkbGeogInnerPoint::operator=(const ObWkbGeogInnerPoint& p) {
  // byte order
  this->set<0>(p.get<0>());
  this->set<1>(p.get<1>());
  return *this;
}


bool ObWkbGeogInnerPoint::operator!=(const ObWkbGeogInnerPoint& p) const {
  return !((fabs(x_ - p.get<0>()) <= OB_GEO_TOLERANCE) && (fabs(y_ - p.get<1>()) <= OB_GEO_TOLERANCE));
}

// Geograph linestring
uint32_t ObWkbGeogLineString::size() const
{
  return read_wkb_element_count(reinterpret_cast<const char *>(this));
}

ObWkbGeogLineString::size_type ObWkbGeogLineString::length() const
{
  return WKB_COMMON_WKB_HEADER_LEN + wkb_coordinate_bytes(size());
}

// iter adaptor
void ObWkbGeogLineString::get_sub_addr(const_pointer last_addr, index_type last_idx, index_type cur_idx,
  ObWkbIterOffsetArray*& offsets, pointer& data)
{
  UNUSED(last_addr);
  UNUSED(last_idx);
  UNUSED(offsets);
  data = wkb_coordinate_address<pointer>(this, WKB_COMMON_WKB_HEADER_LEN, cur_idx);
}

// Geograph linearring
uint32_t ObWkbGeogLinearRing::size(ObGeoWkbByteOrder bo /*= ObGeoWkbByteOrder::LittleEndian*/) const
{
  return read_wkb_ring_count(this, bo);
}

ObWkbGeogLinearRing::size_type ObWkbGeogLinearRing::length(ObGeoWkbByteOrder bo /*= ObGeoWkbByteOrder::LittleEndian*/) const
{
  return sizeof(uint32_t) + wkb_coordinate_bytes(size(bo));
}

// iter adaptor
void ObWkbGeogLinearRing::get_sub_addr(const_pointer last_addr, index_type last_idx, index_type cur_idx,
  ObWkbIterOffsetArray*& offsets, pointer& data)
{
  UNUSED(last_addr);
  UNUSED(last_idx);
  UNUSED(offsets);
  data = wkb_coordinate_address<pointer>(this, sizeof(uint32_t), cur_idx);
}


// Geograph InnerRings
// [bo][type][num][ex][inner_rings]
uint32_t ObWkbGeogPolygonInnerRings::size() const
{
  return read_wkb_element_count(reinterpret_cast<const char *>(this)) - 1;
}

ObWkbGeogPolygonInnerRings::size_type ObWkbGeogPolygonInnerRings::length() const
{
  return ObWkbUtils::sum_sub_size(*this);
}

// iter adaptor
void ObWkbGeogPolygonInnerRings::get_sub_addr(const_pointer last_addr, index_type last_idx, index_type cur_idx,
  ObWkbIterOffsetArray*& offsets, pointer& data)
{
  ObWkbUtils::get_sub_addr_common(*this, last_addr, last_idx, cur_idx, offsets, data);
}


// Geograph Polygon
// [bo][type][num][ex][inner_rings]
uint32_t ObWkbGeogPolygon::size() const
{
  return read_wkb_element_count(reinterpret_cast<const char *>(this));
}

uint64_t ObWkbGeogPolygon::length() const
{
  return wkb_polygon_length(*this, static_cast<ObGeoWkbByteOrder>(bo_));
}

ObWkbGeogLinearRing& ObWkbGeogPolygon::exterior_ring()
{
  char *ptr = reinterpret_cast<char*>(const_cast<ObWkbGeogPolygon*>(this));
  ptr += WKB_COMMON_WKB_HEADER_LEN; // move [bo][type][num]
  return *reinterpret_cast<ObWkbGeogLinearRing*>(ptr);
}

const ObWkbGeogLinearRing& ObWkbGeogPolygon::exterior_ring() const
{
  const char *ptr = reinterpret_cast<const char*>(this);
  ptr += WKB_COMMON_WKB_HEADER_LEN; // move [bo][type][num]
  return *reinterpret_cast<const ObWkbGeogLinearRing*>(ptr);
}

ObWkbGeogPolygonInnerRings& ObWkbGeogPolygon::inner_rings()
{
  char *ptr = reinterpret_cast<char*>(const_cast<ObWkbGeogPolygon*>(this));
  return *reinterpret_cast<ObWkbGeogPolygonInnerRings*>(ptr);
}

const ObWkbGeogPolygonInnerRings& ObWkbGeogPolygon::inner_rings() const
{
  const char *ptr = reinterpret_cast<const char*>(this);
  return *reinterpret_cast<const ObWkbGeogPolygonInnerRings*>(ptr);
}


// Geograph MultiPoint
uint32_t ObWkbGeogMultiPoint::size() const
{
  return read_wkb_element_count(reinterpret_cast<const char *>(this));
}

ObWkbGeogMultiPoint::size_type ObWkbGeogMultiPoint::length() const
{
  return WKB_COMMON_WKB_HEADER_LEN + size() * WKB_POINT_LENGTH;
}

// iter adaptor
void ObWkbGeogMultiPoint::get_sub_addr(const_pointer last_addr, index_type last_idx, index_type cur_idx,
  ObWkbIterOffsetArray*& offsets, pointer& data)
{
  UNUSED(last_addr);
  UNUSED(last_idx);
  UNUSED(offsets);
  char *ptr = reinterpret_cast<char*>(const_cast<ObWkbGeogMultiPoint*>(this));
  uint64_t offset = WKB_COMMON_WKB_HEADER_LEN;
  ObWkbGeogPoint p;
  offset += cur_idx * p.length();
  offset += sizeof(uint8_t) + sizeof(uint32_t); // bo + type
  data = reinterpret_cast<pointer>(ptr + offset);
}


// Geograph MultiLineString
uint32_t ObWkbGeogMultiLineString::size() const
{
  return read_wkb_element_count(reinterpret_cast<const char *>(this));
}

ObWkbGeogMultiLineString::size_type ObWkbGeogMultiLineString::length() const
{
  return wkb_collection_length(*this);
}

// iter adaptor
void ObWkbGeogMultiLineString::get_sub_addr(const_pointer last_addr, index_type last_idx, index_type cur_idx,
  ObWkbIterOffsetArray*& offsets, pointer& data)
{
  ObWkbUtils::get_sub_addr_common(*this, last_addr, last_idx, cur_idx, offsets, data);
}

// Geograph MultiPolygon
uint32_t ObWkbGeogMultiPolygon::size() const
{
  return read_wkb_element_count(reinterpret_cast<const char *>(this));
}

ObWkbGeogMultiPolygon::size_type ObWkbGeogMultiPolygon::length() const
{
  return wkb_collection_length(*this);
}

// iter adaptor
void ObWkbGeogMultiPolygon::get_sub_addr(const_pointer last_addr, index_type last_idx, index_type cur_idx,
  ObWkbIterOffsetArray*& offsets, pointer& data)
{
  ObWkbUtils::get_sub_addr_common(*this, last_addr, last_idx, cur_idx, offsets, data);
}


// Geograph GeometryCollection
uint32_t ObWkbGeogCollection::size() const
{
  return read_wkb_element_count(reinterpret_cast<const char *>(this));
}

ObWkbGeogCollection::size_type ObWkbGeogCollection::length() const
{
  return wkb_collection_length(*this);
}

// iter adaptor
void ObWkbGeogCollection::get_sub_addr(const_pointer last_addr, index_type last_idx, index_type cur_idx,
  ObWkbIterOffsetArray*& offsets, pointer& data)
{
  ObWkbUtils::get_sub_addr_common(*this, last_addr, last_idx, cur_idx, offsets, data);
}

ObWkbGeogCollection::size_type ObWkbGeogCollection::get_sub_size(const_pointer data) const
{
  return wkb_collection_child_size<ObWkbGeogPoint, ObWkbGeogLineString, ObWkbGeogPolygon,
      ObWkbGeogMultiPoint, ObWkbGeogMultiLineString, ObWkbGeogMultiPolygon, ObWkbGeogCollection>(data);
}

ObGeoType ObWkbGeogCollection::get_sub_type(const_pointer data) const
{
  return read_wkb_geometry_type(data);
}

} // namespace common
} // namespace oceanbase
