//! Convert a WGC texture to planar YUV before readback. Only the compiled
//! shader bytecode survives between captures. No extra RGB texture is cached.

use super::{
    CapturedPixels, ChromaSubsampling, PREVIEW_SIZE, YuvPlanar8, YuvPlanar10, preview_size,
};
use anyhow::{Context, Result, ensure};
use std::sync::OnceLock;
use windows::Win32::Graphics::{
    Direct3D::{Fxc::D3DCompile, ID3DBlob},
    Direct3D11::*,
    Dxgi::Common::{DXGI_FORMAT_R8_UINT, DXGI_FORMAT_R16_UINT},
};
use windows::core::{PCSTR, s};

pub(super) struct Layout {
    width: u32,
    height: u32,
    hdr: bool,
    sub: ChromaSubsampling,
    canvas: [u32; 2],
}

impl Layout {
    pub(super) fn new(
        width: u32,
        height: u32,
        hdr: bool,
        sub: ChromaSubsampling,
        preview: bool,
    ) -> Self {
        Self {
            width,
            height,
            hdr,
            sub,
            canvas: if preview { PREVIEW_SIZE } else { [0, 0] },
        }
    }

    fn groups(&self) -> [u32; 2] {
        [self.width.div_ceil(16), self.height.div_ceil(16)]
    }

    fn chroma(&self) -> [u32; 2] {
        let scale = if self.sub == ChromaSubsampling::Cs420 {
            2
        } else {
            1
        };
        [self.width.div_ceil(scale), self.height.div_ceil(scale)]
    }

    fn stats(&self) -> u32 {
        let [x, y] = self.groups();
        if self.hdr { x * y * 4 } else { 0 }
    }

    fn preview_len(&self) -> u32 {
        self.canvas[0] * self.canvas[1] * 4
    }

    // Y, Cb, Cr, per-group light levels, optional BGRA popup, completion marker.
    fn elements(&self) -> u32 {
        let [cw, ch] = self.chroma();
        self.width * self.height + 2 * cw * ch + self.stats() + self.preview_len() + 1
    }

    pub(super) fn bytes(&self) -> u32 {
        (self.elements() * if self.hdr { 2 } else { 1 }).next_multiple_of(4)
    }

    fn constants(&self) -> [u32; 8] {
        let [tw, th] = self.canvas;
        let [pw, ph] = preview_size(self.width, self.height);
        [
            self.width,
            self.height,
            self.hdr as u32,
            (self.sub == ChromaSubsampling::Cs420) as u32,
            tw,
            th,
            pw,
            ph,
        ]
    }

    fn unpack(&self, data: &[u8]) -> Result<CapturedPixels> {
        let [width, height] = [self.width, self.height].map(|n| n as usize);
        let [chroma_width, chroma_height] = self.chroma().map(|n| n as usize);
        let subsampling = self.sub;
        let y_end = width * height;
        let cb_end = y_end + chroma_width * chroma_height;
        let cr_end = cb_end + chroma_width * chroma_height;
        let preview = cr_end + self.stats() as usize;
        let end = preview + self.preview_len() as usize;
        if self.hdr {
            let values: &[u16] = bytemuck::try_cast_slice(data)
                .map_err(|_| anyhow::anyhow!("unaligned GPU readback"))?;
            ensure!(values.get(end) == Some(&173), "incomplete HDR dispatch");
            let mut peak = 0.0f32;
            let mut sum = 0.0f64;
            for group in values[cr_end..preview].as_chunks::<4>().0 {
                let unpack =
                    |lo: u16, hi: u16| f32::from_bits(u32::from(lo) | (u32::from(hi) << 16));
                let max = unpack(group[0], group[1]);
                let total = unpack(group[2], group[3]);
                ensure!(
                    max.is_finite() && total.is_finite(),
                    "invalid GPU light levels"
                );
                peak = peak.max(max);
                sum += f64::from(total);
            }
            let max_cll = peak.round().clamp(0., 10000.) as u16;
            let max_fall = (sum / y_end as f64).round().clamp(0., f64::from(max_cll)) as u16;
            Ok(CapturedPixels::HdrPlanes(
                YuvPlanar10 {
                    width,
                    height,
                    chroma_width,
                    chroma_height,
                    subsampling,
                    max_cll,
                    max_fall,
                    y: values[..y_end].to_vec(),
                    cb: values[y_end..cb_end].to_vec(),
                    cr: values[cb_end..cr_end].to_vec(),
                },
                values[preview..end].iter().map(|&v| v as u8).collect(),
            ))
        } else {
            ensure!(data.get(end) == Some(&173), "incomplete SDR dispatch");
            Ok(CapturedPixels::SdrPlanes(
                YuvPlanar8 {
                    width,
                    height,
                    chroma_width,
                    chroma_height,
                    subsampling,
                    y: data[..y_end].to_vec(),
                    cb: data[y_end..cb_end].to_vec(),
                    cr: data[cb_end..cr_end].to_vec(),
                },
                data[preview..end].to_vec(),
            ))
        }
    }
}

