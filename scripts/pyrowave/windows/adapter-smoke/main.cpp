#include "abi.h"

#include <algorithm>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <limits>
#include <memory>
#include <vector>

namespace {
constexpr uint32_t kWidth = 640;
constexpr uint32_t kHeight = 360;
constexpr size_t kBudget = 96 * 1024;
constexpr size_t kMaxPackets = 8192;

struct ContextDeleter {
    void operator()(glv_pyro_context *context) const {
        if (context) glv_pyro_destroy(context);
    }
};
using ContextPtr = std::unique_ptr<glv_pyro_context, ContextDeleter>;

bool check_invalid_config_without_device() {
    glv_pyro_context *context = reinterpret_cast<glv_pyro_context *>(1);
    if (glv_pyro_create(31, kHeight, kBudget, &context) != GLV_PYRO_INVALID_ARGUMENT ||
        context != nullptr) {
        std::fprintf(stderr, "invalid dimension was not rejected/reset before device creation\n");
        return false;
    }
    if (glv_pyro_create(kWidth, kHeight, 0, &context) != GLV_PYRO_INVALID_ARGUMENT ||
        context != nullptr) {
        std::fprintf(stderr, "zero budget was not rejected/reset before device creation\n");
        return false;
    }
    if (glv_pyro_create(kWidth, kHeight, kBudget, nullptr) != GLV_PYRO_INVALID_ARGUMENT) {
        std::fprintf(stderr, "null create out-pointer was not rejected\n");
        return false;
    }
    std::puts("negative input validation: passed (no device requested)");
    return true;
}

uint8_t y_pixel(uint32_t x, uint32_t y) {
    return static_cast<uint8_t>((x * 3 + y * 5 + (x / 16) * 13) & 0xff);
}

uint8_t u_pixel(uint32_t x, uint32_t y) {
    return static_cast<uint8_t>(96 + ((x * 2 + y * 3 + (x / 16) * 7) % 64));
}

uint8_t v_pixel(uint32_t x, uint32_t y) {
    return static_cast<uint8_t>(96 + ((x * 3 + y * 2 + (y / 8) * 5) % 64));
}

bool generate_and_check_roundtrip(glv_pyro_context *context) {
    const size_t y_size = static_cast<size_t>(kWidth) * kHeight;
    const size_t c_size = y_size / 4;
    std::vector<uint8_t> y(y_size), u(c_size), v(c_size);
    std::vector<uint8_t> decoded_y(y_size), decoded_u(c_size), decoded_v(c_size);
    for (uint32_t row = 0; row < kHeight; ++row) {
        for (uint32_t col = 0; col < kWidth; ++col) {
            y[static_cast<size_t>(row) * kWidth + col] = y_pixel(col, row);
        }
    }
    for (uint32_t row = 0; row < kHeight / 2; ++row) {
        for (uint32_t col = 0; col < kWidth / 2; ++col) {
            const size_t index = static_cast<size_t>(row) * (kWidth / 2) + col;
            u[index] = u_pixel(col, row);
            v[index] = v_pixel(col, row);
        }
    }

    std::vector<uint8_t> packet_bytes(kBudget);
    std::vector<glv_pyro_packet_extent> packets(kMaxPackets);
    size_t byte_count = 0;
    size_t packet_count = 0;
    const int32_t encode_status = glv_pyro_encode(
        context,
        y.data(), y.size(),
        u.data(), u.size(),
        v.data(), v.size(),
        packet_bytes.data(), packet_bytes.size(),
        packets.data(), packets.size(),
        &byte_count, &packet_count);
    if (encode_status != GLV_PYRO_OK) {
        std::fprintf(stderr, "adapter encode failed: status=%d\n", encode_status);
        return false;
    }
    if (byte_count == 0 || byte_count > kBudget ||
        packet_count == 0 || packet_count > kMaxPackets) {
        std::fprintf(stderr, "adapter encode returned out-of-cap extent/count\n");
        return false;
    }

    size_t cursor = 0;
    for (size_t i = 0; i < packet_count; ++i) {
        const auto &packet = packets[i];
        if (packet.size == 0 || packet.offset != cursor ||
            packet.offset > byte_count || packet.size > byte_count - packet.offset) {
            std::fprintf(stderr, "adapter encode packet extent invalid at index=%zu\n", i);
            return false;
        }
        cursor += packet.size;
    }
    if (cursor != byte_count) {
        std::fprintf(stderr, "adapter packet extents do not cover exact byte count\n");
        return false;
    }

    const int32_t decode_status = glv_pyro_decode(
        context, packet_bytes.data(), byte_count, packets.data(), packet_count,
        decoded_y.data(), decoded_y.size(),
        decoded_u.data(), decoded_u.size(),
        decoded_v.data(), decoded_v.size());
    if (decode_status != GLV_PYRO_OK) {
        std::fprintf(stderr, "adapter decode/readiness failed: status=%d\n", decode_status);
        return false;
    }

    auto mean_abs_error = [](const std::vector<uint8_t> &actual, size_t width,
                             size_t height, uint8_t (*expected)(uint32_t, uint32_t)) {
        uint64_t error_sum = 0;
        for (size_t row = 0; row < height; ++row) {
            for (size_t col = 0; col < width; ++col) {
                const int diff = static_cast<int>(actual[row * width + col]) -
                                 static_cast<int>(expected(static_cast<uint32_t>(col),
                                                           static_cast<uint32_t>(row)));
                error_sum += static_cast<uint64_t>(std::abs(diff));
            }
        }
        return static_cast<double>(error_sum) / static_cast<double>(width * height);
    };
    const double y_mae = mean_abs_error(decoded_y, kWidth, kHeight, y_pixel);
    const double u_mae = mean_abs_error(decoded_u, kWidth / 2, kHeight / 2, u_pixel);
    const double v_mae = mean_abs_error(decoded_v, kWidth / 2, kHeight / 2, v_pixel);
    const auto varies = [](const std::vector<uint8_t> &plane) {
        return std::any_of(plane.begin() + 1, plane.end(),
                           [&](uint8_t pixel) { return pixel != plane.front(); });
    };
    if (!varies(decoded_y) || !varies(decoded_u) || !varies(decoded_v) ||
        y_mae > 24.0 || u_mae > 28.0 || v_mae > 28.0) {
        std::fprintf(stderr,
                     "decoded output failed quality check: y_mae=%.2f u_mae=%.2f v_mae=%.2f\n",
                     y_mae, u_mae, v_mae);
        return false;
    }
    std::printf(
        "adapter roundtrip: %ux%u I420, bytes=%zu packets=%zu, MAE y/u/v=%.2f/%.2f/%.2f\n",
        kWidth, kHeight, byte_count, packet_count, y_mae, u_mae, v_mae);
    return true;
}
} // namespace

int main() {
    if (!check_invalid_config_without_device()) return 2;

    glv_pyro_context *raw = nullptr;
    const int32_t status = glv_pyro_create(kWidth, kHeight, kBudget, &raw);
    ContextPtr context(raw);
    if (status != GLV_PYRO_OK) {
        std::fprintf(stderr,
                     "adapter create failed: status=%d (Vulkan loader/device/codec prerequisite)\n",
                     status);
        return 3;
    }
    if (!context) {
        std::fprintf(stderr, "adapter create returned success with null context\n");
        return 4;
    }
    return generate_and_check_roundtrip(context.get()) ? 0 : 5;
}
