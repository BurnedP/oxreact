// SPDX-License-Identifier: MIT
//! The developer overlays rendered on the GPU. Set OXREACT_GPU_TESTS=1 to run
//! them; they need an adapter. Flat fills are checked exactly or within a
//! small blend tolerance; nothing here depends on antialiasing.

use std::sync::Arc;

use oxreact_gpu::StaticRenderer;
use oxreact_paint::{
    CommittedFrame, DebugView, LayerKind, SelectionPaint, build_frame,
    build_window_frame_with_overlays,
};
use oxreact_types::{
    NodeId, Rect, Size,
    fragment::{
        ArtValues, AtomId, DisplayKind, Edges, Fragment, FragmentContent, FragmentId, FragmentKind,
        FragmentTree, Links, MirrorRead, NodeKind, NodeRead, PaintColor, PaintValues,
    },
    journal::ElementState,
    render::{
        Bitmap, BitmapFormat, DebugOverlays, FrameFocus, FrameId, GlyphKey, ImageKey,
        ResourceMessage, ResourceSeq, ResourceUpdate, Viewport,
    },
};

const ROOT: FragmentId = FragmentId(1);
const BOX: FragmentId = FragmentId(2);
const DOCUMENT: NodeId = NodeId::from_raw(0x1_000001);
const ELEMENT: NodeId = NodeId::from_raw(0x2_000002);
const WHITE: [u8; 4] = [255; 4];

fn gpu() -> Option<StaticRenderer> {
    if std::env::var("OXREACT_GPU_TESTS").as_deref() != Ok("1") {
        return None;
    }
    let gpu = pollster::block_on(StaticRenderer::headless()).unwrap();
    eprintln!("static renderer adapter: {}", gpu.adapter_name());
    Some(gpu)
}

/// document > box, with the pointer over the box.
struct Mirror;

impl MirrorRead for Mirror {
    fn document(&self) -> NodeId {
        DOCUMENT
    }
    fn node(&self, id: NodeId) -> Option<NodeRead<'_>> {
        let (kind, links, state) = if id == DOCUMENT {
            (
                NodeKind::Document,
                Links {
                    first: Some(ELEMENT),
                    ..Links::default()
                },
                ElementState::default(),
            )
        } else if id == ELEMENT {
            (
                NodeKind::Element,
                Links {
                    parent: Some(DOCUMENT),
                    ..Links::default()
                },
                ElementState::HOVER,
            )
        } else {
            return None;
        };
        Some(NodeRead {
            kind,
            links,
            name: None,
            attrs: Vec::new(),
            text: None,
            state,
            own: Default::default(),
            descendants: Default::default(),
            listeners: Default::default(),
        })
    }
    fn atom(&self, _: AtomId) -> Option<&[u16]> {
        None
    }
}

fn fragment(id: FragmentId, rect: Rect, background: Option<PaintColor>) -> Fragment {
    let mut style = PaintValues::default();
    style.stacking.display = DisplayKind::Block;
    if let Some(background_color) = background {
        style.art = ArtValues {
            background_color,
            ..Default::default()
        };
    }
    Fragment {
        id,
        owner: if id == ROOT { DOCUMENT } else { ELEMENT },
        kind: if id == ROOT {
            FragmentKind::Viewport
        } else {
            FragmentKind::Box
        },
        parent: (id != ROOT).then_some(ROOT),
        containing_block: (id != ROOT).then_some(ROOT),
        children: if id == ROOT {
            Box::new([BOX])
        } else {
            Box::new([])
        },
        border_box: rect,
        padding: if id == ROOT {
            Edges::default()
        } else {
            Edges {
                top: 6.0,
                right: 6.0,
                bottom: 6.0,
                left: 6.0,
            }
        },
        border: if id == ROOT {
            Edges::default()
        } else {
            Edges {
                top: 4.0,
                right: 4.0,
                bottom: 4.0,
                left: 4.0,
            }
        },
        margin: if id == ROOT {
            Edges::default()
        } else {
            Edges {
                top: 10.0,
                right: 10.0,
                bottom: 10.0,
                left: 10.0,
            }
        },
        first_baseline: None,
        last_baseline: None,
        scrollable_overflow: rect,
        scroll: None,
        sticky: None,
        content: FragmentContent::None,
        style: Arc::new(style),
    }
}

