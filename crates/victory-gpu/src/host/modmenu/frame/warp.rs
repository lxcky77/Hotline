//! The test of the drawing on the software adapter (WARP): one page drawn
//! into an offscreen target that stands for the back buffer, a few pixels
//! compared, and the same with the drawing left out as the control that
//! must fail.

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory4};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::core::Interface;

use super::paint::{Painter, heap_of, mapped_buffer};
use super::drawer::MadeCache;
use super::font::Baked;
use super::look::{ACCENT, BACKGROUND, EDGE, Item, Layout, RAIL, Rgba, baked_for, layout, quads};
use super::{View, samples};
use crate::host::transition;

const CLEAR: [f32; 4] = [10.0 / 255.0, 20.0 / 255.0, 31.0 / 255.0, 1.0];

fn warp() -> Option<ID3D12Device> {
    // SAFETY: plain creation of the software adapter's device.
    unsafe {
        let factory: IDXGIFactory4 = CreateDXGIFactory1().ok()?;
        let adapter: IDXGIAdapter = factory.EnumWarpAdapter().ok()?;
        let mut device: Option<ID3D12Device> = None;
        D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device).ok()?;
        device
    }
}

/// What is behind the menu.
#[derive(Clone, Copy)]
pub(crate) enum Scene {
    Flat([f32; 4]),
    /// The mock's busy scene: black and white diagonal stripes.
    Busy,
    /// The mock's dark scene.
    Dark,
}

impl Scene {
    pub(crate) const WHITE: Scene = Scene::Flat([1.0, 1.0, 1.0, 1.0]);
    pub(crate) const BLACK: Scene = Scene::Flat([0.0, 0.0, 0.0, 1.0]);

    fn at(self, x: u32, y: u32, (w, h): (u32, u32)) -> [u8; 3] {
        match self {
            Scene::Flat(c) => [c[0], c[1], c[2]].map(|v| (v * 255.0).round() as u8),
            Scene::Busy => {
                let k = h as f32 / 1080.0;
                let d = ((x as f32 + (h - y) as f32) / std::f32::consts::SQRT_2 / k).rem_euclid(48.0);
                if d < 24.0 { [255; 3] } else { [17; 3] }
            }
            Scene::Dark => {
                let (dx, dy) = (x as f32 / w as f32 - 0.7, y as f32 / h as f32 - 0.8);
                let t = ((dx / 0.99).powi(2) + (dy / 1.13).powi(2)).sqrt() / 0.6;
                let t = t.min(1.0);
                let (a, b) = ([43.0, 51.0, 80.0], [10.0, 12.0, 20.0]);
                [0, 1, 2].map(|i| (a[i] + (b[i] - a[i]) * t) as u8)
            }
        }
    }
}

/// The target's pixels as RGB rows, after the menu was (or was not) drawn.
fn render(device: &ID3D12Device, painter: &mut Painter, size: (u32, u32), l: &Layout, baked: &Baked, draw: bool) -> Vec<[u8; 3]> {
    let generation = 1 + painter.records;
    let q = quads(l, baked);
    draw_on(device, painter.format, size, CLEAR, &mut |list, target| {
        if draw {
            painter.record(list, 0, target, size, baked, &q, generation, (0, 0)).unwrap();
        }
    })
}

/// The pixels after `record` on a target cleared to `clear` (in the PRESENT state).
fn draw_on(
    device: &ID3D12Device,
    format: DXGI_FORMAT,
    size: (u32, u32),
    clear: [f32; 4],
    record: &mut dyn FnMut(&ID3D12GraphicsCommandList, &ID3D12Resource),
) -> Vec<[u8; 3]> {
    draw_timed(device, format, size, clear, record, &mut 0.0)
}

