//! Audio Worklet backend implementation.
//!
//! Available on WebAssembly with the `audioworklet` feature. Requires atomics support.
//! See the `audioworklet-beep` example for setup instructions.

use std::{
    cell::RefCell,
    fmt,
    rc::Rc,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use js_sys::wasm_bindgen;
use wasm_bindgen::prelude::*;

use crate::{
    host::frames_to_duration,
    traits::{DeviceTrait, HostTrait, StreamTrait},
    BufferSize, ChannelCount, Data, DeviceDescription, DeviceDescriptionBuilder, DeviceDirection,
    DeviceId, Error, ErrorKind, FrameCount, InputCallbackInfo, InputStreamTimestamp,
    OutputCallbackInfo, OutputStreamTimestamp, SampleFormat, SampleRate, StreamConfig,
    StreamInstant, SupportedBufferSize, SupportedStreamConfig, SupportedStreamConfigRange,
};

mod dependent_module;
use crate::dependent_module;

/// Content is false if the iterator is empty.
pub struct Devices(bool);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Device;

impl fmt::Display for Device {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let desc = self.description().map_err(|_| fmt::Error)?;
        f.write_str(desc.name())
    }
}

pub struct Host;

pub struct Stream {
    audio_context: web_sys::AudioContext,
    buffer_size_frames: Arc<AtomicU64>,
    _latency_poller: Option<LatencyPoller>,
    // Input streams keep their media-graph nodes alive here so the browser does not garbage
    // collect them mid-capture, and tear them down (stopping the microphone) on drop. Populated
    // asynchronously once `getUserMedia` resolves; `None` for output streams.
    _input: Option<Rc<RefCell<Option<InputNodes>>>>,
}

/// How often the main thread re-reads `outputLatency` to publish it to the worklet.
const LATENCY_POLL_INTERVAL: Duration = Duration::from_millis(500);

pub use crate::iter::{SupportedInputConfigs, SupportedOutputConfigs};

// https://webaudio.github.io/web-audio-api/#dom-audioworkletnode-audioworkletnode
const MIN_CHANNELS: ChannelCount = 1;
const MAX_CHANNELS: ChannelCount = 32;

// https://webaudio.github.io/web-audio-api/#supported-sample-rates
const MIN_SAMPLE_RATE: SampleRate = 3_000;
const MAX_SAMPLE_RATE: SampleRate = 768_000;

// https://webaudio.github.io/web-audio-api/#audio-processing-model
const SUPPORTED_SAMPLE_FORMAT: SampleFormat = SampleFormat::F32;

// https://webaudio.github.io/web-audio-api/#render-quantum-size
const DEFAULT_RENDER_SIZE: u64 = 128;

fn render_quantum_size_supported() -> bool {
    (|| -> Option<bool> {
        let global = js_sys::global();
        let ctor = js_sys::Reflect::get(&global, &JsValue::from("AudioContext")).ok()?;
        let proto = js_sys::Reflect::get(&ctor, &JsValue::from("prototype")).ok()?;
        js_sys::Reflect::has(&proto, &JsValue::from("renderQuantumSize")).ok()
    })()
    .unwrap_or(false)
}

fn supported_render_quantum_range(sample_rate: SampleRate) -> SupportedBufferSize {
    // https://webaudio.github.io/web-audio-api/#supported-render-quantum-sizes
    if render_quantum_size_supported() {
        SupportedBufferSize::Range {
            min: 1,
            max: sample_rate.saturating_mul(6),
        }
    } else {
        SupportedBufferSize::Range {
            min: DEFAULT_RENDER_SIZE as FrameCount,
            max: DEFAULT_RENDER_SIZE as FrameCount,
        }
    }
}

