#ifndef GLV_WINDOWS_PYROWAVE_ABI_H
#define GLV_WINDOWS_PYROWAVE_ABI_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Scalar status ABI. Native pyrowave enums never cross this boundary. */
enum {
    GLV_PYRO_OK = 0,
    GLV_PYRO_INVALID_ARGUMENT = 1,
    GLV_PYRO_LIMIT_EXCEEDED = 2,
    GLV_PYRO_CODEC_ERROR = 3,
    GLV_PYRO_INCOMPLETE_FRAME = 4,
    GLV_PYRO_GPU_ERROR = 5,
    GLV_PYRO_BUFFER_TOO_SMALL = 6,
    GLV_PYRO_OUT_OF_MEMORY = 7
};

typedef struct glv_pyro_context glv_pyro_context;

typedef struct glv_pyro_packet_extent {
    size_t offset;
    size_t size;
} glv_pyro_packet_extent;

int32_t glv_pyro_create(uint32_t width, uint32_t height, size_t byte_budget,
                        glv_pyro_context **out_context);
void glv_pyro_destroy(glv_pyro_context *context);

int32_t glv_pyro_encode(
    glv_pyro_context *context,
    const uint8_t *y, size_t y_size,
    const uint8_t *u, size_t u_size,
    const uint8_t *v, size_t v_size,
    uint8_t *packet_bytes, size_t packet_capacity,
    glv_pyro_packet_extent *packets, size_t packet_capacity_count,
    size_t *out_byte_count, size_t *out_packet_count);

int32_t glv_pyro_decode(
    glv_pyro_context *context,
    const uint8_t *packet_bytes, size_t byte_count,
    const glv_pyro_packet_extent *packets, size_t packet_count,
    uint8_t *y, size_t y_capacity,
    uint8_t *u, size_t u_capacity,
    uint8_t *v, size_t v_capacity);

#ifdef __cplusplus
}
#endif
#endif