/// The same; `ran`: microseconds from the execution to its fence.
fn draw_timed(
    device: &ID3D12Device,
    format: DXGI_FORMAT,
    size: (u32, u32),
    clear: [f32; 4],
    record: &mut dyn FnMut(&ID3D12GraphicsCommandList, &ID3D12Resource),
    ran: &mut f64,
) -> Vec<[u8; 3]> {
    let (w, h) = size;
    // SAFETY: plain objects of the test's own, all alive until the fence has passed.
    unsafe {
        let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC::default()).unwrap();
        let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
        let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).unwrap();
        let mut target: Option<ID3D12Resource> = None;
        device
            .CreateCommittedResource(
                &heap_of(D3D12_HEAP_TYPE_DEFAULT),
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                    Width: u64::from(w),
                    Height: h,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: format,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                    ..Default::default()
                },
                D3D12_RESOURCE_STATE_PRESENT,
                Some(&D3D12_CLEAR_VALUE { Format: format, Anonymous: D3D12_CLEAR_VALUE_0 { Color: clear } }),
                &mut target,
            )
            .unwrap();
        let target = target.unwrap();
        let pitch = (w * 4).next_multiple_of(256);
        let (readback, ptr) = mapped_buffer(device, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST, u64::from(pitch) * u64::from(h)).unwrap();
        let rtvs: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV, NumDescriptors: 1, ..Default::default() })
            .unwrap();
        let rtv = rtvs.GetCPUDescriptorHandleForHeapStart();
        device.CreateRenderTargetView(&target, None, rtv);
        // The title's picture, here a flat colour; left in the PRESENT state.
        list.ResourceBarrier(&[transition(&target, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_RENDER_TARGET)]);
        list.ClearRenderTargetView(rtv, &clear, None);
        list.ResourceBarrier(&[transition(&target, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_PRESENT)]);
        record(&list, &target);
        list.ResourceBarrier(&[transition(&target, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
        let to = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(&readback),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: 0,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: format, Width: w, Height: h, Depth: 1, RowPitch: pitch },
                },
            },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(&target),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
        list.Close().unwrap();
        let began = std::time::Instant::now();
        queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        let event: HANDLE = CreateEventW(None, false, false, None).unwrap();
        queue.Signal(&fence, 1).unwrap();
        fence.SetEventOnCompletion(1, event).unwrap();
        WaitForSingleObject(event, INFINITE);
        *ran = began.elapsed().as_secs_f64() * 1e6;
        device.GetDeviceRemovedReason().unwrap();
        let bgra = format == DXGI_FORMAT_B8G8R8A8_UNORM;
        (0..h as usize)
            .flat_map(|y| (0..w as usize).map(move |x| (x, y)))
            .map(|(x, y)| {
                let p = std::slice::from_raw_parts(ptr.add(y * pitch as usize + x * 4), 4);
                if bgra { [p[2], p[1], p[0]] } else { [p[0], p[1], p[2]] }
            })
            .collect()
    }
}

fn near(a: [u8; 3], b: [u8; 3]) -> bool {
    a.iter().zip(b).all(|(a, b)| a.abs_diff(b) <= 2)
}

/// The menu alone over a transparent-like scene twice (black, white) gives
/// its colour and opacity at each pixel; blended over `scene` as the card does.
fn over_scene(device: &ID3D12Device, view: &View, size: (u32, u32), scene: Scene) -> Vec<[u8; 3]> {
    let baked = baked_for(size);
    let l = layout(view, &baked, size);
    let shot = |c: f32| {
        let mut painter = Painter::new(device, DXGI_FORMAT_R8G8B8A8_UNORM, 0).unwrap();
        let q = quads(&l, &baked);
        draw_on(device, painter.format, size, [c, c, c, 1.0], &mut |list, target| {
            painter.record(list, 0, target, size, &baked, &q, 1, (0, 0)).unwrap();
        })
    };
    let (black, white) = (shot(0.0), shot(1.0));
    let mut out = Vec::with_capacity(black.len());
    for (i, (b, w)) in black.iter().zip(&white).enumerate() {
        let behind = scene.at(i as u32 % size.0, i as u32 / size.0, size);
        out.push([0, 1, 2].map(|k| {
            let through = (f32::from(w[k]) - f32::from(b[k])) / 255.0;
            (f32::from(b[k]) + through * f32::from(behind[k]) + 0.5) as u8
        }));
    }
    out
}

/// A colour of the picture over the title's flat colour, as the blend gives it.
fn over(c: Rgba, below: [u8; 3]) -> [u8; 3] {
    let a = f32::from(c.3) / 255.0;
    let mix = |t: u8, b: u8| (f32::from(t) * a + f32::from(b) * (1.0 - a)).round() as u8;
    [mix(c.0, below[0]), mix(c.1, below[1]), mix(c.2, below[2])]
}

const SCENE: [u8; 3] = [10, 20, 31];

