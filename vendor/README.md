# wgpu-hal 30.0.0 on macOS

Both shell manifests pin the published wgpu-hal 30.0.0 crate with a local
patch.
Pinned upstream crates.io archive SHA-256: `cf765132d8d5f50e192e7880464890c13f4e7457aafe8e5466e8174586e9f101`.
The package includes the upstream MIT and Apache licenses.

In `src/metal/surface.rs`, the occlusion query calls `NSView.window` and
`NSWindow.occlusionState`. The patch runs that query only when
`objc2::MainThreadMarker::new()` succeeds. On a worker, Metal can still
wait for a drawable. The winit event thread receives window visibility
events and continues guest VI and audio work during that wait.
On macOS the patch enables the layer's one-second drawable timeout so a
worker can release its resources when a window closes. When a worker
reconfigures a layer, it explicitly commits the Core Animation transaction
because its condition-variable loop has no application run loop.
[Apple drawable timeout](https://developer.apple.com/documentation/quartzcore/cametallayer/allowsnextdrawabletimeout)
[Apple Core Animation transactions](https://developer.apple.com/documentation/quartzcore/catransaction)

`src/metal/mod.rs` exposes a compile-time marker so a standalone shell
built against the original crate cannot quietly use the unsafe path.

When upstream ships the thread guard or an equivalent window-state cache,
recheck worker acquisition, resize and close on Metal before removing the
two Cargo patches and the marker.
[Upstream issue](https://github.com/gfx-rs/wgpu/issues/10627)
