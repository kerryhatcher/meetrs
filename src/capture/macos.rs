//! macOS system-audio + microphone capture.
//!
//! One aggregate device = one global process tap (system audio, excluding our
//! own process to avoid feedback) + the chosen or default input device (mic), with
//! drift compensation on both legs. One IOProc on that aggregate means Core
//! Audio does the clock sync for us. See docs/research/rust-audio-macos.md,
//! which lives in git history rather than the working tree
//! for the sourcing behind every non-obvious choice below (isExclusive
//! inversion, mandatory dispatch queue, tap-only-aggregate zero-samples risk).
//!
//! With `Options::system_audio` off the tap is still part of the aggregate,
//! so the stream layout, clocking and mic-driven cycles are unchanged, but the
//! IOProc writes zeros in place of every tap sample: no system audio reaches
//! the ring, the meters or the files.
//!
//! CONTRACT (do not change):
//!   `pub fn start(ring_samples: usize, opts: &Options) -> Result<(CaptureInfo, rtrb::Consumer<f32>)>`
//!   `pub fn stop()`
//!   `pub fn list_input_devices() -> Result<DeviceList>`

use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::mem::MaybeUninit;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use anyhow::{Result, anyhow};
use block2::{DynBlock, RcBlock};
use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained};
use objc2::AnyThread;
use objc2_core_audio::{
    AudioDeviceCreateIOProcIDWithBlock, AudioDeviceDestroyIOProcID, AudioDeviceIOProcID,
    AudioDeviceStart, AudioDeviceStop, AudioHardwareCreateAggregateDevice,
    AudioHardwareCreateProcessTap, AudioHardwareDestroyAggregateDevice,
    AudioHardwareDestroyProcessTap, AudioObjectGetPropertyData, AudioObjectGetPropertyDataSize,
    AudioObjectID, AudioObjectPropertyAddress, AudioObjectPropertySelector, CATapDescription,
    CATapMuteBehavior, kAudioAggregateDeviceIsPrivateKey, kAudioAggregateDeviceMainSubDeviceKey,
    kAudioAggregateDeviceNameKey, kAudioAggregateDeviceSubDeviceListKey,
    kAudioAggregateDeviceTapAutoStartKey, kAudioAggregateDeviceTapListKey,
    kAudioAggregateDeviceUIDKey, kAudioDevicePermissionsError, kAudioDevicePropertyDeviceUID,
    kAudioDevicePropertyStreams, kAudioHardwarePropertyDefaultInputDevice,
    kAudioHardwarePropertyDevices, kAudioHardwarePropertyTranslatePIDToProcessObject,
    kAudioHardwarePropertyTranslateUIDToDevice, kAudioObjectPropertyElementMain,
    kAudioObjectPropertyName, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyScopeInput,
    kAudioObjectSystemObject, kAudioStreamPropertyVirtualFormat,
    kAudioSubDeviceDriftCompensationKey, kAudioSubDeviceUIDKey, kAudioSubTapDriftCompensationKey,
    kAudioSubTapUIDKey, kAudioTapPropertyFormat,
};
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, AudioStreamBasicDescription, AudioTimeStamp,
    kAudioFormatFlagIsFloat, kAudioFormatFlagIsNonInterleaved, kAudioFormatFlagIsPacked,
    kAudioFormatLinearPCM,
};
use objc2_core_foundation::{CFArray, CFBoolean, CFDictionary, CFRetained, CFString, CFType};
use objc2_foundation::{NSArray, NSNumber};

use super::{DeviceList, InputDevice, Options};
use crate::types::{CaptureInfo, SAMPLE_RATE};

/// UID prefix of the aggregate devices `start()` creates. They are private, so
/// they should never be listed, but one left behind by a crash is skipped too.
const AGGREGATE_UID_PREFIX: &str = "com.meetrs.aggregate.";

/// The IOProc block's exact `Fn` shape (must match `AudioDeviceIOBlock`).
type IoBlockDyn = dyn Fn(
    NonNull<AudioTimeStamp>,
    NonNull<AudioBufferList>,
    NonNull<AudioTimeStamp>,
    NonNull<AudioBufferList>,
    NonNull<AudioTimeStamp>,
);