/// A white window of `device` pixels at scale 1 with a red box at (40, 30)
/// of 60 by 40: a 4 px border, 6 px padding and a 10 px margin.
struct Scene {
    tree: FragmentTree,
    viewport: Viewport,
}

impl Scene {
    fn new(device: [u32; 2]) -> Self {
        let css = Size {
            width: device[0] as f32,
            height: device[1] as f32,
        };
        let root = fragment(
            ROOT,
            Rect::new(0.0, 0.0, css.width, css.height),
            Some(PaintColor::srgb(1.0, 1.0, 1.0, 1.0)),
        );
        let red = fragment(
            BOX,
            Rect::new(40.0, 30.0, 60.0, 40.0),
            Some(PaintColor::srgb(1.0, 0.0, 0.0, 1.0)),
        );
        Self {
            tree: FragmentTree {
                root: ROOT,
                caret: None,
                ime_area: None,
                nodes: [(ROOT, root), (BOX, red)].into(),
                generation: 0,
            },
            viewport: Viewport {
                css,
                device,
                scale: 1.0,
                epoch: 1,
            },
        }
    }

    fn frame(&self, overlays: DebugOverlays, debug: Option<DebugView>) -> CommittedFrame {
        let focus = FrameFocus {
            active_document: oxreact_types::DocumentId::ROOT,
            window_active: true,
        };
        let frame = if overlays.is_empty() {
            build_frame(&self.tree, &Mirror, ResourceSeq(0), 1.0).unwrap()
        } else {
            build_window_frame_with_overlays(
                oxreact_types::DocumentId::ROOT,
                &self.tree,
                &Mirror,
                ResourceSeq(0),
                1.0,
                Default::default(),
                SelectionPaint {
                    focus,
                    caret_visible: true,
                },
                overlays,
            )
            .unwrap()
        };
        CommittedFrame {
            id: FrameId(1),
            viewport: self.viewport,
            frame,
            publication: None,
            drag_overlay: None,
            // The compositor latches a view with the mask on every frame, and the
            // page's layout items are drawn only while that view has them on.
            debug: debug
                .or_else(|| (!overlays.is_empty()).then(|| view(overlays)))
                .map(Arc::new),
        }
    }
}

struct Pixels {
    width: usize,
    data: Vec<u8>,
}

impl Pixels {
    fn at(&self, x: usize, y: usize) -> [u8; 4] {
        let at = (x + y * self.width) * 4;
        self.data[at..at + 4].try_into().unwrap()
    }

    fn near(&self, x: usize, y: usize, pixel: [u8; 4], delta: u8) {
        let actual = self.at(x, y);
        assert!(
            actual
                .into_iter()
                .zip(pixel)
                .all(|(a, b)| a.abs_diff(b) <= delta),
            "({x}, {y}) expected {pixel:?} within {delta}, got {actual:?}"
        );
    }
}

fn render(gpu: &mut StaticRenderer, scene: &Scene, frame: &CommittedFrame) -> Pixels {
    Pixels {
        width: scene.viewport.device[0] as usize,
        data: gpu.render_rgba(frame).unwrap(),
    }
}

fn render_cached(gpu: &mut StaticRenderer, scene: &Scene, frame: &CommittedFrame) -> Pixels {
    Pixels {
        width: scene.viewport.device[0] as usize,
        data: gpu.render_cached_rgba(frame).unwrap(),
    }
}

fn view(mask: DebugOverlays) -> DebugView {
    DebugView {
        mask,
        ..DebugView::default()
    }
}

