// Copyright (c) 2026 OceanBase.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

#include <stdint.h>

#define EXPORT(name) __attribute__((export_name(name)))

typedef struct {
    uint32_t kind;
    unsigned char *values;
    uint32_t length;
    uint32_t *offsets;
    uint32_t offsets_len;
    unsigned char *valid;
    uint32_t valid_len;
    uint32_t reserved;
} Column;

typedef struct {
    uint32_t version, arity, rows, bytes, reserved[4];
    Column columns[];
} Frame;

_Static_assert(sizeof(Frame) == 32 && sizeof(Column) == 32, "column ABI layout");

__attribute__((import_module("env"), import_name("emit")))
extern void emit(const unsigned char *bytes, uint32_t length);

#ifdef SECOND_EMIT
__attribute__((import_module("env"), import_name("echo")))
extern void second_emit(const unsigned char *bytes, uint32_t length);
#endif

#ifdef BAD_ARITY
EXPORT("bad-arity")
void bad_arity(void)
{
}
#endif

EXPORT("batch-width")
uint32_t batch_width(uint32_t rows, Frame *frame)
{
#ifdef SECOND_EMIT
    second_emit(0, 0);
#endif
    Column output = frame->columns[1];
    for (uint32_t row = 0; row < rows; ++row) {
        ((double *)output.values)[row] = rows;
        output.valid[row / 8] |= 1u << (row % 8);
    }
    return 0;
}

EXPORT("grow")
uint32_t try_grow(uint32_t rows, Frame *frame)
{
    Column output = frame->columns[0];
    int32_t previous_pages = __builtin_wasm_memory_grow(0, 1);
    for (uint32_t row = 0; row < rows; ++row) {
        ((double *)output.values)[row] = previous_pages;
        output.valid[row / 8] |= 1u << (row % 8);
    }
    return 0;
}

EXPORT("repeat")
uint32_t repeat(uint32_t rows, Frame *frame)
{
    Column input = frame->columns[0];
    Column output = frame->columns[1];
    uint32_t buffered = 0;
    uint32_t total = 0;
    output.offsets[0] = 0;
    for (uint32_t row = 0; row < rows; ++row) {
        uint32_t start = input.offsets[row], end = input.offsets[row + 1];
        for (uint32_t pass = 0; pass < 2; ++pass) {
            for (uint32_t i = start; i < end; ++i) {
                output.values[buffered++] = input.values[i];
                ++total;
                if (buffered == output.length) {
                    emit(output.values, buffered);
                    buffered = 0;
                }
            }
        }
        output.offsets[row + 1] = total;
        output.valid[row / 8] |= 1u << (row % 8);
    }
    if (buffered != 0) {
        emit(output.values, buffered);
    }
    return 0;
}

EXPORT("ordered-repeat")
uint32_t ordered_repeat(uint32_t rows, Frame *frame)
{
    return repeat(rows, frame);
}

EXPORT("bad-offsets")
uint32_t bad_offsets(uint32_t rows, Frame *frame)
{
    uint32_t status = repeat(rows, frame);
    frame->columns[1].offsets[rows] += 1;
    return status;
}

EXPORT("single-width")
uint32_t single_width(uint32_t rows, Frame *frame)
{
    return batch_width(rows, frame);
}

EXPORT("segment-width")
uint32_t segment_width(uint32_t rows, Frame *frame)
{
    return batch_width(rows, frame);
}

EXPORT("work")
uint32_t use_fuel(uint32_t rows, Frame *frame)
{
    volatile uint32_t counter = 0;
    for (uint32_t i = 0; i < 40000; ++i) {
        counter += i;
    }
    return batch_width(rows, frame);
}

EXPORT("pages")
uint32_t pages(uint32_t rows, Frame *frame)
{
    Column output = frame->columns[1];
    for (uint32_t row = 0; row < rows; ++row) {
        output.values[0] = '0' + __builtin_wasm_memory_size(0);
        emit(output.values, 1);
        output.offsets[row + 1] = row + 1;
        output.valid[row / 8] |= 1u << (row % 8);
    }
    return 0;
}

EXPORT("bad-header")
uint32_t bad_header(uint32_t rows, Frame *frame)
{
    frame->columns[0].length += 1;
    return 0;
}

EXPORT("bad-tail")
uint32_t bad_tail(uint32_t rows, Frame *frame)
{
    frame->columns[1].valid[0] = 255;
    return 0;
}

EXPORT("bad-emit")
uint32_t bad_emit(uint32_t rows, Frame *frame)
{
    emit(frame->columns[0].values, 1);
    return 0;
}

EXPORT("limited")
uint32_t limited(uint32_t rows, Frame *frame)
{
    return repeat(rows, frame);
}

EXPORT("report")
uint32_t report(uint32_t rows, Frame *frame)
{
    const double *values = (const double *)frame->columns[0].values;
    for (uint32_t row = 0; row < rows; ++row) {
        if (values[row] == 6) {
            return row + 1;
        }
    }
    return batch_width(rows, frame);
}

EXPORT("report-single")
uint32_t report_single(uint32_t rows, Frame *frame)
{
    return report(rows, frame);
}

EXPORT("wide")
uint32_t wide(uint32_t rows, Frame *frame)
{
    Column output = frame->columns[1];
    for (uint32_t i = 0; i < 1024; ++i) {
        emit(output.values, output.length);
    }
    output.offsets[1] = 1024 * output.length;
    output.valid[0] = 1;
    return 0;
}