/// Holds the IOProc block's retain until `stop()`.
///
/// `RcBlock`'s Drop impl is the whole reason to hold it; nothing reads out of
/// the tuple field.
struct SendBlock(
    #[expect(dead_code, reason = "held only for its Drop (the block release)")] RcBlock<IoBlockDyn>,
);
// SAFETY: RcBlock<F> has no Send/Sync impls (raw pointer inside). We never
// call it ourselves -- Core Audio does, via the pointer handed to
// AudioDeviceCreateIOProcIDWithBlock -- we only hold it so the retain stays
// alive until stop(), which may run on a different thread than start(). That
// retain/release is atomic at the ObjC-runtime level, so moving or sharing the
// handle across threads for that sole use is sound.
unsafe impl Send for SendBlock {}
// SAFETY: see the Send impl above; no method of the block is ever called
// through a shared reference.
unsafe impl Sync for SendBlock {}

struct State {
    tap_id: AudioObjectID,
    aggregate_id: AudioObjectID,
    io_proc_id: AudioDeviceIOProcID,
    // Kept alive only so they aren't dropped early; Core Audio retains its
    // own copies internally (per AudioDeviceCreateIOProcIDWithBlock's docs).
    _queue: DispatchRetained<DispatchQueue>,
    _block: SendBlock,
}

static STATE: OnceLock<Mutex<Option<State>>> = OnceLock::new();
static DROPPED_SAMPLES: AtomicU64 = AtomicU64::new(0);

// The IOProc drops a cycle silently in three cases, and all three present
// identically from outside: no samples arrive. Counting them is the difference
// between "the callback never ran" and "the callback ran and we threw it all
// away", which are completely different bugs. Relaxed ordering throughout: these
// are diagnostics read after the fact, never synchronization.
static IOPROC_CALLS: AtomicU64 = AtomicU64::new(0);
static SHAPE_MISMATCH: AtomicU64 = AtomicU64::new(0);
static EMPTY_CYCLES: AtomicU64 = AtomicU64::new(0);
/// `mNumberBuffers` from the most recent callback, so a shape mismatch can say
/// what the device actually handed us instead of just that it disagreed.
static LAST_N_BUFFERS: AtomicU64 = AtomicU64::new(0);
/// Buffer count `start()` discovered, i.e. what the callback demands.
static EXPECTED_N_BUFFERS: AtomicU64 = AtomicU64::new(0);

/// Samples dropped because the ring buffer was full. The writer should poll
/// this and surface `Status::Overrun` on increase.
pub fn dropped_samples() -> u64 {
    DROPPED_SAMPLES.load(Ordering::Relaxed)
}

/// Why the callback produced nothing, when it produced nothing.
#[derive(Debug, Clone, Copy)]
pub struct IoStats {
    /// Times Core Audio invoked the IOProc. Zero means the block was never
    /// registered or the device never started -- not a data problem at all.
    pub calls: u64,
    /// Cycles dropped because `mNumberBuffers` disagreed with the stream layout
    /// discovered in `start()`.
    pub shape_mismatch: u64,
    /// Cycles where every buffer was empty or null.
    pub empty: u64,
    /// `mNumberBuffers` last seen, for comparison against `expected_n_buffers`.
    pub last_n_buffers: u64,
    /// What the callback expects, fixed at `start()`.
    pub expected_n_buffers: u64,
}

pub fn io_stats() -> IoStats {
    IoStats {
        calls: IOPROC_CALLS.load(Ordering::Relaxed),
        shape_mismatch: SHAPE_MISMATCH.load(Ordering::Relaxed),
        empty: EMPTY_CYCLES.load(Ordering::Relaxed),
        last_n_buffers: LAST_N_BUFFERS.load(Ordering::Relaxed),
        expected_n_buffers: EXPECTED_N_BUFFERS.load(Ordering::Relaxed),
    }
}

/// Aggregate devices with more legs than this are refused rather than
/// silently truncated -- the realtime callback walks buffers with a plain
/// loop bound to this, not a heap allocation.
const MAX_STREAMS: usize = 8;

