//! The card side of the menu in the frame: what draws [`Quad`]s onto a back
//! buffer, with nothing of the title's and nothing of the host's shared
//! state: its own root signature and pipeline, its own descriptor heaps (one
//! for the atlases, one render target view), its own atlas textures and quad
//! buffers, its own timestamp queries. The caller gives it an open command
//! list of its own and the slot (a list that has finished) to use.
//!
//! The back buffer is expected in the PRESENT state and is left in it.

use std::sync::atomic::Ordering;

use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::{PCSTR, s};

use crate::host::transition;
use super::font::Baked;
use super::{COST, GPU_N, GPU_NS, Quad};

/// Quads in a picture at most, and lists that may be in the air at once.
pub(crate) const MAX_QUADS: usize = 2048;
pub(crate) const MAX_SLOTS: usize = 16;

const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=2, b0, visibility=SHADER_VISIBILITY_VERTEX), SRV(t1, visibility=SHADER_VISIBILITY_VERTEX), DescriptorTable(SRV(t0), SRV(t2), visibility=SHADER_VISIBILITY_PIXEL), StaticSampler(s0, filter=FILTER_MIN_MAG_MIP_POINT, addressU=TEXTURE_ADDRESS_CLAMP, addressV=TEXTURE_ADDRESS_CLAMP, visibility=SHADER_VISIBILITY_PIXEL)"
struct Q { float4 r; float4 uv; float4 c; };
StructuredBuffer<Q> quads : register(t1);
cbuffer C : register(b0) { float2 screen; };
Texture2D<float> atlas : register(t0);
Texture2D<float4> art : register(t2);
SamplerState point_ : register(s0);
struct V { float4 at : SV_Position; float2 uv : TEXCOORD0; float4 c : COLOR0; };
[RootSignature(RS)]
V vs(uint id : SV_VertexID) {
    Q q = quads[id / 6];
    uint k = id % 6;
    float2 corner = float2((k == 1 || k == 4 || k == 5) ? 1 : 0, (k == 2 || k == 3 || k == 5) ? 1 : 0);
    float2 px = q.r.xy + corner * q.r.zw;
    V v;
    v.at = float4(px.x / screen.x * 2 - 1, 1 - px.y / screen.y * 2, 0, 1);
    v.uv = lerp(q.uv.xy, q.uv.zw, corner);
    v.c = q.c;
    return v;
}
[RootSignature(RS)]
float4 ps(V v) : SV_Target {
    if (v.c.r < 0) return art.SampleLevel(point_, v.uv, 0);
    // Light letters a little stronger, dark ones plain, as a browser's text is.
    float a = atlas.SampleLevel(point_, v.uv, 0);
    float k = 1.15 * dot(v.c.rgb, float3(0.2126, 0.7152, 0.0722)) - 0.15;
    return float4(v.c.rgb, v.c.a * (a + k * a * (1 - a)));
}
"#;

fn compile(entry: PCSTR, target: PCSTR) -> windows::core::Result<ID3DBlob> {
    let mut code: Option<ID3DBlob> = None;
    // SAFETY: the source and names live through the call; the out pointer is ours.
    unsafe {
        D3DCompile(SOURCE.as_ptr().cast(), SOURCE.len(), s!("modmenu-frame"), None, None, entry, target, 0, 0, &mut code, None)?;
    }
    code.ok_or_else(windows::core::Error::empty)
}

/// A texture of the atlas, and the buffer it is filled from.
struct Sheet {
    format: DXGI_FORMAT,
    texture: ID3D12Resource,
    /// Kept: the first list that uses the atlas copies from it.
    upload: ID3D12Resource,
    pitch: u32,
    size: (u32, u32),
}

struct Atlas {
    quarters: u32,
    /// Coverage, then colour.
    sheets: [Sheet; 2],
    /// Not copied to the card yet.
    pending: bool,
}

struct Slot {
    buffer: ID3D12Resource,
    ptr: *mut u8,
    /// The generation of the quads in it (0: none).
    generation: u64,
    /// The timestamps of its last list are still to be read.
    timed: bool,
}

struct Stamps {
    heap: ID3D12QueryHeap,
    back: ID3D12Resource,
    ptr: *const u64,
    frequency: u64,
}

