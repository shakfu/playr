//! Device output: rate negotiation, the ring buffer, and the realtime callback.
//!
//! Rate negotiation is the part that matters for fidelity. The stream is opened
//! at the file's own sample rate whenever the device offers it, so a 44.1kHz
//! track reaches the device without passing through a resampler at all.

use std::any::Any;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{
    Device, DeviceId, ErrorKind, SampleFormat, StreamConfig, SupportedStreamConfig,
    SupportedStreamConfigRange,
};

use super::bus::{Bus, BusControl, Cue, Handover};
use super::decode::Spec;
use super::eq::{Eq, Gains};
use super::meter::Meter;

/// How much audio the ring holds. Two seconds is enough to ride out scheduler
/// jitter and a slow disk without making seek feel laggy.
const BUFFER_SECONDS: u32 = 2;

#[derive(Debug)]
pub enum OutputError {
    NoDevice,
    /// No device has the ID asked for; `available` lists those that do.
    NotFound {
        want: String,
        available: Vec<String>,
    },
    /// Another program holds the device, as PipeWire holds a `hw:` device.
    Busy,
    NoConfig,
    Build(String),
}

impl std::fmt::Display for OutputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OutputError::NoDevice => write!(f, "no audio output device"),
            OutputError::NotFound { want, available } => {
                write!(f, "no output device {want}; `playr devices` lists them")?;
                if !available.is_empty() {
                    write!(f, ":")?;
                }
                available.iter().try_for_each(|id| write!(f, "\n  {id}"))
            }
            OutputError::Busy => write!(
                f,
                "the output device is busy; another program, such as PipeWire or PulseAudio, holds it"
            ),
            OutputError::NoConfig => write!(f, "device offers no usable output format"),
            OutputError::Build(s) => write!(f, "could not open audio stream: {s}"),
        }
    }
}

impl std::error::Error for OutputError {}

impl OutputError {
    /// `e` from opening a stream, as [`OutputError::Busy`] where it says so.
    fn build(e: cpal::Error) -> Self {
        match e.kind() {
            ErrorKind::DeviceBusy => OutputError::Busy,
            _ => OutputError::Build(e.to_string()),
        }
    }
}

/// What a device reports while its stream runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceEvent {
    /// The stream cannot continue: the device is gone, or the stream must be rebuilt.
    Lost(String),
    /// The system moved the stream to another device, and it keeps playing.
    Rerouted,
    /// Any other error; the stream may still be playing.
    Error(String),
}

impl From<cpal::Error> for DeviceEvent {
    fn from(e: cpal::Error) -> Self {
        match e.kind() {
            ErrorKind::DeviceChanged => DeviceEvent::Rerouted,
            ErrorKind::DeviceNotAvailable
            | ErrorKind::HostUnavailable
            | ErrorKind::StreamInvalidated => DeviceEvent::Lost(e.to_string()),
            _ => DeviceEvent::Error(e.to_string()),
        }
    }
}

/// An output device the engine plays to.
///
/// The engine owns the ring buffer and the pause state; a backend only chooses
/// a format and runs a stream that drains the ring. [`Cpal`] is the real one.
/// Tests supply a fake, which can fail on demand.
pub trait Backend: Send + 'static {
    /// Chooses an output format for `src`.
    fn negotiate(&self, src: Spec) -> Result<Plan, OutputError>;

    /// Starts a stream per `plan` that plays `consumer` and `bus` through
    /// [`render`], sending device events to `events`. Dropping the result
    /// stops it.
    fn start(
        &self,
        plan: Plan,
        consumer: rtrb::Consumer<f32>,
        bus: Bus,
        shared: Arc<Shared>,
        events: Sender<DeviceEvent>,
    ) -> Result<Box<dyn Any>, OutputError>;
}

/// A cpal output device.
pub struct Cpal(pub Device);

impl Backend for Cpal {
    fn negotiate(&self, src: Spec) -> Result<Plan, OutputError> {
        negotiate(&self.0, src)
    }

    fn start(
        &self,
        plan: Plan,
        consumer: rtrb::Consumer<f32>,
        bus: Bus,
        shared: Arc<Shared>,
        events: Sender<DeviceEvent>,
    ) -> Result<Box<dyn Any>, OutputError> {
        let config = StreamConfig {
            channels: plan.channels,
            sample_rate: plan.rate,
            buffer_size: cpal::BufferSize::Default,
        };
        let device = &self.0;
        let stream = match plan.format {
            SampleFormat::F32 => {
                build::<f32>(device, &config, consumer, bus, shared, events, |v| v)
            }
            SampleFormat::F64 => {
                build::<f64>(device, &config, consumer, bus, shared, events, |v| v as f64)
            }
            SampleFormat::I32 => {
                build::<i32>(device, &config, consumer, bus, shared, events, to_i32)
            }
            SampleFormat::I24 => {
                build::<cpal::I24>(device, &config, consumer, bus, shared, events, |v| {
                    cpal::I24::new_unchecked(to_i24(v))
                })
            }
            SampleFormat::I16 => {
                build::<i16>(device, &config, consumer, bus, shared, events, to_i16)
            }
            SampleFormat::U16 => {
                build::<u16>(device, &config, consumer, bus, shared, events, to_u16)
            }
            other => {
                return Err(OutputError::Build(format!(
                    "unsupported sample format {other:?}"
                )))
            }
        }?;
        // The device runs continuously; silence is produced in the callback
        // when paused. See `Shared::paused`.
        stream.play().map_err(OutputError::build)?;
        Ok(Box::new(stream))
    }
}