/// Tears down whatever partial state `start()` built up if it bails out
/// early. Every fallible step below registers its resource here first, so a
/// `?` anywhere just works instead of needing a bespoke cleanup block at
/// each call site (this used to be four copy-pasted unsafe blocks).
struct Guard {
    tap_id: Option<AudioObjectID>,
    aggregate_id: Option<AudioObjectID>,
    io_proc: Option<(AudioObjectID, AudioDeviceIOProcID)>,
    disarmed: bool,
}
impl Drop for Guard {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        // SAFETY: each ID was returned by the matching Core Audio create call in
        // start() and has not been destroyed (the guard is disarmed once State
        // takes ownership). The calls take plain integer IDs, no pointers.
        unsafe {
            if let Some((agg, proc_id)) = self.io_proc {
                AudioDeviceStop(agg, proc_id);
                AudioDeviceDestroyIOProcID(agg, proc_id);
            }
            if let Some(agg) = self.aggregate_id {
                AudioHardwareDestroyAggregateDevice(agg);
            }
            if let Some(tap) = self.tap_id {
                AudioHardwareDestroyProcessTap(tap);
            }
        }
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "one linear Core Audio setup sequence; each step depends on the previous"
)]
pub fn start(ring_samples: usize, opts: &Options) -> Result<(CaptureInfo, rtrb::Consumer<f32>)> {
    let state_cell = STATE.get_or_init(|| Mutex::new(None));
    let mut state_guard = state_cell
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if state_guard.is_some() {
        return Err(anyhow!("capture already started; call stop() first"));
    }

    // --- tap: global, excluding our own process (no self-feedback) ---
    let our_pid = i32::try_from(std::process::id())?;
    let our_process_object: AudioObjectID = get_property(
        kAudioObjectSystemObject as AudioObjectID,
        kAudioHardwarePropertyTranslatePIDToProcessObject,
        kAudioObjectPropertyScopeGlobal,
        Some(&our_pid.to_ne_bytes()),
    )
    .unwrap_or(0);

    let exclude_us = NSNumber::new_u32(our_process_object);
    let exclude_array = if our_process_object != 0 {
        NSArray::<NSNumber>::from_slice(&[&*exclude_us])
    } else {
        NSArray::<NSNumber>::from_slice(&[])
    };

    // SAFETY: `alloc()` + `init...` is the standard objc2 two-step Cocoa
    // initializer pattern; the description outlives the tap it creates.
    let tap_desc = unsafe {
        CATapDescription::initStereoGlobalTapButExcludeProcesses(
            CATapDescription::alloc(),
            &exclude_array,
        )
    };
    // Do NOT touch isExclusive: the convenience initializer already set it
    // correctly, and flipping it inverts to "tap only the excluded PIDs",
    // which with an empty list is "tap nothing" while still returning noErr.
    // SAFETY: plain property setters on a fully initialized CATapDescription.
    unsafe {
        tap_desc.setPrivate(true);
        tap_desc.setMuteBehavior(CATapMuteBehavior::Unmuted);
    }
    // SAFETY: getters on a fully initialized CATapDescription; UUID() always
    // returns a valid NSUUID.
    let uid_string = unsafe { tap_desc.UUID().UUIDString() }.to_string();

    let mut tap_id: AudioObjectID = 0;
    // SAFETY: `tap_desc` is a valid description and `tap_id` a valid out
    // pointer to an AudioObjectID for the duration of the call.
    let status = unsafe { AudioHardwareCreateProcessTap(Some(&tap_desc), &raw mut tap_id) };
    check(status, "AudioHardwareCreateProcessTap")?;
    let mut guard = Guard {
        tap_id: Some(tap_id),
        aggregate_id: None,
        io_proc: None,
        disarmed: false,
    };

    // --- input device (mic): the chosen one, else the default ---
    let device_uid = match opts.input_device() {
        Some(uid) => {
            // An aggregate built on a UID that does not exist would fail later
            // with a bare OSStatus, so name the problem here instead.
            if device_for_uid(uid)? == 0 {
                return Err(anyhow!(
                    "the input device {uid:?} was not found. Pick another microphone in \
                     meetrs-gui's settings, or remove input_device from \
                     ~/.meetrs/config.toml to use the default."
                ));
            }
            uid.to_owned()
        }
        None => {
            let default_input: AudioObjectID = get_property(
                kAudioObjectSystemObject as AudioObjectID,
                kAudioHardwarePropertyDefaultInputDevice,
                kAudioObjectPropertyScopeGlobal,
                None,
            )?;
            if default_input == 0 {
                return Err(anyhow!("no default input device (microphone) is available"));
            }
            device_uid_string(default_input)?
        }
    };

    // --- aggregate device: sub-device (mic) + tap (system), drift-compensated ---
    let sub_device_dict = CFDictionary::<CFType, CFType>::from_slices(
        &[
            cfkey(kAudioSubDeviceUIDKey).as_ref(),
            cfkey(kAudioSubDeviceDriftCompensationKey).as_ref(),
        ],
        &[
            CFString::from_str(&device_uid).as_ref(),
            CFBoolean::new(true).as_ref(),
        ],
    );
    let sub_tap_dict = CFDictionary::<CFType, CFType>::from_slices(
        &[
            cfkey(kAudioSubTapUIDKey).as_ref(),
            cfkey(kAudioSubTapDriftCompensationKey).as_ref(),
        ],
        &[
            CFString::from_str(&uid_string).as_ref(),
            CFBoolean::new(true).as_ref(),
        ],
    );
    let sub_device_list = CFArray::<CFDictionary>::from_objects(&[sub_device_dict.as_ref()]);
    let tap_list = CFArray::<CFDictionary>::from_objects(&[sub_tap_dict.as_ref()]);
    let agg_uid = format!("com.meetrs.aggregate.{}", std::process::id());

    let top_dict = CFDictionary::<CFType, CFType>::from_slices(
        &[
            cfkey(kAudioAggregateDeviceUIDKey).as_ref(),
            cfkey(kAudioAggregateDeviceNameKey).as_ref(),
            cfkey(kAudioAggregateDeviceIsPrivateKey).as_ref(),
            cfkey(kAudioAggregateDeviceTapAutoStartKey).as_ref(),
            cfkey(kAudioAggregateDeviceMainSubDeviceKey).as_ref(),
            cfkey(kAudioAggregateDeviceSubDeviceListKey).as_ref(),
            cfkey(kAudioAggregateDeviceTapListKey).as_ref(),
        ],
        &[
            CFString::from_str(&agg_uid).as_ref(),
            CFString::from_str("meetrs-capture").as_ref(),
            CFBoolean::new(true).as_ref(),
            // TapAutoStart must stay false. When true, coreaudiod parks the whole
            // aggregate in an autostart context until some process writes system
            // audio, mic leg included: with nothing playing the IOProc is never
            // called, so a mic-only session (in-person meeting, or the minutes
            // before remote audio starts) records nothing at all. False starts IO
            // immediately; the tap just contributes zeros while the system is quiet.
            CFBoolean::new(false).as_ref(),
            CFString::from_str(&device_uid).as_ref(),
            sub_device_list.as_ref(),
            tap_list.as_ref(),
        ],
    );

    let mut aggregate_id: AudioObjectID = 0;
    // SAFETY: `top_dict` is a valid CFDictionary built above and
    // `aggregate_id` a valid out pointer for the duration of the call.
    let status = unsafe {
        AudioHardwareCreateAggregateDevice(top_dict.as_ref(), NonNull::from(&mut aggregate_id))
    };
    check(status, "AudioHardwareCreateAggregateDevice")?;
    guard.aggregate_id = Some(aggregate_id);

    // --- discover the real per-stream layout (an aggregate of a stereo tap
    // + a mono/stereo mic presents as MULTIPLE streams, not one interleaved
    // blob -- kAudioDevicePropertyStreamFormat only ever returns stream 0's
    // ASBD, which is how the earlier version under-counted channels). ---
    let stream_ids = discover_input_streams(aggregate_id)?;
    if stream_ids.len() > MAX_STREAMS {
        return Err(anyhow!(
            "aggregate device has {} input streams, more than the {} this build supports",
            stream_ids.len(),
            MAX_STREAMS
        ));
    }
    let mut stream_channels: Vec<usize> = Vec::with_capacity(stream_ids.len());
    for &sid in &stream_ids {
        let format: AudioStreamBasicDescription = get_property(
            sid,
            kAudioStreamPropertyVirtualFormat,
            kAudioObjectPropertyScopeGlobal,
            None,
        )?;
        validate_stream_format(&format)?;
        stream_channels.push(format.mChannelsPerFrame as usize);
    }
    let total_channels: usize = stream_channels.iter().sum();

    // The tap's own channel count is known independently of stream order
    // (the stereo initializer always yields 2, but query it rather than
    // hardcode -- confirms the tap leg is the one we think it is).
    let tap_format: AudioStreamBasicDescription = get_property(
        tap_id,
        kAudioTapPropertyFormat,
        kAudioObjectPropertyScopeGlobal,
        None,
    )?;
    let tap_channels = tap_format.mChannelsPerFrame as usize;

    if stream_ids.len() < 2 {
        // Exactly the failure mode the coordinator's option 1 describes:
        // the tap leg never made it into the aggregate's stream list.
        return Err(anyhow!(
            "aggregate device only exposes {} input stream(s) -- the process tap \
             is missing from the aggregate (expected a mic stream and a tap stream)",
            stream_ids.len()
        ));
    }
    // Empirically (and per how AudioHardwareCreateAggregateDevice composes
    // streams): sub-device streams enumerate first, tap streams last. Verify
    // that assumption against the tap's own reported width instead of
    // trusting it blindly.
    if stream_channels.last() != Some(&tap_channels) {
        return Err(anyhow!(
            "aggregate stream order assumption violated: expected the last input \
             stream to be the {tap_channels}-channel tap, got channel layout {stream_channels:?}"
        ));
    }
    let mic_channels_total = total_channels - tap_channels;
    if mic_channels_total == 0 {
        return Err(anyhow!("aggregate device reports zero mic channels"));
    }
    let channels = u16::try_from(total_channels)?;
    let mic_channels_total = u16::try_from(mic_channels_total)?;

    let info = CaptureInfo {
        channels,
        sample_rate: SAMPLE_RATE,
        mic_channels: (0, mic_channels_total - 1),
        system_channels: (mic_channels_total, channels - 1),
    };

    EXPECTED_N_BUFFERS.store(stream_channels.len() as u64, Ordering::Relaxed);

    // Streams at or past this index are written as zeros. The tap is the last
    // stream (checked above), so this silences exactly the system leg.
    let silent_from = if opts.system_audio {
        usize::MAX
    } else {
        stream_channels.len() - 1
    };

    let (producer, consumer) = rtrb::RingBuffer::<f32>::new(ring_samples);
    let producer_cell = UnsafeCell::new(producer);

    let io_block: RcBlock<IoBlockDyn> = RcBlock::new(
        move |_now: NonNull<AudioTimeStamp>,
              in_data: NonNull<AudioBufferList>,
              _in_time: NonNull<AudioTimeStamp>,
              _out_data: NonNull<AudioBufferList>,
              _out_time: NonNull<AudioTimeStamp>| {
            // Realtime audio thread: no alloc, no locks, no I/O, no panics
            // escaping. catch_unwind is the primary guard; `panic = "abort"`
            // in Cargo.toml is the backstop if it's somehow bypassed.
            // `stream_channels`/`total_channels` are captured by value, built
            // once in start() -- reading them here allocates nothing.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                // SAFETY: Core Audio never invokes an IOProc concurrently
                // with itself (one call in flight at a time, even across
                // dispatch-queue thread hops), so this is never aliased.
                let producer = unsafe { &mut *producer_cell.get() };
                IOPROC_CALLS.fetch_add(1, Ordering::Relaxed);
                // SAFETY: Core Audio passes a valid AudioBufferList that stays
                // alive for the duration of this callback.
                let list = unsafe { in_data.as_ref() };
                let n_buffers = list.mNumberBuffers as usize;
                LAST_N_BUFFERS.store(n_buffers as u64, Ordering::Relaxed);
                if n_buffers != stream_channels.len() {
                    // stream shape changed since start(); drop this cycle.
                    SHAPE_MISMATCH.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                // AudioBufferList is a C flexible-array-member struct: the
                // Rust binding only declares `mBuffers: [AudioBuffer; 1]`,
                // so buffers beyond index 0 are read via pointer arithmetic
                // over the (guaranteed contiguous, #[repr(C)]) array.
                let bufs: *const AudioBuffer = list.mBuffers.as_ptr();

                // Per-buffer frame counts can disagree between streams; take
                // the min for actual interleaving and count the shortfall on
                // the longer buffer(s) as dropped.
                let mut min_frames = usize::MAX;
                let mut max_frames = 0usize;
                for (i, &ch) in stream_channels.iter().enumerate() {
                    // SAFETY: i < stream_channels.len() == mNumberBuffers
                    // (checked above), so bufs.add(i) is inside the list.
                    let buf = unsafe { &*bufs.add(i) };
                    let frames = if ch == 0 || buf.mData.is_null() {
                        0
                    } else {
                        buf.mDataByteSize as usize / (ch * size_of::<f32>())
                    };
                    min_frames = min_frames.min(frames);
                    max_frames = max_frames.max(frames);
                }
                if min_frames == usize::MAX {
                    min_frames = 0;
                }
                if max_frames > min_frames {
                    DROPPED_SAMPLES.fetch_add(
                        ((max_frames - min_frames) * total_channels) as u64,
                        Ordering::Relaxed,
                    );
                }
                if min_frames == 0 {
                    EMPTY_CYCLES.fetch_add(1, Ordering::Relaxed);
                    return;
                }

                for frame in 0..min_frames {
                    for (i, &ch) in stream_channels.iter().enumerate() {
                        if ch == 0 {
                            continue;
                        }
                        // SAFETY: i < mNumberBuffers, as in the frame count
                        // loop above.
                        let buf = unsafe { &*bufs.add(i) };
                        let data = buf.mData.cast::<f32>().cast_const();
                        for c in 0..ch {
                            let sample = if i >= silent_from {
                                0.0
                            } else {
                                // SAFETY: mData is non-null whenever min_frames > 0
                                // (a null buffer counts as 0 frames), and
                                // frame < min_frames <= mDataByteSize / (ch * 4),
                                // so the index is inside the buffer's packed f32s.
                                unsafe { *data.add(frame * ch + c) }
                            };
                            if producer.push(sample).is_err() {
                                DROPPED_SAMPLES.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                }
            }));
        },
    );

    // Mandatory on macOS 26: a nil dispatch queue silently no-ops the IOProc.
    let queue = DispatchQueue::new("com.meetrs.tap-ioproc", DispatchQueueAttr::SERIAL);
    let block_ptr: objc2_core_audio::AudioDeviceIOBlock =
        std::ptr::from_ref::<DynBlock<IoBlockDyn>>(&*io_block).cast_mut();

    let mut io_proc_id: AudioDeviceIOProcID = None;
    // SAFETY: `io_proc_id` is a valid out pointer, `queue` a live serial
    // queue, and `block_ptr` points to `io_block`, which State keeps alive
    // until stop() destroys the IOProc.
    let status = unsafe {
        AudioDeviceCreateIOProcIDWithBlock(
            NonNull::from(&mut io_proc_id),
            aggregate_id,
            Some(&queue),
            block_ptr,
        )
    };
    check(status, "AudioDeviceCreateIOProcIDWithBlock")?;
    // noErr with a null ID would mean AudioDeviceStart starts the device with no
    // IOProc attached: a running aggregate that never calls us, indistinguishable
    // from the macOS 26 nil-queue no-op. Refuse it here rather than debug it there.
    if io_proc_id.is_none() {
        return Err(anyhow!(
            "AudioDeviceCreateIOProcIDWithBlock returned success but no IOProc ID"
        ));
    }
    guard.io_proc = Some((aggregate_id, io_proc_id));

    // SAFETY: both IDs were just created above and are still alive.
    let status = unsafe { AudioDeviceStart(aggregate_id, io_proc_id) };
    check(status, "AudioDeviceStart")?;

    guard.disarmed = true;
    *state_guard = Some(State {
        tap_id,
        aggregate_id,
        io_proc_id,
        _queue: queue,
        _block: SendBlock(io_block),
    });

    Ok((info, consumer))
}

fn discover_input_streams(device_id: AudioObjectID) -> Result<Vec<AudioObjectID>> {
    get_id_list(
        device_id,
        kAudioDevicePropertyStreams,
        kAudioObjectPropertyScopeInput,
    )
}

/// Every input device Core Audio knows, by UID, plus the current default.
/// A device counts as an input when it has at least one input stream.
#[cfg_attr(
    not(feature = "gui"),
    expect(dead_code, reason = "only meetrs-gui lists devices")
)]
pub fn list_input_devices() -> Result<DeviceList> {
    let ids = get_id_list(
        kAudioObjectSystemObject as AudioObjectID,
        kAudioHardwarePropertyDevices,
        kAudioObjectPropertyScopeGlobal,
    )?;
    let mut devices = Vec::new();
    for id in ids {
        if discover_input_streams(id).map_or(true, |s| s.is_empty()) {
            continue;
        }
        // A device that vanishes between the list and this read is skipped.
        let Ok(uid) = device_uid_string(id) else {
            continue;
        };
        if uid.starts_with(AGGREGATE_UID_PREFIX) {
            continue;
        }
        let name = cf_string_property(id, kAudioObjectPropertyName).unwrap_or_else(|_| uid.clone());
        devices.push(InputDevice { id: uid, name });
    }
    devices.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    let default = get_property::<AudioObjectID>(
        kAudioObjectSystemObject as AudioObjectID,
        kAudioHardwarePropertyDefaultInputDevice,
        kAudioObjectPropertyScopeGlobal,
        None,
    )
    .ok()
    .filter(|&d| d != 0)
    .and_then(|d| device_uid_string(d).ok());
    Ok(DeviceList { devices, default })
}

