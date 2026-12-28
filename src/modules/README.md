# `src/modules/` — Hyperemia Rust host modules

## Responsibility
Minimal Wayland/GPU/media/IPC host beneath `src/app/run.rs`. Domain rules (mode transitions, pause count, easing/progress, effect IDs, hex geometry, playlist wraparound) live in `blood/hyperemia/` and enter solely via `blood_ffi.rs`.

## Modules & public API
- `blood_ffi.rs` — sole FFI boundary to `libhyperemia_blood.so` (`MODE_*`, `EVENT_*`, `eased_progress`, `effect_id_from_name`, `next_mode`, `next_pause_count`, `should_render`, `next_index`, `prev_index`).
- `wayland_host.rs` — layer-shell surfaces per output (`WaylandHost`, `OutputSlot`, `namespace`).
- `renderer.rs` (+ `shader.wgsl`) — `wgpu` RGBA/NV12 renderer, single-submit multi-output passes, `SwapchainState` cooldown recovery (`Renderer`, `ImageSlot`, `RenderParams`, `RenderReport`).
- `decode_image.rs` — still RGBA8 decode and source dispatch (`load_rgba`, `LoadedSource`, `DecodedImage`, `PixelData`, `Nv12Color`, `SourceKind`).
- `video_source.rs` — `ffmpeg` NV12 pipe with explicit `Cuda -> Vaapi -> Software` fallback, continuous `stderr` drainer, buffer pool, and `pipe_stats()` (`VideoSource`, `DecodeBackend`, `build_ffmpeg_args`).
- `ipc.rs` — Unix line protocol with quoted arguments (`parse_command`, `parse_command_with_effects`, `split_line`, `join_line`, `Command`, `effect_names`).
- `ipc_server.rs` — dedicated `<100ms` IPC thread, `WakePipe`, `SharedControl` (`RenderSnapshot` + `IpcSettings`), off-loop media loader (`ApplyClaim`), and `MediaReaper` (`IpcServer`, `DaemonEvent`, `PlaylistStep`).
- `playlist.rs` — sorted directory playlist with Blood wraparound (`Playlist`).

## Allowed imports & invariants
- Modules may import sibling modules through their public items, never `src/app/`.
- Call `blood_ffi::*` **only from the main thread**; background IPC/loader threads validate against main-thread-supplied tables.
- Represent multi-phase lifecycles with explicit enums (`SlotTextures`, `SwapchainState`, `DecodeBackend`, `OpenFailure`, `ApplyClaim`, `DaemonEvent`), never implicit bool/Option flags.
- Confine `wayland-client` `ReadEventsGuard` to the poll helper so it never overlaps Vulkan WSI calls.

## Where to add something new
- New IPC command: parse in `ipc.rs`, route in `ipc_server.rs` (fast path on IPC thread or off-loop loader), handle `DaemonEvent` in `src/app/run.rs`.
- New shader transition: add effect ID/math in `blood/hyperemia/`, register name in `ipc.rs`, implement branch in `shader.wgsl`.
- New media backend/format: extend `SourceKind` in `decode_image.rs` or `DecodeBackend` in `video_source.rs` with unit tests alongside.
