// The source is either linear scRGB (FP16) or sRGB (BGRA8 UNORM).
// The typed UAV stores a single 16-bit or 8-bit component per element.
Texture2D<float4> source : register(t0);
RWBuffer<uint> outputData : register(u0);
cbuffer Layout : register(b0) {
    uint2 size;
    uint hdr;
    uint subsample;
    uint2 canvas;
    uint2 preview;
};

groupshared uint2 chroma[256];
groupshared float2 light[256];

float3 loadRgb(uint2 p) {
    float3 rgb = source.Load(int3(p, 0)).rgb;
    return float3(isfinite(rgb.r) ? rgb.r : 0,
                  isfinite(rgb.g) ? rgb.g : 0,
                  isfinite(rgb.b) ? rgb.b : 0);
}

// ITU-R BT.2087 followed by ST.2084, with one scRGB unit equal to 80 nits.
float3 to2020(float3 rgb) {
    return clamp(float3(
        dot(rgb, float3(0.6274039, 0.3292830, 0.0433131)),
        dot(rgb, float3(0.0690973, 0.9195404, 0.0113623)),
        dot(rgb, float3(0.0163914, 0.0880133, 0.8955953))
    ), 0, 125);
}

float3 pq(float3 linearRgb) {
    float3 p = pow(linearRgb * 0.008, 2610.0 / 16384.0);
    return pow((0.8359375 + 18.8515625 * p) / (1.0 + 18.6875 * p), 78.84375);
}

uint3 toYuv(float3 rgb) {
    float3 k = hdr ? float3(0.2627, 0.678, 0.0593) : float3(0.2126, 0.7152, 0.0722);
    float y = dot(rgb, k);
    float2 uv = (rgb.br - y) / (2.0 * (1.0 - k.br));
    float peak = hdr ? 1023.0 : 255.0;
    float center = hdr ? 512.0 : 128.0;
    return (uint3)clamp(floor(float3(y, uv) * peak + float3(0, center, center) + 0.5), 0, peak);
}

// Use the same four samples and Reinhard mapping as the CPU popup.
void writePreview(uint2 p, uint base) {
    uint2 q = p - (canvas - preview) / 2;
    uint4 bgra = 0;
    if (all(q < preview)) {
        uint2 a = ((4 * q + 1) * size) / (4 * preview);
        uint2 b = ((4 * q + 3) * size) / (4 * preview);
        float3 rgb = (loadRgb(a) + loadRgb(uint2(b.x, a.y)) +
                      loadRgb(uint2(a.x, b.y)) + loadRgb(b)) * 0.25;
        if (hdr) {
            rgb = max(0, rgb);
            rgb = pow(rgb / (1 + rgb), 1.0 / 2.2);
        }
        bgra = uint4((uint3)floor(saturate(rgb.bgr) * 255 + 0.5001), 255);
    }
    uint offset = base + (p.y * canvas.x + p.x) * 4;
    outputData[offset] = bgra.x;
    outputData[offset + 1] = bgra.y;
    outputData[offset + 2] = bgra.z;
    outputData[offset + 3] = bgra.w;
}

[numthreads(16,16,1)]
void main(uint3 id : SV_DispatchThreadID, uint lane : SV_GroupIndex, uint3 group : SV_GroupID) {
    uint2 p = id.xy;
    uint count = size.x * size.y;
    uint2 csize = (size + subsample) >> subsample;
    uint ccount = csize.x * csize.y;
    uint end = count + 2 * ccount;
    uint2 groups = (size + 15) / 16;
    bool valid = all(p < size);

    // Replicate the last column/row for odd-sized 4:2:0 chroma blocks.
    float3 rgb = loadRgb(min(p, size - 1));
    if (hdr) {
        float3 lin = to2020(rgb);
        light[lane] = valid ? float2(max(lin.r, max(lin.g, lin.b)),
                                     dot(lin, float3(0.2627, 0.678, 0.0593))) * 80 : 0;
        rgb = pq(lin);
    }
    uint3 yuv = toYuv(rgb);
    if (valid) outputData[p.y * size.x + p.x] = yuv.x;
    if (subsample) {
        chroma[lane] = yuv.yz;
        GroupMemoryBarrierWithGroupSync();
        if (valid && ((p.x | p.y) & 1) == 0) {
            uint2 uv = (chroma[lane] + chroma[lane+1] + chroma[lane+16] + chroma[lane+17] + 2) / 4;
            uint i = (p.y / 2) * csize.x + p.x / 2;
            outputData[count + i] = uv.x;
            outputData[count + ccount + i] = uv.y;
        }
    } else if (valid) {
        uint i = p.y * size.x + p.x;
        outputData[count + i] = yuv.y;
        outputData[count + ccount + i] = yuv.z;
    }

    if (hdr) {
        // Only two floats per group cross the bus for MaxCLL and MaxFALL.
        [unroll] for (uint stepSize = 128; stepSize > 0; stepSize >>= 1) {
            GroupMemoryBarrierWithGroupSync();
            if (lane < stepSize) {
                float2 other = light[lane + stepSize];
                light[lane] = float2(max(light[lane].x, other.x), light[lane].y + other.y);
            }
        }
        if (lane == 0) {
            uint i = end + (group.y * groups.x + group.x) * 4;
            uint2 bits = asuint(light[0]);
            outputData[i] = bits.x & 65535;
            outputData[i+1] = bits.x >> 16;
            outputData[i+2] = bits.y & 65535;
            outputData[i+3] = bits.y >> 16;
        }
        end += groups.x * groups.y * 4;
    }
    if (all(p < canvas)) writePreview(p, end);
    if (all(p == 0)) outputData[end + 4 * canvas.x * canvas.y] = 173;
}
