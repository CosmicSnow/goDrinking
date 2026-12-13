// Narrow exception-safe bridge over the pinned PyroWave C ABI.
// Build only in the future Windows/MSVC opt-in plugin; no loader probing here.
#include "abi.h"

#include <algorithm>
#include <limits>
#include <memory>
#include <new>
#include <vector>

#include <vulkan/vulkan.h>
#include <pyrowave.h>

namespace {
constexpr uint32_t kMinDimension = 32;
constexpr uint32_t kMaxWidth = 1920;
constexpr uint32_t kMaxHeight = 1080;
constexpr size_t kMaxBudget = 8u * 1024u * 1024u;
constexpr size_t kMaxPackets = 8192;
constexpr size_t kPacketBoundary = 1024;

bool dimensions_ok(uint32_t w, uint32_t h) {
    return w >= kMinDimension && h >= kMinDimension &&
           w <= kMaxWidth && h <= kMaxHeight && !(w & 1u) && !(h & 1u);
}

bool plane_sizes(uint32_t w, uint32_t h, size_t *y, size_t *c) {
    if (!dimensions_ok(w, h) ||
        static_cast<size_t>(w) > std::numeric_limits<size_t>::max() / h) {
        return false;
    }
    *y = static_cast<size_t>(w) * h;
    *c = *y / 4;
    return true;
}
} // namespace

struct glv_pyro_context {
    uint32_t width = 0;
    uint32_t height = 0;
    size_t y_size = 0;
    size_t c_size = 0;
    size_t budget = 0;
    pyrowave_device device = nullptr;
    pyrowave_encoder encoder = nullptr;
    pyrowave_decoder decoder = nullptr;
    // Reused on every encode; the C ABI out extents are separately validated
    // before publication to Rust.
    std::vector<pyrowave_packet> native_packets;

    ~glv_pyro_context() {
        if (decoder) pyrowave_decoder_destroy(decoder);
        if (encoder) pyrowave_encoder_destroy(encoder);
        if (device) pyrowave_device_destroy(device);
    }
};

extern "C" int32_t glv_pyro_create(uint32_t width, uint32_t height,
                                    size_t byte_budget,
                                    glv_pyro_context **out_context) {
    if (out_context) *out_context = nullptr;
    if (!out_context || !dimensions_ok(width, height) ||
        byte_budget == 0 || byte_budget > kMaxBudget) {
        return GLV_PYRO_INVALID_ARGUMENT;
    }
    try {
        size_t y_size = 0, c_size = 0;
        if (!plane_sizes(width, height, &y_size, &c_size)) {
            return GLV_PYRO_INVALID_ARGUMENT;
        }
        std::unique_ptr<glv_pyro_context> context(new (std::nothrow) glv_pyro_context());
        if (!context) return GLV_PYRO_OUT_OF_MEMORY;
        context->width = width;
        context->height = height;
        context->y_size = y_size;
        context->c_size = c_size;
        context->budget = byte_budget;
        context->native_packets.reserve(kMaxPackets);

        // PyroWave owns all Vulkan device/encoder/decoder state within this
        // context. Its CPU API still performs codec work on that device.
        const pyrowave_result device_status =
            pyrowave_create_default_device(&context->device);
        if (device_status != PYROWAVE_SUCCESS) {
            // The upstream API normally leaves this null on failure, but
            // dispose a partially returned handle defensively through RAII.
            if (device_status == PYROWAVE_ERROR_NO_VULKAN ||
                device_status == PYROWAVE_ERROR_OUT_OF_DEVICE_MEMORY ||
                device_status == PYROWAVE_ERROR_UNSUPPORTED_EXTERNAL_HANDLE ||
                device_status == PYROWAVE_ERROR_FAILED_EXTERNAL_HANDLE) {
                return GLV_PYRO_GPU_ERROR;
            }
            if (device_status == PYROWAVE_ERROR_OUT_OF_HOST_MEMORY) {
                return GLV_PYRO_OUT_OF_MEMORY;
            }
            if (device_status == PYROWAVE_ERROR_INVALID_ARGUMENT) {
                return GLV_PYRO_INVALID_ARGUMENT;
            }
            return GLV_PYRO_CODEC_ERROR;
        }
        if (!context->device) {
            return GLV_PYRO_CODEC_ERROR;
        }
        pyrowave_encoder_create_info encoder_info = {};
        encoder_info.device = context->device;
        encoder_info.width = static_cast<int>(width);
        encoder_info.height = static_cast<int>(height);
        encoder_info.chroma = PYROWAVE_CHROMA_SUBSAMPLING_420;
        if (pyrowave_encoder_create(&encoder_info, &context->encoder) != PYROWAVE_SUCCESS) {
            return GLV_PYRO_CODEC_ERROR;
        }
        pyrowave_decoder_create_info decoder_info = {};
        decoder_info.device = context->device;
        decoder_info.width = static_cast<int>(width);
        decoder_info.height = static_cast<int>(height);
        decoder_info.chroma = PYROWAVE_CHROMA_SUBSAMPLING_420;
        decoder_info.fragment_path = false;
        if (pyrowave_decoder_create(&decoder_info, &context->decoder) != PYROWAVE_SUCCESS) {
            return GLV_PYRO_CODEC_ERROR;
        }
        *out_context = context.release();
        return GLV_PYRO_OK;
    } catch (const std::bad_alloc &) {
        return GLV_PYRO_OUT_OF_MEMORY;
    } catch (...) {
        return GLV_PYRO_CODEC_ERROR;
    }
}