fn bytecode() -> Result<&'static [u8]> {
    const SOURCE: &[u8] = include_bytes!("convert.hlsl");
    static CODE: OnceLock<Result<Vec<u8>, String>> = OnceLock::new();
    let result = CODE.get_or_init(|| {
        let mut code = None;
        let mut errors = None;
        let bytes = |blob: &ID3DBlob| unsafe {
            std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
                .to_vec()
        };
        unsafe {
            D3DCompile(
                SOURCE.as_ptr().cast(),
                SOURCE.len(),
                PCSTR::null(),
                None,
                None,
                s!("main"),
                s!("cs_5_0"),
                0,
                0,
                &mut code,
                Some(&mut errors),
            )
        }
        .map_err(|err| {
            errors
                .as_ref()
                .map(|b| String::from_utf8_lossy(&bytes(b)).into_owned())
                .unwrap_or_else(|| err.to_string())
        })?;
        code.as_ref()
            .map(bytes)
            .ok_or_else(|| "no compute bytecode".to_string())
    });
    result.as_deref().map_err(|msg| anyhow::anyhow!("{msg}"))
}

pub(super) fn convert(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    source: &ID3D11Texture2D,
    layout: &Layout,
) -> Result<CapturedPixels> {
    let [gx, gy] = layout.groups();
    ensure!(
        layout.width >= layout.canvas[0] && layout.height >= layout.canvas[1],
        "frame smaller than preview"
    );
    ensure!(
        layout.elements() <= 1 << 27,
        "frame exceeds D3D11 typed buffer limit"
    );
    let mut shader = None;
    let mut input = None;
    let mut output = None;
    let mut view = None;
    let mut staging = None;
    let mut constants = None;
    let params = layout.constants();
    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: params.as_ptr().cast(),
        ..Default::default()
    };
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: layout.bytes(),
        BindFlags: D3D11_BIND_UNORDERED_ACCESS.0 as u32,
        Usage: D3D11_USAGE_DEFAULT,
        ..Default::default()
    };
    let uav = D3D11_UNORDERED_ACCESS_VIEW_DESC {
        Format: if layout.hdr {
            DXGI_FORMAT_R16_UINT
        } else {
            DXGI_FORMAT_R8_UINT
        },
        ViewDimension: D3D11_UAV_DIMENSION_BUFFER,
        Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
            Buffer: D3D11_BUFFER_UAV {
                FirstElement: 0,
                NumElements: layout.elements(),
                Flags: 0,
            },
        },
    };
    // The WGC frame is still open. A texture without shader-resource support
    // falls back to the original CPU readback without a second capture.
    unsafe {
        device.CreateComputeShader(bytecode()?, None, Some(&mut shader))?;
        device.CreateShaderResourceView(source, None, Some(&mut input))?;
        device.CreateBuffer(
            &D3D11_BUFFER_DESC {
                ByteWidth: std::mem::size_of_val(&params) as u32,
                Usage: D3D11_USAGE_IMMUTABLE,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            },
            Some(&init),
            Some(&mut constants),
        )?;
        device.CreateBuffer(&desc, None, Some(&mut output))?;
        device.CreateBuffer(
            &D3D11_BUFFER_DESC {
                ByteWidth: desc.ByteWidth,
                Usage: D3D11_USAGE_STAGING,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..Default::default()
            },
            None,
            Some(&mut staging),
        )?;
    }
    let output = output.context("missing output buffer")?;
    let staging = staging.context("missing staging buffer")?;
    let shader = shader.context("missing compute shader")?;
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe {
        device.CreateUnorderedAccessView(&output, Some(&uav), Some(&mut view))?;
        ensure!(
            input.is_some() && constants.is_some() && view.is_some(),
            "missing conversion resource"
        );
        context.CSSetShader(&shader, None);
        context.CSSetConstantBuffers(0, Some(&[constants]));
        context.CSSetShaderResources(0, Some(&[input]));
        context.CSSetUnorderedAccessViews(0, 1, Some(&view), None);
        context.Dispatch(gx, gy, 1);
        // Release all context bindings before readback, including the WGC surface.
        context.CSSetUnorderedAccessViews(0, 1, Some(&None), None);
        context.CSSetShaderResources(0, Some(&[None]));
        context.CSSetConstantBuffers(0, Some(&[None]));
        context.CSSetShader(None, None);
        context.CopyResource(&staging, &output);
        drop((view, output));
        context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
    }
    // Map synchronizes the copy. Read only initialized elements, excluding
    // the byte padding at the end of the staging allocation.
    let result = if mapped.pData.is_null() {
        Err(anyhow::anyhow!("empty GPU readback"))
    } else {
        let len = layout.elements() as usize * if layout.hdr { 2 } else { 1 };
        let data = unsafe { std::slice::from_raw_parts(mapped.pData.cast::<u8>(), len) };
        layout.unpack(data)
    };
    unsafe { context.Unmap(&staging, 0) };
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::native_still::color::{
        convert_bgr8_srgb_to_bt709_8bit, convert_scrgb16f_to_bt2020_pq_10bit,
    };
    use windows::Win32::Graphics::{
        Direct3D::D3D_DRIVER_TYPE_WARP,
        Dxgi::Common::{
            DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
        },
    };

    #[test]
    fn rejects_incomplete_readback() {
        for hdr in [true, false] {
            let layout = Layout::new(3, 5, hdr, ChromaSubsampling::Cs420, false);
            assert!(layout.unpack(&[]).is_err());
            assert!(layout.unpack(&vec![0; layout.bytes() as usize]).is_err());
        }
    }

    fn near<T: Copy + Into<i32>>(actual: &[T], expected: &[T]) {
        assert_eq!(actual.len(), expected.len());
        for (i, (&a, &b)) in actual.iter().zip(expected).enumerate() {
            assert!(
                (a.into() - b.into()).abs() <= 1,
                "color mismatch at sample {i}"
            );
        }
    }

    // WARP exercises the Windows shader compiler, typed UAVs and readback
    // without a live monitor or a physical graphics card.
    #[test]
    fn warp_matches_cpu_on_odd_sized_frames() -> Result<()> {
        let (device, context) = super::super::create_d3d11_device(D3D_DRIVER_TYPE_WARP)?;
        let (w, h) = (321usize, 181usize);
        let bgra: Vec<[u8; 4]> = (0..w * h)
            .map(|i| [i as u8, (i / 3) as u8, (i / 7) as u8, 255])
            .collect();
        let rgba: Vec<[u16; 4]> = bgra
            .iter()
            .map(|&[b, g, r, _]| {
                [
                    0x3800 + u16::from(r) * 16,
                    0x3000 + u16::from(g) * 8,
                    0x3400 + u16::from(b) * 4,
                    0x3c00,
                ]
            })
            .collect();
        for hdr in [true, false] {
            let (format, data): (_, &[u8]) = if hdr {
                (DXGI_FORMAT_R16G16B16A16_FLOAT, bytemuck::cast_slice(&rgba))
            } else {
                (DXGI_FORMAT_B8G8R8A8_UNORM, bytemuck::cast_slice(&bgra))
            };
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w as u32,
                Height: h as u32,
                MipLevels: 1,
                ArraySize: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_IMMUTABLE,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                ..Default::default()
            };
            let init = D3D11_SUBRESOURCE_DATA {
                pSysMem: data.as_ptr().cast(),
                SysMemPitch: (data.len() / h) as u32,
                ..Default::default()
            };
            let mut tex = None;
            unsafe {
                device.CreateTexture2D(&desc, Some(&init), Some(&mut tex))?;
            }
            let tex = tex.context("missing test texture")?;
            for sub in [ChromaSubsampling::Cs420, ChromaSubsampling::Cs444] {
                let preview = sub == ChromaSubsampling::Cs444;
                let layout = Layout::new(w as u32, h as u32, hdr, sub, preview);
                let thumb = match convert(&device, &context, &tex, &layout)? {
                    CapturedPixels::HdrPlanes(gpu, thumb) => {
                        let src: Vec<_> = rgba.iter().flat_map(|&[r, g, b, _]| [r, g, b]).collect();
                        let cpu = convert_scrgb16f_to_bt2020_pq_10bit(&src, w, h, sub);
                        near(&gpu.y, &cpu.y);
                        near(&gpu.cb, &cpu.cb);
                        near(&gpu.cr, &cpu.cr);
                        near(&[gpu.max_cll, gpu.max_fall], &[cpu.max_cll, cpu.max_fall]);
                        thumb
                    }
                    CapturedPixels::SdrPlanes(gpu, thumb) => {
                        let src: Vec<_> = bgra.iter().flat_map(|&[b, g, r, _]| [b, g, r]).collect();
                        let cpu = convert_bgr8_srgb_to_bt709_8bit(&src, w, h, sub);
                        near(&gpu.y, &cpu.y);
                        near(&gpu.cb, &cpu.cb);
                        near(&gpu.cr, &cpu.cr);
                        thumb
                    }
                    _ => panic!("unexpected raw readback"),
                };
                assert_eq!(thumb.len(), layout.preview_len() as usize);
                if preview {
                    assert_eq!(thumb[3], 255);
                }
            }
        }
        Ok(())
    }
}
