// Reference blocks for every weight encoding ggml reads (ADR-280), from ggml itself.
//
// For each type with a to_float, writes lines of
//     <type> <kind> <block bytes, hex> <ggml's float32 values, hex, little-endian>
// kind q: ggml_quantize_chunk of a fixed pseudo-random row (an all-ones importance matrix where
// the type requires one); kind r: random bytes, so every bit of every field is exercised,
// including patterns the quantiser never writes. Built and run by make_vectors.sh.
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <math.h>
#include "ggml.h"
#include "ggml-cpu.h"

#define ROW 256       // elements per vector: a whole number of blocks of every type
#define QUANTISED 2   // q vectors per type
#define RANDOM 4      // r vectors per type

static uint64_t state = 0x9E3779B97F4A7C15ull;
static uint64_t next(void) {
    state ^= state << 13; state ^= state >> 7; state ^= state << 17;
    return state;
}
static float gaussian(void) {
    // Sum of uniforms: bell-shaped, deterministic, no libm randomness.
    float s = 0;
    for (int i = 0; i < 12; i++) s += (float)(next() >> 40) / (float)(1ull << 24);
    return s - 6.0f;
}
static void hex(const void * p, size_t n) {
    const uint8_t * b = p;
    for (size_t i = 0; i < n; i++) printf("%02x", b[i]);
}

int main(void) {
    ggml_cpu_init();
    float src[ROW], out[ROW], ones[ROW];
    uint8_t blocks[ROW * 8];
    for (int i = 0; i < ROW; i++) ones[i] = 1.0f;
    for (int t = 0; t < GGML_TYPE_COUNT; t++) {
        const struct ggml_type_traits * tr = ggml_get_type_traits(t);
        if (t == GGML_TYPE_F32 || !tr->to_float || tr->blck_size == 0) continue;
        const size_t bytes = ggml_row_size(t, ROW);
        for (int v = 0; v < QUANTISED + RANDOM; v++) {
            const int quantised = v < QUANTISED;
            if (quantised) {
                const float spread = v == 0 ? 0.02f : 1.5f;
                for (int i = 0; i < ROW; i++) src[i] = gaussian() * spread;
                const float * imatrix = ggml_quantize_requires_imatrix(t) ? ones : NULL;
                ggml_quantize_chunk(t, src, blocks, 0, 1, ROW, imatrix);
            } else {
                for (size_t i = 0; i < bytes; i++) blocks[i] = (uint8_t)(next() >> 56);
            }
            tr->to_float(blocks, out, ROW);
            printf("%s %c ", tr->type_name, quantised ? 'q' : 'r');
            hex(blocks, bytes);
            printf(" ");
            hex(out, sizeof(out));
            printf("\n");
        }
    }
    return 0;
}
