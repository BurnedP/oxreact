// SPDX-License-Identifier: MIT
//! Which canvas pixels a stream reads while it replays, rather than in its
//! last raster.

use oxreact_types::NodeId;

use crate::{Context, Error, Source, wire::Command};

/// Whether replaying `stream` on canvas `id` from `context` rasters pixels
/// of a canvas before its last raster: a `drawImage` of the canvas onto
/// itself, or of any canvas under a filter (the filter runs on an isolated
/// raster of the draw). Every other canvas a stream samples is read only by
/// the last raster ([`crate::Renderer::finish`]), so it may still be pending
/// while the stream replays, as long as it is finished first.
pub fn reads_canvas_pixels(context: &Context, id: NodeId, stream: &[u8]) -> Result<bool, Error> {
    let mut filtered = !context.state.filters.is_empty();
    let mut stack: Vec<bool> = context
        .stack
        .iter()
        .map(|state| !state.filters.is_empty())
        .collect();
    for command in crate::wire::decode(stream)? {
        match command {
            Command::Save => stack.push(filtered),
            Command::Restore => {
                if let Some(previous) = stack.pop() {
                    filtered = previous;
                }
            }
            Command::Filters(filters) => filtered = !filters.is_empty(),
            Command::Image(Source::Canvas(source), ..) if source == id || filtered => {
                return Ok(true);
            }
            _ => {}
        }
    }
    Ok(false)
}

/// An upper bound of the image pixels replaying `stream` on a canvas of
/// `size` adds to its scene: each `drawImage` source at `source_size`
/// (repeats counted), each glyph run as a full-canvas coloured mask, each
/// `putImageData` at its size. Undecodable streams count as zero; their
/// submit fails anyway.
pub fn stream_image_pixels(
    stream: &[u8],
    size: [u32; 2],
    source_size: impl Fn(Source) -> Option<[u32; 2]>,
) -> u64 {
    let area = |[width, height]: [u32; 2]| u64::from(width) * u64::from(height);
    let Ok(commands) = crate::wire::decode(stream) else {
        return 0;
    };
    commands
        .iter()
        .map(|command| match command {
            Command::Image(source, ..) => source_size(*source).map_or(0, area),
            Command::Text(..) => area(size),
            Command::Pixels(_, pixels, _) => area(*pixels),
            _ => 0,
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use oxreact_types::fragment::Filter;

    use super::*;

    /// A JCV1 stream of `(opcode, payload)` records.
    fn stream(records: &[(u8, Vec<u8>)]) -> Vec<u8> {
        let mut body = Vec::new();
        for (opcode, payload) in records {
            body.extend([*opcode, 0, 0, 0]);
            body.extend((payload.len() as u32).to_le_bytes());
            body.extend(payload);
            body.resize(body.len().next_multiple_of(8), 0);
        }
        let mut bytes = b"JCV1".to_vec();
        bytes.extend(((12 + body.len()) as u32).to_le_bytes());
        bytes.extend((records.len() as u32).to_le_bytes());
        bytes.extend(body);
        bytes
    }

    fn draw_canvas(source: NodeId) -> (u8, Vec<u8>) {
        let mut payload = 1u32.to_le_bytes().to_vec();
        payload.extend(source.raw().to_le_bytes());
        for value in [0.0f64, 0.0, 4.0, 4.0, 0.0, 0.0, 4.0, 4.0] {
            payload.extend(value.to_le_bytes());
        }
        (23, payload)
    }

    fn invert(amount: f32) -> (u8, Vec<u8>) {
        (
            28,
            [1u32.to_le_bytes(), 6u32.to_le_bytes(), amount.to_le_bytes()].concat(),
        )
    }

    fn no_filter() -> (u8, Vec<u8>) {
        (28, 0u32.to_le_bytes().to_vec())
    }

    #[test]
    fn only_self_draws_and_filtered_canvas_draws_read_pixels_during_replay() {
        let [own, other] = [1, 2].map(|slot| NodeId::new(slot, 0).unwrap());
        let start = Context::default();
        let reads =
            |records: &[(u8, Vec<u8>)]| reads_canvas_pixels(&start, own, &stream(records)).unwrap();
        assert!(!reads(&[draw_canvas(other)]));
        assert!(reads(&[draw_canvas(own)]));
        assert!(reads(&[invert(1.0), draw_canvas(other)]));
        assert!(!reads(&[invert(1.0), no_filter(), draw_canvas(other)]));
        // restore() brings back the unfiltered state saved before.
        let save = (1, Vec::new());
        let restore = (2, Vec::new());
        assert!(!reads(&[
            save.clone(),
            invert(1.0),
            restore.clone(),
            draw_canvas(other)
        ]));
        assert!(reads(&[save, invert(1.0), draw_canvas(other), restore]));
    }

    #[test]
    fn image_pixels_count_every_drawn_source_and_skip_unknown_ones() {
        let [own, other, unknown] = [1, 2, 3].map(|slot| NodeId::new(slot, 0).unwrap());
        let records = [draw_canvas(other), draw_canvas(other), draw_canvas(unknown)];
        let sizes = |source| match source {
            Source::Canvas(id) if id == other => Some([10, 20]),
            _ => None,
        };
        assert_eq!(stream_image_pixels(&stream(&records), [64, 64], sizes), 400);
        assert_eq!(stream_image_pixels(&stream(&[]), [64, 64], sizes), 0);
        assert_eq!(stream_image_pixels(b"JCV1", [64, 64], sizes), 0);
        let _ = own;
    }

    #[test]
    fn a_filter_set_by_an_earlier_submit_still_applies() {
        let [own, other] = [1, 2].map(|slot| NodeId::new(slot, 0).unwrap());
        let mut filtered = Context::default();
        filtered.state.filters = Arc::from([Filter::Invert(1.0)]);
        let draw = stream(&[draw_canvas(other)]);
        assert!(reads_canvas_pixels(&filtered, own, &draw).unwrap());
        let mut saved = Context::default();
        saved.stack.push(filtered.state.clone());
        let restored = stream(&[(2, Vec::new()), draw_canvas(other)]);
        assert!(reads_canvas_pixels(&saved, own, &restored).unwrap());
        assert!(!reads_canvas_pixels(&saved, own, &draw).unwrap());
    }
}
