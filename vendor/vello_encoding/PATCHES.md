# Local changes to Vello Encoding 0.12.0

The source is the crates.io release 0.12.0, used by `vello` 0.12.0.
Oxreact patches it in through `[patch.crates-io]` in the root `Cargo.toml`.

- `dropped_images()`: a process-wide count of images the resolver could
  not place in a full atlas (`resolve_pending_images` gives them no
  position and they are not drawn). Upstream drops them without a log
  above `debug`. Oxreact's render timing (`OXREACT_RENDER_TIMING`) reports
  the count per frame.