/// The checks, each by name when it fails.
fn failures(pixels: &[[u8; 3]], size: (u32, u32), l: &Layout) -> Vec<&'static str> {
    let at = |x: i32, y: i32| pixels[(y as u32 * size.0 + x as u32) as usize];
    let mut failed = Vec::new();
    let mut check = |name, ok: bool| {
        if !ok {
            failed.push(name);
        }
    };
    let rect = |color: Rgba| {
        l.items.iter().find_map(|i| match i {
            Item::Rect { r, color: c } if *c == color && r[2] - r[0] > 100 => Some(*r),
            _ => None,
        })
    };
    check("outside the panel", near(at(1, 1), SCENE) && near(at(size.0 as i32 - 2, size.1 as i32 - 2), SCENE));
    // The panel's colour over the scene, and the rail's over that: neither is opaque.
    let [_, _, right, _] = rect(BACKGROUND).unwrap();
    let panel = over(BACKGROUND, SCENE);
    let q = l.quarters as i32;
    let (bx, by) = (right - 3 * q, l.panel[1] + (2 + 52 + 32 + 20) * q / 4 - 4 * q);
    check("panel", near(at(bx, by), panel) && panel != [BACKGROUND.0, BACKGROUND.1, BACKGROUND.2]);
    let rail = rect(RAIL).unwrap();
    check("rail over the panel", near(at(rail[2] - 4, rail[1] + 2 * q), over(RAIL, panel)));
    let row = l.items.iter().find_map(|i| if let Item::Rect { r, color } = i { (*color == ACCENT && r[2] - r[0] > 100 * q / 4).then_some(*r) } else { None }).unwrap();
    check("focused row", near(at(row[2] - 2, row[3] - 2), [ACCENT.0, ACCENT.1, ACCENT.2]));
    check("edge", near(at(l.panel[0], (l.panel[1] + l.panel[3]) / 2), [EDGE.0, EDGE.1, EDGE.2]));
    // The header's strip: Hotline's midnight violet sky above, neon sunset glow low down.
    let art = l.items.iter().find_map(|i| if let Item::Art { spot, x, y } = i { (spot.w > 100).then_some((*spot, *x, *y)) } else { None }).unwrap();
    let sky = |down: u32| at(art.1 + art.0.w as i32 * 2 / 3, art.2 + (art.0.h * down / 100) as i32);
    check("horizon strip", sky(5)[2] > sky(5)[0] && sky(79)[0] > sky(79)[2]);
    // The one name: bright pixels, many, and more than one brightness (its edges are smooth).
    let (tx, base, w) = l
        .items
        .iter()
        .find_map(|i| match i {
            Item::Text { x, baseline, text, room, .. } if text == "HOTLINE" => Some((*x as i32, *baseline, (room[1] - *x as i32).min(100 * q / 4))),
            _ => None,
        })
        .unwrap();
    let mut seen = std::collections::BTreeSet::new();
    let mut lit = 0;
    for y in base - 3 * q..base {
        for x in tx..tx + w {
            let v = at(x, y)[0];
            lit += u32::from(v >= 0xC0);
            seen.insert(v / 16);
        }
    }
    check("the name", lit >= 60 && seen.len() >= 6);
    failed
}

const ALL_FAIL: [&str; 7] = ["panel", "rail over the panel", "focused row", "edge", "horizon strip", "the name", ""];

#[test]
fn a_page_is_drawn_into_an_offscreen_target_and_not_without_the_draw() {
    let Some(device) = warp() else {
        eprintln!("skipping the WARP render test: no software adapter");
        return;
    };
    let size = (1280, 720);
    let baked = baked_for(size);
    let l = layout(&samples::view(samples::graphics()), &baked, size);
    let mut painter = Painter::new(&device, DXGI_FORMAT_R8G8B8A8_UNORM, 0).unwrap();
    assert_eq!(painter.resources(), 0, "nothing is made before the first draw");
    let drawn = render(&device, &mut painter, size, &l, &baked, true);
    assert_eq!(failures(&drawn, size, &l), Vec::<&str>::new());
    // Inside the panel only: nothing past it.
    let [x0, y0, x1, y1] = l.panel;
    for (i, p) in drawn.iter().enumerate() {
        let (x, y) = ((i as u32 % size.0) as i32, (i as u32 / size.0) as i32);
        let inside = x >= x0 && x < x1 && y >= y0 && y < y1;
        assert!(inside || near(*p, SCENE), "({x}, {y}) {p:?} outside the panel");
    }
    // The control that must fail: the draw left out, no pixel changed, and every check on the panel fails.
    let mut idle = Painter::new(&device, DXGI_FORMAT_R8G8B8A8_UNORM, 0).unwrap();
    let none = render(&device, &mut idle, size, &l, &baked, false);
    assert!(none.iter().all(|p| near(*p, SCENE)));
    assert_eq!(failures(&none, size, &l), ALL_FAIL[..6].to_vec());
    assert_eq!(idle.resources(), 0, "a painter that is not asked to draw holds nothing");
}

