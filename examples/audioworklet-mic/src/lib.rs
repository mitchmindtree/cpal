use std::{
    cell::Cell,
    rc::Rc,
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc,
    },
};

use cpal::{
    traits::{DeviceTrait, HostTrait, StreamTrait},
    Error, ErrorKind, HostId, InputCallbackInfo, Stream, StreamConfig,
};
use wasm_bindgen::prelude::*;
use web_sys::console;

// This is like the `main` function, except for JavaScript.
#[wasm_bindgen(start)]
pub fn main_js() -> Result<(), JsValue> {
    // This provides better error messages in debug mode.
    // It's disabled in release mode, so it doesn't bloat up the file size.
    #[cfg(debug_assertions)]
    console_error_panic_hook::set_once();

    let document = gloo::utils::document();
    let start_button = document.get_element_by_id("start").unwrap();
    let stop_button = document.get_element_by_id("stop").unwrap();

    // The latest captured buffer's peak, written by the audio callback and read by the meter
    // refresh. Stored as `f32` bits so it can live in an atomic.
    let peak = Arc::new(AtomicU32::new(0));
    spawn_meter_refresh(peak.clone());

    // The stream must outlive the click handlers, so keep it on the heap.
    let stream: Rc<Cell<Option<Stream>>> = Rc::new(Cell::new(None));

    // Start button: open the microphone and begin capturing.
    {
        let stream = stream.clone();
        let peak = peak.clone();
        let closure = Closure::<dyn FnMut(_)>::new(move |_event: web_sys::MouseEvent| {
            let stream = stream.clone();
            let peak = peak.clone();
            // `getUserMedia` is asynchronous, so drive the async build on the local task queue.
            wasm_bindgen_futures::spawn_local(async move {
                match start(peak).await {
                    Ok(s) => stream.set(Some(s)),
                    Err(err) => console::error_1(&format!("Failed to start input: {err}").into()),
                }
            });
        });
        start_button
            .add_event_listener_with_callback("mousedown", closure.as_ref().unchecked_ref())?;
        closure.forget();
    }

    // Stop button: drop the stream, which stops capture and releases the microphone.
    {
        let closure = Closure::<dyn FnMut(_)>::new(move |_event: web_sys::MouseEvent| {
            stream.take();
        });
        stop_button
            .add_event_listener_with_callback("mousedown", closure.as_ref().unchecked_ref())?;
        closure.forget();
    }

    Ok(())
}

/// Open the default microphone via the AudioWorklet host and stream its peak level into `peak`.
async fn start(peak: Arc<AtomicU32>) -> Result<Stream, Error> {
    let host = cpal::host_from_id(HostId::AudioWorklet).expect("AudioWorklet host not available");
    let device = host.default_input_device().ok_or_else(|| {
        Error::with_message(ErrorKind::DeviceNotAvailable, "no default input device")
    })?;
    let config: StreamConfig = device.default_input_config()?.into();

    let err_fn = |err: Error| console::error_1(&format!("Input stream error: {err}").into());

    // `build_input_stream_async` awaits the microphone permission prompt and worklet setup, so a
    // denied permission is returned here as `Err` rather than delivered to `err_fn`.
    let stream = device
        .build_input_stream_async(
            config,
            move |data: &[f32], _: &InputCallbackInfo| {
                let frame_peak = data.iter().fold(0.0f32, |max, &s| max.max(s.abs()));
                peak.store(frame_peak.to_bits(), Ordering::Relaxed);
            },
            err_fn,
            None,
        )
        .await?;
    stream.play()?;
    Ok(stream)
}

/// Refresh the on-screen meter ~30 times a second from the shared peak, with a peak-hold falloff.
fn spawn_meter_refresh(peak: Arc<AtomicU32>) {
    let document = gloo::utils::document();
    let bar = document.get_element_by_id("bar");
    let label = document.get_element_by_id("db");
    let displayed = Rc::new(Cell::new(0.0f32));

    let interval = gloo::timers::callback::Interval::new(33, move || {
        let current = f32::from_bits(peak.load(Ordering::Relaxed)).clamp(0.0, 1.0);
        // Peak-hold with exponential falloff for a smoother-looking meter.
        let shown = current.max(displayed.get() * 0.85);
        displayed.set(shown);

        if let Some(bar) = &bar {
            let _ = bar.set_attribute(
                "style",
                &format!(
                    "height: 100%; background: #3a3; width: {:.1}%;",
                    shown * 100.0
                ),
            );
        }
        if let Some(label) = &label {
            let text = if shown > 0.0 {
                format!("{:.1} dBFS", 20.0 * shown.log10())
            } else {
                "-inf dBFS".to_string()
            };
            label.set_text_content(Some(&text));
        }
    });
    // Keep the meter running for the lifetime of the page.
    interval.forget();
}
