# Local changes to Vello Shaders 0.12.0

The source is the crates.io release 0.12.0, used by `vello` 0.12.0.
Oxreact patches it in through `[patch.crates-io]` in the root `Cargo.toml`.

- Stroke flattening, `flatten_euler` in `shader/flatten.wgsl` and its CPU
  twin `src/cpu/flatten.rs`, the same change in both. The normal ESPC
  branch places points on the parallel curve with
  `s = (espc_int_inv_approx(u) - b) / a`. It is now used only when that
  inverse gives back `s = 0` and `s = 1` at the segment's ends to within
  0.01 (`INVERSE_THRESH`); otherwise the segment takes the low-distance
  branch. Upstream, `espc_int` has a cusp at -1 where its f32 value is
  pi/4 plus a term that rounding removes. Nearly straight segments sit
  on that cusp, `s` came out far outside [0, 1] (-0.6 for a 1686 unit
  edge), and the parallel curve spiked hundreds of units past the
  segment's end. Excalidraw's hand-drawn edges are such cubics: the
  spikes, clipped by each element's canvas, showed as stubs at rectangle
  corners. Segments whose inverse does round-trip keep upstream's output
  bit for bit (`well_conditioned_curves_flatten_exactly_as_upstream`).
  Upstream `main` (research/vello_shaders) still has the unpatched code
  as of 2026-12-16.