/// The device ID that names [`Null`]. ALSA's own `null` device is a real one.
pub const NONE: &str = "none";

/// No device: a thread renders 10 ms every 10 ms and discards it, so
/// playback runs in real time on a machine with no audio, as CI runners are.
pub struct Null;

/// Stops a [`Null`] stream's thread when dropped.
struct NullStream(Arc<AtomicBool>);

impl Drop for NullStream {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

impl Backend for Null {
    fn negotiate(&self, src: Spec) -> Result<Plan, OutputError> {
        Ok(Plan {
            rate: if src.rate == 0 { 48_000 } else { src.rate },
            channels: 2,
            format: SampleFormat::F32,
        })
    }

    fn start(
        &self,
        plan: Plan,
        mut consumer: rtrb::Consumer<f32>,
        mut bus: Bus,
        shared: Arc<Shared>,
        _events: Sender<DeviceEvent>,
    ) -> Result<Box<dyn Any>, OutputError> {
        use std::time::{Duration, Instant};
        const CHUNK: Duration = Duration::from_millis(10);
        let running = Arc::new(AtomicBool::new(true));
        let alive = running.clone();
        std::thread::Builder::new()
            .name("playr-null-output".into())
            .spawn(move || {
                let channels = plan.channels as usize;
                let mut buf = vec![0.0f32; (plan.rate / 100) as usize * channels];
                let mut eq = Eq::new(plan.rate, plan.channels);
                let mut meter = Meter::new(plan.rate, plan.channels);
                // Due by the clock, so late wakes do not slow playback.
                let mut due = Instant::now();
                while alive.load(Ordering::Relaxed) {
                    while due <= Instant::now() {
                        render(
                            &mut buf,
                            &mut consumer,
                            &mut bus,
                            &shared,
                            &mut eq,
                            &mut meter,
                            plan.channels as u64,
                            |v| v,
                        );
                        due += CHUNK;
                    }
                    std::thread::sleep(due.saturating_duration_since(Instant::now()));
                }
            })
            .map_err(|e| OutputError::Build(e.to_string()))?;
        Ok(Box::new(NullStream(running)))
    }
}

/// The format the device will actually be opened in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    pub rate: u32,
    pub channels: u16,
    pub format: SampleFormat,
}

impl Plan {
    /// True when the source must be rate-converted to reach the device.
    pub fn needs_resample(&self, src: Spec) -> bool {
        src.rate != 0 && src.rate != self.rate
    }
}

/// Chooses an output format for `src` on `device`. See [`choose`].
pub fn negotiate(device: &Device, src: Spec) -> Result<Plan, OutputError> {
    let ranges: Vec<SupportedStreamConfigRange> = device
        .supported_output_configs()
        .map_err(|e| match e.kind() {
            ErrorKind::DeviceBusy => OutputError::Busy,
            _ => OutputError::NoConfig,
        })?
        .collect();
    choose(&ranges, device.default_output_config().ok(), src).ok_or(OutputError::NoConfig)
}

/// Chooses an output format for `src`, preferring the source's own sample rate.
///
/// Preference order: exact rate and channel count, then exact rate with a
/// different channel count, then the device default. Sample rate is ranked
/// above channel count because resampling colours the signal while channel
/// remapping does not. Returns `None` when no offered format can be written.
pub fn choose(
    ranges: &[SupportedStreamConfigRange],
    default: Option<SupportedStreamConfig>,
    src: Spec,
) -> Option<Plan> {
    let want_ch = if src.channels == 0 { 2 } else { src.channels };
    let supports = |r: &SupportedStreamConfigRange, rate: u32| {
        r.min_sample_rate() <= rate && rate <= r.max_sample_rate()
    };
    let usable: Vec<_> = ranges
        .iter()
        .filter_map(|r| format_rank(r.sample_format()).map(|rank| (rank, r)))
        .collect();
    let plan = |r: &SupportedStreamConfigRange, rate| Plan {
        rate,
        channels: r.channels(),
        format: r.sample_format(),
    };

    if src.rate != 0 {
        // Exact rate, exact channels.
        let exact = usable
            .iter()
            .filter(|(_, r)| r.channels() == want_ch && supports(r, src.rate))
            .min_by_key(|(rank, _)| *rank);
        if let Some((_, r)) = exact {
            return Some(plan(r, src.rate));
        }

        // Exact rate, any channel count. Remapping channels is lossless enough
        // to be preferable to resampling.
        let by_rate = usable
            .iter()
            .filter(|(_, r)| supports(r, src.rate))
            .min_by_key(|(rank, r)| (*rank, r.channels().abs_diff(want_ch)));
        if let Some((_, r)) = by_rate {
            return Some(plan(r, src.rate));
        }
    }

    let default = default?;
    if format_rank(default.sample_format()).is_some() {
        return Some(Plan {
            rate: default.sample_rate(),
            channels: default.channels(),
            format: default.sample_format(),
        });
    }
    // The default format cannot be written; keep its rate in one that can.
    usable
        .iter()
        .filter(|(_, r)| supports(r, default.sample_rate()))
        .min_by_key(|(rank, r)| (*rank, r.channels().abs_diff(default.channels())))
        .map(|(_, r)| plan(r, default.sample_rate()))
}