/// What draws the menu, for one swap chain format.
pub(crate) struct Painter {
    device: ID3D12Device,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) format: DXGI_FORMAT,
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    views: ID3D12DescriptorHeap,
    view_step: usize,
    target: ID3D12DescriptorHeap,
    atlas: Option<Atlas>,
    slots: Vec<Option<Slot>>,
    stamps: Option<Stamps>,
    /// Retired atlases, with the newest submission that a list of ours was
    /// sent as when they were retired: they go when that submission has
    /// finished.
    retired: Vec<(u64, Atlas)>,
    /// The newest submission of ours in the air, as of the record being made.
    newest_flown: u64,
    pub(super) records: u64,
    /// Atlases made (the first, and one for each scale after).
    pub(crate) atlases: u32,
}

// SAFETY: free-threaded D3D12 objects; the mapped pointers are written only
// by whoever holds the painter (`&mut self`) to slots that have finished.
unsafe impl Send for Painter {}

pub(super) fn heap_of(kind: D3D12_HEAP_TYPE) -> D3D12_HEAP_PROPERTIES {
    D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() }
}

fn buffer_desc(bytes: u64) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: bytes,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    }
}

pub(super) fn mapped_buffer(device: &ID3D12Device, kind: D3D12_HEAP_TYPE, state: D3D12_RESOURCE_STATES, bytes: u64) -> windows::core::Result<(ID3D12Resource, *mut u8)> {
    let mut res: Option<ID3D12Resource> = None;
    // SAFETY: plain creation and mapping of a buffer of ours.
    unsafe {
        device.CreateCommittedResource(&heap_of(kind), D3D12_HEAP_FLAG_NONE, &buffer_desc(bytes), state, None, &mut res)?;
        let res = res.ok_or_else(windows::core::Error::empty)?;
        let mut ptr = std::ptr::null_mut();
        res.Map(0, None, Some(&mut ptr))?;
        Ok((res, ptr.cast()))
    }
}

/// Drops what was retired at a submission that has finished.
pub(super) fn prune_retired<T>(retired: &mut Vec<(u64, T)>, finished: u64) {
    retired.retain(|(at, _)| *at > finished);
}

