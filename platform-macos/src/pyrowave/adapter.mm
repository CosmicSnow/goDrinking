#import <Metal/Metal.h>
#import <Foundation/Foundation.h>
#include "adapter.h"
#include "pyrowave_metal.h"

#include <algorithm>
#include <memory>
#include <new>
#include <vector>

struct glv_pyrowave_context {
    uint32_t width, height;
    size_t y_size, c_size, bit_budget;
    pyrowave_device device = nullptr;
    pyrowave_encoder encoder = nullptr;
    pyrowave_decoder decoder = nullptr;
    ~glv_pyrowave_context() {
        if (decoder) pyrowave_decoder_destroy(decoder);
        if (encoder) pyrowave_encoder_destroy(encoder);
        if (device) pyrowave_device_destroy(device);
    }
};

namespace {
static bool valid_dims(uint32_t w, uint32_t h) {
    return w >= 32 && h >= 32 && !(w & 1) && !(h & 1) &&
           w <= GLV_PYROWAVE_MAX_WIDTH && h <= GLV_PYROWAVE_MAX_HEIGHT;
}
}

extern "C" glv_pyrowave_result glv_pyrowave_create(
    uint32_t w, uint32_t h, size_t budget, glv_pyrowave_context **out) {
    if (out) *out = nullptr;
    if (!out || !valid_dims(w, h)) return GLV_PYROWAVE_INVALID_ARGUMENT;
    if (!budget || budget > GLV_PYROWAVE_MAX_BYTES) return GLV_PYROWAVE_LIMIT_EXCEEDED;
    @autoreleasepool {
      @try { try {
        std::unique_ptr<glv_pyrowave_context> c(new (std::nothrow) glv_pyrowave_context());
        if (!c) return GLV_PYROWAVE_OUT_OF_MEMORY;
        c->width = w; c->height = h;
        c->y_size = (size_t)w * h; c->c_size = c->y_size / 4;
        c->bit_budget = budget;
        pyrowave_device_create_info di = {};
        if (pyrowave_device_create(&di, &c->device) != PYROWAVE_SUCCESS)
            return GLV_PYROWAVE_CODEC_ERROR;
        pyrowave_encoder_create_info ei = {};
        ei.device = c->device; ei.width = (int)w; ei.height = (int)h;
        ei.chroma = PYROWAVE_CHROMA_SUBSAMPLING_420;
        if (pyrowave_encoder_create(&ei, &c->encoder) != PYROWAVE_SUCCESS)
            return GLV_PYROWAVE_CODEC_ERROR;
        pyrowave_decoder_create_info xi = {};
        xi.device = c->device; xi.width = (int)w; xi.height = (int)h;
        xi.chroma = PYROWAVE_CHROMA_SUBSAMPLING_420;
        if (pyrowave_decoder_create(&xi, &c->decoder) != PYROWAVE_SUCCESS)
            return GLV_PYROWAVE_CODEC_ERROR;
        *out = c.release();
        return GLV_PYROWAVE_OK;
      } catch (const std::bad_alloc &) { return GLV_PYROWAVE_OUT_OF_MEMORY; }
        catch (...) { return GLV_PYROWAVE_CODEC_ERROR; }
      } @catch (NSException *) { return GLV_PYROWAVE_CODEC_ERROR; }
    }
}

extern "C" void glv_pyrowave_destroy(glv_pyrowave_context *c) {
    @try { try { delete c; } catch (...) {} }
    @catch (NSException *) {}
}