/// Rank of a format the output can write, best first; `None` if it cannot.
///
/// Floats first: the decoder produces f32, so they need no quantisation.
/// Integers follow by width, widest first.
fn format_rank(f: SampleFormat) -> Option<u8> {
    match f {
        SampleFormat::F32 => Some(0),
        SampleFormat::F64 => Some(1),
        SampleFormat::I32 => Some(2),
        SampleFormat::I24 => Some(3),
        SampleFormat::I16 => Some(4),
        SampleFormat::U16 => Some(5),
        _ => None,
    }
}

/// The output device `want` names, or the host default for `None`.
///
/// `want` is a cpal device ID, `<host>:<id>` as `playr devices` prints it.
/// Without a known host in front, as in `hw:2,0`, it is an ID on the default
/// host.
pub fn device(want: Option<&str>) -> Result<Device, OutputError> {
    let Some(want) = want else {
        return cpal::default_host()
            .default_output_device()
            .ok_or(OutputError::NoDevice);
    };
    let (host, id) = match want.parse::<DeviceId>() {
        Ok(id) => (cpal::host_from_id(id.host()).ok(), id),
        Err(_) => (None, DeviceId::new(cpal::default_host().id(), want)),
    };
    let host = host.unwrap_or_else(cpal::default_host);
    // The exact ID first: cpal 0.18.2's ALSA lookup appends `,DEV=0` to an ID
    // with a card and no device, so it misses `sysdefault:CARD=X`, which it lists.
    let exact = host
        .output_devices()
        .ok()
        .and_then(|mut all| all.find(|d| d.id().ok().as_ref() == Some(&id)));
    exact
        .or_else(|| host.device_by_id(&id))
        .ok_or_else(|| OutputError::NotFound {
            want: want.to_owned(),
            available: devices()
                .map(|all| all.into_iter().map(|d| d.id).collect())
                .unwrap_or_default(),
        })
}

/// An output device as `playr devices` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    /// What `--device` and the `device` setting take.
    pub id: String,
    pub name: String,
    pub default: bool,
}

/// The default host's output devices, without the duplicates [`by_index`]
/// finds.
pub fn devices() -> Result<Vec<DeviceInfo>, OutputError> {
    let host = cpal::default_host();
    let default = host.default_output_device().and_then(|d| d.id().ok());
    let all = host
        .output_devices()
        .map_err(|e| OutputError::Build(e.to_string()))?;
    Ok(all
        .filter_map(|d| describe(&d, default.as_ref()))
        .filter(|d| !by_index(&d.id))
        .collect())
}

