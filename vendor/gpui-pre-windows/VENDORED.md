# gpui-pre-windows, vendored (2026-12-14)

Copy of `crates.io` / `gpui-pre-windows` 0.3.11 **as it stands in `gelenmedya/gpui-pre-windows` at
`2db16dabfd5cba5b61da3ee512605d5e7150f6c8`**, taken from the Cargo checkout and put here as a path
dependency because the sidebar's fade needed the renderer to change.

Why a path and not the rev: Cargo builds a git source as it stood at its rev — edits in
`~/.cargo/git/checkouts/...` are ignored (the build kept the old `.rlib` and failed with "cannot find
function `set_content_fade`"). A `[patch.crates-io]` path is the only way to build a changed copy from
this repository.

## What was added to the fork

* `src/shaders.hlsl` — `content_fade` in `GlobalParams`, and `content_fade_alpha()`: the band the app
  sets is faded per pixel, 0 at its top and 1 at its bottom, multiplied into every pipeline that paints
  inside it (quads, shadows, underlines, monochrome/subpixel/polychrome sprites). Path rasterizations
  are drawn from a screen-space atlas and do not take it yet.
* `src/hybrid.rs` — `set_content_fade(Option<[f32; 4]>)`: the band, left/top/right/bottom in window
  pixels, set by the app every frame.
* `src/directx_renderer.rs` — `GlobalParams.content_fade`, filled from `hybrid::content_fade()`.

Only primitives whose content mask starts at the band's top fade, so the panel's own background (clipped
by the sidebar, whose top is far above) stays opaque. See `FORK.md` for the rest of the fork.

## Putting it back on a rev

Push these three files to the fork, bump the rev in the workspace `Cargo.toml`, delete this folder and
the `[patch]` path, and run `cargo check` to refresh `Cargo.lock`.