extern "C" void glv_pyro_destroy(glv_pyro_context *context) {
    try {
        delete context;
    } catch (...) {
        // Destruction is best-effort and never unwinds across the C ABI.
    }
}

extern "C" int32_t glv_pyro_encode(
    glv_pyro_context *context,
    const uint8_t *y, size_t y_size, const uint8_t *u, size_t u_size,
    const uint8_t *v, size_t v_size, uint8_t *packet_bytes,
    size_t packet_capacity, glv_pyro_packet_extent *packets,
    size_t packet_capacity_count, size_t *out_byte_count,
    size_t *out_packet_count) {
    if (out_byte_count) *out_byte_count = 0;
    if (out_packet_count) *out_packet_count = 0;
    if (!context || !y || !u || !v || !packet_bytes || !packets ||
        !out_byte_count || !out_packet_count) {
        return GLV_PYRO_INVALID_ARGUMENT;
    }
    if (y_size != context->y_size || u_size != context->c_size ||
        v_size != context->c_size) {
        return GLV_PYRO_INVALID_ARGUMENT;
    }
    if (packet_capacity < context->budget || packet_capacity > kMaxBudget ||
        packet_capacity_count == 0 || packet_capacity_count > kMaxPackets) {
        return GLV_PYRO_LIMIT_EXCEEDED;
    }
    try {
        pyrowave_cpu_buffer input = {};
        input.data[0] = const_cast<uint8_t *>(y);
        input.data[1] = const_cast<uint8_t *>(u);
        input.data[2] = const_cast<uint8_t *>(v);
        input.row_stride_in_bytes[0] = context->width;
        input.row_stride_in_bytes[1] = context->width / 2;
        input.row_stride_in_bytes[2] = context->width / 2;
        input.plane_size_in_bytes[0] = y_size;
        input.plane_size_in_bytes[1] = u_size;
        input.plane_size_in_bytes[2] = v_size;
        input.width = static_cast<int>(context->width);
        input.height = static_cast<int>(context->height);
        input.format = PYROWAVE_CPU_BUFFER_FORMAT_YUV420P;
        pyrowave_rate_control rate = {};
        rate.maximum_bitstream_size = context->budget;
        if (pyrowave_encoder_encode_cpu(context->encoder, &input, &rate) !=
            PYROWAVE_SUCCESS) {
            return GLV_PYRO_CODEC_ERROR;
        }

        size_t required = 0;
        if (pyrowave_encoder_compute_num_packets(
                context->encoder, kPacketBoundary, &required) != PYROWAVE_SUCCESS) {
            return GLV_PYRO_CODEC_ERROR;
        }
        if (required == 0 || required > packet_capacity_count ||
            required > kMaxPackets) {
            return GLV_PYRO_LIMIT_EXCEEDED;
        }
        context->native_packets.resize(required);
        size_t actual = 0;
        if (pyrowave_encoder_packetize(
                context->encoder, context->native_packets.data(), kPacketBoundary,
                &actual, packet_bytes, packet_capacity) != PYROWAVE_SUCCESS) {
            return GLV_PYRO_CODEC_ERROR;
        }
        if (actual == 0 || actual > required || actual > kMaxPackets) {
            return GLV_PYRO_CODEC_ERROR;
        }
        size_t cursor = 0;
        for (size_t i = 0; i < actual; ++i) {
            const auto &packet = context->native_packets[i];
            if (packet.size == 0 || packet.offset != cursor ||
                packet.offset > packet_capacity ||
                packet.size > packet_capacity - packet.offset) {
                return GLV_PYRO_CODEC_ERROR;
            }
            packets[i].offset = packet.offset;
            packets[i].size = packet.size;
            cursor += packet.size; // bounded by packet_capacity above
        }
        if (cursor == 0 || cursor > context->budget) return GLV_PYRO_LIMIT_EXCEEDED;
        *out_byte_count = cursor;
        *out_packet_count = actual;
        return GLV_PYRO_OK;
    } catch (const std::bad_alloc &) {
        return GLV_PYRO_OUT_OF_MEMORY;
    } catch (...) {
        return GLV_PYRO_CODEC_ERROR;
    }
}