#[test]
fn layout_draws_the_box_model_in_chromes_colours_and_off_is_byte_identical() {
    let Some(mut gpu) = gpu() else { return };
    let scene = Scene::new([200, 120]);
    let plain = render(&mut gpu, &scene, &scene.frame(DebugOverlays::NONE, None));
    plain.near(35, 50, WHITE, 0);
    plain.near(42, 50, [255, 0, 0, 255], 0);

    let on = render(&mut gpu, &scene, &scene.frame(DebugOverlays::LAYOUT, None));
    // Margin 30..40 over the white page: orange. Border 40..44, padding
    // 44..50 and content 50.. over the red box: yellow, green and blue tints
    // of the red. Which tint matters; each ring is its own colour.
    let margin = on.at(35, 50);
    let border = on.at(42, 50);
    let padding = on.at(47, 50);
    let content = on.at(70, 50);
    assert!(
        margin[0] > 240 && margin[1] > 160 && margin[1] < 230 && margin[2] < 200,
        "margin {margin:?}"
    );
    assert!(
        border[0] > 240 && border[1] > 100 && border[2] > 60,
        "border {border:?}"
    );
    assert!(
        padding[1] > border[1] - 60 && padding[0] < border[0],
        "padding {padding:?}"
    );
    assert!(
        content[2] > padding[2] && content[0] < 200,
        "content {content:?}"
    );
    let all = [margin, border, padding, content];
    for (index, pixel) in all.iter().enumerate() {
        assert!(
            all[..index].iter().all(|other| other != pixel),
            "rings are distinct: {all:?}"
        );
    }
    // Outside the margin box nothing changed.
    for (x, y) in [(5, 5), (150, 100), (28, 50), (112, 50), (70, 82)] {
        on.near(x, y, plain.at(x, y), 0);
    }
    // Inside the content box (50..90, 40..60) is the blue tint, at both ends.
    assert_eq!(on.at(52, 42), on.at(88, 58));

    // Off again is byte-identical to the render that never had overlays.
    let off = render(&mut gpu, &scene, &scene.frame(DebugOverlays::NONE, None));
    assert_eq!(off.data, plain.data);
}

#[test]
fn layout_all_outlines_with_one_pixel() {
    let Some(mut gpu) = gpu() else { return };
    let scene = Scene::new([200, 120]);
    let plain = render(&mut gpu, &scene, &scene.frame(DebugOverlays::NONE, None));
    let on = render(
        &mut gpu,
        &scene,
        &scene.frame(DebugOverlays::LAYOUT_ALL, None),
    );
    // The box's border-box edge changes, one pixel inside it does not.
    assert_ne!(on.at(40, 50), plain.at(40, 50));
    assert_ne!(on.at(60, 30), plain.at(60, 30));
    assert_eq!(on.at(42, 50), plain.at(42, 50));
    assert_eq!(on.at(60, 40), plain.at(60, 40));
}

#[test]
fn paint_flash_tints_its_rect_by_its_alpha() {
    let Some(mut gpu) = gpu() else { return };
    let scene = Scene::new([200, 120]);
    let mut flash = view(DebugOverlays::PAINT_FLASH);
    flash.flashes = Box::new([(Rect::new(120.0, 10.0, 50.0, 50.0), 0.5)]);
    let on = render(
        &mut gpu,
        &scene,
        &scene.frame(DebugOverlays::NONE, Some(flash)),
    );
    let inside = on.at(140, 30);
    // Red at half opacity over white.
    assert!(
        inside[0] > 245 && (110..150).contains(&inside[1]) && (110..150).contains(&inside[2]),
        "{inside:?}"
    );
    on.near(110, 30, WHITE, 0);
    on.near(175, 30, WHITE, 0);
    // Fully faded is nothing.
    let mut faded = view(DebugOverlays::PAINT_FLASH);
    faded.flashes = Box::new([(Rect::new(120.0, 10.0, 50.0, 50.0), 0.0)]);
    let gone = render(
        &mut gpu,
        &scene,
        &scene.frame(DebugOverlays::NONE, Some(faded)),
    );
    gone.near(140, 30, WHITE, 0);
}

