# AudioWorklet microphone input example

Captures audio from the default microphone via cpal's `audioworklet` backend and shows a live
input level meter. Speak into your microphone and the bar moves.

It demonstrates input (capture) on the web, including the asynchronous
[`build_input_stream_async`](https://docs.rs/cpal) API, which awaits the browser's `getUserMedia`
permission prompt so a denied permission is returned as an `Err` rather than via the error callback.
(The synchronous `build_input_stream` also works and returns immediately, delivering any setup
error to the error callback instead.)

## How to install

Like the `audioworklet-beep` example, this requires a nightly version of Rust to enable WebAssembly
atomics and to recompile the standard library with atomics enabled (see `.cargo/config.toml`). This
lets the audio thread read/write shared memory directly, like a native platform.

The nightly requirement is transitive: building the standard library from source needs cargo's
unstable `-Zbuild-std`. It is expected to relax once that
[stabilises](https://rust-lang.github.io/rust-project-goals/2025h1/build-std.html), but not soon.

To use shared memory the browser requires a specific 'CORS' configuration on the server-side (the
cross-origin isolation headers in `Trunk.toml`).

[trunk](https://trunkrs.dev/) is used to build and serve the example.

```sh
cargo install --locked trunk
# -- or --
cargo binstall trunk
```

## How to run

```sh
# Builds the project and opens it in a new browser tab. Auto-reloads when the project changes.
trunk serve --open
```

Click **start**, grant the microphone permission when prompted, and speak - the level meter should
respond. Click **stop** to end capture and release the microphone.

To build in release mode instead:

```sh
trunk build --release
```