extern "C" glv_pyrowave_result glv_pyrowave_encode(
    glv_pyrowave_context *c,
    const uint8_t *y, size_t ys, const uint8_t *u, size_t us,
    const uint8_t *v, size_t vs, uint8_t *bytes, size_t cap,
    glv_pyrowave_packet *packets, size_t pcap,
    size_t *out_bytes, size_t *out_packets) {
    if (out_bytes) *out_bytes = 0;
    if (out_packets) *out_packets = 0;
    if (!c || !y || !u || !v || !bytes || !packets || !out_bytes || !out_packets)
        return GLV_PYROWAVE_INVALID_ARGUMENT;
    if (ys != c->y_size || us != c->c_size || vs != c->c_size)
        return GLV_PYROWAVE_INVALID_ARGUMENT;
    if (cap > GLV_PYROWAVE_MAX_BYTES || cap < c->bit_budget)
        return GLV_PYROWAVE_LIMIT_EXCEEDED;
    if (pcap == 0 || pcap > GLV_PYROWAVE_MAX_PACKETS)
        return GLV_PYROWAVE_LIMIT_EXCEEDED;
  @try { try {
    pyrowave_cpu_buffer in = {};
    in.data[0] = const_cast<uint8_t *>(y); in.data[1] = const_cast<uint8_t *>(u);
    in.data[2] = const_cast<uint8_t *>(v);
    in.row_stride_in_bytes[0] = c->width;
    in.row_stride_in_bytes[1] = in.row_stride_in_bytes[2] = c->width / 2;
    in.plane_size_in_bytes[0] = ys; in.plane_size_in_bytes[1] = us;
    in.plane_size_in_bytes[2] = vs;
    in.width = (int)c->width; in.height = (int)c->height;
    in.format = PYROWAVE_CPU_BUFFER_FORMAT_YUV420P;
    pyrowave_rate_control rc = {}; rc.maximum_bitstream_size = c->bit_budget;
    if (pyrowave_encoder_encode_cpu(c->encoder, &in, &rc) != PYROWAVE_SUCCESS)
        return GLV_PYROWAVE_CODEC_ERROR;
    size_t n = 0;
    if (pyrowave_encoder_compute_num_packets(c->encoder, 1024, &n) != PYROWAVE_SUCCESS)
        return GLV_PYROWAVE_CODEC_ERROR;
    if (!n || n > pcap || n > GLV_PYROWAVE_MAX_PACKETS)
        return GLV_PYROWAVE_LIMIT_EXCEEDED;
    std::vector<pyrowave_packet> native_packets(n);
    size_t actual = 0;
    if (pyrowave_encoder_packetize(c->encoder, native_packets.data(),
                                   1024, &actual, bytes, cap) != PYROWAVE_SUCCESS)
        return GLV_PYROWAVE_CODEC_ERROR;
    if (!actual || actual > n) return GLV_PYROWAVE_CODEC_ERROR;
    size_t total = 0;
    for (size_t i = 0; i < actual; ++i) {
        size_t end;
        const pyrowave_packet &packet = native_packets[i];
        if (!packet.size || packet.offset > cap || packet.size > cap - packet.offset)
            return GLV_PYROWAVE_CODEC_ERROR;
        if (i == 0 ? packet.offset != 0 : packet.offset != packets[i-1].offset + packets[i-1].size)
            return GLV_PYROWAVE_CODEC_ERROR;
        end = packet.offset + packet.size;
        packets[i].offset = packet.offset;
        packets[i].size = packet.size;
        total = std::max(total, end);
    }
    if (total > c->bit_budget) return GLV_PYROWAVE_LIMIT_EXCEEDED;
    *out_bytes = total; *out_packets = actual;
    return GLV_PYROWAVE_OK;
  } catch (const std::bad_alloc &) { return GLV_PYROWAVE_OUT_OF_MEMORY; }
    catch (...) { return GLV_PYROWAVE_CODEC_ERROR; }
  } @catch (NSException *) { return GLV_PYROWAVE_CODEC_ERROR; }
}