#[test]
fn layers_outline_scroll_frames_and_effect_groups_in_two_colours() {
    let Some(mut gpu) = gpu() else { return };
    let scene = Scene::new([200, 120]);
    let mut layers = view(DebugOverlays::LAYERS);
    layers.layers = Box::new([
        (Rect::new(10.0, 80.0, 60.0, 30.0), LayerKind::Scroll),
        (Rect::new(100.0, 80.0, 60.0, 30.0), LayerKind::Effect),
    ]);
    let on = render(
        &mut gpu,
        &scene,
        &scene.frame(DebugOverlays::NONE, Some(layers)),
    );
    let scroll = on.at(10, 95);
    let effect = on.at(100, 95);
    assert!(scroll[2] > scroll[0] + 40, "blue-ish {scroll:?}");
    assert!(
        effect[0] > effect[1] + 40 && effect[2] > effect[1] + 40,
        "purple-ish {effect:?}"
    );
    // A 2px ring: the interior is untouched.
    on.near(40, 95, WHITE, 0);
    on.near(130, 95, WHITE, 0);
}

#[test]
fn tiles_draw_the_grid_and_mark_only_what_was_rerastered() {
    let Some(mut gpu) = gpu() else { return };
    let scene = Scene::new([1100, 600]);
    let frame = scene.frame(DebugOverlays::NONE, Some(view(DebugOverlays::TILES)));
    // First frame: every tile is rastered, so each is tinted red, and the
    // lines between tiles are grey.
    let first = render_cached(&mut gpu, &scene, &frame);
    let tinted = first.at(300, 300);
    assert!(
        tinted[0] > 240 && tinted[1] < 250 && tinted[1] > 150,
        "re-rastered tile is tinted: {tinted:?}"
    );
    assert_ne!(
        first.at(512, 300),
        first.at(300, 300),
        "the line is drawn over the tint"
    );
    // The same frame again keeps every tile: no tint, the grid stays.
    let second = render_cached(&mut gpu, &scene, &frame);
    assert_eq!(gpu.tile_stats().rasterized, 0);
    second.near(300, 300, WHITE, 0);
    let line = second.at(512, 300);
    assert!(
        line[0].abs_diff(line[1]) < 12 && line[0] < 200,
        "grid line is grey: {line:?}"
    );
    assert_eq!(second.at(1024, 300), line, "the vertical lines match");
    assert_eq!(second.at(300, 512), line, "and so does the horizontal one");
    second.near(511, 300, WHITE, 0);
    second.near(513, 300, WHITE, 0);

    // The retained scene is free of overlay pixels: with overlays off the
    // cached render is the plain scene, byte for byte.
    let plain_frame = scene.frame(DebugOverlays::NONE, None);
    let off = render_cached(&mut gpu, &scene, &plain_frame);
    let reference = render(&mut gpu, &scene, &plain_frame);
    assert_eq!(off.data, reference.data);
}

/// A white window with `count` opaque boxes stacked on the same corner, each
/// 20 px smaller than the last, so the pixel at (10 + 10 * k, 10 + 10 * k)
/// is covered by exactly k + 1 boxes.
fn stacked(count: u64) -> Scene {
    let mut scene = Scene::new([200, 120]);
    let mut children = Vec::new();
    for index in 0..count {
        let id = FragmentId(10 + index);
        let inset = 20.0 * index as f32;
        let mut boxed = fragment(
            id,
            Rect::new(
                5.0 + inset / 2.0,
                5.0 + inset / 2.0,
                100.0 - inset,
                100.0 - inset,
            ),
            Some(PaintColor::srgb(0.0, 0.0, 0.0, 1.0)),
        );
        boxed.children = Box::new([]);
        children.push(id);
        scene.tree.nodes.insert(id, boxed);
    }
    scene.tree.nodes.remove(&BOX);
    scene.tree.nodes.get_mut(&ROOT).unwrap().children = children.into_boxed_slice();
    scene
}