impl Painter {
    /// `frequency`: the queue's timestamp ticks a second (0: no GPU timing).
    pub(crate) fn new(device: &ID3D12Device, format: DXGI_FORMAT, frequency: u64) -> windows::core::Result<Painter> {
        let (vs, ps) = (compile(s!("vs"), s!("vs_5_1"))?, compile(s!("ps"), s!("ps_5_1"))?);
        // SAFETY: the blobs' own bytes, alive through the calls; plain object creation.
        unsafe {
            let bytes = |b: &ID3DBlob| std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize());
            let root: ID3D12RootSignature = crate::pipeline::create_root_signature(device, bytes(&vs), "modmenu-frame")?;
            let code = |b: &ID3DBlob| D3D12_SHADER_BYTECODE { pShaderBytecode: b.GetBufferPointer(), BytecodeLength: b.GetBufferSize() };
            let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                VS: code(&vs),
                PS: code(&ps),
                SampleMask: u32::MAX,
                RasterizerState: D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID,
                    CullMode: D3D12_CULL_MODE_NONE,
                    ..Default::default()
                },
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                NumRenderTargets: 1,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                ..Default::default()
            };
            desc.RTVFormats[0] = format;
            desc.BlendState.RenderTarget[0] = D3D12_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D12_BLEND_SRC_ALPHA,
                DestBlend: D3D12_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D12_BLEND_OP_ADD,
                SrcBlendAlpha: D3D12_BLEND_ONE,
                DestBlendAlpha: D3D12_BLEND_ZERO,
                BlendOpAlpha: D3D12_BLEND_OP_ADD,
                // Colour only: the back buffer's alpha is not ours.
                RenderTargetWriteMask: (D3D12_COLOR_WRITE_ENABLE_RED.0 | D3D12_COLOR_WRITE_ENABLE_GREEN.0 | D3D12_COLOR_WRITE_ENABLE_BLUE.0) as u8,
                ..Default::default()
            };
            let pso: ID3D12PipelineState = device.CreateGraphicsPipelineState(&desc)?;
            let views: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 2 * MAX_SLOTS as u32,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })?;
            let target: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: 1,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
                NodeMask: 0,
            })?;
            let stamps = (frequency != 0).then(|| -> windows::core::Result<Stamps> {
                let mut heap: Option<ID3D12QueryHeap> = None;
                device.CreateQueryHeap(&D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: 2 * MAX_SLOTS as u32, NodeMask: 0 }, &mut heap)?;
                let (back, ptr) = mapped_buffer(device, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST, 16 * MAX_SLOTS as u64)?;
                Ok(Stamps { heap: heap.ok_or_else(windows::core::Error::empty)?, back, ptr: ptr.cast(), frequency })
            });
            let stamps = stamps.and_then(Result::ok);
            Ok(Painter {
                device: device.clone(),
                format,
                root,
                pso,
                views,
                view_step: device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize,
                target,
                atlas: None,
                slots: (0..MAX_SLOTS).map(|_| None).collect(),
                stamps,
                retired: Vec::new(),
                newest_flown: 0,
                records: 0,
                atlases: 0,
            })
        }
    }

    /// Resources held: for the test that a switch that is off makes none.
    #[cfg(test)]
    pub(crate) fn resources(&self) -> usize {
        usize::from(self.atlas.is_some()) + self.slots.iter().flatten().count()
    }

    fn make_sheet(&self, format: DXGI_FORMAT, bytes_a_pixel: u32, (width, height): (u32, u32), pixels: &[u8]) -> Result<Sheet, String> {
        let row = (width * bytes_a_pixel) as usize;
        let pitch = (row as u32).next_multiple_of(256);
        let bytes = u64::from(pitch) * u64::from(height);
        let (upload, ptr) = mapped_buffer(&self.device, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_STATE_GENERIC_READ, bytes).map_err(|e| e.to_string())?;
        // SAFETY: a mapped buffer of `bytes`, written row by row within it.
        unsafe {
            for (y, line) in pixels.chunks_exact(row).take(height as usize).enumerate() {
                std::ptr::copy_nonoverlapping(line.as_ptr(), ptr.add(y * pitch as usize), row);
            }
        }
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: u64::from(width),
            Height: height,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        let mut texture: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a texture.
        unsafe {
            self.device
                .CreateCommittedResource(&heap_of(D3D12_HEAP_TYPE_DEFAULT), D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut texture)
                .map_err(|e| e.to_string())?;
        }
        Ok(Sheet { format, texture: texture.ok_or("no atlas texture")?, upload, pitch, size: (width, height) })
    }

    fn make_atlas(&mut self, baked: &Baked) -> Result<(), String> {
        let sheets = [
            self.make_sheet(DXGI_FORMAT_R8_UNORM, 1, (baked.width, baked.height), &baked.pixels)?,
            self.make_sheet(DXGI_FORMAT_R8G8B8A8_UNORM, 4, (baked.art_width, baked.art_height), &baked.art)?,
        ];
        if let Some(old) = self.atlas.take() {
            self.retired.push((self.newest_flown, old));
        }
        tracing::info!(
            scale = f64::from(baked.quarters) / 4.0, faces = %baked.family, coverage = ?(baked.width, baked.height), colour = ?(baked.art_width, baked.art_height),
            made_in_ms = baked.took_ms, "mod menu in the frame: atlas made"
        );
        self.atlas = Some(Atlas { quarters: baked.quarters, sheets, pending: true });
        self.atlases += 1;
        Ok(())
    }

    /// Reads the timestamps of `slot`'s last list into the cost counters.
    fn harvest(&mut self, slot: usize) {
        let (Some(stamps), Some(Some(s))) = (&self.stamps, self.slots.get_mut(slot)) else { return };
        if !std::mem::take(&mut s.timed) {
            return;
        }
        // SAFETY: the readback buffer is mapped; the slot's list has finished (the caller's rule).
        let (a, b) = unsafe { (stamps.ptr.add(2 * slot).read_volatile(), stamps.ptr.add(2 * slot + 1).read_volatile()) };
        if b > a {
            COST[GPU_NS].fetch_add((b - a) * 1_000_000_000 / stamps.frequency.max(1), Ordering::Relaxed);
            COST[GPU_N].fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Records the picture of `quads` (slot generation `generation`: it must
    /// change whenever the quads do) onto `back`,
    /// a buffer of `size` in the PRESENT state, with the atlas `baked` that
    /// the quads were laid out for. `slot`: below [`MAX_SLOTS`], a
    /// list of the caller's that is no longer in the air. `fence`: the newest
    /// submission that has finished, and the newest one of the caller's lists
    /// was sent as (0: none); a retired atlas goes only once the second has
    /// finished.
    pub(crate) fn record(
        &mut self,
        list: &ID3D12GraphicsCommandList,
        slot: usize,
        back: &ID3D12Resource,
        size: (u32, u32),
        baked: &Baked,
        quads: &[Quad],
        generation: u64,
        fence: (u64, u64),
    ) -> Result<(), String> {
        if slot >= MAX_SLOTS {
            return Err("no slot".into());
        }
        self.records += 1;
        // What was retired stays while a list in the air may read it.
        self.newest_flown = fence.1;
        prune_retired(&mut self.retired, fence.0);
        if self.atlas.as_ref().is_none_or(|a| a.quarters != baked.quarters) {
            self.make_atlas(baked)?;
            super::REBUILDS.fetch_add(1, Ordering::Relaxed);
        }
        self.harvest(slot);
        if self.slots[slot].is_none() {
            let (buffer, ptr) = mapped_buffer(&self.device, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_STATE_GENERIC_READ, (MAX_QUADS * std::mem::size_of::<Quad>()) as u64)
                .map_err(|e| e.to_string())?;
            self.slots[slot] = Some(Slot { buffer, ptr, generation: 0, timed: false });
        }
        let quads = &quads[..quads.len().min(MAX_QUADS)];
        let (Some(atlas), Some(slot_ref)) = (self.atlas.as_mut(), self.slots[slot].as_mut()) else { return Err("no atlas".into()) };
        if slot_ref.generation != generation {
            // SAFETY: a mapped buffer of MAX_QUADS quads, not read by any list in the air.
            unsafe { std::ptr::copy_nonoverlapping(quads.as_ptr(), slot_ref.ptr.cast::<Quad>(), quads.len()) };
            slot_ref.generation = generation;
        }
        // SAFETY: an open list of ours; live resources; this slot's descriptor is not read by a list in the air.
        unsafe {
            let gpu = D3D12_GPU_DESCRIPTOR_HANDLE { ptr: self.views.GetGPUDescriptorHandleForHeapStart().ptr + (2 * slot * self.view_step) as u64 };
            for (i, sheet) in atlas.sheets.iter().enumerate() {
                let cpu = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: self.views.GetCPUDescriptorHandleForHeapStart().ptr + (2 * slot + i) * self.view_step };
                let srv = D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: sheet.format,
                    ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() } },
                };
                self.device.CreateShaderResourceView(&sheet.texture, Some(&srv), cpu);
            }
            let rtv = self.target.GetCPUDescriptorHandleForHeapStart();
            self.device.CreateRenderTargetView(back, None, rtv);

            if let Some(stamps) = &self.stamps {
                list.EndQuery(&stamps.heap, D3D12_QUERY_TYPE_TIMESTAMP, 2 * slot as u32);
            }
            if std::mem::take(&mut atlas.pending) {
                for sheet in &atlas.sheets {
                    let from = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::transmute_copy(&sheet.upload),
                        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                            PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                                Offset: 0,
                                Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                                    Format: sheet.format,
                                    Width: sheet.size.0,
                                    Height: sheet.size.1,
                                    Depth: 1,
                                    RowPitch: sheet.pitch,
                                },
                            },
                        },
                    };
                    let to = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::transmute_copy(&sheet.texture),
                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                    };
                    list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
                    list.ResourceBarrier(&[transition(&sheet.texture, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE)]);
                }
            }
            list.ResourceBarrier(&[transition(back, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_RENDER_TARGET)]);
            list.OMSetRenderTargets(1, Some(&rtv), false, None);
            list.RSSetViewports(&[D3D12_VIEWPORT { Width: size.0 as f32, Height: size.1 as f32, MaxDepth: 1.0, ..Default::default() }]);
            list.RSSetScissorRects(&[windows::Win32::Foundation::RECT { left: 0, top: 0, right: size.0 as i32, bottom: size.1 as i32 }]);
            list.SetDescriptorHeaps(&[Some(self.views.clone())]);
            list.SetGraphicsRootSignature(&self.root);
            list.SetPipelineState(&self.pso);
            let screen = [size.0 as f32, size.1 as f32];
            list.SetGraphicsRoot32BitConstants(0, 2, screen.as_ptr().cast(), 0);
            list.SetGraphicsRootShaderResourceView(1, slot_ref.buffer.GetGPUVirtualAddress());
            list.SetGraphicsRootDescriptorTable(2, gpu);
            list.IASetPrimitiveTopology(windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            if !quads.is_empty() {
                list.DrawInstanced(6 * quads.len() as u32, 1, 0, 0);
            }
            list.ResourceBarrier(&[transition(back, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_PRESENT)]);
            if let Some(stamps) = &self.stamps {
                list.EndQuery(&stamps.heap, D3D12_QUERY_TYPE_TIMESTAMP, 2 * slot as u32 + 1);
                list.ResolveQueryData(&stamps.heap, D3D12_QUERY_TYPE_TIMESTAMP, 2 * slot as u32, 2, &stamps.back, 16 * slot as u64);
                slot_ref.timed = true;
            }
        }
        Ok(())
    }
}
