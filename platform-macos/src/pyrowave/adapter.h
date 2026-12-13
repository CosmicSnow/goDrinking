#ifndef GOLIVE_PYROWAVE_ADAPTER_H
#define GOLIVE_PYROWAVE_ADAPTER_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define GLV_PYROWAVE_MAX_WIDTH 1920u
#define GLV_PYROWAVE_MAX_HEIGHT 1080u
#define GLV_PYROWAVE_MAX_BYTES (8u * 1024u * 1024u)
#define GLV_PYROWAVE_MAX_PACKETS 8192u

typedef struct glv_pyrowave_context glv_pyrowave_context;

typedef enum glv_pyrowave_result {
    GLV_PYROWAVE_OK = 0,
    GLV_PYROWAVE_INVALID_ARGUMENT = 1,
    GLV_PYROWAVE_LIMIT_EXCEEDED = 2,
    GLV_PYROWAVE_CODEC_ERROR = 3,
    GLV_PYROWAVE_INCOMPLETE_FRAME = 4,
    GLV_PYROWAVE_GPU_ERROR = 5,
    GLV_PYROWAVE_BUFFER_TOO_SMALL = 6,
    GLV_PYROWAVE_OUT_OF_MEMORY = 7
} glv_pyrowave_result;

/* Fixed-dimension 8-bit planar I420 context. Contexts are thread-confined:
 * serialize all operations on a context and destroy only after calls end.
 * The ABI catches C++ and Objective-C exceptions; native/Objective-C failures
 * map to CODEC_ERROR or GPU_ERROR. Destroy is best-effort and never throws.
 */
glv_pyrowave_result glv_pyrowave_create(uint32_t width, uint32_t height,
                                        size_t frame_bit_budget,
                                        glv_pyrowave_context **out_context);
void glv_pyrowave_destroy(glv_pyrowave_context *context);

/* Encode one frame. Planes are tightly packed; Y=w*h, U/V=(w/2)*(h/2).
 * Packet records describe slices of caller-owned packet_bytes. Output counts
 * are reset on entry; no output memory is retained by the adapter. Packetizer
 * target is 1024 bytes, not a hard packet/MTU cap.
 */
typedef struct glv_pyrowave_packet {
    size_t offset;
    size_t size;
} glv_pyrowave_packet;
glv_pyrowave_result glv_pyrowave_encode(
    glv_pyrowave_context *context,
    const uint8_t *y, size_t y_size,
    const uint8_t *u, size_t u_size,
    const uint8_t *v, size_t v_size,
    uint8_t *packet_bytes, size_t packet_capacity,
    glv_pyrowave_packet *packets, size_t packet_capacity_count,
    size_t *out_byte_count, size_t *out_packet_count);

/* Decode one complete frame packet batch into caller-owned tight I420 planes.
 * Every packet must be non-empty, in-bounds, and batches are capped above.
 */
glv_pyrowave_result glv_pyrowave_decode(
    glv_pyrowave_context *context,
    const uint8_t *packet_bytes, size_t byte_count,
    const glv_pyrowave_packet *packets, size_t packet_count,
    uint8_t *y, size_t y_capacity,
    uint8_t *u, size_t u_capacity,
    uint8_t *v, size_t v_capacity);

#ifdef __cplusplus
}
#endif
#endif