/// The device with this UID, or 0 (`kAudioObjectUnknown`) when there is none.
fn device_for_uid(uid: &str) -> Result<AudioObjectID> {
    let cf_uid = CFString::from_str(uid);
    // The qualifier is the CFStringRef itself, so its bytes are the pointer.
    // `cf_uid` stays alive until get_property returns.
    let qualifier = std::ptr::from_ref::<CFString>(&cf_uid)
        .expose_provenance()
        .to_ne_bytes();
    get_property(
        kAudioObjectSystemObject as AudioObjectID,
        kAudioHardwarePropertyTranslateUIDToDevice,
        kAudioObjectPropertyScopeGlobal,
        Some(&qualifier),
    )
}

/// A variable-length property holding `AudioObjectID`s.
fn get_id_list(
    object_id: AudioObjectID,
    selector: AudioObjectPropertySelector,
    scope: objc2_core_audio::AudioObjectPropertyScope,
) -> Result<Vec<AudioObjectID>> {
    let mut address = AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: scope,
        mElement: kAudioObjectPropertyElementMain,
    };
    let mut size: u32 = 0;
    // SAFETY: `address` and `size` are valid for the duration of the call; a
    // zero qualifier size with a null qualifier pointer is the documented
    // "no qualifier" form.
    let status = unsafe {
        AudioObjectGetPropertyDataSize(
            object_id,
            NonNull::from(&mut address),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
        )
    };
    check(status, "AudioObjectGetPropertyDataSize")?;
    let n = size as usize / size_of::<AudioObjectID>();
    let mut ids = vec![0u32; n];
    if n == 0 {
        return Ok(ids);
    }
    let mut io_size = size;
    // SAFETY: `ids` holds exactly `size` bytes of AudioObjectIDs, and
    // `io_size` tells Core Audio that capacity.
    let status = unsafe {
        AudioObjectGetPropertyData(
            object_id,
            NonNull::from(&mut address),
            0,
            std::ptr::null(),
            NonNull::from(&mut io_size),
            NonNull::from(ids.as_mut_slice()).cast::<c_void>(),
        )
    };
    check(status, "AudioObjectGetPropertyData")?;
    // The list can shrink between the two calls; keep only what was written.
    ids.truncate(io_size as usize / size_of::<AudioObjectID>());
    Ok(ids)
}