extern "C" int32_t glv_pyro_decode(
    glv_pyro_context *context, const uint8_t *packet_bytes, size_t byte_count,
    const glv_pyro_packet_extent *packets, size_t packet_count,
    uint8_t *y, size_t y_capacity, uint8_t *u, size_t u_capacity,
    uint8_t *v, size_t v_capacity) {
    if (!context || !packet_bytes || !packets || !y || !u || !v ||
        packet_count == 0) {
        return GLV_PYRO_INVALID_ARGUMENT;
    }
    if (byte_count == 0 || byte_count > context->budget ||
        byte_count > kMaxBudget || packet_count > kMaxPackets) {
        return GLV_PYRO_LIMIT_EXCEEDED;
    }
    if (y_capacity < context->y_size || u_capacity < context->c_size ||
        v_capacity < context->c_size) {
        return GLV_PYRO_BUFFER_TOO_SMALL;
    }
    size_t cursor = 0;
    for (size_t i = 0; i < packet_count; ++i) {
        const auto &packet = packets[i];
        if (packet.size == 0 || packet.offset != cursor ||
            packet.offset > byte_count || packet.size > byte_count - packet.offset) {
            return GLV_PYRO_INVALID_ARGUMENT;
        }
        cursor += packet.size;
    }
    if (cursor != byte_count) return GLV_PYRO_INVALID_ARGUMENT;
    try {
        pyrowave_decoder_clear(context->decoder);
        for (size_t i = 0; i < packet_count; ++i) {
            const auto &packet = packets[i];
            if (pyrowave_decoder_push_packet(
                    context->decoder, packet_bytes + packet.offset, packet.size) !=
                PYROWAVE_SUCCESS) {
                pyrowave_decoder_clear(context->decoder);
                return GLV_PYRO_CODEC_ERROR;
            }
        }
        if (!pyrowave_decoder_decode_is_ready(context->decoder, false)) {
            pyrowave_decoder_clear(context->decoder);
            return GLV_PYRO_INCOMPLETE_FRAME;
        }
        pyrowave_cpu_buffer output = {};
        output.data[0] = y;
        output.data[1] = u;
        output.data[2] = v;
        output.row_stride_in_bytes[0] = context->width;
        output.row_stride_in_bytes[1] = context->width / 2;
        output.row_stride_in_bytes[2] = context->width / 2;
        output.plane_size_in_bytes[0] = y_capacity;
        output.plane_size_in_bytes[1] = u_capacity;
        output.plane_size_in_bytes[2] = v_capacity;
        output.width = static_cast<int>(context->width);
        output.height = static_cast<int>(context->height);
        output.format = PYROWAVE_CPU_BUFFER_FORMAT_YUV420P;
        const auto result = pyrowave_decoder_decode_cpu_buffer_synchronous(
            context->decoder, &output);
        if (result != PYROWAVE_SUCCESS) {
            pyrowave_decoder_clear(context->decoder);
            return GLV_PYRO_GPU_ERROR;
        }
        pyrowave_decoder_clear(context->decoder);
        return GLV_PYRO_OK;
    } catch (const std::bad_alloc &) {
        pyrowave_decoder_clear(context->decoder);
        return GLV_PYRO_OUT_OF_MEMORY;
    } catch (...) {
        pyrowave_decoder_clear(context->decoder);
        return GLV_PYRO_CODEC_ERROR;
    }
}