#[test]
fn a_new_size_and_a_new_format_make_new_resources_and_still_draw() {
    let Some(device) = warp() else { return };
    let mut painter = Painter::new(&device, DXGI_FORMAT_R8G8B8A8_UNORM, 0).unwrap();
    let mut seen = Vec::new();
    for size in [(1280, 720), (3840, 2160), (1280, 720)] {
        let baked = baked_for(size);
        let l = layout(&samples::view(samples::graphics()), &baked, size);
        let pixels = render(&device, &mut painter, size, &l, &baked, true);
        assert_eq!(failures(&pixels, size, &l), Vec::<&str>::new(), "{size:?}");
        seen.push((l.quarters, painter.atlases));
    }
    assert_eq!(seen, [(4, 1), (8, 2), (4, 3)], "an atlas for each change of scale");
    // Another swap chain format: red and blue in their places.
    let mut bgra = Painter::new(&device, DXGI_FORMAT_B8G8R8A8_UNORM, 0).unwrap();
    let size = (1280, 720);
    let baked = baked_for(size);
    let l = layout(&samples::view(samples::graphics()), &baked, size);
    let pixels = render(&device, &mut bgra, size, &l, &baked, true);
    assert_eq!(failures(&pixels, size, &l), Vec::<&str>::new());
}

/// The wiring, not only the counter: one view, one generation, one slot, a new
/// size: the slot's quads are the new size's. With the slot keyed by the
/// view's generation (the old way, the control) the old quads stay.
#[test]
fn a_slot_is_rewritten_for_a_new_size_of_the_same_view() {
    let Some(device) = warp() else { return };
    let view = samples::view(samples::graphics());
    // (Both of the scale 1: the atlas stays, only the panel's place moves.)
    let (a, b) = ((1280, 720), (1920, 1080));
    let baked = baked_for(a);
    assert_eq!(baked.quarters, baked_for(b).quarters);
    let generation = 7;
    let draw = |painter: &mut Painter, made: Option<&mut MadeCache>, size: (u32, u32)| {
        let format = painter.format;
        let mut made = made;
        draw_on(&device, format, size, CLEAR, &mut |list, target| match made.as_deref_mut() {
            Some(m) => m.record(painter, list, 0, target, size, (generation, &view), &baked, (0, 0)).unwrap(),
            None => {
                let q = quads(&layout(&view, &baked, size), &baked);
                painter.record(list, 0, target, size, &baked, &q, generation, (0, 0)).unwrap();
            }
        })
    };
    let new = || Painter::new(&device, DXGI_FORMAT_R8G8B8A8_UNORM, 0).unwrap();
    let want = draw(&mut new(), None, b);
    let (mut painter, mut made) = (new(), MadeCache::new());
    draw(&mut painter, Some(&mut made), a);
    assert!(draw(&mut painter, Some(&mut made), b) == want, "the old size's quads were drawn");
    let mut old = new();
    draw(&mut old, None, a);
    assert!(draw(&mut old, None, b) != want, "the control: keyed by the view's generation");
}

