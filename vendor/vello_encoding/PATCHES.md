# Local changes to Vello Encoding 0.12.0

The source is the crates.io release 0.12.0, used by `vello` 0.12.0.
Oxreact patches it in through `[patch.crates-io]` in the root `Cargo.toml`.

- `dropped_images()`: a process-wide count of images the resolver could
  not place in a full atlas (`resolve_pending_images` gives them no
  position and they are not drawn). Upstream drops them without a log
  above `debug`. Oxreact's render timing (`OXREACT_RENDER_TIMING`) reports
  the count per frame.
- A resolve without image patches reports the current atlas instead of
  a 0x0 one (`ImageCache::unchanged`, used by the fast path in
  `Resolver::resolve`). Upstream, every such scene (a cleared canvas,
  solid strokes, a path atlas) makes `vello` free its atlas texture and
  the next scene with images allocate it again (up to 8192x8192, 256 MiB)
  and copy every image back in, while the cache still believes the images
  are resident. In Excalidraw that happened twice per frame and cost
  about 12 ms of render thread on an RTX 3070.
- The atlas shrinks back when the images used in the last two resolves
  would fill at most a quarter of an atlas half its size
  (`ImageCache::shrink_to_live_set`, run at the start of each resolve
  with images): images not used in those resolves are evicted and the
  rest repacked. Upstream the atlas only grows, so keeping it would hold
  up to 256 MiB for good.
- At the maximum size, an image that does not fit after the one eviction
  pass gets one repack of the atlas at the same size per resolve (to
  close the holes evictions leave) before it is dropped.