pub fn stop() {
    let Some(cell) = STATE.get() else { return };
    let mut guard = cell
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(state) = guard.take() else { return };
    // SAFETY: the IDs came from start() and are destroyed exactly once: State
    // was just taken out of the mutex, so no second stop() can see them.
    unsafe {
        AudioDeviceStop(state.aggregate_id, state.io_proc_id);
        AudioDeviceDestroyIOProcID(state.aggregate_id, state.io_proc_id);
        AudioHardwareDestroyAggregateDevice(state.aggregate_id);
        AudioHardwareDestroyProcessTap(state.tap_id);
    }
}

/// Validates one input stream's format. Each stream in a multi-stream
/// aggregate has its own ASBD; there is no single "the aggregate's format"
/// (see module doc) so this is called once per stream, not once overall.
fn validate_stream_format(format: &AudioStreamBasicDescription) -> Result<()> {
    if format.mFormatID != kAudioFormatLinearPCM {
        return Err(anyhow!(
            "input stream format is not linear PCM (got {:#x})",
            format.mFormatID
        ));
    }
    let flags = format.mFormatFlags;
    let packed_float32 = flags & kAudioFormatFlagIsFloat != 0
        && flags & kAudioFormatFlagIsPacked != 0
        && flags & kAudioFormatFlagIsNonInterleaved == 0
        && format.mBitsPerChannel == 32;
    if !packed_float32 {
        return Err(anyhow!(
            "input stream format isn't packed float32 (flags {:#x}, {} bits/channel) \
             -- unsupported layout, see docs/research/rust-audio-macos.md in git history",
            flags,
            format.mBitsPerChannel
        ));
    }
    #[expect(
        clippy::float_cmp,
        reason = "rounded rate compared with an integer-valued constant"
    )]
    if format.mSampleRate.round() != f64::from(SAMPLE_RATE) {
        return Err(anyhow!(
            "input stream negotiated {} Hz, need exactly {} Hz -- refusing to silently resample",
            format.mSampleRate,
            SAMPLE_RATE
        ));
    }
    Ok(())
}