/// What a frame costs on the software adapter, and on this thread: the panel,
/// the plates. Said; the plates must not cost more than the panel.
#[test]
fn the_cost_of_a_frame() {
    let Some(device) = warp() else { return };
    let size = (1920, 1080);
    let baked = baked_for(size);
    let mut seen = Vec::new();
    for (name, view) in [
        ("nothing", None),
        ("panel", Some(samples::view(samples::performance()))),
        ("full plate", Some(samples::plate(samples::hud(true)))),
        ("minimal plate", Some(samples::plate(samples::hud(false)))),
    ] {
        let mut painter = Painter::new(&device, DXGI_FORMAT_R8G8B8A8_UNORM, 0).unwrap();
        let q = view.as_ref().map(|v| quads(&layout(v, &baked, size), &baked)).unwrap_or_default();
        let (mut cpu, mut card) = (Vec::new(), Vec::new());
        for _ in 0..24 {
            let mut us = 0.0;
            let mut run = 0.0;
            draw_timed(&device, painter.format, size, CLEAR, &mut |list, target| {
                if view.is_some() {
                    let began = std::time::Instant::now();
                    painter.record(list, 0, target, size, &baked, &q, 1, (0, 0)).unwrap();
                    us = began.elapsed().as_secs_f64() * 1e6;
                }
            }, &mut run);
            cpu.push(us);
            card.push(run);
        }
        // (The first frame makes the atlas; the median of the rest.)
        let median = |v: &mut Vec<f64>| {
            v.remove(0);
            v.sort_by(f64::total_cmp);
            v[v.len() / 2]
        };
        seen.push((name, median(&mut cpu), median(&mut card), q.len()));
    }
    let empty = seen[0].2;
    for (name, cpu, card, n) in &seen {
        eprintln!("{name}: {n} quads, {cpu:.0} us to record, {:.0} us run on WARP (over an empty frame's {empty:.0})", (card - empty).max(0.0));
    }
    assert!(seen[2].3 < seen[1].3 && seen[3].3 < seen[2].3);
}

/// With `VICTORY_FRAME_PNG_DIR` set, pictures of the mock's own pages as the painter draws them.
#[test]
fn the_mocks_pages_as_pictures() {
    let Some(dir) = std::env::var_os("VICTORY_FRAME_PNG_DIR").map(std::path::PathBuf::from) else { return };
    let (bright, black) = (Scene::WHITE, Scene::BLACK);
    let jobs: Vec<(&str, View, (u32, u32), Scene)> = vec![
        ("graphics", samples::view(samples::graphics()), (1920, 1080), Scene::Dark),
        ("graphics-on-white", samples::view(samples::graphics()), (1920, 1080), bright),
        ("graphics-on-black", samples::view(samples::graphics()), (1920, 1080), black),
        ("performance", samples::view(samples::performance()), (1920, 1080), bright),
        ("presets", samples::view(samples::presets()), (1920, 1080), Scene::Dark),
        ("favourites", samples::view(samples::favourites()), (1920, 1080), Scene::Dark),
        ("search-busy", samples::view(samples::search()), (1920, 1080), Scene::Busy),
        ("search-typing-2160p", samples::view(samples::search()), (3840, 2160), Scene::Busy),
        ("dev-pad", samples::view(samples::dev()), (1920, 1080), Scene::Flat([0.49, 0.51, 0.54, 1.0])),
        ("graphics-720p", samples::view(samples::graphics()), (1280, 720), Scene::Busy),
        ("graphics-1440p", samples::view(samples::graphics()), (2560, 1440), Scene::Dark),
        ("graphics-3440x1440", samples::view(samples::graphics()), (3440, 1440), Scene::Dark),
        ("presets-2160p", samples::view(samples::presets()), (3840, 2160), Scene::Dark),
        ("hud-minimal", samples::plate(samples::hud(false)), (1920, 1080), Scene::Busy),
        ("hud-full", samples::plate(samples::hud(true)), (1920, 1080), Scene::Busy),
        ("hud-full-on-white", samples::plate(samples::hud(true)), (1920, 1080), bright),
        ("hud-full-on-black", samples::plate(samples::hud(true)), (1920, 1080), black),
        ("hud-full-720p", samples::plate(samples::hud(true)), (1280, 720), Scene::Dark),
        ("hud-full-2160p", samples::plate(samples::hud(true)), (3840, 2160), Scene::Dark),
    ];
    for (name, view, size, scene) in jobs {
        save(&dir, &format!("4-{name}"), &view, size, scene);
    }
}

/// Writes the picture of `view` over `scene` as `name`.png (no software adapter: nothing).
pub(crate) fn save(dir: &std::path::Path, name: &str, view: &View, size: (u32, u32), scene: Scene) {
    let Some(device) = warp() else { return };
    std::fs::create_dir_all(dir).unwrap();
    let px = over_scene(&device, view, size, scene);
    let rgba: Vec<u8> = px.iter().flat_map(|p| [p[0], p[1], p[2], 255]).collect();
    std::fs::write(dir.join(format!("{name}.png")), super::pngout::rgba(size.0, size.1, &rgba)).unwrap();
}
