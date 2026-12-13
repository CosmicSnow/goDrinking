// PyroWave native-Metal synthetic roundtrip smoke.
//
// NOT part of the app: nothing here is vendored into, linked by, or built
// with golive-app. It compiles against a caller-provided upstream source
// tree (Themaister/pyrowave @ pinned MIT revision, metal/) and links only
// the freshly built libpyrowave-metal.dylib from an external temp dir.
//
// Provenance: adapted from the verified local smoke (encode_cpu ->
// packetize -> push -> decode_is_ready(strict) -> decode_gpu -> readback
// at 128x128, tight 3000-byte budget, SMOKE_PASS on Apple M4).
//
// What it proves: one synthetic YUV420P frame round-trips through the GPU
// codec and decodes to non-constant luma+chroma. What it does NOT prove:
// end-to-end app media, any frame rate (single frame only), quality, or
// fitness for any resolution beyond the one under test.
//
// Dims come from -DSMOKE_W/-DSMOKE_H (defaults 128x128). The optional
// 1920x1080 probe reuses this exact binary logic; its report lines are
// tagged LARGE_* and must never be quoted as a benchmark or 60 FPS claim.
#import <Metal/Metal.h>
#import <Foundation/Foundation.h>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <ctime>
#include <vector>
#include "pyrowave_metal.h"

#ifndef SMOKE_W
#define SMOKE_W 128
#endif
#ifndef SMOKE_H
#define SMOKE_H 128
#endif
#ifndef SMOKE_TAG
#define SMOKE_TAG "SMOKE"
#endif

static double now_ms() {
  struct timespec ts;
  clock_gettime(CLOCK_MONOTONIC, &ts);
  return (double)ts.tv_sec * 1000.0 + (double)ts.tv_nsec / 1e6;
}