#[test]
fn overdraw_colours_pixels_by_how_many_draws_touch_them() {
    let Some(mut gpu) = gpu() else { return };
    let scene = stacked(5);
    let plain = render(&mut gpu, &scene, &scene.frame(DebugOverlays::NONE, None));
    let on = render(
        &mut gpu,
        &scene,
        &scene.frame(DebugOverlays::NONE, Some(view(DebugOverlays::OVERDRAW))),
    );
    // Box k covers (5 + 10k ..= 105 - 10k). The pixels below sit inside k + 1
    // boxes (ring k is covered by boxes 0..=k), and the white page is drawn
    // too, so the draw counts are one more than the box counts.
    for (x, expected) in [
        (150, None),          // page only: one draw
        (8, Some("blue")),    // box 0 + page
        (18, Some("green")),  // boxes 0, 1
        (28, Some("yellow")), // boxes 0..=2
        (38, Some("red")),    // boxes 0..=3
        (48, Some("red")),    // boxes 0..=4: five or more stays red
    ] {
        let before = plain.at(x, 60);
        let after = on.at(x, 60);
        match expected {
            None => assert_eq!(after, before, "x = {x}: a single draw is not tinted"),
            Some(name) => {
                assert_ne!(after, before, "x = {x} should be tinted {name}");
                let [r, g, b, _] = after;
                let ok = match name {
                    "blue" => b > r && b > g,
                    "green" => g > r && g > b,
                    "yellow" => r > b && g > b && r.abs_diff(g) < 80,
                    _ => r > g && r > b,
                };
                assert!(ok, "x = {x} expected {name}, got {after:?}");
            }
        }
    }
    // Turning it off again leaves exactly the plain render.
    let off = render(&mut gpu, &scene, &scene.frame(DebugOverlays::NONE, None));
    assert_eq!(off.data, plain.data);
}

#[test]
fn atlas_shows_each_page_with_an_occupancy_bar_only_while_it_is_on() {
    let Some(mut gpu) = gpu() else { return };
    let scene = Scene::new([400, 300]);
    let plain = render(&mut gpu, &scene, &scene.frame(DebugOverlays::NONE, None));
    let atlas = || scene.frame(DebugOverlays::NONE, Some(view(DebugOverlays::ATLAS)));

    // No page exists yet, so there is nothing to show.
    assert_eq!(render(&mut gpu, &scene, &atlas()).data, plain.data);

    // A colour image and a glyph land on one atlas page each.
    let image = Bitmap {
        size: [2, 2],
        stride: 8,
        format: BitmapFormat::Rgba8SrgbPremultiplied,
        pixels: [255, 0, 0, 255].repeat(4).into(),
    };
    let glyph = Bitmap {
        size: [2, 2],
        stride: 2,
        format: BitmapFormat::R8Coverage,
        pixels: [255; 4].into(),
    };
    gpu.apply_resources([
        ResourceMessage {
            document: oxreact_types::DocumentId::ROOT,
            boundary: true,
            seq: ResourceSeq(1),
            update: ResourceUpdate::PutImage {
                key: ImageKey(1),
                bitmap: image,
            },
        },
        ResourceMessage {
            document: oxreact_types::DocumentId::ROOT,
            boundary: true,
            seq: ResourceSeq(2),
            update: ResourceUpdate::PutGlyph {
                key: GlyphKey {
                    font: oxreact_types::render::FontInstanceId(1),
                    glyph_id: 1,
                    phase: [0, 0],
                    scale: 1,
                },
                bitmap: glyph,
                bearing: [0, 0],
            },
        },
    ])
    .unwrap();
    let plain = render(&mut gpu, &scene, &scene.frame(DebugOverlays::NONE, None));
    let on = render(&mut gpu, &scene, &atlas());
    // Two 128 px thumbnails along the bottom right, 8 px from the edge and
    // from each other, each with a 6 px bar under it.
    for left in [264, 128] {
        let inside = on.at(left + 64, 154 + 64);
        assert_ne!(inside, WHITE, "the page at x = {left} is drawn");
        let bar = on.at(left + 100, 288);
        assert!(
            bar[0] < 60 && bar[1] < 60,
            "the bar's empty track is dark: {bar:?}"
        );
    }
    // Everything else is the plain scene.
    for (x, y) in [(5, 5), (200, 100), (100, 220), (399, 10), (260, 220)] {
        assert_eq!(on.at(x, y), plain.at(x, y), "({x}, {y})");
    }
    // The tiny images fill a sliver of their pages: the bar shows green at the
    // start of the track only if at least a pixel of it is used, otherwise it
    // stays dark. Either way it is never the full-page red.
    let used = on.at(264, 288);
    assert!(used[0] < 120, "{used:?}");
    // Off again: byte-identical to the render before the overlay.
    let off = render(&mut gpu, &scene, &scene.frame(DebugOverlays::NONE, None));
    assert_eq!(off.data, plain.data);
}