/// The stream configurations supported by this backend, shared by input and output.
///
/// In actuality the number of supported channels cannot be fully known until the browser attempts
/// to initialize the AudioWorklet.
fn supported_configs() -> Vec<SupportedStreamConfigRange> {
    (MIN_CHANNELS..=MAX_CHANNELS)
        .flat_map(|channels| {
            crate::COMMON_SAMPLE_RATES
                .iter()
                .copied()
                .filter(|&r| (MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&r))
                .map(move |rate| SupportedStreamConfigRange {
                    channels,
                    min_sample_rate: rate,
                    max_sample_rate: rate,
                    buffer_size: supported_render_quantum_range(rate),
                    sample_format: SUPPORTED_SAMPLE_FORMAT,
                })
        })
        .collect()
}

/// The default stream configuration, shared by input and output.
fn default_config() -> Result<SupportedStreamConfig, Error> {
    let range = supported_configs()
        .into_iter()
        .max_by(|a, b| a.cmp_default_heuristics(b))
        .ok_or_else(|| {
            Error::with_message(ErrorKind::UnsupportedConfig, "No supported configuration")
        })?;
    Ok(range
        .try_with_standard_sample_rate()
        .unwrap_or_else(|| range.with_max_sample_rate()))
}

/// Validate the parts of a stream config this backend can check up front (shared by input/output).
fn check_stream_config(config: &StreamConfig, sample_format: SampleFormat) -> Result<(), Error> {
    crate::validate_stream_config(config)?;
    if config.channels > MAX_CHANNELS {
        return Err(Error::with_message(
            ErrorKind::UnsupportedConfig,
            format!(
                "Channel count {} exceeds the maximum of {MAX_CHANNELS}",
                config.channels
            ),
        ));
    }
    if sample_format != SUPPORTED_SAMPLE_FORMAT {
        return Err(Error::with_message(
            ErrorKind::UnsupportedConfig,
            format!(
                "Sample format {sample_format} is not supported; required format is {SUPPORTED_SAMPLE_FORMAT}"
            ),
        ));
    }
    if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&config.sample_rate) {
        return Err(Error::with_message(
            ErrorKind::UnsupportedConfig,
            format!(
                "Sample rate {} Hz is not in the supported range {MIN_SAMPLE_RATE}..={MAX_SAMPLE_RATE} Hz",
                config.sample_rate
            ),
        ));
    }
    if let BufferSize::Fixed(n) = config.buffer_size {
        if let SupportedBufferSize::Range { min, max } =
            supported_render_quantum_range(config.sample_rate)
        {
            if !(min..=max).contains(&n) {
                return Err(Error::with_message(
                    ErrorKind::UnsupportedConfig,
                    format!(
                        "Buffer size {n} is not in the supported render quantum range {min}..={max}"
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// Create an [`AudioContext`](web_sys::AudioContext) configured for `config`, returning it together
/// with the initial render quantum (frames per callback) the browser selected.
fn create_audio_context(config: &StreamConfig) -> Result<(web_sys::AudioContext, u64), Error> {
    let stream_opts = web_sys::AudioContextOptions::new();
    stream_opts.set_sample_rate(config.sample_rate as f32);
    if let BufferSize::Fixed(n) = config.buffer_size {
        let _ = js_sys::Reflect::set(
            stream_opts.as_ref(),
            &JsValue::from_str("renderSizeHint"),
            &JsValue::from_f64(n as f64),
        );
    }

    let audio_context =
        web_sys::AudioContext::new_with_context_options(&stream_opts).map_err(|_| {
            Error::with_message(
                ErrorKind::UnsupportedConfig,
                "Failed to create audio context",
            )
        })?;

    // Chrome rounds renderSizeHint to a power of two; read back the actual quantum.
    let actual_render_quantum =
        js_sys::Reflect::get(audio_context.as_ref(), &JsValue::from("renderQuantumSize"))
            .ok()
            .and_then(|v| v.as_f64())
            .map(|v| v as u64);
    let initial_quantum = actual_render_quantum.unwrap_or(match config.buffer_size {
        BufferSize::Fixed(n) => n as u64,
        BufferSize::Default => DEFAULT_RENDER_SIZE,
    });

    Ok((audio_context, initial_quantum))
}

impl Host {
    pub fn new() -> Result<Self, Error> {
        if Self::is_available() {
            Ok(Host)
        } else {
            Err(Error::with_message(
                ErrorKind::HostUnavailable,
                "AudioWorklet is not available",
            ))
        }
    }
}

impl HostTrait for Host {
    type Devices = Devices;
    type Device = Device;

    fn is_available() -> bool {
        if let Some(window) = web_sys::window() {
            let has_audio_worklet =
                js_sys::Reflect::has(&window, &JsValue::from_str("AudioWorklet")).unwrap_or(false);

            let cross_origin_isolated =
                js_sys::Reflect::get(&window, &JsValue::from_str("crossOriginIsolated"))
                    .ok()
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);

            has_audio_worklet && cross_origin_isolated
        } else {
            false
        }
    }

    fn devices(&self) -> Result<Self::Devices, Error> {
        Devices::new()
    }

    fn default_input_device(&self) -> Option<Self::Device> {
        if Self::is_available() {
            Some(Device)
        } else {
            None
        }
    }

    fn default_output_device(&self) -> Option<Self::Device> {
        if Self::is_available() {
            Some(Device)
        } else {
            None
        }
    }
}

impl Devices {
    fn new() -> Result<Self, Error> {
        Ok(Devices(Host::is_available()))
    }
}

impl DeviceTrait for Device {
    type SupportedInputConfigs = SupportedInputConfigs;
    type SupportedOutputConfigs = SupportedOutputConfigs;
    type Stream = Stream;

    fn description(&self) -> Result<DeviceDescription, Error> {
        Ok(DeviceDescriptionBuilder::new("Default Device")
            .direction(DeviceDirection::Duplex)
            .build())
    }

    fn id(&self) -> Result<DeviceId, Error> {
        Ok(DeviceId::new(
            crate::platform::HostId::AudioWorklet,
            "default",
        ))
    }

    fn supported_input_configs(&self) -> Result<Self::SupportedInputConfigs, Error> {
        Ok(supported_configs().into_iter())
    }

    fn supported_output_configs(&self) -> Result<Self::SupportedOutputConfigs, Error> {
        Ok(supported_configs().into_iter())
    }

    fn default_input_config(&self) -> Result<SupportedStreamConfig, Error> {
        default_config()
    }

    fn default_output_config(&self) -> Result<SupportedStreamConfig, Error> {
        default_config()
    }

    /// Create an input (microphone) stream.
    ///
    /// # Async completion
    ///
    /// Microphone access goes through `getUserMedia`, which is asynchronous and prompts the user
    /// for permission. Like [`build_output_stream_raw`](Self::build_output_stream_raw), this
    /// returns `Ok` synchronously once the [`AudioContext`](web_sys::AudioContext) is created and
    /// runs the rest of setup - the permission prompt, source node, and worklet - in the
    /// background via [`wasm_bindgen_futures::spawn_local`]. A setup failure, including a denied
    /// permission, is delivered to `error_callback`. To instead await setup and receive such
    /// errors as `Err`, use [`build_input_stream_raw_async`](Self::build_input_stream_raw_async).
    fn build_input_stream_raw<D, E>(
        &self,
        config: StreamConfig,
        sample_format: SampleFormat,
        data_callback: D,
        mut error_callback: E,
        _timeout: Option<Duration>,
    ) -> Result<Self::Stream, Error>
    where
        D: FnMut(&Data, &InputCallbackInfo) + Send + 'static,
        E: FnMut(Error) + Send + 'static,
    {
        let (stream, setup) = prepare_input_stream(config, sample_format, data_callback)?;
        wasm_bindgen_futures::spawn_local(async move {
            if let Err(err) = setup.await {
                error_callback(err);
            }
        });
        Ok(stream)
    }

    /// Create an input (microphone) stream, awaiting setup.
    ///
    /// Unlike [`build_input_stream_raw`](Self::build_input_stream_raw), the returned future
    /// resolves only once `getUserMedia` and the worklet have been set up, so setup errors -
    /// including a denied permission prompt - are returned as `Err` rather than delivered to
    /// `error_callback` (which is therefore unused here).
    fn build_input_stream_raw_async<D, E>(
        &self,
        config: StreamConfig,
        sample_format: SampleFormat,
        data_callback: D,
        _error_callback: E,
        _timeout: Option<Duration>,
    ) -> impl std::future::Future<Output = Result<Self::Stream, Error>>
    where
        D: FnMut(&Data, &InputCallbackInfo) + Send + 'static,
        E: FnMut(Error) + Send + 'static,
    {
        let prepared = prepare_input_stream(config, sample_format, data_callback);
        async move {
            let (stream, setup) = prepared?;
            setup.await?;
            Ok(stream)
        }
    }

    /// Create an output stream.
    ///
    /// # Async completion
    ///
    /// This function returns `Ok` synchronously once the [`AudioContext`] is created, before the
    /// AudioWorklet module has been loaded or the [`AudioWorkletNode`] has been initialized. The
    /// actual worklet setup runs asynchronously via [`wasm_bindgen_futures::spawn_local`]. If
    /// setup fails (e.g. `add_module` or `AudioWorkletNode` construction throws), the error is
    /// delivered to `error_callback` after the caller already holds a [`Stream`]. There is no
    /// way to surface such errors synchronously given the Web Audio API's design.
    ///
    /// [`AudioContext`]: web_sys::AudioContext
    /// [`AudioWorkletNode`]: web_sys::AudioWorkletNode
    fn build_output_stream_raw<D, E>(
        &self,
        config: StreamConfig,
        sample_format: SampleFormat,
        data_callback: D,
        mut error_callback: E,
        _timeout: Option<Duration>,
    ) -> Result<Self::Stream, Error>
    where
        D: FnMut(&mut Data, &OutputCallbackInfo) + Send + 'static,
        E: FnMut(Error) + Send + 'static,
    {
        check_stream_config(&config, sample_format)?;
        // Keep `playback` monotonic: the polled outputLatency can drop when the
        // page calls `setSinkId()` to switch output devices, pulling `playback` backward.
        let mut data_callback = crate::host::monotonic_output_callback(data_callback);

        let (audio_context, initial_quantum) = create_audio_context(&config)?;
        let destination = audio_context.destination();
        if config.channels as u32 > destination.max_channel_count() {
            return Err(Error::with_message(
                ErrorKind::UnsupportedConfig,
                format!(
                    "Channel count {} exceeds the destination's maximum of {}",
                    config.channels,
                    destination.max_channel_count()
                ),
            ));
        }
        destination.set_channel_count(config.channels as u32);

        let buffer_size_frames = Arc::new(AtomicU64::new(initial_quantum));
        let buffer_size_frames_cb = buffer_size_frames.clone();
        // The worklet realm cannot read AudioContext properties, so share the value via an atomic.
        let latency_nanos = Arc::new(AtomicU64::new(total_latency_nanos(&audio_context)));
        let latency_nanos_cb = latency_nanos.clone();
        let ctx = audio_context.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let result: Result<(), JsValue> = async move {
                let mod_url = dependent_module!("worklet.js")?;
                wasm_bindgen_futures::JsFuture::from(ctx.audio_worklet()?.add_module(&mod_url)?)
                    .await?;

                let options = web_sys::AudioWorkletNodeOptions::new();

                let js_array = js_sys::Array::new();
                js_array.push(&JsValue::from_f64(destination.channel_count() as _));

                options.set_output_channel_count(&js_array);
                options.set_number_of_inputs(0);

                options.set_processor_options(Some(&js_sys::Array::of3(
                    &wasm_bindgen::module(),
                    &wasm_bindgen::memory(),
                    &WasmAudioProcessor::new(Box::new(
                        move |interleaved_data, frame_size, sample_rate, now| {
                            buffer_size_frames_cb.store(frame_size as u64, Ordering::Relaxed);
                            let data = interleaved_data.as_mut_ptr() as *mut ();
                            let mut data = unsafe {
                                Data::from_parts(data, interleaved_data.len(), sample_format)
                            };

                            let callback = StreamInstant::from_secs_f64(now);
                            let buffer_duration =
                                frames_to_duration(frame_size as FrameCount, sample_rate);
                            let latency =
                                Duration::from_nanos(latency_nanos_cb.load(Ordering::Relaxed));
                            let playback = callback + (buffer_duration + latency);
                            let timestamp = OutputStreamTimestamp { callback, playback };
                            let info = OutputCallbackInfo { timestamp };
                            (data_callback)(&mut data, &info);
                        },
                    ))
                    .pack()
                    .into(),
                )));
                // This name 'CpalProcessor' must match the name registered in worklet.js
                let audio_worklet_node =
                    web_sys::AudioWorkletNode::new_with_options(&ctx, "CpalProcessor", &options)?;

                audio_worklet_node.connect_with_audio_node(&destination)?;
                Ok(())
            }
            .await;

            if let Err(err) = result {
                let message = err
                    .as_string()
                    .unwrap_or_else(|| "Failed to initialize audio worklet".to_string());
                error_callback(Error::with_message(
                    ErrorKind::UnsupportedOperation,
                    message,
                ))
            }
        });

        // outputLatency can change at runtime (e.g. an output-device switch) but is only readable
        // on the main thread, so poll it here and publish it to the worklet via the shared atomic.
        let latency_poller = web_sys::window().and_then(|window| {
            let poll_ctx = audio_context.clone();
            let poll_latency = latency_nanos.clone();
            let closure = Closure::<dyn FnMut()>::new(move || {
                poll_latency.store(total_latency_nanos(&poll_ctx), Ordering::Relaxed);
            });
            window
                .set_interval_with_callback_and_timeout_and_arguments_0(
                    closure.as_ref().unchecked_ref(),
                    LATENCY_POLL_INTERVAL.as_millis() as i32,
                )
                .ok()
                .map(|interval_id| LatencyPoller {
                    window,
                    interval_id,
                    _closure: closure,
                })
        });

        Ok(Self::Stream {
            audio_context,
            buffer_size_frames,
            _latency_poller: latency_poller,
            _input: None,
        })
    }
}

impl StreamTrait for Stream {
    fn buffer_size(&self) -> Result<FrameCount, Error> {
        Ok(self.buffer_size_frames.load(Ordering::Relaxed) as FrameCount)
    }

    fn play(&self) -> Result<(), Error> {
        match self.audio_context.resume() {
            Ok(_) => Ok(()),
            Err(_) => Err(Error::with_message(
                ErrorKind::DeviceNotAvailable,
                "Failed to resume audio context",
            )),
        }
    }

    fn pause(&self) -> Result<(), Error> {
        match self.audio_context.suspend() {
            Ok(_) => Ok(()),
            Err(_) => Err(Error::with_message(
                ErrorKind::DeviceNotAvailable,
                "Failed to suspend audio context",
            )),
        }
    }

    fn now(&self) -> StreamInstant {
        StreamInstant::from_secs_f64(self.audio_context.current_time())
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let _ = self.audio_context.close();
    }
}

impl Iterator for Devices {
    type Item = Device;

    fn next(&mut self) -> Option<Self::Item> {
        if self.0 {
            self.0 = false;
            Some(Device)
        } else {
            None
        }
    }
}

type AudioProcessorCallback = Box<dyn FnMut(&mut [f32], u32, u32, f64)>;

/// WasmAudioProcessor provides an interface for the JavaScript code
/// running in the AudioWorklet to interact with Rust.
#[wasm_bindgen]
pub struct WasmAudioProcessor {
    interleaved_buffer: Vec<f32>,
    // Passes in an interleaved scratch buffer, frame size, sample rate, and current time.
    callback: AudioProcessorCallback,
}

impl WasmAudioProcessor {
    pub fn new(callback: AudioProcessorCallback) -> Self {
        Self {
            interleaved_buffer: Vec::new(),
            callback,
        }
    }
}

#[wasm_bindgen]
impl WasmAudioProcessor {
    pub fn process(
        &mut self,
        channels: u32,
        frame_size: u32,
        sample_rate: u32,
        current_time: f64,
    ) -> u32 {
        let frame_size = frame_size as usize;

        // Ensure there's enough space in the output buffer
        // This likely only occurs once, or very few times.
        let interleaved_buffer_size = channels as usize * frame_size;
        self.interleaved_buffer.resize(
            interleaved_buffer_size.max(self.interleaved_buffer.len()),
            0.0,
        );

        (self.callback)(
            &mut self.interleaved_buffer[..interleaved_buffer_size],
            frame_size as u32,
            sample_rate,
            current_time,
        );

        // Returns a pointer to the raw interleaved buffer to Javascript so
        // it can deinterleave it into the output buffers.
        //
        // Deinterleaving is done on the Javascript side because it's simpler and it may be faster.
        // Doing it this way avoids an extra copy and the JS deinterleaving code
        // is likely heavily optimized by the browser's JS engine,
        // although I have not tested that assumption.
        self.interleaved_buffer.as_mut_ptr() as _
    }

    /// Converts this `WasmAudioProcessor` into a raw pointer (as `usize`) for FFI use.
    ///
    /// Transfers ownership of the processor to the caller. The returned pointer must be passed to
    /// [`unpack`] exactly once. Failing to call [`unpack`] will leak the allocation.
    ///
    /// [`unpack`]: Self::unpack
    pub fn pack(self) -> usize {
        Box::into_raw(Box::new(self)) as usize
    }
    /// # Safety
    ///
    /// The `val` parameter must be a value previously returned by `Self::pack`.
    /// It must not have already been unpacked or deallocated, and must not be used after this call.
    /// Using an invalid or already-consumed pointer will result in undefined behavior.
    pub unsafe fn unpack(val: usize) -> Self {
        *Box::from_raw(val as *mut _)
    }
}

/// Drives a `setInterval` that refreshes the shared output-latency value.
struct LatencyPoller {
    window: web_sys::Window,
    interval_id: i32,
    _closure: Closure<dyn FnMut()>,
}

impl Drop for LatencyPoller {
    fn drop(&mut self) {
        self.window.clear_interval_with_handle(self.interval_id);
    }
}

/// Reads the playback buffer depth from a context.
fn total_latency_nanos(ctx: &web_sys::AudioContext) -> u64 {
    let read = |key: &str| {
        js_sys::Reflect::get(ctx.as_ref(), &JsValue::from(key))
            .ok()
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0)
    };
    // `baseLatency` is fixed for the context lifetime; `outputLatency` can change.
    let secs = read("baseLatency") + read("outputLatency");
    if secs.is_finite() && secs > 0.0 {
        (secs * 1_000_000_000.0).round() as u64
    } else {
        0
    }
}

/// Synchronously create the input [`Stream`] together with a future that performs the
/// asynchronous, permission-gated `getUserMedia` + worklet setup and populates the stream's node
/// holder. Shared by the synchronous (fire-and-forget) and asynchronous build paths.
fn prepare_input_stream<D>(
    config: StreamConfig,
    sample_format: SampleFormat,
    data_callback: D,
) -> Result<(Stream, impl std::future::Future<Output = Result<(), Error>>), Error>
where
    D: FnMut(&Data, &InputCallbackInfo) + Send + 'static,
{
    check_stream_config(&config, sample_format)?;
    // Keep `capture` monotonic across any latency changes.
    let mut data_callback = crate::host::monotonic_input_callback(data_callback);

    let (audio_context, initial_quantum) = create_audio_context(&config)?;
    let buffer_size_frames = Arc::new(AtomicU64::new(initial_quantum));
    let buffer_size_frames_cb = buffer_size_frames.clone();
    // `baseLatency` approximates the capture-to-callback delay. Unlike output there is no
    // `outputLatency` analogue exposed for input, so we read it once at setup.
    let latency_nanos = total_latency_nanos(&audio_context);
    let channels = config.channels;

    let nodes: Rc<RefCell<Option<InputNodes>>> = Rc::new(RefCell::new(None));
    let setup_nodes = nodes.clone();
    let ctx = audio_context.clone();

    let setup = async move {
        let window = web_sys::window()
            .ok_or_else(|| Error::with_message(ErrorKind::BackendError, "no window available"))?;
        let media_devices = window.navigator().media_devices().map_err(|_| {
            Error::with_message(ErrorKind::BackendError, "MediaDevices is unavailable")
        })?;
        let constraints = web_sys::MediaStreamConstraints::new();
        constraints.set_audio_bool(true);
        let promise = media_devices
            .get_user_media_with_constraints(&constraints)
            .map_err(|_| {
                Error::with_message(ErrorKind::BackendError, "getUserMedia call failed")
            })?;
        let media_stream: web_sys::MediaStream = wasm_bindgen_futures::JsFuture::from(promise)
            .await
            .map_err(map_get_user_media_error)?
            .dyn_into()
            .map_err(|_| {
                Error::with_message(
                    ErrorKind::BackendError,
                    "getUserMedia did not return a MediaStream",
                )
            })?;

        let source = ctx.create_media_stream_source(&media_stream).map_err(|_| {
            Error::with_message(ErrorKind::BackendError, "createMediaStreamSource failed")
        })?;

        let mod_url = dependent_module!("worklet.js").map_err(|_| {
            Error::with_message(ErrorKind::BackendError, "failed to load worklet module")
        })?;
        wasm_bindgen_futures::JsFuture::from(
            ctx.audio_worklet()
                .map_err(|_| {
                    Error::with_message(ErrorKind::BackendError, "AudioWorklet is unavailable")
                })?
                .add_module(&mod_url)
                .map_err(|_| Error::with_message(ErrorKind::BackendError, "addModule failed"))?,
        )
        .await
        .map_err(|_| {
            Error::with_message(ErrorKind::BackendError, "failed to add worklet module")
        })?;

        let options = web_sys::AudioWorkletNodeOptions::new();
        options.set_number_of_inputs(1);
        // A zero-output "sink" node is still pulled by the graph because it has a connected input,
        // so it needs no connection to the destination. (If a browser ever fails to pull it, route
        // it to the destination through a muted GainNode instead.)
        options.set_number_of_outputs(0);
        // Mix the captured signal to exactly `config.channels` so the callback always receives that
        // many channels regardless of the microphone's own channel count.
        options.set_channel_count(channels as u32);
        options.set_channel_count_mode(web_sys::ChannelCountMode::Explicit);
        options.set_processor_options(Some(&js_sys::Array::of3(
            &wasm_bindgen::module(),
            &wasm_bindgen::memory(),
            &WasmAudioInputProcessor::new(Box::new(
                move |interleaved_data: &[f32], frame_size, sample_rate, now| {
                    buffer_size_frames_cb.store(frame_size as u64, Ordering::Relaxed);
                    let data = interleaved_data.as_ptr() as *mut ();
                    let data =
                        unsafe { Data::from_parts(data, interleaved_data.len(), sample_format) };

                    let callback = StreamInstant::from_secs_f64(now);
                    let buffer_duration = frames_to_duration(frame_size as FrameCount, sample_rate);
                    let latency = Duration::from_nanos(latency_nanos);
                    // The frames were captured `buffer_duration + latency` before this callback.
                    let capture = callback
                        .checked_sub(buffer_duration + latency)
                        .unwrap_or(callback);
                    let timestamp = InputStreamTimestamp { callback, capture };
                    let info = InputCallbackInfo { timestamp };
                    data_callback(&data, &info);
                },
            ))
            .pack()
            .into(),
        )));
        // This name 'CpalInputProcessor' must match the name registered in worklet.js.
        let node =
            web_sys::AudioWorkletNode::new_with_options(&ctx, "CpalInputProcessor", &options)
                .map_err(|_| {
                    Error::with_message(
                        ErrorKind::BackendError,
                        "failed to create AudioWorkletNode",
                    )
                })?;
        source.connect_with_audio_node(&node).map_err(|_| {
            Error::with_message(ErrorKind::BackendError, "failed to connect input nodes")
        })?;

        *setup_nodes.borrow_mut() = Some(InputNodes {
            media_stream,
            _source: source,
            _node: node,
        });
        Ok(())
    };

    let stream = Stream {
        audio_context,
        buffer_size_frames,
        _latency_poller: None,
        _input: Some(nodes),
    };
    Ok((stream, setup))
}

/// Map a `getUserMedia` rejection (a `DOMException`) to an [`Error`] with a meaningful kind.
fn map_get_user_media_error(err: JsValue) -> Error {
    let field = |key: &str| {
        js_sys::Reflect::get(&err, &JsValue::from_str(key))
            .ok()
            .and_then(|v| v.as_string())
    };
    let name = field("name").unwrap_or_default();
    let message = field("message").unwrap_or_else(|| "getUserMedia failed".to_string());
    let kind = match name.as_str() {
        "NotAllowedError" | "SecurityError" => ErrorKind::PermissionDenied,
        "NotFoundError" | "OverconstrainedError" => ErrorKind::DeviceNotAvailable,
        "NotReadableError" => ErrorKind::DeviceBusy,
        _ => ErrorKind::BackendError,
    };
    Error::with_message(kind, message)
}

/// Web Audio graph nodes backing an input stream. Held by the [`Stream`] so the browser does not
/// garbage-collect them mid-capture, and dropped - stopping the microphone - with the stream.
struct InputNodes {
    media_stream: web_sys::MediaStream,
    _source: web_sys::MediaStreamAudioSourceNode,
    _node: web_sys::AudioWorkletNode,
}

impl Drop for InputNodes {
    fn drop(&mut self) {
        // Stop the capture tracks so the browser releases the microphone and clears the recording
        // indicator.
        let tracks = self.media_stream.get_tracks();
        for i in 0..tracks.length() {
            if let Ok(track) = tracks.get(i).dyn_into::<web_sys::MediaStreamTrack>() {
                track.stop();
            }
        }
    }
}

type InputProcessorCallback = Box<dyn FnMut(&[f32], u32, u32, f64)>;

/// The input counterpart to [`WasmAudioProcessor`]. The worklet writes interleaved captured frames
/// into the shared scratch buffer (sized via [`input_ptr`](Self::input_ptr)) and then calls
/// [`process_input`](Self::process_input) to hand them to Rust.
#[wasm_bindgen]
pub struct WasmAudioInputProcessor {
    interleaved_buffer: Vec<f32>,
    callback: InputProcessorCallback,
}

impl WasmAudioInputProcessor {
    pub fn new(callback: InputProcessorCallback) -> Self {
        Self {
            interleaved_buffer: Vec::new(),
            callback,
        }
    }
}

#[wasm_bindgen]
impl WasmAudioInputProcessor {
    /// Resize the shared scratch buffer to hold `channels * frame_size` interleaved samples and
    /// return a pointer to it for the worklet to write the captured frames into.
    pub fn input_ptr(&mut self, channels: u32, frame_size: u32) -> u32 {
        let len = channels as usize * frame_size as usize;
        if self.interleaved_buffer.len() < len {
            self.interleaved_buffer.resize(len, 0.0);
        }
        self.interleaved_buffer.as_mut_ptr() as u32
    }

    /// Hand the interleaved frames - written to the [`input_ptr`](Self::input_ptr) buffer by the
    /// worklet - to the user callback.
    pub fn process_input(
        &mut self,
        channels: u32,
        frame_size: u32,
        sample_rate: u32,
        current_time: f64,
    ) {
        let len = channels as usize * frame_size as usize;
        (self.callback)(
            &self.interleaved_buffer[..len],
            frame_size,
            sample_rate,
            current_time,
        );
    }

    /// Converts this processor into a raw pointer (as `usize`) for transfer into the worklet realm.
    /// The returned pointer must be passed to [`unpack`](Self::unpack) exactly once.
    pub fn pack(self) -> usize {
        Box::into_raw(Box::new(self)) as usize
    }

    /// # Safety
    ///
    /// The `val` parameter must be a value previously returned by [`pack`](Self::pack) that has not
    /// already been unpacked. Using an invalid or already-consumed pointer is undefined behavior.
    pub unsafe fn unpack(val: usize) -> Self {
        *Box::from_raw(val as *mut _)
    }
}