extern "C" glv_pyrowave_result glv_pyrowave_decode(
    glv_pyrowave_context *c, const uint8_t *bytes, size_t count,
    const glv_pyrowave_packet *packets, size_t n,
    uint8_t *y, size_t ys, uint8_t *u, size_t us, uint8_t *v, size_t vs) {
    if (!c || !bytes || !packets || !n || !y || !u || !v)
        return GLV_PYROWAVE_INVALID_ARGUMENT;
    if (count > GLV_PYROWAVE_MAX_BYTES || count > c->bit_budget ||
        n > GLV_PYROWAVE_MAX_PACKETS) return GLV_PYROWAVE_LIMIT_EXCEEDED;
    if (ys < c->y_size || us < c->c_size || vs < c->c_size)
        return GLV_PYROWAVE_BUFFER_TOO_SMALL;
    size_t end = 0;
    for (size_t i=0; i<n; ++i) {
        if (!packets[i].size || packets[i].offset != end ||
            packets[i].offset > count || packets[i].size > count - packets[i].offset)
            return GLV_PYROWAVE_INVALID_ARGUMENT;
        end += packets[i].size;
    }
    if (end != count) return GLV_PYROWAVE_INVALID_ARGUMENT;
    @autoreleasepool {
      @try { try {
        pyrowave_decoder_clear(c->decoder);
        for (size_t i=0; i<n; ++i) {
            pyrowave_result r = pyrowave_decoder_push_packet(
                c->decoder, bytes + packets[i].offset, packets[i].size);
            if (r != PYROWAVE_SUCCESS) { pyrowave_decoder_clear(c->decoder); return GLV_PYROWAVE_CODEC_ERROR; }
        }
        if (!pyrowave_decoder_decode_is_ready(c->decoder, false)) {
            pyrowave_decoder_clear(c->decoder); return GLV_PYROWAVE_INCOMPLETE_FRAME;
        }
        id<MTLDevice> md = MTLCreateSystemDefaultDevice();
        id<MTLCommandQueue> q = [md newCommandQueue];
        if (!md || !q) return GLV_PYROWAVE_GPU_ERROR;
        MTLTextureDescriptor *td = [[MTLTextureDescriptor alloc] init];
        td.textureType = MTLTextureType2D; td.storageMode = MTLStorageModeShared;
        td.usage = MTLTextureUsageShaderWrite | MTLTextureUsageShaderRead;
        td.pixelFormat = MTLPixelFormatR8Unorm;
        td.width = c->width; td.height = c->height;
        id<MTLTexture> ty = [md newTextureWithDescriptor:td];
        td.width = c->width / 2; td.height = c->height / 2;
        id<MTLTexture> tu = [md newTextureWithDescriptor:td];
        id<MTLTexture> tv = [md newTextureWithDescriptor:td];
        if (!ty || !tu || !tv) return GLV_PYROWAVE_OUT_OF_MEMORY;
        pyrowave_gpu_buffers gb = {};
        gb.planes[0] = (__bridge void *)ty; gb.planes[1] = (__bridge void *)tu;
        gb.planes[2] = (__bridge void *)tv;
        id<MTLCommandBuffer> cb = [q commandBuffer];
        if (!cb || pyrowave_decoder_decode_gpu_buffer(c->decoder, (__bridge void *)cb, &gb) != PYROWAVE_SUCCESS)
            return GLV_PYROWAVE_GPU_ERROR;
        [cb commit]; [cb waitUntilCompleted];
        if (cb.status != MTLCommandBufferStatusCompleted) return GLV_PYROWAVE_GPU_ERROR;
        [ty getBytes:y bytesPerRow:c->width fromRegion:MTLRegionMake2D(0,0,c->width,c->height) mipmapLevel:0];
        [tu getBytes:u bytesPerRow:c->width/2 fromRegion:MTLRegionMake2D(0,0,c->width/2,c->height/2) mipmapLevel:0];
        [tv getBytes:v bytesPerRow:c->width/2 fromRegion:MTLRegionMake2D(0,0,c->width/2,c->height/2) mipmapLevel:0];
        return GLV_PYROWAVE_OK;
      } catch (const std::bad_alloc &) { pyrowave_decoder_clear(c->decoder); return GLV_PYROWAVE_OUT_OF_MEMORY; }
        catch (...) { pyrowave_decoder_clear(c->decoder); return GLV_PYROWAVE_CODEC_ERROR; }
      } @catch (NSException *) { pyrowave_decoder_clear(c->decoder); return GLV_PYROWAVE_GPU_ERROR; }
    }
}
