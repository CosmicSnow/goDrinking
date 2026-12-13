#import <Foundation/Foundation.h>
#include "adapter.h"
#include <cstdio>
#include <vector>
#include "pyrowave_metal.h"

static bool varied(const std::vector<uint8_t> &plane) {
    uint8_t first = plane.empty() ? 0 : plane[0];
    for (uint8_t x : plane) if (x != first) return true;
    return false;
}
static int roundtrip(uint32_t w, uint32_t h) {
    size_t ys=(size_t)w*h, cs=ys/4, budget=(w==1920 ? (4u<<20) : (1u<<20));
    glv_pyrowave_context *ctx=nullptr;
    auto r=glv_pyrowave_create(w,h,budget,&ctx);
    if (r!=GLV_PYROWAVE_OK) { printf("CREATE_FAIL %u %u result=%d\n",w,h,r); return 1; }
    std::vector<uint8_t> y(ys),u(cs),v(cs), outy(ys),outu(cs),outv(cs), bits(GLV_PYROWAVE_MAX_BYTES);
    std::vector<glv_pyrowave_packet> p(GLV_PYROWAVE_MAX_PACKETS);
    size_t last_bytes=0,last_packets=0;
    for (unsigned frame=0;frame<2;++frame) {
        for(size_t i=0;i<ys;++i) y[i]=(uint8_t)((i*3+frame*37)&255);
        for(size_t i=0;i<cs;++i) { u[i]=(uint8_t)((i+frame*11)&255); v[i]=(uint8_t)((255-i+frame*7)&255); }
        size_t nb=0,np=0;
        r=glv_pyrowave_encode(ctx,y.data(),ys,u.data(),cs,v.data(),cs,bits.data(),bits.size(),p.data(),p.size(),&nb,&np);
        if(r!=GLV_PYROWAVE_OK || !nb || !np) { printf("ENCODE_FAIL result=%d\n",r); glv_pyrowave_destroy(ctx); return 2; }
        last_bytes=nb; last_packets=np;
        r=glv_pyrowave_decode(ctx,bits.data(),nb,p.data(),np,outy.data(),ys,outu.data(),cs,outv.data(),cs);
        if(r!=GLV_PYROWAVE_OK) { printf("DECODE_FAIL result=%d\n",r); glv_pyrowave_destroy(ctx); return 3; }
        if (!varied(outy) || !varied(outu) || !varied(outv)) {
            puts("CONSTANT_READBACK"); glv_pyrowave_destroy(ctx); return 4;
        }
        printf("FRAME_PASS %ux%u index=%u bytes=%zu packets=%zu\n",w,h,frame,nb,np);
    }
    // A truncated extent, overlap/duplicate offset, and trailing unclaimed byte
    // must all be rejected before any packet is passed to the native decoder.
    glv_pyrowave_packet malformed[GLV_PYROWAVE_MAX_PACKETS];
    for(size_t i=0;i<last_packets;++i) malformed[i]=p[i];
    r=glv_pyrowave_decode(ctx,bits.data(),p[0].size-1,p.data(),1,outy.data(),ys,outu.data(),cs,outv.data(),cs);
    if(r!=GLV_PYROWAVE_INVALID_ARGUMENT) { puts("TRUNCATION_NOT_REJECTED"); glv_pyrowave_destroy(ctx); return 5; }
    if(p.size()>1) {
        malformed[1].offset=malformed[0].offset;
        r=glv_pyrowave_decode(ctx,bits.data(),last_bytes,malformed,last_packets,outy.data(),ys,outu.data(),cs,outv.data(),cs);
        if(r!=GLV_PYROWAVE_INVALID_ARGUMENT) { puts("OVERLAP_NOT_REJECTED"); glv_pyrowave_destroy(ctx); return 6; }
    }
    r=glv_pyrowave_decode(ctx,bits.data(),p[0].size+1,p.data(),1,outy.data(),ys,outu.data(),cs,outv.data(),cs);
    glv_pyrowave_destroy(ctx);
    if(r!=GLV_PYROWAVE_INVALID_ARGUMENT) { printf("TRAILING_BYTES_NOT_REJECTED result=%d\n",r); return 7; }
    return 0;
}

int main() {
    @autoreleasepool {
        uint32_t major=0,minor=0,patch=0;
        pyrowave_get_api_version(&major,&minor,&patch);
        if(major!=1 || minor!=0 || patch!=0) {
            printf("ABI_VERSION_FAIL %u.%u.%u\n",major,minor,patch); return 8;
        }
        glv_pyrowave_context *ctx=nullptr;
        if(glv_pyrowave_create(32,32,GLV_PYROWAVE_MAX_BYTES+1,&ctx)!=GLV_PYROWAVE_LIMIT_EXCEEDED || ctx) {
            puts("BUDGET_CAP_FAIL"); return 5;
        }
        if(roundtrip(128,128) || roundtrip(256,128) || roundtrip(1920,1080)) return 9;
        puts("ADAPTER_PASS");
        return 0;
    }
}