int main() {
  const int W = SMOKE_W, H = SMOKE_H;
  if ((W % 2) != 0 || (H % 2) != 0 || W < 32 || H < 32) {
    printf("%s_BAD_DIMS %dx%d (need even, >=32)\n", SMOKE_TAG, W, H);
    return 20;
  }
  @autoreleasepool {
    id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
    if (!dev) { printf("%s_NO_METAL_DEVICE\n", SMOKE_TAG); return 2; }
    printf("%s_DEVICE device=%s apple7_supported=%d\n", SMOKE_TAG,
           [[dev name] UTF8String],
           (int)pyrowave_device_is_supported((__bridge void*)dev));
    if (!pyrowave_device_is_supported((__bridge void*)dev)) {
      printf("%s_DEVICE_UNSUPPORTED\n", SMOKE_TAG);
      return 3;
    }
    pyrowave_device device = nullptr;
    pyrowave_device_create_info dinfo = {};
    dinfo.mtl_device = (__bridge void*)dev;
    if (pyrowave_device_create(&dinfo, &device) != PYROWAVE_SUCCESS) {
      printf("%s_DEVICE_CREATE_FAIL\n", SMOKE_TAG);
      return 4;
    }

    pyrowave_encoder encoder = nullptr;
    pyrowave_encoder_create_info einfo = {};
    einfo.device = device; einfo.width = W; einfo.height = H;
    einfo.chroma = PYROWAVE_CHROMA_SUBSAMPLING_420;
    if (pyrowave_encoder_create(&einfo, &encoder) != PYROWAVE_SUCCESS) {
      printf("%s_ENCODER_CREATE_FAIL dims=%dx%d\n", SMOKE_TAG, W, H);
      return 5;
    }
    printf("%s_ENCODER_CREATED width=%d height=%d chroma=420\n", SMOKE_TAG, W, H);

    // Synthetic YUV420P: gradient Y + checker detail (non-constant);
    // chroma planes vary with x/y (not flat) to prove the chroma path.
    std::vector<uint8_t> Y((size_t)W*H), U((size_t)(W/2)*(H/2)), V((size_t)(W/2)*(H/2));
    for (int y = 0; y < H; y++) for (int x = 0; x < W; x++)
      Y[(size_t)y*W+x] = (uint8_t)((x*3 + y*5 + ((x/8+y/8)%2)*60) & 255);
    for (int y = 0; y < H/2; y++) for (int x = 0; x < W/2; x++) {
      U[(size_t)y*(W/2)+x] = (uint8_t)((128 + x*2 - y) & 255);
      V[(size_t)y*(W/2)+x] = (uint8_t)((128 - x + y*2) & 255);
    }
    pyrowave_cpu_buffer in = {};
    in.data[0]=Y.data(); in.data[1]=U.data(); in.data[2]=V.data();
    in.row_stride_in_bytes[0]=(size_t)W;
    in.row_stride_in_bytes[1]=(size_t)W/2; in.row_stride_in_bytes[2]=(size_t)W/2;
    in.plane_size_in_bytes[0]=Y.size();
    in.plane_size_in_bytes[1]=U.size(); in.plane_size_in_bytes[2]=V.size();
    in.width=W; in.height=H; in.format=PYROWAVE_CPU_BUFFER_FORMAT_YUV420P;

    // Bounded budgets: rate-control budget scales with frame area but is
    // capped; the packetize-side bitstream buffer is fixed below.
    const size_t frame_px = (size_t)W * (size_t)H;
    pyrowave_rate_control rc = {};
    rc.maximum_bitstream_size = frame_px > (1u << 20) ? frame_px / 2 : (1u << 20);
    double t0 = now_ms();
    if (pyrowave_encoder_encode_cpu(encoder, &in, &rc) != PYROWAVE_SUCCESS) {
      printf("%s_ENCODE_FAIL\n", SMOKE_TAG);
      return 6;
    }
    double t_encode = now_ms() - t0;
    printf("%s_ENCODE_OK ms=%.1f\n", SMOKE_TAG, t_encode);

    size_t n = 0;
    const size_t boundary = 1024;
    if (pyrowave_encoder_compute_num_packets(encoder, boundary, &n) != PYROWAVE_SUCCESS || n == 0) {
      printf("%s_PACKETIZE_COUNT_FAIL n=%zu\n", SMOKE_TAG, n);
      return 7;
    }
    std::vector<pyrowave_packet> pkts(n);
    // Fixed 8 MiB bitstream cap: bounds memory at 1080p (typical payload
    // is ~2 orders of magnitude smaller); packetize must fit inside it.
    std::vector<uint8_t> bitstream(8u << 20);
    size_t out = 0;
    if (pyrowave_encoder_packetize(encoder, pkts.data(), boundary, &out,
                                   bitstream.data(), bitstream.size()) != PYROWAVE_SUCCESS) {
      printf("%s_PACKETIZE_FAIL\n", SMOKE_TAG);
      return 8;
    }
    size_t total = 0; for (size_t i=0;i<out;i++) total += pkts[i].size;
    printf("%s_PACKETIZED packets=%zu total_bytes=%zu first8=%02x%02x%02x%02x%02x%02x%02x%02x\n",
           SMOKE_TAG, out, total, bitstream[0],bitstream[1],bitstream[2],bitstream[3],
           bitstream[4],bitstream[5],bitstream[6],bitstream[7]);
    if (total == 0) { printf("%s_ZERO_BITSTREAM\n", SMOKE_TAG); return 9; }

    pyrowave_decoder decoder = nullptr;
    pyrowave_decoder_create_info cinfo = {};
    cinfo.device=device; cinfo.width=W; cinfo.height=H;
    cinfo.chroma=PYROWAVE_CHROMA_SUBSAMPLING_420;
    if (pyrowave_decoder_create(&cinfo, &decoder) != PYROWAVE_SUCCESS) {
      printf("%s_DECODER_CREATE_FAIL\n", SMOKE_TAG);
      return 10;
    }
    printf("%s_DECODER_CREATED\n", SMOKE_TAG);
    size_t off = 0;
    for (size_t i = 0; i < out; i++) {
      if (pyrowave_decoder_push_packet(decoder, bitstream.data()+off, pkts[i].size) != PYROWAVE_SUCCESS) {
        printf("%s_PUSH_FAIL i=%zu\n", SMOKE_TAG, i);
        return 11;
      }
      off += pkts[i].size;
    }
    bool ready = pyrowave_decoder_decode_is_ready(decoder, false);
    printf("%s_DECODE_READY strict=%d\n", SMOKE_TAG, (int)ready);
    if (!ready) { printf("%s_NOT_READY_STRICT\n", SMOKE_TAG); return 12; }

    id<MTLCommandQueue> q = [dev newCommandQueue];
    if (!q) { printf("%s_NO_COMMAND_QUEUE\n", SMOKE_TAG); return 15; }
    MTLTextureDescriptor* td = [[MTLTextureDescriptor alloc] init];
    td.textureType = MTLTextureType2D; td.storageMode = MTLStorageModeShared;
    td.usage = MTLTextureUsageShaderWrite | MTLTextureUsageShaderRead;
    td.pixelFormat = MTLPixelFormatR8Unorm; td.width = W; td.height = H;
    id<MTLTexture> tY = [dev newTextureWithDescriptor:td];
    td.width = W/2; td.height = H/2;
    id<MTLTexture> tU = [dev newTextureWithDescriptor:td];
    id<MTLTexture> tV = [dev newTextureWithDescriptor:td];
    if (!tY || !tU || !tV) { printf("%s_TEXTURE_ALLOC_FAIL\n", SMOKE_TAG); return 16; }
    pyrowave_gpu_buffers buf = {};
    buf.planes[0]=(__bridge void*)tY;
    buf.planes[1]=(__bridge void*)tU; buf.planes[2]=(__bridge void*)tV;
    id<MTLCommandBuffer> cb = [q commandBuffer];
    if (!cb) { printf("%s_NO_COMMAND_BUFFER\n", SMOKE_TAG); return 17; }
    if (pyrowave_decoder_decode_gpu_buffer(decoder, (__bridge void*)cb, &buf) != PYROWAVE_SUCCESS) {
      printf("%s_DECODE_ENCODE_FAIL\n", SMOKE_TAG);
      return 13;
    }
    t0 = now_ms();
    [cb commit]; [cb waitUntilCompleted];
    double t_decode = now_ms() - t0;
    // MTLCommandBufferStatusCompleted == 4; anything else is a GPU failure.
    printf("%s_DECODE_COMMITTED status=%ld ms=%.1f\n", SMOKE_TAG, (long)[cb status], t_decode);
    if ([cb status] != 4 /* Completed */) {
      printf("%s_COMMAND_BUFFER_FAILED status=%ld error=%s\n", SMOKE_TAG,
             (long)[cb status], cb.error ? [[cb.error localizedDescription] UTF8String] : "unknown");
      return 18;
    }

    std::vector<uint8_t> oY((size_t)W*H), oU((size_t)(W/2)*(H/2)), oV((size_t)(W/2)*(H/2));
    MTLRegion rY = MTLRegionMake2D(0,0,W,H), rC = MTLRegionMake2D(0,0,W/2,H/2);
    [tY getBytes:oY.data() bytesPerRow:(size_t)W fromRegion:rY mipmapLevel:0];
    [tU getBytes:oU.data() bytesPerRow:(size_t)W/2 fromRegion:rC mipmapLevel:0];
    [tV getBytes:oV.data() bytesPerRow:(size_t)W/2 fromRegion:rC mipmapLevel:0];
    auto stats = [](const std::vector<uint8_t>& a, const std::vector<uint8_t>& b, const char* n, const char* tag){
      bool seen[256]={}; int distinct=0; long sum=0; double se=0;
      for (size_t i=0;i<a.size();i++){
        if(!seen[a[i]]){seen[a[i]]=1;distinct++;}
        sum+=a[i]; double d=(double)a[i]-(double)b[i]; se+=d*d;
      }
      printf("%s_%s out_mean=%.1f out_distinct=%d mse_vs_in=%.1f\n",
             tag, n, (double)sum/a.size(), distinct, se/a.size());
      return distinct;
    };
    int dY = stats(oY, Y, "Y ", SMOKE_TAG);
    int dU = stats(oU, U, "Cb", SMOKE_TAG);
    int dV = stats(oV, V, "Cr", SMOKE_TAG);
    printf("%s_RESULT dims=%dx%d packets=%zu bytes=%zu distinct=%d/%d/%d encode_ms=%.1f decode_ms=%.1f\n",
           SMOKE_TAG, W, H, out, total, dY, dU, dV, t_encode, t_decode);
    // NOTE: ms figures are single-frame wall clock on this machine, not a
    // benchmark and not a frame-rate claim.
    bool pass = (dY > 4 && dU > 1 && dV > 1 && total > 0);
    if (pass) printf("%s_PASS native_metal_encode_decode\n", SMOKE_TAG);
    else { printf("%s_WEAK output_near_constant\n", SMOKE_TAG); }
    pyrowave_decoder_destroy(decoder);
    pyrowave_encoder_destroy(encoder);
    pyrowave_device_destroy(device);
    return pass ? 0 : 14;
  }
}