fn device_uid_string(device_id: AudioObjectID) -> Result<String> {
    cf_string_property(device_id, kAudioDevicePropertyDeviceUID)
}

/// A global-scope CFString property, such as a device's UID or name.
fn cf_string_property(
    object_id: AudioObjectID,
    selector: AudioObjectPropertySelector,
) -> Result<String> {
    let ptr: *const CFString =
        get_property(object_id, selector, kAudioObjectPropertyScopeGlobal, None)?;
    let ptr =
        NonNull::new(ptr.cast_mut()).ok_or_else(|| anyhow!("CFString property returned null"))?;
    // SAFETY: AudioObjectGetPropertyData follows the "copy" rule for CF
    // properties -- the caller owns the returned object and must release it.
    let uid: CFRetained<CFString> = unsafe { CFRetained::from_raw(ptr) };
    Ok(uid.to_string())
}

/// Build a `CFString` from one of the `&CStr` property-key constants.
fn cfkey(key: &std::ffi::CStr) -> CFRetained<CFString> {
    CFString::from_str(&key.to_string_lossy())
}

/// Fetch a fixed-size Core Audio property. `T` must exactly match the
/// property's underlying C type (e.g. `u32` for an `AudioObjectID`,
/// `AudioStreamBasicDescription` for a stream format).
fn get_property<T>(
    object_id: AudioObjectID,
    selector: AudioObjectPropertySelector,
    scope: objc2_core_audio::AudioObjectPropertyScope,
    qualifier: Option<&[u8]>,
) -> Result<T> {
    let mut address = AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: scope,
        mElement: kAudioObjectPropertyElementMain,
    };
    let expected = u32::try_from(size_of::<T>())?;
    let mut size = expected;
    let mut value: MaybeUninit<T> = MaybeUninit::uninit();
    let (q_size, q_ptr) = match qualifier {
        Some(bytes) => (u32::try_from(bytes.len())?, bytes.as_ptr().cast::<c_void>()),
        None => (0u32, std::ptr::null()),
    };
    // SAFETY: `value` has room for exactly `size` bytes, the qualifier slice
    // (if any) outlives the call, and `address`/`size` are valid pointers.
    let status = unsafe {
        AudioObjectGetPropertyData(
            object_id,
            NonNull::from(&mut address),
            q_size,
            q_ptr,
            NonNull::from(&mut size),
            NonNull::from(&mut value).cast::<c_void>(),
        )
    };
    check(status, "AudioObjectGetPropertyData")?;
    if size != expected {
        return Err(anyhow!(
            "AudioObjectGetPropertyData wrote {size} bytes, expected {expected}"
        ));
    }
    // SAFETY: the call succeeded and wrote all `expected` bytes of `T` (checked
    // just above), and T is a plain C type with no invalid bit patterns.
    Ok(unsafe { value.assume_init() })
}

/// Map an `OSStatus` to an actionable error, decoding it as a four-char code
/// when printable (Core Audio statuses are almost always one) and calling
/// out permission failures by name instead of a bare number.
fn check(status: i32, what: &str) -> Result<()> {
    if status == 0 {
        return Ok(());
    }
    let bytes = status.to_be_bytes();
    let printable = bytes.iter().all(|&b| (0x20..=0x7e).contains(&b));
    let code = if printable {
        format!("'{}'", bytes.iter().map(|&b| b as char).collect::<String>())
    } else {
        status.to_string()
    };
    if status == kAudioDevicePermissionsError {
        return Err(anyhow!(
            "{what} failed: OSStatus {status} ({code}) -- permission denied. Grant \
             \"System Audio Recording\" (and Microphone) access to this binary in \
             System Settings > Privacy & Security, then relaunch."
        ));
    }
    Err(anyhow!("{what} failed: OSStatus {status} ({code})"))
}