/// The PipeWire sink `device` plays to, by its description, when it goes
/// through PipeWire: `alsa:pipewire`, or `alsa:default` while PipeWire
/// serves it. Asks `wpctl`, and gives up after 500 ms.
pub fn pipewire_sink(device: &DeviceInfo) -> Option<String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let routed = device.id == "alsa:pipewire"
        || (device.id == "alsa:default" && device.name.contains("PipeWire"));
    if !routed {
        return None;
    }
    let mut child = Command::new("wpctl")
        .args(["inspect", "@DEFAULT_AUDIO_SINK@"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // Polled, as `:device` runs on the interface's thread. The output is
    // a few KB, under a pipe's buffer, so the child cannot block on it.
    let deadline = Instant::now() + Duration::from_millis(500);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let mut text = String::new();
    child.stdout.take()?.read_to_string(&mut text).ok()?;
    status.success().then(|| sink_description(&text)).flatten()
}

/// `node.description` from `wpctl inspect` output.
pub fn sink_description(inspect: &str) -> Option<String> {
    inspect.lines().find_map(|line| {
        let line = line.trim_start().trim_start_matches('*').trim_start();
        let value = line.strip_prefix("node.description = ")?;
        Some(value.trim().trim_matches('"').to_owned()).filter(|v| !v.is_empty())
    })
}

/// The index of `used` in `all`, appended first when the listing left it
/// out, as it leaves out a device named by card index.
pub fn place(all: &mut Vec<DeviceInfo>, used: DeviceInfo) -> usize {
    all.iter().position(|d| d.id == used.id).unwrap_or_else(|| {
        all.push(used);
        all.len() - 1
    })
}

/// `device` as `playr devices` lists it, or `None` when it has no ID.
pub fn info(device: &Device) -> Option<DeviceInfo> {
    let default = cpal::default_host()
        .default_output_device()
        .and_then(|d| d.id().ok());
    let mine = describe(device, default.as_ref())?;
    // The listing's name: cpal names the default device it hands back
    // "Default Audio Device", not as it lists the same ID.
    let listed = devices()
        .ok()
        .and_then(|all| all.into_iter().find(|d| d.id == mine.id));
    Some(listed.unwrap_or(mine))
}

fn describe(device: &Device, default: Option<&DeviceId>) -> Option<DeviceInfo> {
    let id = device.id().ok()?;
    let name = device
        .description()
        .map_or_else(|_| String::new(), |n| n.name().to_owned());
    Some(DeviceInfo {
        default: Some(&id) == default,
        id: id.to_string(),
        name,
    })
}

/// Whether `id` names an ALSA card by index, as `CARD=2`, which ALSA lists
/// beside the same device by name. Card indices can change at boot, so
/// names are the ones to keep.
pub fn by_index(id: &str) -> bool {
    id.split([':', ','])
        .filter_map(|part| part.strip_prefix("CARD="))
        .any(|card| !card.is_empty() && card.bytes().all(|b| b.is_ascii_digit()))
}

/// State the realtime callback shares with the rest of the player.
///
/// All of it is atomic: the callback must never take a lock.
pub struct Shared {
    /// Frames handed to the device since the last reset. This is the audible
    /// position, as distinct from how far the decoder has read ahead.
    pub frames_out: AtomicU64,
    /// Playback gain, as f32 bits.
    volume: AtomicU32,
    /// The gain the callback reached at the end of its last call, as f32
    /// bits. Only the callback writes it; it ramps from here to `volume`.
    applied: AtomicU32,
    /// When set, the callback emits silence and consumes nothing.
    ///
    /// Pausing is done here rather than with `Stream::pause` because ALSA
    /// devices commonly reject `snd_pcm_pause` (errno 77), and stopping the
    /// device also risks a click on resume.
    pub paused: AtomicBool,
    /// Set by [`Output::fade_out`] and [`Output::fade_in`]: the callback ramps
    /// the player to silence, or back from it, over one call.
    pub fade: AtomicBool,
    /// Set by the callback once a faded pause has reached silence, and
    /// cleared when it plays again. Only the callback writes it.
    pub faded: AtomicBool,
    /// Silences the callback as `paused` does, while the engine refills a ring
    /// that a seek emptied or a new stream started with. A device started on
    /// the first few frames underruns when the engine is late with the next.
    pub priming: AtomicBool,
    /// Output sample rate, for converting `frames_out` into a time.
    pub position_rate: AtomicU32,
    /// `frames_out` value at which the current track began.
    pub track_start: AtomicU64,
    /// Frames to add to the position, set when seeking.
    ///
    /// A seek resets `frames_out` to zero while playback is actually partway
    /// into the track. This carries the difference.
    /// It is an addition rather than a negative `track_start` because these are
    /// unsigned: a wrapped subtraction reads back as a clamp to zero.
    pub position_offset: AtomicU64,
    /// Playback speed, as f32 bits, for turning device time into track time.
    speed_bits: AtomicU32,
    /// Raised by the engine to have the callback discard everything buffered.
    pub flush_requested: AtomicU64,
    /// The last `flush_requested` value the callback has acted on.
    pub flush_done: AtomicU64,
    /// The last `flush_requested` whose position the engine has reset.
    ///
    /// The callback raises `flush_done` as soon as it discards, but
    /// `frames_out`, `track_start` and `position_offset` still describe the
    /// audio from before the seek until the engine's next pass. A position
    /// read in between was the one from before it, so a reader holds the seek
    /// target until this catches up.
    pub flush_applied: AtomicU64,
    /// Where the latest seek resumes, in nanoseconds, which is the position
    /// until the callback has acted on its flush.
    pub seek_target: AtomicU64,
    /// Momentary loudness of what was last played, in LUFS, as f32 bits.
    momentary_bits: AtomicU32,
    /// Largest sample magnitude played since it was last taken, as f32 bits.
    peak_bits: AtomicU32,
    /// The same of the master: the player after its volume, with the sources.
    master_peak_bits: AtomicU32,
    /// Callbacks whose master the recording ring had no room for.
    pub rec_dropped: Arc<AtomicU64>,
    /// The tone control's gains, which the callback applies.
    pub eq: Gains,
    /// The open stream's channels; 0 with none open.
    pub out_channels: AtomicU32,
    /// How many times the device has been lost.
    pub lost: AtomicU64,
    /// Commands sent to the engine, and those it has acted on and published.
    pub sent: AtomicU64,
    pub taken: AtomicU64,
    /// The `frames_out` the player hands over to a source at, or
    /// [`NO_HANDOVER`]. Stored last, after `handover_id` and `handover`.
    pub handover_at: AtomicU64,
    /// The source a handover starts.
    pub handover_id: AtomicU64,
    /// Where the last handover got to, a [`Handover`] as `u8`.
    pub handover: AtomicU8,
    /// Raised by the callback when it pauses for a handover; the engine
    /// lowers it and pauses too.
    pub handed: AtomicBool,
}

/// `Shared::handover_at` with no handover armed.
pub const NO_HANDOVER: u64 = u64::MAX;

impl Shared {
    pub fn new() -> Self {
        Shared {
            frames_out: AtomicU64::new(0),
            volume: AtomicU32::new(1.0f32.to_bits()),
            applied: AtomicU32::new(1.0f32.to_bits()),
            paused: AtomicBool::new(false),
            fade: AtomicBool::new(false),
            faded: AtomicBool::new(false),
            priming: AtomicBool::new(false),
            position_rate: AtomicU32::new(0),
            track_start: AtomicU64::new(0),
            position_offset: AtomicU64::new(0),
            speed_bits: AtomicU32::new(1.0f32.to_bits()),
            flush_requested: AtomicU64::new(0),
            flush_done: AtomicU64::new(0),
            flush_applied: AtomicU64::new(0),
            seek_target: AtomicU64::new(0),
            momentary_bits: AtomicU32::new(f32::NEG_INFINITY.to_bits()),
            peak_bits: AtomicU32::new(0),
            master_peak_bits: AtomicU32::new(0),
            rec_dropped: Arc::default(),
            eq: Gains::default(),
            out_channels: AtomicU32::new(0),
            lost: AtomicU64::new(0),
            sent: AtomicU64::new(0),
            taken: AtomicU64::new(0),
            handover_at: AtomicU64::new(NO_HANDOVER),
            handover_id: AtomicU64::new(0),
            handover: AtomicU8::new(Handover::None as u8),
            handed: AtomicBool::new(false),
        }
    }

    /// Momentary loudness in LUFS, or `None` below [`meter::SILENCE_LUFS`](super::meter::SILENCE_LUFS).
    pub fn loudness(&self) -> Option<f32> {
        let lufs = f32::from_bits(self.momentary_bits.load(Ordering::Relaxed));
        (lufs >= super::meter::SILENCE_LUFS).then_some(lufs)
    }

    /// The largest sample magnitude played since the last call, which resets it.
    pub fn take_peak(&self) -> f32 {
        f32::from_bits(self.peak_bits.swap(0, Ordering::Relaxed))
    }

    /// The largest magnitude of the master since the last call, which resets
    /// it: what the device was sent, before the cue's routing.
    pub fn take_master_peak(&self) -> f32 {
        f32::from_bits(self.master_peak_bits.swap(0, Ordering::Relaxed))
    }

    pub fn volume(&self) -> f32 {
        f32::from_bits(self.volume.load(Ordering::Relaxed))
    }

    pub fn set_volume(&self, v: f32) {
        self.volume
            .store(v.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn speed(&self) -> f64 {
        f32::from_bits(self.speed_bits.load(Ordering::Relaxed)) as f64
    }

    pub fn set_speed(&self, v: f64) {
        self.speed_bits
            .store((v as f32).to_bits(), Ordering::Relaxed);
    }
}

impl Default for Shared {
    fn default() -> Self {
        Self::new()
    }
}

/// An open output stream, the producer end of its ring buffer, and the end
/// that attaches sources to its bus.
pub struct Output {
    _stream: Box<dyn Any>,
    pub producer: rtrb::Producer<f32>,
    pub(crate) bus: BusControl,
    pub plan: Plan,
    pub capacity: usize,
    pub shared: Arc<Shared>,
}

impl Output {
    /// Opens a stream on `backend` per `plan`, with a two second ring. Its
    /// bus starts empty, and sends its sources to `home` when it closes.
    ///
    /// It plays or stays silent as `shared.paused` already says.
    pub(crate) fn open(
        backend: &dyn Backend,
        plan: Plan,
        shared: Arc<Shared>,
        events: Sender<DeviceEvent>,
        home: Sender<Vec<super::bus::Attached>>,
    ) -> Result<Self, OutputError> {
        let capacity = (plan.rate * BUFFER_SECONDS) as usize * plan.channels as usize;
        let (producer, consumer) = rtrb::RingBuffer::<f32>::new(capacity);
        let (bus, control) = Bus::new(Some(home));
        let stream = backend.start(plan, consumer, bus, shared.clone(), events)?;
        Ok(Output {
            _stream: stream,
            producer,
            bus: control,
            plan,
            capacity,
            shared,
        })
    }

    /// Plays at once at the volume, as a new track or a one-shot must.
    pub fn play(&self) {
        self.shared.fade.store(false, Ordering::Relaxed);
        self.shared.paused.store(false, Ordering::Release);
    }

    /// Plays, ramping up from silence over one callback after a
    /// [`Self::fade_out`].
    pub fn fade_in(&self) {
        self.shared.fade.store(true, Ordering::Relaxed);
        self.shared.paused.store(false, Ordering::Release);
    }

    /// Silences the player at once, as a cued track must be.
    pub fn pause(&self) {
        self.shared.fade.store(false, Ordering::Relaxed);
        self.shared.paused.store(true, Ordering::Release);
    }

    /// Pauses over one callback, from the volume to silence, so it does not
    /// click.
    pub fn fade_out(&self) {
        self.shared.fade.store(true, Ordering::Relaxed);
        self.shared.paused.store(true, Ordering::Release);
    }

    /// Frames currently sitting in the ring, not yet played.
    pub fn buffered_frames(&self) -> usize {
        (self.capacity - self.producer.slots()) / self.plan.channels as usize
    }

    pub fn is_drained(&self) -> bool {
        self.buffered_frames() == 0
    }
}

/// Builds a cpal stream. `conv` maps a gain-applied f32 sample to the device type.
#[allow(clippy::too_many_arguments)]
fn build<T>(
    device: &Device,
    config: &StreamConfig,
    mut consumer: rtrb::Consumer<f32>,
    mut bus: Bus,
    shared: Arc<Shared>,
    events: Sender<DeviceEvent>,
    conv: fn(f32) -> T,
) -> Result<cpal::Stream, OutputError>
where
    T: cpal::SizedSample + Send + 'static,
{
    let channels = config.channels as u64;
    let mut meter = Meter::new(config.sample_rate, config.channels);
    let mut eq = Eq::new(config.sample_rate, config.channels);
    device
        .build_output_stream::<T, _, _>(
            *config,
            move |out: &mut [T], _| {
                render(
                    out,
                    &mut consumer,
                    &mut bus,
                    &shared,
                    &mut eq,
                    &mut meter,
                    channels,
                    conv,
                )
            },
            // Printing here would draw over the interface.
            move |e| {
                let _ = events.send(e.into());
            },
            None,
        )
        .map_err(OutputError::build)
}

/// Fills `out` from the ring, applies the tone control, meters it, adds the
/// bus's sources, and counts the frames played.
///
/// The body of every output callback, so it must not lock or allocate. The
/// player is silent while paused or priming, and on underrun rather than
/// repeating stale samples, which would click; the sources play on. Metering
/// is the player's, after the tone control and before the volume, so it
/// describes what plays, ReplayGain and EQ included, rather than the volume
/// setting. With no sources the output is the player's, sample for sample.
#[allow(clippy::too_many_arguments)]
pub fn render<T>(
    out: &mut [T],
    consumer: &mut rtrb::Consumer<f32>,
    bus: &mut Bus,
    shared: &Shared,
    eq: &mut Eq,
    meter: &mut Meter,
    channels: u64,
    conv: fn(f32) -> T,
) {
    // Before the pause check, so a seek while paused still discards.
    let requested = shared.flush_requested.load(Ordering::Relaxed);
    if requested != shared.flush_done.load(Ordering::Relaxed) {
        if let Ok(chunk) = consumer.read_chunk(consumer.slots()) {
            chunk.commit_all();
        }
        shared.flush_done.store(requested, Ordering::Relaxed);
        if shared.handover_at.swap(NO_HANDOVER, Ordering::Relaxed) != NO_HANDOVER {
            shared
                .handover
                .store(Handover::Cancelled as u8, Ordering::Relaxed);
        }
    }
    bus.commands();
    let ch = channels as usize;
    let frames = out.len() / ch;
    let paused = shared.paused.load(Ordering::Acquire);
    let priming = shared.priming.load(Ordering::Relaxed);
    let fade = shared.fade.load(Ordering::Relaxed);
    let faded = shared.faded.load(Ordering::Relaxed);
    // A faded pause plays one more call, down to silence.
    let fading = paused && !priming && fade && !faded;
    let silent = (paused || priming) && !fading;
    let to = if fading { 0.0 } else { shared.volume() };
    // Ramped across the call, so a volume change does not step. Out of a
    // faded pause, `fade_in` ramps up from silence and `play` starts at `to`.
    let mut from = f32::from_bits(shared.applied.load(Ordering::Relaxed));
    if faded && !silent {
        shared.faded.store(false, Ordering::Relaxed);
        from = if fade { 0.0 } else { to };
    }
    if fading {
        shared.faded.store(true, Ordering::Relaxed);
    }
    if !bus.is_empty() || bus.recording() {
        return mixed(
            out, consumer, bus, shared, eq, meter, ch, conv, !silent, from, to,
        );
    }
    if silent {
        out.iter_mut().for_each(|slot| *slot = conv(0.0));
        return;
    }
    let step = (to - from) / frames.max(1) as f32;
    eq.follow(shared.eq.get());
    // Whole frames, counted once: the engine pushes whole frames, but a pop
    // that found the ring empty and then saw a push land mid-callback would
    // start a frame on the wrong channel, and swap channels from there on.
    let filled = consumer.slots().min(out.len()) / channels as usize * channels as usize;
    let mut master = 0.0f32;
    for (i, slot) in out.iter_mut().enumerate() {
        let s = match i < filled {
            true => consumer.pop().unwrap_or(0.0),
            false => 0.0,
        };
        let s = eq.process(s);
        if let Some(lufs) = meter.sample(s) {
            shared
                .momentary_bits
                .store(lufs.to_bits(), Ordering::Relaxed);
        }
        let left = frames.saturating_sub(i / ch + 1);
        let s = s * (to - step * left as f32);
        master = master.max(s.abs());
        *slot = conv(s);
    }
    shared
        .master_peak_bits
        .fetch_max(master.to_bits(), Ordering::Relaxed);
    shared.applied.store(to.to_bits(), Ordering::Relaxed);
    let peak = meter.take_peak();
    // The reader resets it to zero, so a plain store could undo a higher peak.
    // A peak is never negative or NaN, and such floats order as their bits.
    shared
        .peak_bits
        .fetch_max(peak.to_bits(), Ordering::Relaxed);
    shared
        .frames_out
        .fetch_add(filled as u64 / channels, Ordering::Relaxed);
}

/// [`render`] with sources attached: the master is the player, silent unless
/// `playing`, ramped from `from` to `to`, plus the sources' main, frame by frame, routed
/// with the cue.
/// The player's channels past the second pass through.
#[allow(clippy::too_many_arguments)]
fn mixed<T>(
    out: &mut [T],
    consumer: &mut rtrb::Consumer<f32>,
    bus: &mut Bus,
    shared: &Shared,
    eq: &mut Eq,
    meter: &mut Meter,
    ch: usize,
    conv: fn(f32) -> T,
    playing: bool,
    from: f32,
    to: f32,
) {
    let frames = out.len() / ch;
    let step = (to - from) / frames.max(1) as f32;
    let mut filled = match playing {
        true => consumer.slots().min(out.len()) / ch * ch,
        false => 0,
    };
    // The player stops on the handover's frame, so pops none after it.
    if let Some(k) = handover_frame(bus, shared, filled / ch) {
        filled = k * ch;
    }
    if playing {
        eq.follow(shared.eq.get());
    }
    let recording = bus.record_room(frames);
    if bus.recording() && !recording {
        shared.rec_dropped.fetch_add(1, Ordering::Relaxed);
    }
    let mut peak = 0.0f32;
    for (frame, o) in out.chunks_exact_mut(ch).enumerate() {
        let mut player = [0.0f32; 2];
        for (c, slot) in o.iter_mut().enumerate() {
            let i = frame * ch + c;
            let mut s = 0.0;
            if playing {
                s = match i < filled {
                    true => consumer.pop().unwrap_or(0.0),
                    false => 0.0,
                };
                s = eq.process(s);
                if let Some(lufs) = meter.sample(s) {
                    shared
                        .momentary_bits
                        .store(lufs.to_bits(), Ordering::Relaxed);
                }
                s *= to - step * frames.saturating_sub(frame + 1) as f32;
            }
            match c {
                0 | 1 => player[c] = s,
                _ => *slot = conv(s),
            }
        }
        let (main, cue, route) = bus.frame(frame, frames);
        let m = match ch {
            1 => [player[0] + main[0], player[0] + main[1]],
            _ => [player[0] + main[0], player[1] + main[1]],
        };
        peak = peak.max(m[0].abs()).max(m[1].abs());
        if recording {
            bus.record(m);
        }
        if ch == 1 {
            o[0] = conv((m[0] + m[1]) / 2.0);
            continue;
        }
        match route {
            Cue::None => {
                o[0] = conv(m[0]);
                o[1] = conv(m[1]);
            }
            Cue::Channels { .. } if ch >= 4 => {
                for (slot, v) in o.iter_mut().zip([m[0], m[1], cue[0], cue[1]]) {
                    *slot = conv(v);
                }
            }
            Cue::Split { swap } | Cue::Channels { swap } => {
                let (l, r) = ((m[0] + m[1]) / 2.0, (cue[0] + cue[1]) / 2.0);
                let (a, b) = if swap { (r, l) } else { (l, r) };
                o[0] = conv(a);
                o[1] = conv(b);
            }
        }
    }
    shared
        .master_peak_bits
        .fetch_max(peak.to_bits(), Ordering::Relaxed);
    if playing {
        shared.applied.store(to.to_bits(), Ordering::Relaxed);
        let peak = meter.take_peak();
        shared
            .peak_bits
            .fetch_max(peak.to_bits(), Ordering::Relaxed);
        shared
            .frames_out
            .fetch_add(filled as u64 / ch as u64, Ordering::Relaxed);
    }
}

/// The frame of this callback a handover falls on, among the `frames` the
/// player plays in it. On that frame the player pauses and the bus starts
/// the handover's source. A frame already behind the device is missed.
fn handover_frame(bus: &mut Bus, shared: &Shared, frames: usize) -> Option<usize> {
    let at = shared.handover_at.load(Ordering::Acquire);
    if at == NO_HANDOVER {
        return None;
    }
    let base = shared.frames_out.load(Ordering::Relaxed);
    let id = shared.handover_id.load(Ordering::Relaxed);
    let missed = at < base || !bus.has(id);
    if !missed && at - base >= frames as u64 {
        return None;
    }
    shared.handover_at.store(NO_HANDOVER, Ordering::Relaxed);
    let reached = match missed {
        true => Handover::Missed,
        false => Handover::Done,
    };
    shared.handover.store(reached as u8, Ordering::Relaxed);
    if missed {
        return None;
    }
    let k = (at - base) as usize;
    bus.start_at(id, k);
    // Cut on the frame, not faded: the source takes over there.
    shared.fade.store(false, Ordering::Relaxed);
    shared.paused.store(true, Ordering::Relaxed);
    shared.handed.store(true, Ordering::Relaxed);
    Some(k)
}

/// Maps interleaved audio from `src_ch` channels to `dst_ch`, appending to `out`.
///
/// Mono fans out to every channel; extra source channels beyond the device's
/// count are dropped. Downmixing properly would need per-layout coefficients,
/// which is not worth it until something actually plays 5.1.
/// What may change a sample between the file and the device, in words;
/// empty when the device receives the file's samples exactly. `device` is
/// the ID played to, `bits` the file's integer width, `None` for a lossy
/// or float file, and `shared` whether the tape or the decks mix into the
/// same output.
pub fn inexact(
    device: &str,
    status: &super::Status,
    volume: f32,
    eq: [f32; 3],
    bits: Option<u8>,
    shared: bool,
) -> Vec<&'static str> {
    let mut why = Vec::new();
    // Only ALSA's `hw:` bypasses every conversion; `plughw:`, `default` and
    // the other hosts' shared modes reach a mixer or a converter.
    let direct = device
        .strip_prefix("alsa:")
        .unwrap_or(device)
        .starts_with("hw:");
    if !direct {
        why.push("the device is shared, so the system may convert");
    }
    if status.resampling {
        why.push("resampling");
    }
    if status.gain_db.is_some_and(|g| g != 0.0) {
        why.push("ReplayGain");
    }
    if volume != 1.0 {
        why.push("volume below full");
    }
    if eq != [0.0; 3] {
        why.push("EQ");
    }
    if status.fading {
        why.push("fades");
    }
    if shared {
        why.push("the tape or decks share the output");
    }
    let width = match status.output_format {
        Some(SampleFormat::I16 | SampleFormat::U16) => Some(16),
        Some(SampleFormat::I24 | SampleFormat::F32) => Some(24),
        Some(SampleFormat::I32) => Some(32),
        Some(SampleFormat::F64) => Some(53),
        _ => None,
    };
    match (width, bits) {
        (None, _) => why.push("an output format playr cannot pass through exactly"),
        (Some(w), Some(b)) if u32::from(b) > w => why.push("fewer bits than the file"),
        _ => {}
    }
    why
}

// The integer formats scale by a power of two, as decoders divide by one,
// so an integer source within the format's width plays exactly as stored.
// The positive full scale, which no integer reaches, clips to the maximum.

/// A sample as 16-bit PCM.
pub fn to_i16(v: f32) -> i16 {
    (v * 32_768.0).round().clamp(-32_768.0, 32_767.0) as i16
}

/// A sample as unsigned 16-bit PCM: [`to_i16`] offset by half the range.
pub fn to_u16(v: f32) -> u16 {
    (to_i16(v) as u16) ^ 0x8000
}

/// A sample as 24-bit PCM, in an `i32`.
pub fn to_i24(v: f32) -> i32 {
    (f64::from(v) * 8_388_608.0)
        .round()
        .clamp(-8_388_608.0, 8_388_607.0) as i32
}

/// A sample as 32-bit PCM; a 16- or 24-bit source fills its top bits.
pub fn to_i32(v: f32) -> i32 {
    (f64::from(v) * 2_147_483_648.0)
        .round()
        .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
}

pub fn remap_channels(input: &[f32], src_ch: usize, dst_ch: usize, out: &mut Vec<f32>) {
    if src_ch == dst_ch {
        out.extend_from_slice(input);
        return;
    }
    if src_ch == 0 || dst_ch == 0 {
        return;
    }
    for frame in input.chunks_exact(src_ch) {
        if src_ch == 1 {
            out.extend(std::iter::repeat_n(frame[0], dst_ch));
        } else {
            for c in 0..dst_ch {
                out.push(frame.get(c).copied().unwrap_or(0.0));
            }
        }
    }
}
