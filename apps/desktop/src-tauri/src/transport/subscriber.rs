//! Subscribe side: join a LiveKit room, subscribe to a remote video track,
//! and hand decoded frames (with their embedded SPEC.md §7 metadata) to a
//! caller callback for latency measurement / preview.
//!
//! ## Real compositor feed (SPEC.md §4.4)
//!
//! [`start_compositor_feed`] is the real receiver path used by the app
//! itself (wired from `session::join_room`): for every subscribed remote
//! video track, it recovers the source `window_id` from the track name
//! (`transport::publisher::window_id_from_track_name` -- see that module's
//! doc comment for why the window_id rides in the track name rather than a
//! separate metadata field), opens a real compositor window
//! (`compositor::ensure_window`) the first time that window_id is seen, and
//! pushes every decoded frame's real `CVPixelBufferRef` straight into it
//! (`compositor::push_frame`) with NO CPU copy -- see `native_display.rs`
//! for the zero-copy display path those pixel buffers feed.
//!
//! This is genuinely a different frame path than [`Subscriber::connect`]
//! below (kept for the M0 latency-measurement harness/examples): that path
//! only ever reads `frame.width`/`frame.height` and the embedded timing
//! metadata -- it never inspects `frame.buffer`'s actual buffer type, so it
//! was never verified against a real `CVPixelBuffer`. `start_compositor_feed`
//! is the first code in this codebase that calls `frame.buffer.buffer_type()`
//! and asserts/logs what it actually gets back on real subscribed H.264
//! frames (see its own doc comment below for exactly what was verified).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use futures::StreamExt;
use livekit::prelude::*;
use livekit::track::VideoQuality;
use livekit::webrtc::stats::RtcStats;
use livekit::webrtc::video_frame::{VideoBuffer, VideoBufferType};
use livekit::webrtc::video_stream::native::NativeVideoStream;
use tokio_util::sync::CancellationToken;

use crate::session::RoomGeneration;
use crate::sync_ext::MutexExt;
use crate::video_color::VideoColorProfile;

const NO_FRAME_WATCHDOG_INTERVAL: Duration = Duration::from_secs(5);
const NO_FRAME_RETIRE_AFTER: Duration = Duration::from_secs(30);
/// Hard receiver-side upper bound for a frozen share whose publication is
/// still present. A crashed source can leave the SFU publication alive and
/// cannot start sender negotiation, so publication presence alone must not
/// keep a native window on screen forever. The first 30s remains the normal
/// repair/hold period; this is the final stale-source backstop.
///
/// INVARIANT — this deadline measures *media* silence, so a sender that keeps
/// re-pushing a parked/cached frame stays under it by construction, and two
/// legitimate cases depend on that: a deliberately hidden/minimized share
/// (#171 hides the capture source without stopping the publication) and a
/// static shared document. On macOS `session/share.rs` re-pushes the last
/// frame every `STATIC_REFRESH_INTERVAL_US` (1s) with
/// `STATIC_FRAME_DEDUP_ENABLED = false`; the Windows pump does the same on its
/// idle timer (`SHARE_IDLE_REFRESH_INTERVAL`, 2s in `session_stub.rs`). If
/// that refresh is ever removed, slowed toward this bound, or made
/// dedup-aware, a live-but-parked share starts being retired a minute later.
/// Keep the parked refresh period far below this value, or teach the
/// retirement path that the source is intentionally parked rather than dead.
///
/// A BROWSER sharer has no such re-push (#202): a static canvas or page
/// (`captureStream`) and a throttled background tab emit nothing, so media
/// silence is its normal parked state, not a crash signature. The runner
/// reproduced the field report from that: a web share frozen for 60 s was
/// retired here with the publication still live and never restored when
/// frames resumed, because the receive state (and decode loop) were gone.
/// Web sharers are therefore EXEMPT from this deadline: the window holds its
/// last frame while the SFU holds the publication, the starvation loop keeps
/// probing and requesting repair, and the decode loop clears the hold when
/// frames resume. A dead browser loses its participant and publication,
/// which the reconcile `Orphaned` path retires.
const STALE_PUBLICATION_RETIRE_AFTER: Duration = Duration::from_secs(60);
const FRAME_HEALTH_LOG_INTERVAL: Duration = Duration::from_secs(5);
/// Receiver-side starvation policy (Windows decode loop): once a window has
/// received its first frame, this long without another decoded frame while
/// the window is on-screen means the SFU stopped serving the requested
/// (HIGH) layer — the observed "black remote window" failure mode, where
/// the publisher's high layer got bandwidth-killed (`target=0kbps,
/// limitation=Bandwidth`) but its low layer kept encoding live content.
/// Downgrading the subscription to LOW asks the SFU to serve the live low
/// layer instead of holding the window frozen on a dead high layer.
/// Sized against the sender's static idle-refresh re-push (~2s cadence): a
/// healthy share delivers a frame at least every ~2s, so 5s is a 2.5x
/// margin that only a genuinely stalled layer trips.
const STARVATION_DOWNGRADE_AFTER: Duration = Duration::from_secs(5);
/// Cadence of the decode loop's stall watchdog tick.
const STARVATION_CHECK_INTERVAL: Duration = Duration::from_secs(1);
/// While starved on LOW, re-request HIGH this often to probe whether the
/// publisher's high layer recovered (congestion cleared). A probe whose
/// frames stall again re-downgrades within `STARVATION_DOWNGRADE_AFTER`.
const STARVATION_PROBE_BASE: Duration = Duration::from_secs(30);
/// Exponential backoff cap for repeated probe failures.
const STARVATION_PROBE_MAX: Duration = Duration::from_secs(120);
/// #408: the first downgrade of a stall episode used to sit on LOW for the
/// full `STARVATION_PROBE_BASE` (30s) no matter what LOW delivered. The
/// comment on `STARVATION_DOWNGRADE_AFTER` assumes the lower layer "kept
/// encoding live content", which held for the old three-rung ladder but not
/// for the two-rung ladder at Retina sizes, where the lower rung is often the
/// one the sender's allocator leaves unfunded. In the field incident the HIGH
/// gap was ~5s and LOW then delivered 1-2.5 fps for 30s, so the fallback was
/// the larger part of a ~35s freeze; the moment HIGH was re-requested it
/// delivered ~29 fps again.
///
/// So on the FIRST liveness downgrade of an episode (no probe has failed
/// yet), LOW gets a short trial instead of the full probe delay:
/// - LOW yields no frame at all within this long of the downgrade -> it is
///   not a fallback, it is a second dead layer: re-request HIGH now.
///   Sized just under `STARVATION_DOWNGRADE_AFTER` (the SFU's layer switch
///   is a keyframe away, well under a second on a live layer).
const LOW_FALLBACK_DEAD_AFTER: Duration = Duration::from_secs(4);
/// - LOW IS delivering -> keep it, but probe HIGH after this long rather
///   than `STARVATION_PROBE_BASE`: the HIGH dip this policy reacts to is
///   usually a short bandwidth/keyframe hiccup, not a lasting loss.
///
/// Neither shortcut applies once a probe has failed in this episode
/// (`consecutive_probe_failures > 0`): from then on the existing 60s/120s
/// backoff and the repair-request escalation govern, unchanged. Neither
/// applies to a quality-triggered (sustained high QP, #907) downgrade
/// either: there HIGH is delivering, and LOW is the better picture.
const LOW_FALLBACK_FIRST_PROBE: Duration = Duration::from_secs(10);
/// Consecutive failed probes before this receiver treats its own probing as
/// insufficient and additionally asks the sharer to repair the publication
/// (`viewer_demand::publish_window_repair_request`, macOS only -- see the
/// decode loop's post-cap `ProbeHigh` handling). Probing itself never stops
/// at this cap (`starvation_action` keeps returning `ProbeHigh` on the
/// backoff ceiling indefinitely); this only gates the repair-request
/// resend, so a share that recovers on its own between probes is not
/// pestered with repeated repair requests.
const STARVATION_PROBE_FAILURE_CAP: u32 = 3;
/// #907: the liveness trigger above (no frame for `STARVATION_DOWNGRADE_AFTER`)
/// catches a dead layer, but the field incident this issue diagnoses never
/// stopped delivering frames -- the top rung kept encoding 1920x1080 the
/// whole time, just at an avg QP of 31.1 (unreadable) instead of a healthy
/// ~17. A frame arriving is not the same thing as a frame worth watching, so
/// macOS also polls this receiver's own inbound-RTP stats
/// (`InboundRtpStreamStats::qp_sum`/`frames_decoded`, the decoder's own
/// account of how hard the bitstream it decoded was quantized -- the same
/// axis the sender-side field measurement used) and downgrades on sustained
/// high QP even while frames keep flowing. Cadence coarser than the 1s
/// liveness tick: QP stats are noisy frame-to-frame and `get_stats()` is not
/// free to call every tick.
const QUALITY_STATS_POLL_INTERVAL: Duration = Duration::from_secs(5);
/// Matches the field-observed "unreadable" threshold (#907: avg QP 31.1 on
/// the starved rung vs 17.2 on the healthy one), with margin below it so the
/// guard trips well before text is unreadable.
///
/// HONEST CAVEAT (#907 adversarial review, finding 8): this number is
/// calibrated from exactly ONE field incident, on text-heavy content. It has
/// not been validated against other content types this product carries
/// (scrolling, video playback inside a shared window, an active
/// remote-control resize burst) where a legitimately complex frame can
/// transiently push QP up even on a healthy link. `QUALITY_DOWNGRADE_SUSTAINED_SAMPLES`
/// below is the only guard against a false-positive downgrade on such
/// content, and it is not corroborated by any other signal (packet loss,
/// freeze count, received bitrate trend) that could distinguish "genuinely
/// starved" from "briefly complex." Treat this threshold as a documented
/// starting point that needs live, content-varied calibration, not a
/// finished tuning.
const QUALITY_DOWNGRADE_AVG_QP: f64 = 30.0;
/// Consecutive high-QP samples (at `QUALITY_STATS_POLL_INTERVAL` cadence, so
/// ~15s) required before downgrading -- long enough that one noisy sample
/// (e.g. a keyframe request burst) can't trip it. Raised from 2 to 3 samples
/// (#907 adversarial review, finding 8) for extra margin against transiently
/// complex healthy content, and to match the sender-side starvation guard's
/// own `RUNG_STARVATION_GUARD_TRIGGER_SAMPLES` (`publisher.rs`) by design.
const QUALITY_DOWNGRADE_SUSTAINED_SAMPLES: u32 = 3;
const PLAYOUT_DELAY_ENV: &str = "PETAL_PLAYOUT_DELAY_MS";
/// Upper bound on a decoded remote frame's width/height before this module
/// will convert or push it. Generous (16K per axis) -- real shares top out
/// far below; anything larger is a corrupt dimension field, not content.
const MAX_DECODED_FRAME_DIMENSION: u32 = 16_384;
/// Throttle for the invalid-dimension warn log: at 30fps a malformed-frame
/// storm logs once per ~10s instead of per frame.
const INVALID_DIMENSION_LOG_EVERY: u64 = 300;

/// libwebrtc's `I420Buffer::Create` RTC_CHECKs its dimensions
/// (`CheckValidDimensions`) and abort()s the WHOLE process on failure -- a
/// remote CVPixelBuffer with bad dims reaching `to_i420()` SIGABRTed a live
/// meeting (desktop-2026-08-06-130423.ips). Gate every decoded frame on
/// this before any conversion/push; dropping is safe (compositor holds the
/// last good frame) and a persistent storm hits the no-frame watchdog's
/// normal retire/resubscribe repair.
fn decoded_frame_dimensions_valid(width: u32, height: u32) -> bool {
    (1..=MAX_DECODED_FRAME_DIMENSION).contains(&width)
        && (1..=MAX_DECODED_FRAME_DIMENSION).contains(&height)
}
// #682: per-window, not a single process-global aggregate -- a global
// counter can report only an aggregate leak rate and can never name which
// window is actually leaking. Cleared whenever the key's `window_states`
// entry is created or removed (`insert_window_state` / `remove_window_state`
// below) so a window's miss count never accumulates across the life of the
// process once it has been legitimately retired or resubscribed. State is
// deliberately retired when a subscription ends, and a late decoded frame
// must remain visible without turning the per-frame callback into a log
// flood -- see `mark_frame_received`.
static RETIRED_RECEIVE_STATE_FRAME_MISSES: OnceLock<Mutex<HashMap<ReceiveWindowKey, u64>>> =
    OnceLock::new();

fn retired_receive_state_frame_misses() -> &'static Mutex<HashMap<ReceiveWindowKey, u64>> {
    RETIRED_RECEIVE_STATE_FRAME_MISSES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Record a decoded frame that arrived with no matching `window_states` entry
/// for `key`, returning the new per-window count. See `mark_frame_received`.
fn record_window_frame_miss(key: &ReceiveWindowKey) -> u64 {
    let mut misses = retired_receive_state_frame_misses().lock_unpoisoned();
    let count = misses.entry(key.clone()).or_insert(0);
    *count += 1;
    *count
}

/// Drop `key`'s miss count. Called from `insert_window_state` and
/// `remove_window_state` so a window's count never accumulates past its
/// current subscription's lifetime.
fn clear_window_frame_misses(key: &ReceiveWindowKey) {
    retired_receive_state_frame_misses()
        .lock_unpoisoned()
        .remove(key);
}

fn parse_playout_delay_ms(value: Option<&str>) -> Result<Option<u64>, String> {
    let Some(value) = value else {
        return Ok(None);
    };

    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!(
            "{PLAYOUT_DELAY_ENV} must be unset or a non-negative integer number of milliseconds (for example, 0 or 75); got {value:?}"
        ));
    }

    let milliseconds = value.parse::<u64>().map_err(|_| {
        format!(
            "{PLAYOUT_DELAY_ENV} must be unset or a non-negative integer number of milliseconds (for example, 0 or 75); got {value:?}"
        )
    })?;
    Ok(Some(milliseconds))
}

fn playout_delay_ms_from_env() -> Result<Option<u64>, String> {
    match std::env::var(PLAYOUT_DELAY_ENV) {
        Ok(value) => parse_playout_delay_ms(Some(&value)),
        Err(std::env::VarError::NotPresent) => parse_playout_delay_ms(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(format!(
            "{PLAYOUT_DELAY_ENV} must be unset or a non-negative integer number of milliseconds (for example, 0 or 75); value is not valid Unicode"
        )),
    }
}

fn configure_playout_delay(video_track: &RemoteVideoTrack, milliseconds: u64) {
    let delay_seconds = milliseconds as f64 / 1000.0;
    let setter_result = video_track
        .transceiver()
        .map(|transceiver| {
            transceiver
                .receiver()
                .set_jitter_buffer_minimum_delay(Some(delay_seconds))
        })
        .ok_or("remote video track has no receiver transceiver");

    log::info!(
        "subscriber: {PLAYOUT_DELAY_ENV} resolved to {milliseconds} ms ({delay_seconds} s); receiver setter returned {setter_result:?}"
    );

    // Loud, but NOT a panic. This runs on the subscription path, and a panic in a
    // media callback aborts the process (CLAUDE.md crash class 3). `transceiver()`
    // returning None is a plausible early-subscription race, not a bug worth
    // crashing a meeting over. A measurement run MUST grep for the marker below --
    // a run that did not apply the delay it reports is void. See #214.
    match setter_result {
        Ok(true) => {}
        Ok(false) => log::error!(
            "PLAYOUT_DELAY_NOT_APPLIED: {PLAYOUT_DELAY_ENV}={milliseconds} was configured, \
             but the receiver playout-delay setter returned false -- any measurement \
             from this run is void"
        ),
        Err(error) => log::error!(
            "PLAYOUT_DELAY_NOT_APPLIED: {PLAYOUT_DELAY_ENV}={milliseconds} was configured, \
             but the receiver playout-delay setter was unavailable ({error}) -- any \
             measurement from this run is void"
        ),
    }
}

type WindowPublicationKey = (String, u32);
static WINDOW_PUBLICATIONS: OnceLock<Mutex<HashMap<WindowPublicationKey, RemoteTrackPublication>>> =
    OnceLock::new();

fn window_publications() -> &'static Mutex<HashMap<WindowPublicationKey, RemoteTrackPublication>> {
    WINDOW_PUBLICATIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn update_window_subscription_dimensions(
    owner_identity: &str,
    window_id: u32,
    pixel_width: u32,
    pixel_height: u32,
) {
    if pixel_width == 0 || pixel_height == 0 {
        return;
    }
    let publication = window_publications()
        .lock_unpoisoned()
        .get(&(owner_identity.to_string(), window_id))
        .cloned();
    let Some(publication) = publication else {
        return;
    };
    // This is reached synchronously from `compositor::ensure_window` after
    // the AppKit panel and chrome are created. LiveKit's seemingly synchronous
    // update method schedules internal work with `tokio::spawn`, so calling it
    // on that main-thread callback panics with "no reactor running" (#262).
    // Move only the SDK call onto Tauri's Tokio runtime; keep compositor
    // geometry/state lookup synchronous and unchanged.
    let owner_identity = owner_identity.to_string();
    tauri::async_runtime::spawn(async move {
        publication.update_video_dimensions(TrackDimension(pixel_width, pixel_height));
        log::debug!(
            "compositor feed: requested subscription dimensions {pixel_width}x{pixel_height} for window {window_id} from '{owner_identity}'"
        );
    });
}

/// Shared subscription-request policy for a recognized shared-window track.
/// Captures the publisher's canonical encode resolution, registers the
/// publication, requests the HIGH simulcast layer, and hints the canonical
/// dimensions. Called by BOTH the macOS and the Windows compositor feed on
/// `TrackSubscribed`, so the two platforms cannot drift (Windows was missing
/// the dimension hint that macOS sends via viewer_demand, which left it on
/// the low layer with window shares).
///
/// Returns the canonical source size (used by the caller to size the remote
/// window), or `None` when the track has no usable dimensions yet.
///
/// Ordering notes:
/// - #416: the canonical read MUST run before the publication is registered
///   (made visible to viewer-demand's own dimension hints), otherwise a
///   concurrent hint write could poison `dimension()` with the receiver's
///   requested panel size.
/// - #551: quality and dimensions are separate SDK requests; both are sent
///   here from async contexts so a race can't reintroduce a low-layer
///   request. The SDK dedups an identical dimension hint.
/// Canonical source dimensions for a shared window, `None` when unusable
/// (zero width/height). Pure so the guard is unit-testable.
fn canonical_subscription_dimensions(width: u32, height: u32) -> Option<(u32, u32)> {
    (width > 0 && height > 0).then_some((width, height))
}

fn register_and_request_shared_window_subscription(
    publication: &RemoteTrackPublication,
    owner_identity: &str,
    window_id: u32,
) -> Option<(u32, u32)> {
    let canonical_source_size = {
        let TrackDimension(width, height) = publication.dimension();
        canonical_subscription_dimensions(width, height)
    };
    window_publications()
        .lock_unpoisoned()
        .insert((owner_identity.to_string(), window_id), publication.clone());

    // HIGH layer request (#551): without an explicit request, a simulcast
    // publish can sit on the lowest layer (or negotiate slowly), which
    // showed up live as a ~15s first-frame delay and ~2fps delivery.
    let owner_for_quality = owner_identity.to_string();
    let pub_for_quality = publication.clone();
    tauri::async_runtime::spawn(async move {
        pub_for_quality.set_video_quality(VideoQuality::High);
        log::info!(
            "compositor feed: requested HIGH subscription for window {window_id} from '{owner_for_quality}'"
        );
    });

    // Canonical dimension hint: steers the SFU to the layer closest to the
    // true source resolution (the SDK turns this into
    // UpdateTrackSettings{quality: High, dimensions}).
    if let Some((width, height)) = canonical_source_size {
        update_window_subscription_dimensions(owner_identity, window_id, width, height);
    }

    canonical_source_size
}

/// Re-assert the HIGH layer after the SFU dropped this window to a lower
/// simulcast tier (a transient bandwidth/adaptive dip — observed as a brief
/// low-layer stint that upscales q into the canonical window; on a slow
/// path the stint can last ~20s until the layer switches). Harmless when
/// already high (`set_video_quality` is idempotent and cheap); throttled
/// per window so a sustained low-layer stint doesn't spam. Windows-only (its
/// caller is the Windows decode loop and it keys on
/// `windows_compositor::WindowKey`).
#[cfg(target_os = "windows")]
fn publication_dimension_for_window(
    key: &crate::windows_compositor::WindowKey,
) -> Option<(u32, u32)> {
    let publication = window_publications()
        .lock_unpoisoned()
        .get(&(key.0.clone(), key.1))
        .cloned()?;
    let TrackDimension(width, height) = publication.dimension();
    (width > 0 && height > 0).then_some((width, height))
}

#[cfg(target_os = "windows")]
fn reassert_high_after_low_layer(
    key: &crate::windows_compositor::WindowKey,
    frame_width: u32,
    frame_height: u32,
) {
    let Some(publication) = window_publications()
        .lock_unpoisoned()
        .get(&(key.0.clone(), key.1))
        .cloned()
    else {
        return;
    };
    let TrackDimension(canonical_w, canonical_h) = publication.dimension();
    if canonical_w == 0 || canonical_h == 0 {
        return;
    }
    // Only a REAL layer drop (decoded frame materially smaller than the
    // canonical source, e.g. q=908 vs h=1215) triggers a re-assert; a
    // canonical-sized frame is already high.
    if frame_width >= canonical_w.saturating_mul(9) / 10
        && frame_height >= canonical_h.saturating_mul(9) / 10
    {
        return;
    }
    // 10s cooldown: `set_video_quality` is idempotent and cheap, but the
    // stint's switch is decided by the SFU's layer/bandwidth allocation —
    // re-requesting more often than this was measured to change nothing
    // (014: a dead high layer stayed dead despite 5s-interval re-asserts;
    // the layer only delivers once the allocator gives it bitrate AND a
    // keyframe is produced). Keep the tuned pre-existing cadence.
    const REASSERT_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(10);
    static LAST_REASSERT: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<u32, std::time::Instant>>,
    > = std::sync::OnceLock::new();
    let last =
        LAST_REASSERT.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    {
        let mut guard = last.lock().unwrap_or_else(|e| e.into_inner());
        let now = std::time::Instant::now();
        if let Some(previous) = guard.get(&key.1) {
            if now.duration_since(*previous) < REASSERT_COOLDOWN {
                return;
            }
        }
        guard.insert(key.1, now);
    }
    let owner_for_log = key.0.clone();
    let window_id = key.1;
    tauri::async_runtime::spawn(async move {
        publication.set_video_quality(VideoQuality::High);
        log::info!(
            "compositor feed: re-asserted HIGH subscription for window {window_id} from '{owner_for_log}' after low-layer drop ({frame_width}x{frame_height} < canonical {canonical_w}x{canonical_h})"
        );
    });
}

/// #355 teardown guard: a republish (quality change, focus switch, repair)
/// publishes the NEW track before unpublishing the OLD one, and both carry
/// the same `petal-window-<id>` name. Removing the compositor window on the
/// old sid's unpublish would kill the just-created live window. Only remove
/// when the unpublished sid is still the one we track.
///
/// Public so `examples/share_lifecycle_probe` can drive this decision with
/// real sids in the real event order observed from a live SFU -- the pure-fn
/// unit test below cannot prove that ordering holds in practice.
pub fn should_remove_window(current_sid: Option<&str>, unpublished_sid: &str) -> bool {
    current_sid.is_some_and(|current_sid| current_sid == unpublished_sid)
}

/// What a teardown signal for a window means once the SFU's own publication
/// set is consulted (#627). The sid guard alone cannot answer this: it is
/// evaluated against whichever `TrackSubscribed` has landed *so far*, and on a
/// republish that is a race the receiver does not control.
///
/// Measured against a real SFU (`examples/share_lifecycle_probe`, 10/10 runs):
/// `TrackSubscribed(new)` beat `TrackUnpublished(old)` by 84-135ms, so the sid
/// guard usually does hold. `HoldForReplacement` exists because "usually" is
/// not a guarantee and the losing side of that race hid a live share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TeardownDecision {
    /// The unpublished sid is already superseded by a newer one we track.
    /// Pre-existing #355 behaviour: nothing to do at all.
    IgnoreSuperseded,
    /// This sid is the one we track AND the SFU still holds a different
    /// publication for the same window -- a republish whose replacement has
    /// not reached us yet. Keep the window on screen with its last frame; the
    /// replacement's `TrackSubscribed` takes over when it lands.
    HoldForReplacement,
    /// A subscription can disappear before a full reconnect announces itself
    /// or before its replacement publication is visible in the room snapshot.
    /// It is therefore not terminal on its own: retain the tracked window
    /// until TrackUnpublished or reconciliation establishes a true departure.
    HoldForTransientUnsubscribe,
    /// This sid is the one we track and the SFU has no publication for the
    /// window. The share is genuinely over.
    RemoveWindow,
}

/// The one rule shared by every native teardown path (#627, "never show a
/// black frame"): a window is hidden only when the SFU has no publication for
/// it. While a publication exists, the window stays on screen holding its last
/// frame -- hiding it makes the share visibly vanish and reveal the desktop,
/// which is the same disruption a black flash is, arrived at by a different
/// route.
pub fn teardown_decision(
    current_sid: Option<&str>,
    unpublished_sid: &str,
    replacement_exists: bool,
) -> TeardownDecision {
    if !should_remove_window(current_sid, unpublished_sid) {
        return TeardownDecision::IgnoreSuperseded;
    }
    if replacement_exists {
        TeardownDecision::HoldForReplacement
    } else {
        TeardownDecision::RemoveWindow
    }
}

/// Resolve the actual `TrackUnsubscribed` event arm.
///
/// Unlike `TrackUnpublished`, unsubscribe says only that this receiver lost
/// its current subscription. During a full reconnect it arrives before both
/// `RoomEvent::Reconnecting` and the replacement publication, so an empty
/// room snapshot is not authority to hide an already-rendered share (#631).
/// Keep its registry entry: a subsequent `TrackSubscribed` resumes normally,
/// while `TrackUnpublished` or reconciliation still performs terminal retire.
pub fn track_unsubscribe_decision(
    current_sid: Option<&str>,
    unsubscribed_sid: &str,
) -> TeardownDecision {
    if should_remove_window(current_sid, unsubscribed_sid) {
        TeardownDecision::HoldForTransientUnsubscribe
    } else {
        TeardownDecision::IgnoreSuperseded
    }
}

/// What a remote sharer's metadata update means for one of its open windows, in
/// the Windows compositor feed.
#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MetadataWindowVerdict {
    /// The update declares the window, or is not Petal's title map at all.
    Keep,
    /// Petal's title map no longer declares the window, but the SFU still
    /// holds a publication for it: keep the last frame on screen.
    HoldForPublication,
    /// Petal's title map no longer declares the window and the SFU holds no
    /// publication for it: the share is gone.
    Retire,
}

/// Decide whether a sharer's metadata update retires one of its windows.
///
/// This is the Windows feed's fallback for a `TrackUnpublished` the pinned SDK
/// never delivers. Only metadata carrying Petal's title map counts, so unrelated
/// or legacy participant metadata can never close a window. Even then the title
/// map is not authority on its own: share start publishes and writes metadata
/// concurrently, so another write from the same sharer (a title refresh on a
/// different window, a failed-start clear) can land after this window's
/// `TrackSubscribed` and before its title entry. The window is retired only when
/// `publication_exists` -- in production, [`window_publication_exists`] -- says
/// the SFU holds nothing for it, which is the same rule every other teardown
/// path follows: close only when no publication exists, otherwise hold the last
/// frame. The lookup runs only when the map omits the window.
#[cfg(any(target_os = "windows", test))]
fn metadata_window_verdict(
    metadata: &str,
    window_id: u32,
    publication_exists: impl FnOnce() -> bool,
) -> MetadataWindowVerdict {
    let undeclared = crate::transport::publisher::has_shared_window_title_metadata(metadata)
        && crate::transport::publisher::shared_window_title_from_metadata(metadata, window_id)
            .is_none();
    if !undeclared {
        MetadataWindowVerdict::Keep
    } else if publication_exists() {
        MetadataWindowVerdict::HoldForPublication
    } else {
        MetadataWindowVerdict::Retire
    }
}

/// Does the SFU hold any publication for this window whose sid is not in
/// `excluding_sids`? Reads `reconcile::discover_window_publications`, the
/// established authoritative seam, rather than replaying events -- the whole
/// point is to consult a source the event race cannot skew.
///
/// Pass no exclusions to ask the plain question "does this share still exist".
fn window_publication_exists(
    room: &Room,
    owner_identity: &str,
    window_id: u32,
    excluding_sids: &[&str],
) -> bool {
    crate::transport::reconcile::discover_window_publications(room)
        .into_iter()
        .any(|publication| {
            publication.owner_identity == owner_identity
                && publication.window_id == window_id
                && !excluding_sids.contains(&publication.sid.as_str())
        })
}

/// What must happen to the publication registry once a teardown is decided.
///
/// This is separated out because getting it wrong is how a hold becomes a
/// PERMANENT phantom window, which is a worse regression than the vanishing it
/// replaced. Every path that can remove a compositor window is keyed off state
/// a naive hold would delete:
///
///   * the teardown arms need a registry entry (`should_remove_window(None, _)`
///     is false, so a missing entry decides `IgnoreSuperseded` forever);
///   * `reconcile`'s `Divergence::Orphaned` -- the authority on a genuinely
///     gone publication -- is only produced for keys present in `tracked`
///     (`reconcile::reconcile`'s second loop), so a forgotten window is
///     invisible to it;
///   * the no-frame watchdog needs a receive-state entry.
///
/// So a held window KEEPS its registry entry. Reconciliation then sees
/// `tracked=old_sid` against `discovered=new_sid`, reports `Replaced`, and
/// `RecoveryStep::Adopt` repoints the registry at the live publication -- the
/// #298 mechanism built for exactly this. If instead the publication really
/// disappears, `Orphaned` fires and the window is removed for real.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RegistryUpdate {
    /// Keep the entry so reconciliation retains authority over this window.
    Keep,
    /// Drop it, but only if it is still the sid we decided against.
    RemoveIfUnchanged,
}

pub(crate) fn registry_update_for(decision: TeardownDecision) -> RegistryUpdate {
    match decision {
        // #627: keeping this entry is what preserves a teardown path for a held
        // window. Dropping it left the window frozen on screen for the rest of
        // the meeting with nothing able to remove it.
        TeardownDecision::HoldForReplacement | TeardownDecision::HoldForTransientUnsubscribe => {
            RegistryUpdate::Keep
        }
        TeardownDecision::RemoveWindow => RegistryUpdate::RemoveIfUnchanged,
        TeardownDecision::IgnoreSuperseded => RegistryUpdate::Keep,
    }
}

/// Resolve a `TrackUnpublished`/`TrackUnsubscribed` against the tracked sid
/// and, for terminal unpublishes, the SFU's live publication set.
///
/// `unpublished` distinguishes the two arms, and the distinction is real: an
/// unpublish removes the publication from the SFU, so the sid must be excluded
/// when asking whether a replacement exists. An UNSUBSCRIBE is not a terminal
/// event at all: a reconnect can clear both the subscription and the snapshot
/// before its replacement arrives, so it always holds the tracked window.
fn resolve_teardown(
    room: &Room,
    owner_identity: &str,
    window_id: u32,
    publication_sid: &str,
    unpublished: bool,
) -> TeardownDecision {
    let key = (owner_identity.to_string(), window_id);
    let current_sid = window_publications()
        .lock_unpoisoned()
        .get(&key)
        .map(|current| current.sid().to_string());
    if !unpublished {
        return track_unsubscribe_decision(current_sid.as_deref(), publication_sid);
    }
    if !should_remove_window(current_sid.as_deref(), publication_sid) {
        return TeardownDecision::IgnoreSuperseded;
    }
    // Ask the SFU while holding no lock: `discover_window_publications`
    // touches the SDK's room object, and the registry lock must not span it.
    let excluding: &[&str] = if unpublished { &[publication_sid] } else { &[] };
    let replacement_exists = window_publication_exists(room, owner_identity, window_id, excluding);
    let decision = teardown_decision(current_sid.as_deref(), publication_sid, replacement_exists);
    if registry_update_for(decision) == RegistryUpdate::RemoveIfUnchanged {
        // Conditional: the lock was released for the SFU query above, so the
        // replacement's `TrackSubscribed` may have inserted its own publication
        // in that window. Removing unconditionally would drop the NEW sid,
        // after which a later genuine unpublish would read `current_sid == None`
        // and leave the window up forever once the share really ended.
        let mut publications = window_publications().lock_unpoisoned();
        if publications
            .get(&key)
            .is_some_and(|current| current.sid().to_string() == publication_sid)
        {
            publications.remove(&key);
        }
    }
    decision
}

/// Drive one `TrackUnpublished`/`TrackUnsubscribed` to its consequence. Shared
/// by both arms so the two cannot drift apart -- they differ only in the log
/// verb and the teardown reason they report.
///
/// `HoldForReplacement` deliberately keeps the receive state in place: the
/// window is still on screen, so the no-frame watchdog must keep watching it,
/// and the replacement's `TrackSubscribed` overwrites the entry when it lands.
#[cfg(target_os = "macos")]
fn apply_teardown_decision(
    app: &tauri::AppHandle,
    room: &Room,
    window_states: &Arc<Mutex<HashMap<ReceiveWindowKey, ReceiveWindowState>>>,
    receive_key: &ReceiveWindowKey,
    publication_sid: &str,
    verb: &str,
    unpublished: bool,
    reason: crate::compositor::RemoveWindowReason,
) {
    let owner_identity = &receive_key.owner_identity;
    let window_id = receive_key.window_id;
    let decision = resolve_teardown(
        room,
        owner_identity,
        window_id,
        publication_sid,
        unpublished,
    );
    match decision {
        TeardownDecision::IgnoreSuperseded => {
            log::debug!(
                "compositor feed: ignoring stale track {verb} for window {window_id} from '{owner_identity}'"
            );
        }
        TeardownDecision::HoldForReplacement | TeardownDecision::HoldForTransientUnsubscribe => {
            let held_for_replacement = decision == TeardownDecision::HoldForReplacement;
            log::debug!(
                "compositor feed: track {verb} for window {window_id} from '{owner_identity}' {}; attempting last-frame hold (#627, #631, #840)",
                if held_for_replacement {
                    "is a republish and the SFU still holds a publication"
                } else {
                    "is non-terminal until an unpublish or reconciliation proves departure"
                }
            );
            if crate::compositor::hold_window_last_frame(
                app,
                owner_identity,
                window_id,
                crate::compositor::HoldWindowReason::ReplacementInbound,
            ) {
                log::info!(
                    "compositor feed: track {verb} for window {window_id} from '{owner_identity}' left the last frame held on screen and the window tracked (#627, #631, #840)"
                );
            } else {
                match undisplayable_hold_fallback(crate::compositor::is_open_for_owner(
                    owner_identity,
                    window_id,
                )) {
                    UndisplayableHoldFallback::KeepTracked => {
                        log::info!(
                            "compositor feed: track {verb} for window {window_id} from '{owner_identity}' could not hold a displayable frame; left the open window tracked and reveal-gated (#627, #631, #840)"
                        );
                    }
                    UndisplayableHoldFallback::Remove => {
                        remove_window_state(window_states, receive_key);
                        crate::compositor::remove_window(app, owner_identity, window_id, reason);
                        log::info!(
                            "compositor feed: track {verb} for window {window_id} from '{owner_identity}' could not hold because no compositor window remained; removed stale receive state (#627, #631, #840)"
                        );
                    }
                }
            }
        }
        TeardownDecision::RemoveWindow => {
            remove_window_state(window_states, receive_key);
            crate::compositor::remove_window(app, owner_identity, window_id, reason);
            log::info!(
                "compositor feed: track {verb} for window {window_id} from '{owner_identity}' found no SFU replacement and removed the window (#627, #631, #840)"
            );
        }
    }
}

/// What a failed `hold_window_last_frame` means on a NON-TERMINAL teardown
/// (#840). Before this, `false` was read as authority to hide, which is how a
/// sharer-side republish storm became visible once-a-second window flapping
/// on the receiver: every republish resets `revealed_first_frame` on pool
/// reuse, so the hold could never succeed and every cycle hid a window the
/// SFU still held a publication for.
///
/// A hold fails for exactly two reasons, and only one of them is a teardown:
/// the window is open but still behind the first-frame reveal gate (NOT on
/// screen -- nothing to hide, and the replacement subscribe will feed it), or
/// there is no compositor window at all (stale receive state to clean up).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UndisplayableHoldFallback {
    KeepTracked,
    Remove,
}

fn undisplayable_hold_fallback(window_is_open: bool) -> UndisplayableHoldFallback {
    if window_is_open {
        UndisplayableHoldFallback::KeepTracked
    } else {
        UndisplayableHoldFallback::Remove
    }
}

/// A LiveKit full reconnect delivers `ParticipantDisconnected` before it
/// announces `Reconnecting`. The event itself is therefore not terminal: keep
/// the participant's rendered windows visible and leave the receiver's
/// tracking alone so reconciliation can retire a genuine departure.
///
/// `hold_windows` is injected to keep this lifecycle decision independently
/// testable without manufacturing a Tauri `AppHandle` or SDK participant.
#[cfg(target_os = "macos")]
pub fn handle_participant_disconnected(
    participant_name: &str,
    identity: &str,
    hold_windows: impl FnOnce(&str),
) {
    log::warn!(
        "compositor feed: '{participant_name}' ({identity}) disconnected -- holding any \
         rendered native windows until reconciliation establishes whether this \
         is a reconnect or a real departure (#631)"
    );
    hold_windows(identity);
}

/// The receiver's own picture of what it is currently receiving, in the shape
/// `transport::reconcile` diffs against the SFU's authoritative publication
/// set (#298). An entry exists exactly while a decode loop does, which is what
/// makes reconciliation's resubscribe recovery safe against double decode
/// loops.
pub(crate) fn tracked_window_publications() -> Vec<crate::transport::reconcile::TrackedWindow> {
    window_publications()
        .lock_unpoisoned()
        .iter()
        .map(|((owner_identity, window_id), publication)| {
            crate::transport::reconcile::TrackedWindow {
                owner_identity: owner_identity.clone(),
                window_id: *window_id,
                sid: publication.sid().to_string(),
            }
        })
        .collect()
}

/// Repoint the teardown SID guard at the authoritative publication (#298).
/// Adoption only: it starts no decode loop and sends no subscription request,
/// so it can never become a second discovery path for a track the
/// `TrackSubscribed` arm is already handling.
pub(crate) fn adopt_window_publication(
    owner_identity: &str,
    window_id: u32,
    publication: RemoteTrackPublication,
) {
    window_publications()
        .lock_unpoisoned()
        .insert((owner_identity.to_string(), window_id), publication);
}

/// Drop receiver state for a window reconciliation has proven is not backed by
/// a live publication (#298).
pub(crate) fn forget_window_publication(owner_identity: &str, window_id: u32) {
    window_publications()
        .lock_unpoisoned()
        .remove(&(owner_identity.to_string(), window_id));
}

/// Drop every recorded publication for one owner. Used when a participant
/// leaves: their windows are being removed, so their publication records must
/// not survive to make a later generation's teardown guard match a phantom.
fn forget_window_publications_for(owner_identity: &str) {
    window_publications()
        .lock_unpoisoned()
        .retain(|(owner, _), _| owner != owner_identity);
}

/// Drop every recorded publication. Used at feed teardown and on a room
/// disconnect, where no record from this generation is meaningful afterwards.
pub(crate) fn forget_all_window_publications() {
    window_publications().lock_unpoisoned().clear();
}

/// #360: bumped by every macOS compositor feed start. A feed exiting for a
/// stale generation (it notices only on its next 5s tick) must not wipe the
/// registry a newer feed -- an automatic rejoin's -- has already populated:
/// that would untrack a window re-bound across the rejoin, and an untracked
/// window is one no remover can reach.
#[cfg(target_os = "macos")]
static COMPOSITOR_FEED_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether a feed exiting with `own_epoch` still owns the shared registry.
#[cfg(any(target_os = "macos", test))]
fn feed_exit_owns_registry(own_epoch: u64, current_epoch: u64) -> bool {
    own_epoch == current_epoch
}

/// Clear the registry only if no newer feed has started, deciding under the
/// registry lock: a newer feed bumps the epoch before it can register
/// anything, so it either sees its epoch already bumped (no clear) or its
/// entries land after this clear.
#[cfg(target_os = "macos")]
fn forget_all_window_publications_if_feed_current(own_epoch: u64) -> bool {
    let mut publications = window_publications().lock_unpoisoned();
    let owns = feed_exit_owns_registry(
        own_epoch,
        COMPOSITOR_FEED_EPOCH.load(std::sync::atomic::Ordering::SeqCst),
    );
    if owns {
        publications.clear();
    }
    owns
}

#[derive(Debug, thiserror::Error)]
pub enum SubscriberError {
    #[error("room connect failed: {0}")]
    Connect(#[from] livekit::RoomError),
    #[error("{0}")]
    PlayoutDelayConfiguration(String),
}

/// One received, decoded frame plus the sender-embedded metadata needed to
/// compute glass-to-glass latency (SPEC.md §7).
pub struct ReceivedFrame {
    pub width: u32,
    pub height: u32,
    /// Wall-clock microseconds (sender's clock) when the frame was captured
    /// from ScreenCaptureKit -- carried via LiveKit's frame metadata
    /// trailer (see `transport::publisher`).
    pub capture_timestamp_us: Option<u64>,
    pub frame_id: Option<u32>,
    /// Wall-clock microseconds (receiver's clock) when this frame was
    /// pulled off the decoded-frame stream. This is only comparable with
    /// `capture_timestamp_us` after diagnostics applies the data-channel
    /// sender/receiver clock offset; raw cross-machine subtraction is invalid.
    pub receive_timestamp_us: u64,
}

pub struct Subscriber {
    pub room: Arc<Room>,
}

impl Subscriber {
    /// Connect to `url` as `identity` in `room_name`, auto-subscribing to
    /// all published tracks. `on_frame` is invoked for every decoded video
    /// frame received from ANY remote video track (the M0 spike only
    /// expects one).
    pub async fn connect(
        url: &str,
        token: &str,
        on_frame: impl Fn(ReceivedFrame) + Send + Sync + 'static,
    ) -> Result<Self, SubscriberError> {
        Self::connect_with_quality_request(url, token, None, on_frame).await
    }

    /// Same as [`Subscriber::connect`], but optionally issues an explicit
    /// `UpdateTrackSettings` quality request on every subscribed video track.
    /// `None` sends nothing, which is what BOTH real receive paths do for
    /// camera tracks today (`start_compositor_feed` requests HIGH only for
    /// `petal-window-*`; the JS gallery bridge sends no track settings at
    /// all). `examples/camera_cadence_probe` drives the explicit arms to
    /// measure whether such a request changes the SFU's initial layer choice
    /// at all, and to force the low layer as a positive control (#592).
    pub async fn connect_with_quality_request(
        url: &str,
        token: &str,
        quality_request: Option<VideoQuality>,
        on_frame: impl Fn(ReceivedFrame) + Send + Sync + 'static,
    ) -> Result<Self, SubscriberError> {
        let playout_delay_ms =
            playout_delay_ms_from_env().map_err(SubscriberError::PlayoutDelayConfiguration)?;
        let mut room_options = RoomOptions::default();
        room_options.auto_subscribe = true;

        let (room, mut events) = Room::connect(url, token, room_options).await?;
        let room = Arc::new(room);

        log::info!(
            "Subscriber connected: room='{}' sid={}",
            room.name(),
            room.sid().await
        );

        let on_frame = Arc::new(on_frame);

        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                if let RoomEvent::TrackSubscribed {
                    track,
                    publication,
                    participant,
                } = event
                {
                    let RemoteTrack::Video(video_track) = track else {
                        continue;
                    };
                    log::info!(
                        "Subscribed to video track from participant '{}'",
                        participant.identity()
                    );
                    if let Some(milliseconds) = playout_delay_ms {
                        configure_playout_delay(&video_track, milliseconds);
                    }
                    if let Some(quality) = quality_request {
                        publication.set_video_quality(quality);
                    }
                    let on_frame = on_frame.clone();
                    tokio::spawn(async move {
                        let rtc_track = video_track.rtc_track();
                        let mut stream = NativeVideoStream::new(rtc_track);
                        while let Some(frame) = stream.next().await {
                            let receive_timestamp_us = now_us();
                            let (capture_timestamp_us, frame_id) = frame
                                .frame_metadata
                                .as_ref()
                                .map(|m| (m.user_timestamp, m.frame_id))
                                .unwrap_or((None, None));
                            on_frame(ReceivedFrame {
                                width: frame.buffer.width(),
                                height: frame.buffer.height(),
                                capture_timestamp_us,
                                frame_id,
                                receive_timestamp_us,
                            });
                        }
                        log::info!("Video stream ended");
                    });
                }
            }
        });

        Ok(Self { room })
    }
}

/// Start the REAL receiver-side compositor feed on the event receiver
/// registered by `Room::connect` (SPEC.md §4.4). Called once per room
/// connection from `session::join_room`, exactly like
/// `telepointer::start_receiver_for_room`/`presence::start_for_room`, but it
/// consumes the connect-time receiver so LiveKit's initial `Connected` and
/// early `TrackSubscribed` events are not lost to a late `room.subscribe()`
/// registration (#357).
///
/// `local_identity` is this process's own LiveKit identity -- used only to
/// skip a track this same process published.
///
/// For each subscribed remote video track:
/// 1. Recovers `window_id` from the track name
///    (`publisher::window_id_from_track_name`) -- a video track that does not
///    parse is an invariant violation because the native subscription
///    coordinator admits only canonical window shares: this feed is
///    specifically for shared-WINDOW tracks, not every video track in the
///    room.
/// 2. Opens (idempotently) a real compositor window for that `window_id` via
///    `compositor::ensure_window`.
/// 3. Runs a per-track decode loop identical in structure to
///    `Subscriber::connect`'s above, but pulls the REAL `CVPixelBufferRef`
///    out of each frame instead of only reading its dimensions, and pushes
///    it straight into the compositor window with `compositor::push_frame`
///    -- zero CPU copies from decode to the `AVSampleBufferDisplayLayer` (see
///    `native_display.rs`).
/// 4. On `TrackUnsubscribed`/`ParticipantDisconnected`, tears down the
///    corresponding compositor window(s) (SPEC.md §4.4 lifecycle: "when a
///    remote participant stops sharing... tear down... when a new remote
///    share starts, create one").
#[cfg(target_os = "macos")]
pub(crate) fn start_compositor_feed(
    app: &tauri::AppHandle,
    mut events: tokio::sync::mpsc::UnboundedReceiver<RoomEvent>,
    room: Arc<Room>,
    local_identity: String,
    generation: RoomGeneration,
) {
    let playout_delay_ms = playout_delay_ms_from_env().unwrap_or_else(|error| panic!("{error}"));
    let app = app.clone();
    let window_states = Arc::new(Mutex::new(
        HashMap::<ReceiveWindowKey, ReceiveWindowState>::new(),
    ));
    let feed_epoch = COMPOSITOR_FEED_EPOCH
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        .wrapping_add(1);

    tauri::async_runtime::spawn(async move {
        let mut watchdog = tokio::time::interval(NO_FRAME_WATCHDOG_INTERVAL);
        // #298 receiver-side reconciliation rides this existing tick rather
        // than adding a timer or a per-trigger signal: reconnect, publication
        // replacement, and subscription churn all surface as the same thing --
        // local state disagreeing with `discover_window_publications`.
        let feed_started = Instant::now();
        let mut recovery_ledger = crate::transport::reconcile::RecoveryLedger::new();
        let mut reconnect_lifecycle = ReconnectLifecycle::default();
        loop {
            let event = tokio::select! {
                _ = watchdog.tick() => {
                    if !generation.is_current() {
                        log::debug!("compositor feed: exiting for stale room generation");
                        break;
                    }
                    log_receiver_frame_health(&window_states);
                    retire_no_frame_windows(&app, &room, &window_states);
                    // Strictly after-the-fact: join-time TrackSubscribed
                    // delivery is already structural (#364), so reconciling
                    // during it would only race a track arriving normally.
                    if feed_started.elapsed() >= crate::transport::reconcile::FIRST_PASS_GRACE {
                        crate::transport::reconcile::run_reconciliation_pass(
                            &app,
                            &room,
                            &mut recovery_ledger,
                            reconnect_lifecycle.is_reconnecting(),
                        );
                    }
                    continue;
                }
                event = events.recv() => event,
            };
            let Some(event) = event else {
                break;
            };
            if !generation.is_current() {
                log::debug!("compositor feed: exiting for stale room generation");
                break;
            }
            match event {
                RoomEvent::TrackSubscribed {
                    track,
                    publication,
                    participant,
                } => {
                    if participant.identity().to_string() == local_identity {
                        continue;
                    }
                    let RemoteTrack::Video(video_track) = track else {
                        continue;
                    };
                    if let Some(milliseconds) = playout_delay_ms {
                        configure_playout_delay(&video_track, milliseconds);
                    }
                    let track_name = video_track.name();
                    let Some(window_id) =
                        crate::transport::publisher::window_id_from_track_name(&track_name)
                    else {
                        // The coordinator never admits non-window video. If
                        // one reaches this feed, SDK subscription semantics or
                        // the ownership seam changed underneath us.
                        crate::transport::native_subscription::log_unexpected_native_video(
                            &track_name,
                        );
                        continue;
                    };

                    let owner_identity = participant.identity().to_string();
                    let receive_key = ReceiveWindowKey::new(owner_identity.clone(), window_id);
                    // Shared subscription policy: capture canonical dims
                    // (pre-registration, #416), register the publication,
                    // request HIGH, and hint the canonical dimensions — the
                    // SAME call the Windows feed makes, so the two platforms
                    // can't drift.
                    let mut canonical_source_size = register_and_request_shared_window_subscription(
                        &publication,
                        &owner_identity,
                        window_id,
                    );
                    let owner_display_name = participant.name();
                    let owner_display_name = if owner_display_name.is_empty() {
                        owner_identity.clone()
                    } else {
                        owner_display_name
                    };
                    let source_title =
                        crate::transport::publisher::shared_window_title_from_metadata(
                            &participant.metadata(),
                            window_id,
                        )
                        .unwrap_or_else(|| track_name.clone());
                    let source_kind = crate::transport::publisher::shared_window_kind_from_metadata(
                        &participant.metadata(),
                        window_id,
                    );
                    let share_instance_id =
                        crate::transport::publisher::shared_window_share_instance_from_metadata(
                            &participant.metadata(),
                            window_id,
                        );
                    if canonical_source_size.is_none()
                        && source_kind
                            == crate::transport::publisher::SharedSourceKind::DisplayRegion
                    {
                        canonical_source_size = crate::transport::publisher::
                            shared_window_region_physical_size_from_metadata(
                                &participant.metadata(),
                                window_id,
                            );
                    }
                    let source_title = source_title_for_kind(source_kind, &source_title);
                    let source_scale_metadata =
                        crate::transport::publisher::shared_window_scale_from_metadata(
                            &participant.metadata(),
                            window_id,
                        );
                    // The sharer's own denial (petalWindowRemoteControl) is
                    // separate from "metadata hasn't arrived yet": the first is
                    // permanent and must read as such, the second is transient.
                    let remote_control_disallowed =
                        !crate::transport::publisher::shared_window_remote_control_allowed_from_metadata(
                            &participant.metadata(),
                            window_id,
                        );
                    let remote_control_available =
                        source_scale_metadata.is_some() && !remote_control_disallowed;
                    if !remote_control_available && !remote_control_disallowed {
                        log::debug!(
                            "compositor feed: native metadata not available yet for window {window_id} from '{}'; remote control stays hidden until metadata arrives",
                            participant.identity()
                        );
                    }
                    let source_scale = source_scale_metadata.unwrap_or(1.0);
                    let source_url = crate::transport::publisher::shared_window_url_from_metadata(
                        &participant.metadata(),
                        window_id,
                    );
                    let owner_palette_index =
                        crate::transport::publisher::identity_palette_index_from_metadata(
                            &participant.metadata(),
                        );
                    let color_profile =
                        shared_window_color_profile_or_default(&participant.metadata(), window_id);

                    log::info!(
                        "compositor feed: track subscribed for window {window_id} from '{owner_display_name}' ({owner_identity}), color_profile {color_profile:?}"
                    );
                    // #682: owns this decode loop's lifetime. Cloned into the
                    // spawned loop below via `next_frame_or_cancelled`; the
                    // original is stored on the state itself so
                    // `insert_window_state`/`remove_window_state` can cancel
                    // it later without needing anything else in scope.
                    let cancel_token = CancellationToken::new();
                    insert_window_state(
                        &window_states,
                        receive_key.clone(),
                        ReceiveWindowState::new(
                            owner_identity.clone(),
                            track_name.clone(),
                            color_profile,
                            Instant::now(),
                            cancel_token.clone(),
                        ),
                    );
                    // #360: a window held across an automatic rejoin is
                    // re-bound here: the registry entry written above tracks
                    // it again, so the rejoin hold lets go and the
                    // `already_open` republish path below reuses the window.
                    // A re-bound window keeps its paused label until its
                    // first new frame clears the hold (`push_frame`).
                    let rebound_after_rejoin = crate::compositor::claim_rejoin_hold(
                        &owner_identity,
                        window_id,
                        generation.value(),
                    );
                    if !rebound_after_rejoin {
                        crate::compositor::set_window_media_paused(
                            &app,
                            &owner_identity,
                            window_id,
                            false,
                        );
                    }
                    crate::diagnostics::record_native_video_stream_state(
                        &app,
                        &owner_identity,
                        &track_name,
                        "active",
                        "livekit-rust-track-subscribed",
                    );

                    // A republish under the SAME window_id (SPEC.md §4.3's
                    // focus-quality switch, `session.rs`'s `apply_quality`
                    // unpublish+republish) fires a fresh `TrackSubscribed`
                    // for a window whose compositor window is already open --
                    // `ensure_window` itself is idempotent (no-op if already
                    // open), so the window/header/pointer overlay are left
                    // exactly as they are; only a new decode loop is started
                    // below, for the NEW track. #682 correction: the OLD
                    // track's decode loop does NOT end on its own here --
                    // `stream.next()` merely stopping yielding does not make
                    // it return (the underlying `VideoFrameQueue` is only
                    // closed by this same task's own `NativeVideoStream::drop`,
                    // which never runs while the task is parked awaiting the
                    // next frame). What actually prevents the double-feed is
                    // `insert_window_state` above: it cancels the OLD state's
                    // `CancellationToken` before installing this new one, so
                    // the old loop's `next_frame_or_cancelled` race resolves
                    // to `Cancelled` and it exits -- logged here so a
                    // quality-switch republish is visibly distinguishable
                    // from a genuinely new share in the logs.
                    let already_open =
                        crate::compositor::is_open_for_owner(&owner_identity, window_id);
                    if already_open {
                        // #679: info -- this is the third way to get no pill,
                        // and it must be visible in a default-level field log.
                        log::info!(
                            "compositor feed: window {window_id} already open -- treating this TrackSubscribed as a republish (e.g. focus-quality switch); no share-started pill (#679)"
                        );
                    }

                    crate::compositor::ensure_window(
                        &app,
                        window_id,
                        &owner_identity,
                        &owner_display_name,
                        &source_title,
                        source_url,
                        source_kind,
                        share_instance_id,
                        source_scale,
                        remote_control_available,
                        remote_control_disallowed,
                        owner_palette_index,
                        canonical_source_size,
                    );

                    // #875 review F1: seed this window's z-rank from
                    // metadata already available at TrackSubscribed time,
                    // the same way every other per-window field above
                    // (title/kind/scale/url/palette) is seeded here.
                    // `ensure_window` always inserts a fresh window with
                    // `z_rank: None`, and the ONLY other writer is the
                    // `ParticipantMetadataChanged` handler below, which only
                    // fires again on a metadata CHANGE -- so a rank that was
                    // already published before this window existed (a
                    // rearrange right after a share starts, before this
                    // subscribe lands) would otherwise be lost until the
                    // sharer's next rearrangement, possibly never.
                    crate::compositor::update_window_z_rank(
                        &owner_identity,
                        window_id,
                        crate::transport::publisher::shared_window_z_rank_from_metadata(
                            &participant.metadata(),
                            window_id,
                        ),
                    );

                    // #679: the "<Name> is sharing a window" pill fires only
                    // for a GENUINELY new remote share -- never for the
                    // republish `already_open` just logged above (a
                    // quality-switch/resize unpublish+republish), and never
                    // for a re-subscribe that follows a transport-side
                    // teardown (reconnect, stalled watchdog, or a deliberate
                    // manual hide -- see
                    // `compositor::consume_share_started_pill_suppression`'s
                    // doc comment for why `already_open` alone is NOT a
                    // sufficient gate for that second case: a full reconnect
                    // removes the key from the open set entirely, so the very
                    // next TrackSubscribed would look identical to a brand
                    // new share without this separate, reason-keyed check).
                    if !already_open {
                        let suppressed = crate::compositor::consume_share_started_pill_suppression(
                            &owner_identity,
                            window_id,
                        );
                        if suppressed {
                            // #679: info, not debug. A field report of "the
                            // pill never appears" is undiagnosable if every
                            // branch of this decision is invisible at the
                            // default log level -- there are three distinct
                            // ways to get no pill (already_open, suppressed,
                            // emitted-but-never-shown) and the log has to say
                            // which one happened.
                            log::info!(
                                "share_notice: suppressed the remote-share-started pill for window {window_id} from '{owner_identity}' (transport-side re-subscribe, not a new share) (#679)"
                            );
                        } else {
                            log::info!(
                                "share_notice: emitting remote-share-started pill for window {window_id} from '{owner_identity}' (#679)"
                            );
                            crate::share_notice::emit_remote_share_started(
                                &app,
                                crate::share_notice::RemoteShareStartedPayload {
                                    window_id,
                                    owner_identity: owner_identity.clone(),
                                    owner_display_name: owner_display_name.clone(),
                                    source_title: source_title.clone(),
                                },
                            );
                        }
                    }

                    // (The HIGH layer + canonical dimension hint were already
                    // requested by register_and_request_shared_window_subscription
                    // above; resize updates continue through viewer-demand.)

                    // #110: metadata race. `ensure_window` marshals the actual
                    // AppKit window creation + `s.windows` insertion onto the
                    // main thread via `run_on_main_thread` and returns
                    // immediately -- it does NOT wait for that to land. If
                    // `participant.metadata()` (read just above) didn't yet
                    // carry this window's real title/scale
                    // (`remote_control_available` false), and the real
                    // metadata publish lands as a `ParticipantMetadataChanged`
                    // event in the gap before the insert completes,
                    // `window_ids_for_participant` finds nothing to update and
                    // that refresh is silently dropped -- the header is then
                    // stuck on the TrackSubscribed-time fallback title (or the
                    // raw track name) forever, with no later event to retry
                    // it. Since that's the ONLY symptom this closes (a window
                    // that already got good metadata at subscribe time needs
                    // nothing further), only run it when metadata was
                    // genuinely absent at subscribe time.
                    if !remote_control_available {
                        let app_for_retry = app.clone();
                        let owner_identity_for_retry = owner_identity.clone();
                        let participant_for_retry = participant.clone();
                        let generation_for_retry = generation.clone();
                        tokio::spawn(async move {
                            // Bounded, cheap polling: main-thread scheduling
                            // lag is on the order of milliseconds, not
                            // seconds, so ~1.5s total gives ample margin
                            // without holding a task open indefinitely if
                            // metadata genuinely never arrives (a separate,
                            // real problem this isn't meant to mask).
                            for _ in 0..10 {
                                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                                if !generation_for_retry.is_current() {
                                    return;
                                }
                                if !crate::compositor::window_ids_for_participant(
                                    &owner_identity_for_retry,
                                )
                                .contains(&window_id)
                                {
                                    continue;
                                }
                                let metadata = participant_for_retry.metadata();
                                let Some(source_scale) =
                                    crate::transport::publisher::shared_window_scale_from_metadata(
                                        &metadata, window_id,
                                    )
                                else {
                                    continue;
                                };
                                let source_title =
                                    crate::transport::publisher::shared_window_title_from_metadata(
                                        &metadata, window_id,
                                    )
                                    .unwrap_or_else(|| format!("Shared window {window_id}"));
                                let source_kind =
                                    crate::transport::publisher::shared_window_kind_from_metadata(
                                        &metadata, window_id,
                                    );
                                let share_instance_id = crate::transport::publisher::
                                    shared_window_share_instance_from_metadata(&metadata, window_id);
                                let source_title =
                                    source_title_for_kind(source_kind, &source_title);
                                let source_url =
                                    crate::transport::publisher::shared_window_url_from_metadata(
                                        &metadata, window_id,
                                    );
                                let owner_palette_index =
                                    crate::transport::publisher::identity_palette_index_from_metadata(
                                        &metadata,
                                    );
                                let owner_display_name = participant_for_retry.name();
                                let owner_display_name = if owner_display_name.is_empty() {
                                    owner_identity_for_retry.clone()
                                } else {
                                    owner_display_name
                                };
                                log::info!(
                                    "compositor feed: applying metadata that raced window creation for window {window_id} from '{owner_display_name}' ({owner_identity_for_retry})"
                                );
                                let remote_control_disallowed = !crate::transport::publisher::
                                    shared_window_remote_control_allowed_from_metadata(
                                        &metadata, window_id,
                                    );
                                crate::compositor::update_window_metadata(
                                    &app_for_retry,
                                    window_id,
                                    &owner_identity_for_retry,
                                    &owner_display_name,
                                    &source_title,
                                    source_url,
                                    Some(source_scale),
                                    !remote_control_disallowed,
                                    remote_control_disallowed,
                                    owner_palette_index,
                                    share_instance_id,
                                );
                                return;
                            }
                            log::debug!(
                                "compositor feed: window {window_id} metadata race-retry gave up after 10 attempts (no metadata landed, or window never appeared)"
                            );
                        });
                    }

                    let app_for_frames = app.clone();
                    let feed_generation_for_frames = generation.value();
                    let owner_identity_for_frames = owner_identity.clone();
                    let track_name_for_frames = track_name.clone();
                    let generation_for_frames = generation.clone();
                    let window_states_for_frames = window_states.clone();
                    let receive_key_for_frames = receive_key.clone();
                    // Resolved once here (not re-read live per probe): a
                    // share's sharer-client identity does not change over the
                    // life of one publication, and re-fetching it would need
                    // a `room` handle this per-track spawn does not
                    // otherwise carry.
                    let sharer_kind_for_frames =
                        crate::transport::publisher::shared_window_sharer_client_from_metadata(
                            &participant.metadata(),
                        );
                    let has_frame_metadata = crate::rc_receiver_timing::has_frame_metadata(
                        &publication.frame_metadata_features(),
                    );
                    tokio::spawn(async move {
                        // #907: cloned before `.rtc_track()` below consumes
                        // `video_track` -- this handle drives the periodic
                        // `get_stats()` poll for the quality-based starvation
                        // trigger (see `starvation_action_for_macos`).
                        // `RemoteVideoTrack` is `Clone` (an `Arc` inside).
                        let video_track_for_stats = video_track.clone();
                        // #376: frame ids restart per publication; key frames by its sid.
                        let photon_track =
                            crate::rc_photon::track_key(&video_track_for_stats.sid().to_string());
                        // #374: must precede `NativeVideoStream::new` below, or
                        // decoder-output timing is never wired into the stream.
                        crate::rc_receiver_timing::spawn_for_window_track(
                            &video_track_for_stats,
                            has_frame_metadata,
                            owner_identity_for_frames.clone(),
                            window_id,
                            cancel_token.clone(),
                        );
                        let rtc_track = video_track.rtc_track();
                        // Keep a handle after building the stream (which
                        // takes it by value) so `set_enabled(false)` can be
                        // called on it once this loop exits -- mirrors the
                        // Windows receiver's existing use of the same setter
                        // (`spawn_windows_decode_loop`).
                        let mut stream = NativeVideoStream::new(rtc_track.clone());
                        let mut logged_buffer_type = false;
                        let mut warned_software_fallback = false;
                        let mut software_fallbacks = 0u64;
                        let mut invalid_dimension_frames = 0u64;
                        // #907 starvation watchdog state -- see
                        // `starvation_action_for_macos`. Structurally the
                        // same state machine ported from the Windows decode
                        // loop (`spawn_windows_decode_loop`), plus the
                        // quality-poll fields the liveness-only Windows guard
                        // doesn't need.
                        let mut first_frame_received = false;
                        let mut last_frame_seen = std::time::Instant::now();
                        let mut starved = false;
                        let mut starved_since: Option<std::time::Instant> = None;
                        let mut consecutive_probe_failures: u32 = 0;
                        let mut probe_outstanding = false;
                        // #408: when the last recovery probe was sent (restarts the
                        // liveness clock, see `starvation_liveness_elapsed`) and what
                        // LOW has delivered since the last downgrade.
                        let mut probe_sent_at: Option<std::time::Instant> = None;
                        let mut low_progress = LowFallbackProgress::default();
                        // Gates `record_remote_video_stalled` to ONCE per
                        // stall episode (the diagnostic event, not the
                        // repair-request resend, which still fires on every
                        // post-cap probe). Reset alongside
                        // `consecutive_probe_failures` when a real frame
                        // proves the stall is over, so a LATER stall on the
                        // same window/loop reports again.
                        let mut stall_diagnostic_sent = false;
                        let mut last_quality_check = std::time::Instant::now();
                        let mut prev_qp_sum: u64 = 0;
                        let mut prev_frames_decoded: u32 = 0;
                        let mut consecutive_high_qp_samples: u32 = 0;
                        let mut qp_signal_available: Option<bool> = None;
                        let mut last_stats_error_logged: Option<std::time::Instant> = None;
                        const STATS_ERROR_LOG_THROTTLE: Duration = Duration::from_secs(60);
                        // #907 review finding 1 (CRITICAL): this MUST be a
                        // persistent `Interval` created once here, not
                        // `tokio::time::sleep(STARVATION_CHECK_INTERVAL)`
                        // built fresh inside the `select!` below. A `sleep`
                        // constructed inside a `select!` arm is a brand-new
                        // future every loop iteration -- at any frame rate
                        // faster than the interval (i.e. any healthy stream
                        // at all) the frame branch wins the race EVERY time
                        // and the sleep never gets a chance to elapse. The
                        // exact incident this quality check exists to catch
                        // is frames arriving continuously at QP 31.1 -- with
                        // a recreated sleep, this tick would never fire while
                        // that was happening, so `get_stats()` would never
                        // be called and the QP downgrade could never trigger
                        // for the case it was built for. Confirmed by
                        // adversarial review (counselors #907) and fixed here
                        // the same way as the Windows decode loop's
                        // equivalent tick (`spawn_windows_decode_loop`).
                        let mut watchdog_tick = tokio::time::interval(STARVATION_CHECK_INTERVAL);
                        watchdog_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                        loop {
                            let frame = tokio::select! {
                                _ = watchdog_tick.tick() => {
                                    if !first_frame_received {
                                        // Subscription negotiation still in
                                        // flight; nothing to evaluate yet.
                                        continue;
                                    }
                                    if last_quality_check.elapsed() >= QUALITY_STATS_POLL_INTERVAL {
                                        last_quality_check = std::time::Instant::now();
                                        match video_track_for_stats.get_stats().await {
                                        Ok(stats) => {
                                            let inbound_video = stats.iter().find_map(|s| match s {
                                                RtcStats::InboundRtp(inbound)
                                                    if inbound.stream.kind == "video" =>
                                                {
                                                    Some(inbound.inbound.clone())
                                                }
                                                _ => None,
                                            });
                                            match inbound_video {
                                                Some(sample) => {
                                                    match inbound_qp_sample(
                                                        prev_qp_sum,
                                                        prev_frames_decoded,
                                                        sample.qp_sum,
                                                        sample.frames_decoded,
                                                    ) {
                                                        QpSample::Average(avg_qp) => {
                                                            if qp_signal_available != Some(true) {
                                                                qp_signal_available = Some(true);
                                                                log::info!(
                                                                    "compositor feed: window {window_id} inbound QP telemetry available (avg {avg_qp:.1}); quality-based starvation guard active (#907)"
                                                                );
                                                            }
                                                            if avg_qp >= QUALITY_DOWNGRADE_AVG_QP {
                                                                consecutive_high_qp_samples =
                                                                    consecutive_high_qp_samples.saturating_add(1);
                                                            } else {
                                                                consecutive_high_qp_samples = 0;
                                                            }
                                                        }
                                                        QpSample::Unsupported => {
                                                            // #907 review finding 8: explicitly
                                                            // reset (not just "leave untouched") --
                                                            // once we know this decoder path never
                                                            // populates qp_sum, a prior streak of
                                                            // genuine `Average` samples must not
                                                            // keep counting toward a downgrade off
                                                            // of stale evidence.
                                                            consecutive_high_qp_samples = 0;
                                                            if qp_signal_available.is_none() {
                                                                qp_signal_available = Some(false);
                                                                log::info!(
                                                                    "compositor feed: window {window_id} decoder does not populate inbound qp_sum; quality-based starvation guard disabled, liveness-only (#907)"
                                                                );
                                                            }
                                                        }
                                                        // Deliberately NOT reset here: a poll that
                                                        // landed between decoded frames is an
                                                        // ABSENCE of evidence, not evidence of
                                                        // health, and resetting on it would let a
                                                        // genuinely sustained high-QP streak get
                                                        // broken up by poll-boundary luck alone.
                                                        QpSample::NoNewFrames => {}
                                                    }
                                                    prev_qp_sum = sample.qp_sum;
                                                    prev_frames_decoded = sample.frames_decoded;
                                                }
                                                None => {
                                                    if qp_signal_available.is_none() {
                                                        qp_signal_available = Some(false);
                                                        log::info!(
                                                            "compositor feed: window {window_id} no inbound-rtp video stats found; quality-based starvation guard disabled, liveness-only (#907)"
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                        Err(error) => {
                                            // #907 review finding 8: `if let Ok(stats) = ...`
                                            // with no `else` silently swallowed every
                                            // `get_stats()` failure -- a persistently broken
                                            // stats poll (and the quality-based guard riding
                                            // on it) would have left no trace at all.
                                            // Throttled, not per-tick.
                                            let should_log = last_stats_error_logged
                                                .is_none_or(|last| last.elapsed() >= STATS_ERROR_LOG_THROTTLE);
                                            if should_log {
                                                last_stats_error_logged = Some(std::time::Instant::now());
                                                log::warn!(
                                                    "compositor feed: window {window_id} get_stats() failed: {error:?} (throttled to once per {}s; quality-based starvation guard cannot observe QP while this persists)",
                                                    STATS_ERROR_LOG_THROTTLE.as_secs()
                                                );
                                            }
                                        }
                                        }
                                    }
                                    let since_last_frame = starvation_liveness_elapsed(
                                        last_frame_seen.elapsed(),
                                        probe_sent_at.map(|t| t.elapsed()),
                                    );
                                    let since_starved = starved_since.map(|t| t.elapsed());
                                    let sender_lower = SenderLowerRungs::for_window(
                                        &owner_identity_for_frames,
                                        window_id,
                                    );
                                    let base_action = starvation_action_for_macos(
                                        since_last_frame,
                                        starved,
                                        since_starved,
                                        consecutive_probe_failures,
                                        consecutive_high_qp_samples,
                                        low_progress,
                                    );
                                    match starvation_action_with_sender_report(
                                        base_action,
                                        since_last_frame,
                                        starved,
                                        consecutive_probe_failures,
                                        sender_lower,
                                    ) {
                                        StarvationAction::Keep => {}
                                        StarvationAction::HoldHigh => {
                                            // #408: same failure accounting as a
                                            // downgrade after a probe -- a re-request
                                            // that produced no frame is a failed probe.
                                            if probe_outstanding {
                                                consecutive_probe_failures =
                                                    consecutive_probe_failures.saturating_add(1);
                                            }
                                            let past_repair_cap =
                                                consecutive_probe_failures >= STARVATION_PROBE_FAILURE_CAP;
                                            probe_outstanding = true;
                                            probe_sent_at = Some(std::time::Instant::now());
                                            let publication = window_publications()
                                                .lock_unpoisoned()
                                                .get(&(owner_identity_for_frames.clone(), window_id))
                                                .cloned();
                                            if let Some(pub_) = publication {
                                                pub_.set_video_quality(VideoQuality::High);
                                            }
                                            log::warn!(
                                                "compositor feed: window {window_id} no frame for >= {}s but the sender reports its lower rungs are not delivering; staying on HIGH and re-requesting it instead of downgrading to LOW (re-request failures so far: {consecutive_probe_failures}) (#408)",
                                                since_last_frame.as_secs()
                                            );
                                            crate::diagnostics::journal_media(
                                                &app_for_frames,
                                                format!("stall: window {window_id} held HIGH (sender lower rungs not delivering), re-requested HIGH (failures so far {consecutive_probe_failures})"),
                                            );
                                            if past_repair_cap {
                                                log::warn!(
                                                    "compositor feed: window {window_id} past {STARVATION_PROBE_FAILURE_CAP} HIGH re-request failures; also asking the owner to repair the publication (#408)"
                                                );
                                                crate::viewer_demand::publish_window_repair_request(
                                                    &app_for_frames,
                                                    window_id,
                                                );
                                                if !stall_diagnostic_sent {
                                                    stall_diagnostic_sent = true;
                                                    let held_by_no_frame_watchdog = window_states_for_frames
                                                        .lock_unpoisoned()
                                                        .get(&receive_key_for_frames)
                                                        .map(|state| state.held_no_frames)
                                                        .unwrap_or(false);
                                                    crate::diagnostics::record_remote_video_stalled(
                                                        sharer_kind_for_frames,
                                                        held_by_no_frame_watchdog,
                                                        consecutive_probe_failures
                                                            .saturating_sub(STARVATION_PROBE_FAILURE_CAP),
                                                        last_frame_seen.elapsed(),
                                                    );
                                                }
                                            }
                                        }
                                        StarvationAction::DowngradeToLow => {
                                            if probe_outstanding {
                                                consecutive_probe_failures =
                                                    consecutive_probe_failures.saturating_add(1);
                                            } else {
                                                consecutive_probe_failures = 0;
                                            }
                                            probe_outstanding = false;
                                            probe_sent_at = None;
                                            low_progress = LowFallbackProgress {
                                                frames_since_downgrade: 0,
                                                liveness_downgrade: since_last_frame >= STARVATION_DOWNGRADE_AFTER,
                                            };
                                            starved = true;
                                            starved_since = Some(std::time::Instant::now());
                                            // Reset the quality counter: the
                                            // downgrade already acted on it,
                                            // and it must not immediately
                                            // re-trigger once back on a
                                            // (lower-resolution) layer.
                                            consecutive_high_qp_samples = 0;
                                            let publication = window_publications()
                                                .lock_unpoisoned()
                                                .get(&(owner_identity_for_frames.clone(), window_id))
                                                .cloned();
                                            if let Some(pub_) = publication {
                                                pub_.set_video_quality(VideoQuality::Low);
                                            }
                                            log::warn!(
                                                "compositor feed: window {window_id} downgrading subscription to LOW (no frame for >= {}s, or sustained high QP >= {consecutive_high_qp_samples} consecutive samples); probe failures so far: {consecutive_probe_failures} (#907)",
                                                STARVATION_DOWNGRADE_AFTER.as_secs()
                                            );
                                            crate::diagnostics::journal_media(
                                                &app_for_frames,
                                                format!("stall: window {window_id} downgraded subscription to LOW (probe failures so far {consecutive_probe_failures})"),
                                            );
                                        }
                                        StarvationAction::ProbeHigh => {
                                            // Read before any reset below --
                                            // this is the failure count the
                                            // probe about to run is
                                            // ATTEMPTING to clear, not a
                                            // count already reset by it.
                                            let past_repair_cap =
                                                consecutive_probe_failures >= STARVATION_PROBE_FAILURE_CAP;
                                            probe_outstanding = true;
                                            probe_sent_at = Some(std::time::Instant::now());
                                            starved = false;
                                            starved_since = None;
                                            let publication = window_publications()
                                                .lock_unpoisoned()
                                                .get(&(owner_identity_for_frames.clone(), window_id))
                                                .cloned();
                                            if let Some(pub_) = publication {
                                                pub_.set_video_quality(VideoQuality::High);
                                            }
                                            log::warn!(
                                                "compositor feed: window {window_id} recovery probe: re-requesting HIGH after {}s on LOW ({} frames on LOW; probe failure {})",
                                                since_starved.unwrap_or_default().as_secs(),
                                                low_progress.frames_since_downgrade,
                                                consecutive_probe_failures + 1
                                            );
                                            crate::diagnostics::journal_media(
                                                &app_for_frames,
                                                format!(
                                                    "stall: window {window_id} recovery probe re-requesting HIGH (probe failure {})",
                                                    consecutive_probe_failures + 1
                                                ),
                                            );
                                            // `starvation_action` no longer gives up past
                                            // STARVATION_PROBE_FAILURE_CAP -- it keeps probing on the
                                            // STARVATION_PROBE_MAX cadence forever. A browser sharer
                                            // does not self-heal like the native sharer does, so once
                                            // our own probing alone has failed this many times in a
                                            // row, also ask the sharer to repair the publication over
                                            // the same channel `retire_no_frame_windows` uses.
                                            if past_repair_cap {
                                                log::warn!(
                                                    "compositor feed: window {window_id} past {STARVATION_PROBE_FAILURE_CAP} probe failures; also asking the owner to repair the publication"
                                                );
                                                crate::diagnostics::journal_media(
                                                    &app_for_frames,
                                                    format!("stall: window {window_id} asked the owner to repair the publication"),
                                                );
                                                crate::viewer_demand::publish_window_repair_request(
                                                    &app_for_frames,
                                                    window_id,
                                                );
                                                // Once per stall episode, not once per (repeated,
                                                // 120s-cadenced) repair request -- see
                                                // `stall_diagnostic_sent`'s declaration.
                                                if !stall_diagnostic_sent {
                                                    stall_diagnostic_sent = true;
                                                    // Read the no-frame watchdog's own hold flag
                                                    // rather than asserting "held" -- the tag must
                                                    // report what the receiver recorded, not what
                                                    // the never-black-frame rule implies.
                                                    let held_by_no_frame_watchdog = window_states_for_frames
                                                        .lock_unpoisoned()
                                                        .get(&receive_key_for_frames)
                                                        .map(|state| state.held_no_frames)
                                                        .unwrap_or(false);
                                                    crate::diagnostics::record_remote_video_stalled(
                                                        sharer_kind_for_frames,
                                                        held_by_no_frame_watchdog,
                                                        consecutive_probe_failures
                                                            .saturating_sub(STARVATION_PROBE_FAILURE_CAP),
                                                        last_frame_seen.elapsed(),
                                                    );
                                                }
                                            }
                                        }
                                    }
                                    continue;
                                }
                                outcome = next_frame_or_cancelled(&mut stream, &cancel_token) => outcome,
                            };
                            match &frame {
                                FrameOrCancelled::Frame(Some(_)) => {
                                    if !first_frame_received {
                                        first_frame_received = true;
                                    }
                                    last_frame_seen = std::time::Instant::now();
                                    if starved {
                                        low_progress.frames_since_downgrade =
                                            low_progress.frames_since_downgrade.saturating_add(1);
                                    }
                                    // #907 review finding 7: the FIRST frame
                                    // received after issuing a recovery probe
                                    // is conclusive success evidence for THAT
                                    // probe -- clear it and reset the failure
                                    // streak here. Without this, an
                                    // outstanding probe that actually
                                    // succeeded stays "outstanding" forever,
                                    // and an unrelated stall/QP event much
                                    // later gets miscounted as a continuation
                                    // of that already-succeeded probe's
                                    // failure history.
                                    if probe_outstanding {
                                        probe_outstanding = false;
                                        consecutive_probe_failures = 0;
                                        stall_diagnostic_sent = false;
                                    }
                                }
                                _ => {}
                            }
                            let frame = match frame {
                                FrameOrCancelled::Cancelled => {
                                    // #682: the normal exit path now. This
                                    // window's `ReceiveWindowState` entry was
                                    // removed or replaced
                                    // (`remove_window_state`/
                                    // `insert_window_state`), so there is
                                    // nothing left for this loop to feed.
                                    log::info!(
                                        "compositor feed: decode loop cancelled for window {window_id} (receive state removed or replaced, #682)"
                                    );
                                    break;
                                }
                                FrameOrCancelled::Frame(None) => {
                                    // Not observed in practice (#682's
                                    // mechanics writeup: the underlying
                                    // `VideoFrameQueue` is only closed by this
                                    // task's own `NativeVideoStream::drop`,
                                    // which cannot run before this `await`
                                    // returns) -- kept as a safety net, not
                                    // relied on.
                                    log::info!(
                                        "compositor feed: video stream ended for window {window_id}"
                                    );
                                    break;
                                }
                                FrameOrCancelled::Frame(Some(frame)) => frame,
                            };
                            // #682 counselors-review follow-up: `select!` is
                            // biased toward `cancelled()` (see
                            // `next_frame_or_cancelled`), but if a frame was
                            // ALREADY dequeued from the stream in the same
                            // poll that raced a concurrent cancellation, this
                            // loop can still observe one stale frame after
                            // its entry was replaced -- `mark_frame_received`
                            // would then attribute it to the NEW state. Drop
                            // it here instead: cheaper than trying to make
                            // the race itself atomic, and turns "bounded to
                            // one misattributed frame" into "bounded to
                            // zero."
                            if cancel_token.is_cancelled() {
                                log::debug!(
                                    "compositor feed: dropping one already-dequeued frame for window {window_id} after cancellation"
                                );
                                continue;
                            }
                            if !generation_for_frames.is_current() {
                                log::debug!(
                                    "compositor feed: video stream exiting for stale room generation"
                                );
                                break;
                            }
                            // Before `mark_frame_received` on purpose: a
                            // stream yielding ONLY invalid frames must look
                            // frameless to the no-frame watchdog so its
                            // retire/resubscribe repair still fires.
                            let frame_width = frame.buffer.width();
                            let frame_height = frame.buffer.height();
                            if !decoded_frame_dimensions_valid(frame_width, frame_height) {
                                invalid_dimension_frames += 1;
                                if invalid_dimension_frames == 1
                                    || invalid_dimension_frames % INVALID_DIMENSION_LOG_EVERY == 0
                                {
                                    log::warn!(
                                        "compositor feed: window {window_id} dropping decoded frame with invalid dimensions {frame_width}x{frame_height} (count {invalid_dimension_frames}) -- to_i420 on such a frame aborts the process"
                                    );
                                }
                                continue;
                            }
                            let Some(color_profile) = mark_frame_received(
                                &window_states_for_frames,
                                &receive_key_for_frames,
                            ) else {
                                // #682 item 3: a stateless frame (this
                                // window's state was removed/replaced but the
                                // cancellation hasn't taken effect on this
                                // exact frame yet) does none of the
                                // diagnostics/CVBuffer/push_frame work below.
                                continue;
                            };
                            let receive_timestamp_us = now_us();
                            let frame_id = frame.frame_metadata.as_ref().and_then(|m| m.frame_id);
                            let present_stamp = crate::rc_receiver_timing::controlled_frame_stamp(
                                &owner_identity_for_frames,
                                window_id,
                                receive_timestamp_us,
                                frame_id,
                                photon_track,
                            );
                            crate::diagnostics::record_native_receiver_frame(
                                &app_for_frames,
                                &owner_identity_for_frames,
                                &track_name_for_frames,
                                frame_id,
                            );
                            if let Some((capture_timestamp_us, frame_id)) = frame
                                .frame_metadata
                                .as_ref()
                                .map(|m| (m.user_timestamp, m.frame_id))
                                .and_then(|(ts, id)| ts.map(|ts| (ts, id)))
                            {
                                // Crisp mode (#384 Phase 1 spike, not wired up
                                // yet): `capture_timestamp_us` here is the SAME
                                // axis `crisp_still::StillValidity` uses to
                                // invalidate a stale still (see that type's
                                // doc comment) -- a follow-up should call
                                // `crisp_still::StillValidity::observe_video_frame(capture_timestamp_us)`
                                // (per-window_id) right here, on every real
                                // decoded video frame, so a still can never
                                // outlive the video frame that supersedes it.
                                crate::diagnostics::record_glass_to_glass_frame_timing(
                                    &app_for_frames,
                                    &owner_identity_for_frames,
                                    &track_name_for_frames,
                                    capture_timestamp_us,
                                    receive_timestamp_us,
                                    frame_id,
                                );
                            }
                            let buffer_type = frame.buffer.buffer_type();
                            if !logged_buffer_type {
                                // Verification hook (see task's honesty
                                // requirement): log the REAL buffer type of
                                // the first decoded frame for this track, so
                                // whether the zero-copy `Native`/CVPixelBuffer
                                // path is actually in use is a directly
                                // observed fact, not an assumption. Every
                                // other build in this module only ever read
                                // `frame.width`/`height`, never this.
                                log::info!(
                                    "compositor feed: window {window_id} first frame buffer_type={buffer_type:?} {}x{}",
                                    frame.buffer.width(),
                                    frame.buffer.height()
                                );
                                logged_buffer_type = true;
                            }

                            if buffer_type == VideoBufferType::Native {
                                if let Some(native) = frame.buffer.as_native() {
                                    let cv_pixel_buffer = native.get_cv_pixel_buffer();
                                    if !cv_pixel_buffer.is_null() {
                                        crate::native_display::attach_video_color_profile_to_cv_pixel_buffer(
                                            cv_pixel_buffer,
                                            color_profile,
                                        );
                                        crate::compositor::push_frame(
                                            &app_for_frames,
                                            &owner_identity_for_frames,
                                            window_id,
                                            cv_pixel_buffer,
                                            frame.buffer.width(),
                                            frame.buffer.height(),
                                            feed_generation_for_frames,
                                            present_stamp,
                                        );
                                        continue;
                                    }
                                }
                            }
                            let i420 = frame.buffer.to_i420();
                            software_fallbacks += 1;
                            if !warned_software_fallback {
                                warned_software_fallback = true;
                                log::warn!(
                                    "compositor feed: software decode fallback activated for window {window_id} track '{track_name_for_frames}'"
                                );
                            }
                            crate::diagnostics::record_native_receiver_software_fallback(
                                &app_for_frames,
                                &owner_identity_for_frames,
                                &track_name_for_frames,
                                software_fallbacks,
                            );
                            let (y, u, v) = i420.data();
                            let (y_stride, u_stride, v_stride) = i420.strides();
                            match crate::native_display::i420_to_cv_pixel_buffer_with_color_profile(
                                crate::native_display::I420Planes {
                                    y,
                                    y_stride,
                                    u,
                                    u_stride,
                                    v,
                                    v_stride,
                                    width: i420.width(),
                                    height: i420.height(),
                                },
                                color_profile,
                            ) {
                                Ok(pixel_buffer) => {
                                    crate::compositor::push_frame(
                                        &app_for_frames,
                                        &owner_identity_for_frames,
                                        window_id,
                                        pixel_buffer.as_ptr(),
                                        i420.width(),
                                        i420.height(),
                                        feed_generation_for_frames,
                                        present_stamp,
                                    );
                                }
                                Err(e) => {
                                    log::warn!(
                                        "compositor feed: window {window_id} failed software I420->CVPixelBuffer fallback for buffer_type={buffer_type:?}: {e:?}"
                                    );
                                }
                            }
                        }
                        // #682 item 2: on every exit path (cancelled, stale
                        // generation, or the unreached natural-end fallback
                        // above), stop libwebrtc from decoding this track on
                        // our behalf. This is the one lever in this loop that
                        // plausibly reclaims actual decode CPU, not just
                        // Rust-side bookkeeping -- decode itself happens
                        // upstream of `NativeVideoStream`'s sink, inside
                        // libwebrtc's `VideoReceiveStream2`, before any frame
                        // reaches this task at all. Cancelling the task (via
                        // `insert_window_state`/`remove_window_state`) and
                        // dropping `stream` here reclaim the Rust-side
                        // per-frame work and this task's own memory/refs --
                        // a DIFFERENT saving from this call, which is why
                        // both are done rather than relying on cancellation
                        // alone.
                        //
                        // Counselors-review guard: `set_enabled` is a plain
                        // sync FFI call on the shared `RtcVideoTrack` handle,
                        // not scoped to this subscription -- if a SUCCESSOR
                        // loop for this same key is already live (a
                        // replacement-insert race), disabling here would
                        // silently kill the successor's live feed with
                        // nothing to ever re-enable it (no #682 exit path
                        // calls `set_enabled(true)`), a delayed black/frozen
                        // share only the 30s watchdog would eventually
                        // surface. Every `add_subscribed_media_track` call
                        // observed in the pinned livekit SDK builds a fresh
                        // `RemoteVideoTrack`, so two `TrackSubscribed` events
                        // are not currently expected to share a handle -- but
                        // that is an SDK-internal invariant this code doesn't
                        // control, so check the cheap, structural signal
                        // instead of assuming it holds.
                        let successor_is_live = window_states_for_frames
                            .lock_unpoisoned()
                            .contains_key(&receive_key_for_frames);
                        if successor_is_live {
                            log::debug!(
                                "compositor feed: window {window_id} skipping set_enabled(false) -- a successor receive state is already live for this key"
                            );
                        } else {
                            rtc_track.set_enabled(false);
                        }
                    });
                }
                RoomEvent::TrackUnsubscribed {
                    track,
                    publication,
                    participant,
                } => {
                    let RemoteTrack::Video(video_track) = track else {
                        continue;
                    };
                    if let Some(window_id) =
                        crate::transport::publisher::window_id_from_track_name(&video_track.name())
                    {
                        let owner_identity = participant.identity().to_string();
                        let receive_key = ReceiveWindowKey::new(owner_identity.clone(), window_id);
                        apply_teardown_decision(
                            &app,
                            &room,
                            &window_states,
                            &receive_key,
                            &publication.sid().to_string(),
                            "unsubscribe",
                            false,
                            crate::compositor::RemoveWindowReason::TrackUnsubscribed,
                        );
                    }
                }
                // A remote peer *unpublishing* a shared window (e.g. clicking
                // "stop sharing") fires `TrackUnpublished`, and in this SDK
                // version that does NOT reliably also fire `TrackUnsubscribed`
                // on the subscriber -- so without this arm the compositor window
                // would linger showing a frozen last frame after the sharer
                // stopped. `publication.name()` carries the same
                // `petal-window-<id>` track name we key windows by.
                RoomEvent::TrackUnpublished {
                    publication,
                    participant,
                } => {
                    if let Some(window_id) =
                        crate::transport::publisher::window_id_from_track_name(&publication.name())
                    {
                        let owner_identity = participant.identity().to_string();
                        let receive_key = ReceiveWindowKey::new(owner_identity.clone(), window_id);
                        apply_teardown_decision(
                            &app,
                            &room,
                            &window_states,
                            &receive_key,
                            &publication.sid().to_string(),
                            "unpublish",
                            true,
                            crate::compositor::RemoveWindowReason::TrackUnpublished,
                        );
                    }
                }
                // #51 waterproofing: `TrackPublished` fires as soon as the SFU
                // registers a remote participant's new track, before the SFU
                // answers the native subscription request. Logging it gives a
                // diagnostic anchor point: if a share never becomes visible,
                // "was TrackPublished seen at all for this identity/track"
                // answers whether the publish reached this client's room-event
                // stream versus subscription silently never completing.
                RoomEvent::TrackPublished {
                    publication,
                    participant,
                } => {
                    let owner_identity = participant.identity().to_string();
                    if owner_identity == local_identity {
                        continue;
                    }
                    let track_name = publication.name();
                    let is_window_share =
                        crate::transport::publisher::window_id_from_track_name(&track_name)
                            .is_some();
                    log::info!(
                        "compositor feed: track published sid={} name='{track_name}' kind={:?} from '{owner_identity}' (window_share={is_window_share}); awaiting native subscription",
                        publication.sid(),
                        publication.kind()
                    );
                }
                // #51 waterproofing: previously unhandled (fell into the `_ =>
                // {}` catch-all with zero log trace). This is the room event
                // for "a native subscription request failed" -- exactly the
                // shape of bug this file exists to catch (a remote share that
                // *was* published but never becomes a visible compositor
                // window for this viewer, with no prior log line explaining
                // why). Surfacing it turns a silent no-op into a diagnosable
                // WARN.
                RoomEvent::TrackSubscriptionFailed {
                    participant,
                    error,
                    track_sid,
                } => {
                    log::warn!(
                        "compositor feed: track subscription FAILED sid={track_sid} from '{}': {error} -- that participant's share may silently never appear for this viewer",
                        participant.identity()
                    );
                }
                RoomEvent::TrackMuted {
                    participant,
                    publication,
                } => {
                    if participant.identity().to_string() == local_identity {
                        continue;
                    }
                    let track_name = publication.name();
                    let Some(window_id) =
                        crate::transport::publisher::window_id_from_track_name(&track_name)
                    else {
                        continue;
                    };
                    window_states
                        .lock_unpoisoned()
                        .entry(ReceiveWindowKey::new(
                            participant.identity().to_string(),
                            window_id,
                        ))
                        .or_insert_with(|| {
                            ReceiveWindowState::new(
                                participant.identity().to_string(),
                                track_name.clone(),
                                shared_window_color_profile_or_default(
                                    &participant.metadata(),
                                    window_id,
                                ),
                                Instant::now(),
                                // No decode loop owns this placeholder entry
                                // (TrackMuted arriving before TrackSubscribed
                                // has one to reuse) -- an inert token nothing
                                // ever races against or cancels twice.
                                CancellationToken::new(),
                            )
                        })
                        .track_muted = true;
                    log::info!("compositor feed: track muted for window {window_id}");
                    crate::compositor::set_window_media_paused(
                        &app,
                        &participant.identity().to_string(),
                        window_id,
                        true,
                    );
                    crate::diagnostics::record_native_video_stream_state(
                        &app,
                        &participant.identity().to_string(),
                        &track_name,
                        "paused",
                        "livekit-rust-track-muted",
                    );
                }
                RoomEvent::TrackUnmuted {
                    participant,
                    publication,
                } => {
                    if participant.identity().to_string() == local_identity {
                        continue;
                    }
                    let track_name = publication.name();
                    let Some(window_id) =
                        crate::transport::publisher::window_id_from_track_name(&track_name)
                    else {
                        continue;
                    };
                    {
                        let mut states = window_states.lock_unpoisoned();
                        let state = states
                            .entry(ReceiveWindowKey::new(
                                participant.identity().to_string(),
                                window_id,
                            ))
                            .or_insert_with(|| {
                                ReceiveWindowState::new(
                                    participant.identity().to_string(),
                                    track_name.clone(),
                                    shared_window_color_profile_or_default(
                                        &participant.metadata(),
                                        window_id,
                                    ),
                                    Instant::now(),
                                    // See the identical TrackMuted placeholder
                                    // above: no decode loop owns this entry.
                                    CancellationToken::new(),
                                )
                            });
                        state.track_muted = false;
                        state.last_frame_at.get_or_insert_with(Instant::now);
                    }
                    log::info!("compositor feed: track unmuted for window {window_id}");
                    crate::compositor::set_window_media_paused(
                        &app,
                        &participant.identity().to_string(),
                        window_id,
                        false,
                    );
                    crate::diagnostics::record_native_video_stream_state(
                        &app,
                        &participant.identity().to_string(),
                        &track_name,
                        "active",
                        "livekit-rust-track-unmuted",
                    );
                }
                RoomEvent::Reconnecting => {
                    reconnect_lifecycle.set_reconnecting(true);
                    set_reconnecting(&window_states, true);
                }
                RoomEvent::Reconnected => {
                    reconnect_lifecycle.set_reconnecting(false);
                    set_reconnecting(&window_states, false);
                }
                RoomEvent::ParticipantMetadataChanged {
                    participant,
                    metadata,
                    ..
                } => {
                    let owner_identity = participant.identity().to_string();
                    if owner_identity == local_identity {
                        continue;
                    }
                    let owner_display_name = participant.name();
                    let owner_display_name = if owner_display_name.is_empty() {
                        owner_identity.clone()
                    } else {
                        owner_display_name
                    };
                    let mut window_ids =
                        crate::compositor::window_ids_for_participant(&owner_identity);
                    // #875 review F3: also refresh a RETIRED (viewer-hidden)
                    // window's z-rank while it's hidden, not just open ones
                    // -- otherwise `plan_participant_raise` restores it into
                    // its stale at-hide position instead of the sharer's
                    // current order. `update_window_metadata` below already
                    // safely no-ops for a window_id with no open entry, so
                    // widening this enumeration only feeds the z-rank path.
                    window_ids.extend(crate::compositor::retired_window_ids_for_participant(
                        &owner_identity,
                    ));
                    #[cfg(target_os = "windows")]
                    window_ids.extend(
                        crate::windows_compositor::compositor_list_windows()
                            .into_iter()
                            .filter(|window| window.owner_identity == owner_identity)
                            .map(|window| window.window_id),
                    );
                    window_ids.sort_unstable();
                    window_ids.dedup();
                    for window_id in window_ids {
                        let source_scale_metadata =
                            crate::transport::publisher::shared_window_scale_from_metadata(
                                &metadata, window_id,
                            );
                        let Some(source_scale) = source_scale_metadata else {
                            continue;
                        };
                        let source_title =
                            crate::transport::publisher::shared_window_title_from_metadata(
                                &metadata, window_id,
                            )
                            .unwrap_or_else(|| format!("Shared window {window_id}"));
                        let source_kind =
                            crate::transport::publisher::shared_window_kind_from_metadata(
                                &metadata, window_id,
                            );
                        let share_instance_id = crate::transport::publisher::
                            shared_window_share_instance_from_metadata(&metadata, window_id);
                        let source_title = source_title_for_kind(source_kind, &source_title);
                        let source_url =
                            crate::transport::publisher::shared_window_url_from_metadata(
                                &metadata, window_id,
                            );
                        let owner_palette_index =
                            crate::transport::publisher::identity_palette_index_from_metadata(
                                &metadata,
                            );
                        let remote_control_disallowed = !crate::transport::publisher::
                            shared_window_remote_control_allowed_from_metadata(
                                &metadata, window_id,
                            );
                        log::info!(
                            "compositor feed: metadata refreshed for native window {window_id} from '{owner_display_name}' ({owner_identity}); remote control {}",
                            if remote_control_disallowed { "DENIED by the sharer" } else { "enabled" }
                        );
                        crate::compositor::update_window_metadata(
                            &app,
                            window_id,
                            &owner_identity,
                            &owner_display_name,
                            &source_title,
                            source_url,
                            Some(source_scale),
                            !remote_control_disallowed,
                            remote_control_disallowed,
                            owner_palette_index,
                            share_instance_id,
                        );
                        // #875: `petalWindowZOrder` -- store this window's
                        // front-to-back rank within the sharer's
                        // currently-shared subset, if the sharer publishes
                        // it. Absent/malformed metadata (older sharer, or no
                        // order published yet) decodes to `None`, which
                        // clears any stale rank rather than leaving one from
                        // before this window dropped out of the shared set.
                        crate::compositor::update_window_z_rank(
                            &owner_identity,
                            window_id,
                            crate::transport::publisher::shared_window_z_rank_from_metadata(
                                &metadata, window_id,
                            ),
                        );
                        #[cfg(target_os = "windows")]
                        {
                            let share_instance_id =
                                crate::transport::publisher::shared_window_share_instance_from_metadata(
                                    &metadata,
                                    window_id,
                                );
                            let control_mode = crate::transport::publisher::
                                shared_window_control_mode_from_metadata(&metadata, window_id);
                            crate::windows_compositor::update_window_metadata(
                                &app,
                                (owner_identity.clone(), window_id),
                                owner_display_name.clone(),
                                source_title.clone(),
                                source_kind,
                                true,
                                share_instance_id,
                                control_mode,
                            )
                            .await;
                        }

                        // #251: color_profile was previously read only at
                        // TrackSubscribed. Under #249's >3s signaling-stall
                        // path, the track can publish before metadata
                        // arrives, so a receiver can subscribe while
                        // color_profile is still the fallback default and --
                        // unlike title/kind/url/scale above -- never see it
                        // corrected. Refresh it here too, fill-only-when-
                        // present so a metadata update that doesn't carry
                        // color info can't clobber an already-correct value.
                        if let Some(new_profile) =
                            refreshed_color_profile_from_metadata(&metadata, window_id)
                        {
                            let receive_key =
                                ReceiveWindowKey::new(owner_identity.clone(), window_id);
                            if update_receive_window_color_profile(
                                &window_states,
                                &receive_key,
                                new_profile,
                            ) {
                                log::info!(
                                    "compositor feed: color_profile refreshed for window {window_id} from '{owner_display_name}' ({owner_identity}) -> {new_profile:?}"
                                );
                            }
                        }
                    }
                }
                RoomEvent::ParticipantDisconnected(participant) => {
                    let identity = participant.identity().to_string();
                    // A full LiveKit reconnect dispatches this event before
                    // `RoomEvent::Reconnecting`, so neither event order nor
                    // the room's current publication set can classify it. Do
                    // not drop receive/publication tracking here: an orphaned
                    // tracked entry is what lets reconciliation retire a real
                    // departure instead of creating a permanent held phantom.
                    handle_participant_disconnected(&participant.name(), &identity, |identity| {
                        crate::compositor::hold_windows_for_participant_reconnect(&app, identity);
                    });
                }
                _ => {}
            }
        }
        cancel_all_window_states(&window_states);
        if forget_all_window_publications_if_feed_current(feed_epoch) {
            log::debug!("compositor feed: exiting; cleared its publication registry");
        } else {
            log::info!(
                "compositor feed: stale feed exiting after a newer feed started; leaving its publication registry intact (#360)"
            );
        }
    });
}

/// Cancel every remaining `window_states` entry's decode loop and drop the
/// entries (#682 follow-up, counselors review). Every `break` out of
/// `start_compositor_feed`'s event loop above (stale generation, closed
/// events channel -- i.e. ordinary room leave/rejoin, not just a republish)
/// used to drop `window_states` with no cleanup. Dropping a
/// `CancellationToken` does NOT fire `cancelled()` -- so without this call,
/// every decode loop still parked in `stream.next()` at leave/rejoin time
/// leaked forever, reproducing #682's exact defect (a task outliving its
/// state) on the most common exit path, not only the republish path the
/// rest of this fix targets. A named function rather than an inline block so
/// the test below drives this exact code, not a duplicated restatement of
/// it.
fn cancel_all_window_states(states: &Arc<Mutex<HashMap<ReceiveWindowKey, ReceiveWindowState>>>) {
    for (_, state) in states.lock_unpoisoned().drain() {
        state.cancel.cancel();
    }
}

fn source_title_for_kind(
    kind: crate::transport::publisher::SharedSourceKind,
    source_title: &str,
) -> String {
    match kind {
        crate::transport::publisher::SharedSourceKind::Window => source_title.to_string(),
        crate::transport::publisher::SharedSourceKind::DisplayRegion => "Petal View".to_string(),
        crate::transport::publisher::SharedSourceKind::Display => {
            let trimmed = source_title.trim();
            if trimmed.is_empty() {
                "Screen".to_string()
            } else if trimmed.to_ascii_lowercase().starts_with("screen") {
                trimmed.to_string()
            } else {
                format!("Screen - {trimmed}")
            }
        }
    }
}

#[cfg(target_os = "windows")]
pub(crate) fn start_compositor_feed(
    app: &tauri::AppHandle,
    mut events: tokio::sync::mpsc::UnboundedReceiver<RoomEvent>,
    // `room` queries the SFU's live publication set for the receiver-side
    // resize-republish decision (does a replacement publication for the
    // window already exist?).
    room: Arc<Room>,
    local_identity: String,
    generation: RoomGeneration,
    on_forced_disconnect: tokio::sync::mpsc::UnboundedSender<livekit::DisconnectReason>,
) {
    // The Windows feed creates/closes Tauri WebviewWindows for remote shares
    // (the surface route renders the header), so it needs the app handle.
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        // Receiver-side cadence log (verification item 10's "measured rather
        // than inferred"): per 5s interval, how many decoded frames were
        // dispatched to the native compositor.
        let frames_this_interval = Arc::new(std::sync::atomic::AtomicU64::new(0));
        // Track subscription time separately from frame timing. A source can
        // crash before its first decoded frame, in which case
        // `active_frame_keys()` has no entry and a frame-only watchdog would
        // never notice the native window it already created.
        let mut window_subscribed_at: HashMap<
            crate::windows_compositor::WindowKey,
            std::time::Instant,
        > = HashMap::new();
        let mut health_interval = tokio::time::interval(std::time::Duration::from_secs(5));
        loop {
            let event = tokio::select! {
                _ = health_interval.tick() => {
                    if !generation.is_current() {
                        log::debug!("windows compositor feed: exiting for stale room generation");
                        break;
                    }
                    let frames = frames_this_interval.swap(0, std::sync::atomic::Ordering::Relaxed);
                    let paused = crate::windows_compositor::off_screen_window_count();
                    if paused > 0 {
                        // A 0-fps health line with every window minimized/
                        // hidden would read as a broken receiver; say why.
                        log::info!(
                            "windows compositor feed: {frames} frame(s) dispatched to compositor in last 5s ({:.1} fps, {paused} window(s) paused off-screen)",
                            frames as f64 / 5.0
                        );
                    } else {
                        log::info!(
                            "windows compositor feed: {frames} frame(s) dispatched to compositor in last 5s ({:.1} fps)",
                            frames as f64 / 5.0
                        );
                    }
                    // Windows no-frame watchdog: the first 30s is a safety
                    // net for a missing unpublish and a poor-network stall.
                    // A source crash can leave the SFU publication present
                    // forever, though, and the sender may have no opportunity
                    // to negotiate its removal. Do not let that stale
                    // publication pin the frozen native window forever:
                    // retire it at the hard receiver-side deadline.
                    let now = std::time::Instant::now();
                    let mut watchdog_keys = window_subscribed_at
                        .keys()
                        .cloned()
                        .collect::<std::collections::HashSet<_>>();
                    watchdog_keys.extend(crate::windows_compositor::active_frame_keys());
                    for key in watchdog_keys {
                        if !generation.is_current() {
                            break;
                        }
                        // A source that crashed before its first frame has no
                        // frame timing at all; its subscription clock is the
                        // only evidence it ever arrived.
                        let last_media_at = crate::windows_compositor::last_frame_at(&key)
                            .or_else(|| window_subscribed_at.get(&key).copied());
                        let Some(last_media_at) = last_media_at else {
                            continue;
                        };
                        let silence = now.duration_since(last_media_at);
                        if silence < NO_FRAME_RETIRE_AFTER {
                            continue;
                        }
                        // A deliberately hidden/minimized remote window has
                        // no decoded frames by design. Its liveness clock is
                        // paused until it is visible again; only an on-screen
                        // frozen window is a user-visible stale-window bug.
                        if !crate::windows_compositor::window_is_on_screen(&key) {
                            // Reset the source clock while hidden so a user
                            // receives a fresh resume grace period.
                            window_subscribed_at.insert(key.clone(), now);
                            crate::windows_compositor::drop_frame_timing(&key);
                            continue;
                        }
                        let (owner_identity, window_id) = &key;
                        let publication_exists =
                            window_publication_exists(&room, owner_identity, *window_id, &[]);
                        if publication_exists && !stale_publication_should_retire(silence) {
                            log::debug!(
                                "windows compositor feed: window {window_id} from '{owner_identity}' has no frames for >= {}s but the SFU still holds the publication; keeping the frozen window until the stale-source deadline",
                                NO_FRAME_RETIRE_AFTER.as_secs()
                            );
                            continue;
                        }
                        if publication_exists {
                            log::warn!(
                                "windows compositor feed: window {window_id} from '{owner_identity}' has no frames for >= {}s while the SFU still holds the publication; retiring stale frozen window without sender negotiation",
                                STALE_PUBLICATION_RETIRE_AFTER.as_secs()
                            );
                        } else {
                            log::warn!(
                                "windows compositor feed: no frames for window {window_id} from '{owner_identity}' for >= {}s and the SFU holds no publication; retiring frozen window",
                                NO_FRAME_RETIRE_AFTER.as_secs()
                            );
                        }
                        crate::windows_compositor::remove_window(&app, key.clone()).await;
                        window_subscribed_at.remove(&key);
                        crate::windows_compositor::drop_frame_timing(&key);
                    }
                    continue;
                }
                event = events.recv() => event,
            };
            let Some(event) = event else {
                break;
            };
            if !generation.is_current() {
                log::debug!("windows compositor feed: exiting for stale room generation");
                break;
            }
            match event {
                RoomEvent::TrackSubscribed {
                    track,
                    publication,
                    participant,
                } => {
                    if participant.identity().to_string() == local_identity {
                        continue;
                    }
                    let RemoteTrack::Video(video_track) = track else {
                        continue;
                    };
                    let track_name = video_track.name();
                    let Some(window_id) =
                        crate::transport::publisher::window_id_from_track_name(&track_name)
                    else {
                        // The coordinator never admits non-window video. If
                        // one reaches this feed, SDK subscription semantics or
                        // the ownership seam changed underneath us.
                        crate::transport::native_subscription::log_unexpected_native_video(
                            &track_name,
                        );
                        continue;
                    };
                    let owner_identity = participant.identity().to_string();
                    let key = (owner_identity.clone(), window_id);
                    // Reset the receiver-side liveness clock for every new
                    // subscription, including a republish. A replacement
                    // that has not produced its first frame must get its own
                    // full grace period rather than inheriting the old SID's
                    // last-frame timestamp.
                    window_subscribed_at.insert(key.clone(), std::time::Instant::now());
                    crate::windows_compositor::drop_frame_timing(&key);
                    // Record the window's current publication so the
                    // TrackUnpublished arm's sid guard (`resolve_teardown` ←
                    // `window_publications()`) can recognize a genuine
                    // unpublish as terminal. The macOS feed does this insert
                    // in its own TrackSubscribed arm; without it on Windows
                    // every unpublish reads `current_sid == None` and is
                    // skipped as "stale" — the frozen window lingers until
                    // the sharer disconnects.
                    window_publications()
                        .lock_unpoisoned()
                        .insert((owner_identity.clone(), window_id), publication.clone());
                    let source_title =
                        crate::transport::publisher::shared_window_title_from_metadata(
                            &participant.metadata(),
                            window_id,
                        )
                        .unwrap_or_else(|| track_name.clone());
                    let source_kind = crate::transport::publisher::shared_window_kind_from_metadata(
                        &participant.metadata(),
                        window_id,
                    );
                    let source_url = crate::transport::publisher::shared_window_url_from_metadata(
                        &participant.metadata(),
                        window_id,
                    );
                    let share_instance_id =
                        crate::transport::publisher::shared_window_share_instance_from_metadata(
                            &participant.metadata(),
                            window_id,
                        );
                    let remote_control_disallowed =
                        !crate::transport::publisher::shared_window_remote_control_allowed_from_metadata(
                            &participant.metadata(),
                            window_id,
                        );
                    let remote_control_available = (share_instance_id.is_some()
                        || crate::transport::publisher::shared_window_scale_from_metadata(
                            &participant.metadata(),
                            window_id,
                        )
                        .is_some())
                        && !remote_control_disallowed;
                    let control_mode =
                        crate::transport::publisher::shared_window_control_mode_from_metadata(
                            &participant.metadata(),
                            window_id,
                        );
                    // Human-readable handle for the header title — mirrors the
                    // macOS feed: participant name, falling back to the UUID
                    // identity when the peer set no display name.
                    let participant_name = participant.name();
                    let owner_display_name = if participant_name.is_empty() {
                        owner_identity.clone()
                    } else {
                        participant_name
                    };
                    log::info!(
                        "windows compositor feed: track subscribed for window {window_id} from '{owner_display_name}' ({owner_identity}) title='{source_title}'"
                    );
                    // Reattach (sender republish under the same window id):
                    // `create_window` is idempotent, so a fresh
                    // TrackSubscribed only starts a new decode loop; the
                    // window keeps its position and last presented frame.
                    // Shared subscription policy (same call as the macOS
                    // feed, so the two can't drift): captures the canonical
                    // encode resolution (used to size the window to the FULL
                    // source resolution, macOS parity — previously the
                    // window followed the first decoded low layer and stayed
                    // perpetually downscaled), registers the publication,
                    // requests the HIGH layer, and hints the canonical
                    // dimensions so the SFU serves the tier closest to the
                    // true resolution (without it, Windows parked on the low
                    // layer and the canonical-sized window upscaled q ~2.1x —
                    // the murky-text complaint).
                    let mut canonical_source_size = register_and_request_shared_window_subscription(
                        &publication,
                        &owner_identity,
                        window_id,
                    );
                    if canonical_source_size.is_none()
                        && source_kind
                            == crate::transport::publisher::SharedSourceKind::DisplayRegion
                    {
                        canonical_source_size = crate::transport::publisher::
                            shared_window_region_physical_size_from_metadata(
                                &participant.metadata(),
                                window_id,
                            );
                    }
                    if !crate::windows_compositor::window_open_for(&key) {
                        crate::windows_compositor::create_window(
                            &app,
                            key.clone(),
                            owner_display_name,
                            source_title,
                            source_url,
                            source_kind,
                            remote_control_available,
                            share_instance_id,
                            control_mode,
                            canonical_source_size,
                            // #322: the sharer's chosen color, as on macOS.
                            crate::transport::publisher::identity_palette_index_from_metadata(
                                &participant.metadata(),
                            ),
                        )
                        .await;
                    } else {
                        log::debug!(
                            "windows compositor feed: window {window_id} already open -- treating this TrackSubscribed as a republish"
                        );
                    }
                    if let Some(size) = canonical_source_size {
                        // `create_window` is intentionally idempotent, but a
                        // sender resize can reuse the same window key. Refresh
                        // the source geometry before the replacement frames
                        // arrive so control/drawing coordinates do not retain
                        // the old publication dimensions.
                        crate::windows_compositor::update_window_canonical_source_size(
                            key.clone(),
                            size,
                        )
                        .await;
                    }
                    // #694: owns this decode loop's lifetime. Cancels
                    // whatever token a PRIOR loop for this same key was
                    // racing (the republish/replacement-insert case just
                    // above -- `window_open_for` was already true), so a
                    // republish stops the old loop instead of double-feeding
                    // the compositor alongside the new one. Mirrors #682's
                    // `insert_window_state` on macOS, adapted to this file's
                    // key-only registry (`windows_compositor` has no
                    // per-window async state map to hang the token off).
                    let cancel_token = crate::windows_compositor::install_decode_loop_token(&key);
                    spawn_windows_decode_loop(
                        video_track,
                        key,
                        source_kind == crate::transport::publisher::SharedSourceKind::DisplayRegion,
                        crate::rc_receiver_timing::has_frame_metadata(
                            &publication.frame_metadata_features(),
                        ),
                        generation.clone(),
                        frames_this_interval.clone(),
                        cancel_token,
                    );
                }
                RoomEvent::ParticipantMetadataChanged {
                    participant,
                    metadata,
                    ..
                } => {
                    let owner_identity = participant.identity().to_string();
                    if owner_identity == local_identity {
                        continue;
                    }
                    let owner_display_name = participant.name();
                    let owner_display_name = if owner_display_name.is_empty() {
                        owner_identity.clone()
                    } else {
                        owner_display_name
                    };
                    for window in crate::windows_compositor::compositor_list_windows().await {
                        if window.owner_identity != owner_identity {
                            continue;
                        }
                        let window_id = window.window_id;
                        // The pinned SDK can fail to deliver the remote
                        // TrackUnpublished event when the sharer's sender
                        // teardown negotiation fails or races with a leave.
                        // The sender still clears this Petal metadata after
                        // stopping the share, so an update that no longer
                        // declares the window is a visual-teardown fallback --
                        // but only once the SFU confirms no publication is
                        // left (see `metadata_window_verdict`).
                        match metadata_window_verdict(&metadata, window_id, || {
                            window_publication_exists(&room, &owner_identity, window_id, &[])
                        }) {
                            MetadataWindowVerdict::Keep => {}
                            MetadataWindowVerdict::HoldForPublication => {
                                log::info!(
                                    "windows compositor feed: metadata no longer declares window {window_id} from '{owner_identity}', but the SFU still holds a publication; the window keeps its last frame on screen"
                                );
                                continue;
                            }
                            MetadataWindowVerdict::Retire => {
                                log::info!(
                                    "windows compositor feed: metadata no longer declares window {window_id} from '{owner_identity}' and the SFU holds no publication, removing stale window"
                                );
                                let key = (owner_identity.clone(), window_id);
                                crate::windows_compositor::remove_window(&app, key.clone()).await;
                                window_subscribed_at.remove(&key);
                                continue;
                            }
                        }
                        let source_title =
                            crate::transport::publisher::shared_window_title_from_metadata(
                                &metadata, window_id,
                            );
                        let source_title =
                            source_title.unwrap_or_else(|| window.source_title.clone());
                        let source_kind =
                            crate::transport::publisher::shared_window_kind_from_metadata(
                                &metadata, window_id,
                            );
                        let source_url =
                            crate::transport::publisher::shared_window_url_from_metadata(
                                &metadata, window_id,
                            );
                        let share_instance_id =
                            crate::transport::publisher::shared_window_share_instance_from_metadata(
                                &metadata, window_id,
                            );
                        let remote_control_disallowed =
                            !crate::transport::publisher::shared_window_remote_control_allowed_from_metadata(
                                &metadata, window_id,
                            );
                        let remote_control_available = (share_instance_id.is_some()
                            || crate::transport::publisher::shared_window_scale_from_metadata(
                                &metadata, window_id,
                            )
                            .is_some())
                            && !remote_control_disallowed;
                        let control_mode =
                            crate::transport::publisher::shared_window_control_mode_from_metadata(
                                &metadata, window_id,
                            );
                        crate::windows_compositor::update_window_metadata(
                            &app,
                            (owner_identity.clone(), window_id),
                            owner_display_name.clone(),
                            source_title,
                            source_url,
                            source_kind,
                            remote_control_available,
                            share_instance_id,
                            control_mode,
                            crate::transport::publisher::identity_palette_index_from_metadata(
                                &metadata,
                            ),
                        )
                        .await;
                    }
                }
                RoomEvent::TrackUnsubscribed { track, .. } => {
                    // Do NOT remove the compositor window: it keeps the last
                    // presented frame. #694 correction (mirrors #682's finding
                    // on the macOS side): the decode loop does NOT end on its
                    // own here -- `stream.next()` merely not yielding does not
                    // make it return (the underlying frame queue is only
                    // closed by this same task's own `NativeVideoStream::drop`,
                    // which never runs while the task is parked awaiting the
                    // next frame). What actually stops a superseded loop is
                    // `windows_compositor::install_decode_loop_token`
                    // (TrackSubscribed republish, above) or
                    // `remove_window`/`remove_all_for`/`remove_all` on a real
                    // teardown -- both cancel the loop's token as part of the
                    // same operation. The sender's resize-republish fires
                    // TrackUnsubscribed+TrackSubscribed, and removing the
                    // window here would make it vanish/reappear on every
                    // resize.
                    if let RemoteTrack::Video(video_track) = track {
                        if let Some(window_id) =
                            crate::transport::publisher::window_id_from_track_name(
                                &video_track.name(),
                            )
                        {
                            log::debug!(
                                "windows compositor feed: track unsubscribed for window {window_id} (window kept with frozen frame)"
                            );
                        }
                    }
                }
                // TERMINAL arm: in this SDK an explicit stop-sharing does NOT
                // reliably also fire TrackUnsubscribed, so without this the
                // frozen window would linger forever.
                RoomEvent::TrackUnpublished {
                    publication,
                    participant,
                } => {
                    if let Some(window_id) =
                        crate::transport::publisher::window_id_from_track_name(&publication.name())
                    {
                        let owner_identity = participant.identity().to_string();
                        // The sender's resize-republish unpublishes the old sid
                        // and publishes a new one under the SAME window id.
                        // Ask the SFU's live publication set whether a
                        // replacement is already announced: if so, keep the
                        // window (its last frame freezes until the
                        // replacement's TrackSubscribed reattaches and resizes
                        // it in place) instead of destroying and recreating it
                        // on every resize (#627, #631 — macOS parity).
                        match resolve_teardown(
                            &room,
                            &owner_identity,
                            window_id,
                            &publication.sid().to_string(),
                            true,
                        ) {
                            TeardownDecision::IgnoreSuperseded => {
                                log::debug!(
                                    "windows compositor feed: ignoring stale track unpublish for window {window_id} from '{owner_identity}'"
                                );
                            }
                            TeardownDecision::HoldForReplacement
                            | TeardownDecision::HoldForTransientUnsubscribe => {
                                log::info!(
                                    "windows compositor feed: window {window_id} unpublished by '{owner_identity}' is a republish and the SFU still holds a publication; the window keeps its last frame on screen (#627, #631)"
                                );
                            }
                            TeardownDecision::RemoveWindow => {
                                log::info!(
                                    "windows compositor feed: window {window_id} unpublished by '{owner_identity}' and the SFU holds no replacement, removing"
                                );
                                let key = (owner_identity.clone(), window_id);
                                crate::windows_compositor::remove_window(&app, key.clone()).await;
                                window_subscribed_at.remove(&key);
                            }
                        }
                    }
                }
                RoomEvent::TrackPublished {
                    publication,
                    participant,
                } => {
                    let owner_identity = participant.identity().to_string();
                    if owner_identity == local_identity {
                        continue;
                    }
                    let track_name = publication.name();
                    let is_window_share =
                        crate::transport::publisher::window_id_from_track_name(&track_name)
                            .is_some();
                    log::info!(
                        "windows compositor feed: track published sid={} name='{track_name}' from '{owner_identity}' (window_share={is_window_share}); awaiting native subscription",
                        publication.sid()
                    );
                }
                RoomEvent::ParticipantDisconnected(participant) => {
                    let identity = participant.identity().to_string();
                    if identity == local_identity {
                        continue;
                    }
                    log::info!(
                        "windows compositor feed: participant '{identity}' disconnected; removing their compositor windows"
                    );
                    crate::windows_compositor::remove_all_for(&app, identity.clone()).await;
                    forget_window_publications_for(&identity);
                    window_subscribed_at.retain(|(owner, _), _| owner != &identity);
                }
                RoomEvent::Disconnected { reason } => {
                    log::warn!(
                        "windows compositor feed: room disconnected ({reason:?}); removing all compositor windows"
                    );
                    crate::windows_compositor::remove_all(&app).await;
                    forget_all_window_publications();
                    window_subscribed_at.clear();
                    // Fan out: the session performs its own teardown on the
                    // receiving end (move of the old disconnect watcher).
                    let _ = on_forced_disconnect.send(reason);
                    break;
                }
                _ => {}
            }
        }
        forget_all_window_publications();
    });
}

/// Receiver starvation-policy decision (Windows decode loop watchdog).
/// Pure so the timing policy is unit-testable without a LiveKit session:
///
/// - Not starved + frames flowing: keep the current (HIGH) request.
/// - Not starved + no frame for `STARVATION_DOWNGRADE_AFTER`: the requested
///   layer is dead — downgrade to LOW so the SFU serves the live layer.
/// - Starved on LOW long enough (probe delay with backoff): re-probe HIGH
///   in case the publisher's high layer recovered.
/// - Starved past the failure cap: KEEP probing HIGH, forever, at the
///   backoff ceiling (`starvation_probe_delay` already clamps to
///   `STARVATION_PROBE_MAX` past the cap, so this is "probe every 120s",
///   not "probe faster"). This policy used to give up permanently here
///   ("recovery then comes from a republish/reconnect") -- but nothing on
///   the RECEIVER side ever
///   triggers that republish for a browser sharer, so a receiver stuck
///   past the cap stayed frozen forever with no path back. The macOS
///   caller (`start_compositor_feed`'s decode loop) now also re-sends
///   `viewer_demand::publish_window_repair_request` on every post-cap
///   probe, so this policy no longer depends on an external reconnect to
///   recover -- it asks for one itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StarvationAction {
    Keep,
    DowngradeToLow,
    ProbeHigh,
    /// #408: HIGH stalled but the sender reports its lower rungs are NOT
    /// delivering, so LOW would be a second dead layer. Stay on HIGH and
    /// re-request it instead (re-sends the subscription settings; the SFU's
    /// forwarder asks the publisher for a keyframe when it re-locks). Paced by
    /// `held_high_rerequest_delay`, counted like a failed probe, and paired
    /// with the owner repair request past `STARVATION_PROBE_FAILURE_CAP`.
    HoldHigh,
}

/// #408: what the window's owner last said about its non-top simulcast rungs
/// (`pipeline_stats::remote_lower_rungs`, carried in the per-window
/// `petal.pipeline-stats` sender message). `Unknown` -- an older sender, a
/// single-layer publish, a browser sharer, or a stale report -- keeps the
/// pre-#408 policy exactly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SenderLowerRungs {
    Unknown,
    Delivering,
    NotDelivering,
}

impl SenderLowerRungs {
    fn from_report(report: Option<crate::pipeline_stats::LowerRungsReport>) -> Self {
        match report {
            None => Self::Unknown,
            Some(report) if report.delivering => Self::Delivering,
            Some(_) => Self::NotDelivering,
        }
    }

    fn for_window(owner_identity: &str, window_id: u32) -> Self {
        Self::from_report(crate::pipeline_stats::remote_lower_rungs(
            owner_identity,
            window_id,
        ))
    }
}

/// #408: spacing of `HoldHigh` re-requests after `consecutive_probe_failures`
/// failed ones: 5s, 10s, 20s, 40s, 80s, then `STARVATION_PROBE_MAX`. The first
/// one fires exactly when the old policy would have downgraded.
fn held_high_rerequest_delay(consecutive_probe_failures: u32) -> Duration {
    let multiplier = 1u32 << consecutive_probe_failures.min(5);
    STARVATION_DOWNGRADE_AFTER
        .saturating_mul(multiplier)
        .min(STARVATION_PROBE_MAX)
}

/// #408 part 2: refine the receiver-only decision (`base`, from
/// `starvation_action_with_low_fallback` / `starvation_action_for_macos`)
/// with the sender's own lower-rung verdict.
///
/// - Sender says lower rungs are NOT delivering:
///   - a downgrade to LOW is never issued. A liveness stall becomes
///     `HoldHigh` (re-request HIGH) on the `held_high_rerequest_delay`
///     cadence; a quality (high-QP) downgrade becomes `Keep`, because HIGH
///     IS delivering and LOW has nothing to show.
///   - already on LOW (an earlier downgrade, or the verdict arrived late):
///     probe HIGH now instead of waiting out the LOW trial.
/// - Sender says delivering, or unknown: `base` unchanged.
fn starvation_action_with_sender_report(
    base: StarvationAction,
    since_last_frame: Duration,
    starved: bool,
    consecutive_probe_failures: u32,
    sender: SenderLowerRungs,
) -> StarvationAction {
    if sender != SenderLowerRungs::NotDelivering {
        return base;
    }
    match base {
        StarvationAction::DowngradeToLow => {
            if since_last_frame >= held_high_rerequest_delay(consecutive_probe_failures) {
                StarvationAction::HoldHigh
            } else {
                StarvationAction::Keep
            }
        }
        StarvationAction::Keep if starved => StarvationAction::ProbeHigh,
        other => other,
    }
}

/// Probe delay after `consecutive_probe_failures` (30s, 60s, 120s, capped).
/// Deliberately has no upper bound on its INPUT: `consecutive_probe_failures`
/// keeps incrementing past `STARVATION_PROBE_FAILURE_CAP` now that
/// `starvation_action` probes forever, but the `.min(2)` shift clamp below
/// already saturates the delay at `STARVATION_PROBE_MAX` regardless of how
/// large the failure count grows, so this never needs its own cap.
fn starvation_probe_delay(consecutive_probe_failures: u32) -> Duration {
    let multiplier = 1u32 << consecutive_probe_failures.min(2);
    STARVATION_PROBE_BASE
        .saturating_mul(multiplier)
        .min(STARVATION_PROBE_MAX)
}

fn starvation_action(
    since_last_frame: Duration,
    starved: bool,
    since_starved: Option<Duration>,
    consecutive_probe_failures: u32,
) -> StarvationAction {
    if starved {
        let Some(since_starved) = since_starved else {
            return StarvationAction::Keep;
        };
        // No failure-count cutoff: past `STARVATION_PROBE_FAILURE_CAP` this
        // keeps returning ProbeHigh, on the `STARVATION_PROBE_MAX` cadence,
        // forever -- see the doc comment above. The caller uses
        // `consecutive_probe_failures >= STARVATION_PROBE_FAILURE_CAP` to
        // decide when a probe is also worth pairing with a repair request.
        if since_starved >= starvation_probe_delay(consecutive_probe_failures) {
            StarvationAction::ProbeHigh
        } else {
            StarvationAction::Keep
        }
    } else if since_last_frame >= STARVATION_DOWNGRADE_AFTER {
        StarvationAction::DowngradeToLow
    } else {
        StarvationAction::Keep
    }
}

/// What the receiver has seen since its most recent downgrade to LOW (#408).
/// Fed into `starvation_action_with_low_fallback` so the first downgrade of a
/// stall episode can be cut short when LOW is not a real fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct LowFallbackProgress {
    /// Frames received since the downgrade was requested.
    frames_since_downgrade: u32,
    /// The downgrade was a liveness one (no frame for
    /// `STARVATION_DOWNGRADE_AFTER`), not a quality-triggered one.
    liveness_downgrade: bool,
}

/// #408: should the receiver re-request HIGH before the regular probe delay?
/// Only for the first liveness downgrade of an episode -- see
/// `LOW_FALLBACK_DEAD_AFTER` / `LOW_FALLBACK_FIRST_PROBE`.
fn early_high_probe_due(
    since_starved: Duration,
    consecutive_probe_failures: u32,
    low: LowFallbackProgress,
) -> bool {
    if consecutive_probe_failures != 0 || !low.liveness_downgrade {
        return false;
    }
    if low.frames_since_downgrade == 0 {
        since_starved >= LOW_FALLBACK_DEAD_AFTER
    } else {
        since_starved >= LOW_FALLBACK_FIRST_PROBE
    }
}

/// `starvation_action` plus the #408 early-probe rule. Both decode loops
/// (macOS via `starvation_action_for_macos`, Windows directly) use this.
fn starvation_action_with_low_fallback(
    since_last_frame: Duration,
    starved: bool,
    since_starved: Option<Duration>,
    consecutive_probe_failures: u32,
    low: LowFallbackProgress,
) -> StarvationAction {
    if starved
        && since_starved
            .is_some_and(|since| early_high_probe_due(since, consecutive_probe_failures, low))
    {
        return StarvationAction::ProbeHigh;
    }
    starvation_action(
        since_last_frame,
        starved,
        since_starved,
        consecutive_probe_failures,
    )
}

/// #408: the liveness clock the starvation policy reads. A recovery probe
/// restarts it, so a HIGH re-request gets the full `STARVATION_DOWNGRADE_AFTER`
/// to deliver before it counts as failed. Without this, a probe issued while
/// LOW was silent (the last frame long past) was re-downgraded -- and counted
/// as a probe failure -- on the very next 1s tick, before the SFU could even
/// switch layers.
fn starvation_liveness_elapsed(since_last_frame: Duration, since_probe: Option<Duration>) -> Duration {
    match since_probe {
        Some(since_probe) => since_last_frame.min(since_probe),
        None => since_last_frame,
    }
}

/// One inbound-RTP QP poll compared against the previous poll (#907's
/// macOS quality-based starvation trigger). `frames_decoded` and `qp_sum`
/// are both monotonically non-decreasing counters read from
/// `RemoteVideoTrack::get_stats()`; this reduces two consecutive readings to
/// what changed between them.
#[derive(Debug, Clone, Copy, PartialEq)]
enum QpSample {
    /// No new frame was decoded between the two polls -- too soon to say
    /// anything about quality this interval (not evidence of a healthy
    /// stream OR a starved one).
    NoNewFrames,
    /// Frames decoded advanced but `qp_sum` never moved. A layer that is
    /// genuinely decoding content can never truly average QP 0, so this
    /// means the decoder path (e.g. a given VideoToolbox/H.264 build) does
    /// not populate `qp_sum` at all -- treat the quality signal as
    /// unsupported rather than reporting a false "perfect quality".
    Unsupported,
    /// Average QP of the frames decoded since the last poll.
    Average(f64),
}

fn inbound_qp_sample(
    prev_qp_sum: u64,
    prev_frames_decoded: u32,
    qp_sum: u64,
    frames_decoded: u32,
) -> QpSample {
    let frame_delta = frames_decoded.saturating_sub(prev_frames_decoded);
    if frame_delta == 0 {
        return QpSample::NoNewFrames;
    }
    let qp_delta = qp_sum.saturating_sub(prev_qp_sum);
    if qp_delta == 0 {
        return QpSample::Unsupported;
    }
    QpSample::Average(qp_delta as f64 / f64::from(frame_delta))
}

/// Whether a streak of sustained-high-QP samples is long enough to downgrade
/// the subscription. Pure so the hysteresis threshold is unit-testable
/// without a real decoder or LiveKit session.
fn quality_downgrade_due(consecutive_high_qp_samples: u32) -> bool {
    consecutive_high_qp_samples >= QUALITY_DOWNGRADE_SUSTAINED_SAMPLES
}

/// macOS starvation decision: the Windows `starvation_action` liveness
/// trigger, layered with the quality-based trigger above. A sustained-high-QP
/// streak downgrades immediately (bypassing the liveness clock, since frames
/// ARE arriving) as long as the layer isn't already starved; once starved,
/// the existing probe/backoff policy in `starvation_action` governs recovery
/// unchanged, so the two triggers share one downgrade/probe/give-up state
/// machine rather than fighting each other. The #408 early probe
/// (`starvation_action_with_low_fallback`) applies to liveness downgrades only.
fn starvation_action_for_macos(
    since_last_frame: Duration,
    starved: bool,
    since_starved: Option<Duration>,
    consecutive_probe_failures: u32,
    consecutive_high_qp_samples: u32,
    low: LowFallbackProgress,
) -> StarvationAction {
    if !starved && quality_downgrade_due(consecutive_high_qp_samples) {
        return StarvationAction::DowngradeToLow;
    }
    starvation_action_with_low_fallback(
        since_last_frame,
        starved,
        since_starved,
        consecutive_probe_failures,
        low,
    )
}

/// #694 (Windows sibling of #682): `cancel_token` ties this loop's lifetime
/// to its window's teardown -- installed by the `TrackSubscribed` arm above
/// via `windows_compositor::install_decode_loop_token`, which is also the
/// ONLY place that can hand this loop a token already cancelled at spawn
/// time (a republish that lands and gets superseded before this task's first
/// poll). Every path that removes a Windows compositor window for this key
/// (`windows_compositor::remove_window`/`remove_all_for`/`remove_all`) and
/// `install_decode_loop_token` itself (the replacement-insert case) cancel
/// this same token, so `stream.next()` no longer needing to return `None`
/// for this loop to exit (see `next_frame_or_cancelled`'s doc comment for why
/// it doesn't, in production) stops mattering: cancellation is the loop's
/// real exit path now, exactly as it is for the macOS decode loop.
#[cfg(target_os = "windows")]
fn spawn_windows_decode_loop(
    video_track: RemoteVideoTrack,
    key: crate::windows_compositor::WindowKey,
    is_display_region: bool,
    has_frame_metadata: bool,
    generation: RoomGeneration,
    frames_this_interval: Arc<std::sync::atomic::AtomicU64>,
    cancel_token: CancellationToken,
) {
    use std::sync::atomic::Ordering;
    tauri::async_runtime::spawn(async move {
        // #374: must precede `NativeVideoStream::new` below, or decoder-output
        // timing is never wired into the stream.
        crate::rc_receiver_timing::spawn_for_window_track(
            &video_track,
            has_frame_metadata,
            key.0.clone(),
            key.1,
            cancel_token.clone(),
        );
        // #376: frame ids restart per publication; key frames by its sid.
        let photon_track = crate::rc_photon::track_key(&video_track.sid().to_string());
        let rtc_track = video_track.rtc_track();
        let mut stream = NativeVideoStream::new(rtc_track.clone());
        let mut first_frame_logged = false;
        let mut invalid_dimension_frames = 0u64;
        let mut enabled = true;
        // Starvation watchdog state (see `starvation_action`): the first
        // frame is given the full subscription-negotiation time before the
        // clock starts, so a slow first-frame does NOT read as starvation;
        // the policy engages only once at least one frame has been received
        // and then gone quiet for `STARVATION_DOWNGRADE_AFTER`.
        let mut first_frame_received = false;
        let mut last_frame_seen = std::time::Instant::now();
        let mut starved = false;
        let mut starved_since: Option<std::time::Instant> = None;
        let mut consecutive_probe_failures: u32 = 0;
        // Set when a recovery probe is outstanding; the next stall-downgrade
        // counts as a probe failure, any other downgrade resets the count.
        let mut probe_outstanding = false;
        // #408: see the macOS decode loop's twins of these two.
        let mut probe_sent_at: Option<std::time::Instant> = None;
        let mut low_progress = LowFallbackProgress::default();
        // #907 review finding 1: this MUST be a persistent `Interval` created
        // once here, not `tokio::time::sleep(STARVATION_CHECK_INTERVAL)`
        // constructed fresh inside the `select!` below. A `sleep` built
        // inside a `select!` arm is a brand-new future every loop iteration,
        // and at any frame rate faster than the interval (here, any healthy
        // stream at all) the frame branch wins the race every single time --
        // the sleep never gets a chance to elapse, so this tick would never
        // fire while frames are flowing. For the liveness-only check this
        // loop originally shipped with, that happened to be harmless (a
        // silent stream lets a freshly-built sleep run uninterrupted), but it
        // is fatal for anything that must run PERIODICALLY regardless of
        // whether frames keep arriving (see the macOS decode loop's
        // quality-based check, which needs exactly that). Fixed here too so
        // the two loops share one correct pattern instead of one working by
        // accident.
        let mut watchdog_tick = tokio::time::interval(STARVATION_CHECK_INTERVAL);
        watchdog_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            // #694: do not remove this check as "redundant with cancel_token" --
            // it is what closes the leave-room race the token alone can't. A
            // token installed after `remove_all` has already drained the
            // registry would never be cancelled by that removal; this check,
            // re-run every iteration BEFORE parking on the frame race, is what
            // makes such a loop exit on its first poll instead of leaking. See
            // the #694 adversarial review notes on this exact interleaving.
            if !generation.is_current() {
                log::debug!(
                    "windows compositor feed: video stream exiting for stale room generation"
                );
                break;
            }
            if cancel_token.is_cancelled() {
                // #694: the normal exit path now. This window's decode-loop
                // token was cancelled or replaced (window removed, or a
                // republish installed a fresh token for the same key).
                log::info!(
                    "windows compositor feed: decode loop cancelled for window {key:?} (window removed or replaced, #694)"
                );
                break;
            }
            let on_screen = crate::windows_compositor::window_is_on_screen(&key);
            if on_screen != enabled {
                // Window minimized / hidden / on another virtual desktop:
                // pause the track so libwebrtc stops delivering frames (and
                // stops decoding). The stream queue is a 1-frame latest-wins
                // slot, so even without the pause it would not grow — but the
                // decode itself happens in the C++ pipeline before the queue,
                // and that is what we save. The compositor thread refreshes
                // the flag every pump tick (~16 ms), and we re-check it on
                // this poll loop. #694: independent of and composes with the
                // cancellation check above -- this pauses decode for a
                // visible-but-minimized window, cancellation stops the loop
                // entirely for a torn-down one.
                rtc_track.set_enabled(on_screen);
                enabled = on_screen;
                if enabled {
                    // Fresh stall clock on restore: the resume handshake
                    // (re-enable -> SFU resumes delivery -> keyframe) needs
                    // its own grace period, and the pre-hide starvation
                    // state must not downgrade a freshly-restored window.
                    last_frame_seen = std::time::Instant::now();
                    starved = false;
                    starved_since = None;
                    probe_outstanding = false;
                    probe_sent_at = None;
                }
                log::debug!(
                    "windows compositor feed: window {:?} {} — track {}",
                    key,
                    if on_screen {
                        "visible again"
                    } else {
                        "off-screen"
                    },
                    if on_screen { "enabled" } else { "paused" }
                );
            }
            if !enabled {
                // Off-screen: do not pull frames (delivery is disabled, so
                // the queue stays empty — no unbounded growth). Poll the
                // flag until the window comes back, then resume decoding.
                // Re-checked against `generation`/`cancel_token` at the top of
                // the loop every 50ms, so a teardown while paused off-screen
                // is still bounded.
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                continue;
            }
            // Stall watchdog + frame wait in one select: a 1s tick wakes the
            // loop even when the requested layer is silent, so a starved
            // HIGH subscription gets downgraded to LOW (and later re-probed)
            // instead of holding the window frozen on a dead layer. Frames
            // cancel the tick normally; `next_frame_or_cancelled` keeps its
            // own biased cancellation handling.
            let frame = tokio::select! {
                _ = watchdog_tick.tick() => {
                    if !first_frame_received {
                        // Initial subscription negotiation in flight; nothing
                        // to starve yet. Do not downgrade a brand-new share
                        // whose first frame is merely slow to land.
                        continue;
                    }
                    let since_last_frame = starvation_liveness_elapsed(
                        last_frame_seen.elapsed(),
                        probe_sent_at.map(|t| t.elapsed()),
                    );
                    let since_starved = starved_since.map(|t| t.elapsed());
                    let base_action = starvation_action_with_low_fallback(
                        since_last_frame,
                        starved,
                        since_starved,
                        consecutive_probe_failures,
                        low_progress,
                    );
                    match starvation_action_with_sender_report(
                        base_action,
                        since_last_frame,
                        starved,
                        consecutive_probe_failures,
                        SenderLowerRungs::for_window(&key.0, key.1),
                    ) {
                        StarvationAction::Keep => {}
                        StarvationAction::HoldHigh => {
                            // #408: see the macOS loop -- LOW is dead per the
                            // sender, so re-request HIGH instead of falling to it.
                            if probe_outstanding {
                                consecutive_probe_failures =
                                    consecutive_probe_failures.saturating_add(1);
                            }
                            probe_outstanding = true;
                            probe_sent_at = Some(std::time::Instant::now());
                            let publication = window_publications()
                                .lock_unpoisoned()
                                .get(&key)
                                .cloned();
                            if let Some(pub_) = publication {
                                pub_.set_video_quality(VideoQuality::High);
                            }
                            log::warn!(
                                "windows compositor feed: window {key:?} no decoded frame for >= {}s but the sender reports its lower rungs are not delivering; staying on HIGH and re-requesting it instead of downgrading to LOW (re-request failures so far: {}) (#408)",
                                since_last_frame.as_secs(),
                                consecutive_probe_failures
                            );
                        }
                        StarvationAction::DowngradeToLow => {
                            // A downgrade right after a recovery probe means
                            // the high layer is still dead; count it so the
                            // probe backoff grows and eventually gives up.
                            if probe_outstanding {
                                consecutive_probe_failures =
                                    consecutive_probe_failures.saturating_add(1);
                            } else {
                                consecutive_probe_failures = 0;
                            }
                            probe_outstanding = false;
                            probe_sent_at = None;
                            // Windows has only the liveness trigger.
                            low_progress = LowFallbackProgress {
                                frames_since_downgrade: 0,
                                liveness_downgrade: true,
                            };
                            starved = true;
                            starved_since = Some(std::time::Instant::now());
                            // On-demand fetch: a sender republish replaces
                            // the registered publication, and the downgrade
                            // must ride the CURRENT one.
                            let publication = window_publications()
                                .lock_unpoisoned()
                                .get(&key)
                                .cloned();
                            if let Some(pub_) = publication {
                                pub_.set_video_quality(VideoQuality::Low);
                            }
                            log::warn!(
                                "windows compositor feed: window {key:?} no decoded frame for >= {}s; downgrading subscription to LOW so the SFU serves the live layer (HIGH layer starved, e.g. bandwidth-killed; probe failures so far: {})",
                                STARVATION_DOWNGRADE_AFTER.as_secs(),
                                consecutive_probe_failures
                            );
                        }
                        StarvationAction::ProbeHigh => {
                            probe_outstanding = true;
                            probe_sent_at = Some(std::time::Instant::now());
                            starved = false;
                            starved_since = None;
                            let publication = window_publications()
                                .lock_unpoisoned()
                                .get(&key)
                                .cloned();
                            if let Some(pub_) = publication {
                                pub_.set_video_quality(VideoQuality::High);
                            }
                            log::warn!(
                                "windows compositor feed: window {key:?} recovery probe: re-requesting HIGH after {}s on LOW ({} frames on LOW; probe failure {})",
                                since_starved
                                    .unwrap_or_default()
                                    .as_secs(),
                                low_progress.frames_since_downgrade,
                                consecutive_probe_failures + 1
                            );
                        }
                    }
                    continue;
                }
                outcome = next_frame_or_cancelled(&mut stream, &cancel_token) => outcome,
            };
            let frame = match frame {
                FrameOrCancelled::Cancelled => {
                    log::info!(
                        "windows compositor feed: decode loop cancelled for window {key:?} (window removed or replaced, #694)"
                    );
                    break;
                }
                FrameOrCancelled::Frame(None) => {
                    // Not observed in practice (`next_frame_or_cancelled`'s
                    // doc comment: the underlying frame queue is only closed
                    // by this task's own `NativeVideoStream::drop`, which
                    // cannot run before this `await` returns) -- kept as a
                    // safety net, not relied on.
                    log::info!("windows compositor feed: video stream ended for window {key:?}");
                    break;
                }
                FrameOrCancelled::Frame(Some(frame)) => frame,
            };
            // #694 (mirrors #682's counselors-review follow-up): `select!` is
            // biased toward cancellation in `next_frame_or_cancelled`, but a
            // frame already dequeued from the stream in the same poll that
            // raced a concurrent cancellation can still reach here once. This
            // window shares no per-subscription state the way macOS's
            // `ReceiveWindowState` does (a stray frame here would just be one
            // stale-but-harmless frame pushed to the SAME compositor window
            // key), but dropping it is free and keeps the two decode loops'
            // behavior in lockstep.
            if cancel_token.is_cancelled() {
                log::debug!(
                    "windows compositor feed: dropping one already-dequeued frame for window {key:?} after cancellation"
                );
                continue;
            }
            // Starvation watchdog: the layer is alive if ANY frame arrives
            // (even one later dropped for invalid dimensions), so restart
            // the stall clock here rather than after validation.
            if !first_frame_received {
                first_frame_received = true;
            }
            last_frame_seen = std::time::Instant::now();
            if starved {
                low_progress.frames_since_downgrade =
                    low_progress.frames_since_downgrade.saturating_add(1);
            }
            // #907 review finding 7: a probe is outstanding exactly when we
            // re-requested HIGH after a downgrade and are waiting to find out
            // whether it recovered. The FIRST frame received afterward is
            // conclusive success evidence for THAT probe -- clear it and
            // reset the failure streak here. Without this, an outstanding
            // probe that actually succeeded stays "outstanding" forever, and
            // an unrelated stall/downgrade much later gets miscounted as a
            // continuation of that already-succeeded probe's failure history
            // -- eventually exhausting the retry cap on phantom failures.
            if probe_outstanding {
                probe_outstanding = false;
                consecutive_probe_failures = 0;
            }
            if !first_frame_logged {
                first_frame_logged = true;
                log::info!(
                    "windows compositor feed: window {:?} first decoded frame buffer_type={:?} {}x{}",
                    key,
                    frame.buffer.buffer_type(),
                    frame.buffer.width(),
                    frame.buffer.height()
                );
            }
            // Same SIGABRT guard as the macOS loop above: to_i420 on a
            // frame with invalid dimensions aborts the whole process
            // (webrtc CheckValidDimensions RTC_CHECK).
            let frame_width = frame.buffer.width();
            let frame_height = frame.buffer.height();
            if !decoded_frame_dimensions_valid(frame_width, frame_height) {
                invalid_dimension_frames += 1;
                if invalid_dimension_frames == 1
                    || invalid_dimension_frames % INVALID_DIMENSION_LOG_EVERY == 0
                {
                    log::warn!(
                        "windows compositor feed: window {key:?} dropping decoded frame with invalid dimensions {frame_width}x{frame_height} (count {invalid_dimension_frames}) -- to_i420 on such a frame aborts the process"
                    );
                }
                continue;
            }
            // Transient SFU adaptive dips can drop this window to the low
            // simulcast layer; nudge it back to HIGH (idempotent, throttled).
            // Suppressed while deliberately starved on LOW: the first LOW
            // frame would otherwise re-request HIGH immediately and fight the
            // starvation downgrade (black/frozen oscillation every few
            // seconds). Recovery from LOW happens via the watchdog's probe.
            if !starved
                && !is_display_region
                && !crate::windows_compositor::decoded_frame_has_source_aspect_change(
                    publication_dimension_for_window(&key),
                    (frame_width, frame_height),
                )
            {
                // A Petal View ROI, or an ordinary sender resize, can
                // legitimately change aspect without a replacement event.
                // Do not fight that source change with repeated HIGH requests.
                reassert_high_after_low_layer(&key, frame_width, frame_height);
            }
            let present_stamp = crate::rc_receiver_timing::controlled_frame_stamp(
                &key.0,
                key.1,
                now_us(),
                frame.frame_metadata.as_ref().and_then(|m| m.frame_id),
                photon_track,
            );
            let i420 = frame.buffer.to_i420();
            let (y, u, v) = i420.data();
            let (y_stride, u_stride, v_stride) = i420.strides();
            crate::windows_compositor::push_frame(
                key.clone(),
                y.to_vec(),
                y_stride as usize,
                u.to_vec(),
                u_stride as usize,
                v.to_vec(),
                v_stride as usize,
                i420.width(),
                i420.height(),
                present_stamp,
            )
            .await;
            frames_this_interval.fetch_add(1, Ordering::Relaxed);
        }
    });
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub(crate) fn start_compositor_feed(
    _app: &tauri::AppHandle,
    _events: tokio::sync::mpsc::UnboundedReceiver<RoomEvent>,
    _local_identity: String,
    _generation: RoomGeneration,
) {
}

use crate::time_util::now_us;

fn shared_window_color_profile_or_default(metadata: &str, window_id: u32) -> VideoColorProfile {
    crate::transport::publisher::shared_window_color_profile_from_metadata(metadata, window_id)
        .unwrap_or_else(VideoColorProfile::legacy_publish_default)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ReceiveWindowKey {
    owner_identity: String,
    window_id: u32,
}

impl ReceiveWindowKey {
    fn new(owner_identity: String, window_id: u32) -> Self {
        Self {
            owner_identity,
            window_id,
        }
    }
}

#[derive(Debug, Clone)]
struct ReceiveWindowState {
    owner_identity: String,
    track_name: String,
    subscribed_at: Instant,
    last_frame_at: Option<Instant>,
    track_muted: bool,
    reconnecting: bool,
    color_profile: VideoColorProfile,
    frames_received: u64,
    last_health_log_at: Instant,
    last_health_log_frames: u64,
    /// #627: the no-frame watchdog has already put this window into a held
    /// last-frame state. The receive state is deliberately KEPT while held (a
    /// removed entry makes the watchdog one-shot and leaves nothing able to
    /// retire the window later), so this flag is what stops the watchdog
    /// re-firing its repair request every tick. Cleared when frames resume.
    held_no_frames: bool,
    /// #682: ties this entry's decode loop's lifetime to the entry itself.
    /// The loop spawned for this window (`start_compositor_feed`'s
    /// `TrackSubscribed` arm) races `stream.next()` against
    /// `cancel.cancelled()` (`next_frame_or_cancelled`) and exits the moment
    /// this token is cancelled. `insert_window_state`/`remove_window_state`
    /// are the ONLY places that should ever cancel it -- both cancel
    /// whatever entry they displace, so "this entry no longer exists in
    /// `window_states`" and "its decode loop has been told to stop" become
    /// the same fact by construction, covering every removal site plus the
    /// republish/replacement-insert path in one stroke.
    cancel: CancellationToken,
}

impl ReceiveWindowState {
    fn new(
        owner_identity: String,
        track_name: String,
        color_profile: VideoColorProfile,
        now: Instant,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            owner_identity,
            track_name,
            subscribed_at: now,
            last_frame_at: None,
            track_muted: false,
            reconnecting: false,
            color_profile,
            frames_received: 0,
            last_health_log_at: now,
            last_health_log_frames: 0,
            held_no_frames: false,
            cancel,
        }
    }
}

/// Insert `state` for `key`, cancelling any PRIOR entry's decode loop first
/// (#682). This is what makes "putting a fresh entry in place of an old one"
/// -- the republish/replacement-insert case #682 identifies as the likely
/// actual defect behind its own log evidence -- equivalent to a removal for
/// cancellation purposes: the old loop's token is cancelled before the new
/// one is spawned, and the decode loop's own `if cancel_token.is_cancelled()
/// { continue; }` guard (added per counselors review) drops any frame the
/// old loop had already dequeued in the same poll that raced this
/// cancellation. Two generations of decode loop for the same key are
/// therefore never both ACTIVE (i.e. both able to reach
/// `mark_frame_received`/`push_frame`) at once -- NOT a claim that the old
/// task's OS thread/future stops executing at the exact instant this
/// function returns, which `cancel()` (wake-only) does not guarantee. Every
/// site that can replace a `window_states` entry (the `TrackSubscribed`
/// arm's republish path) MUST go through this helper rather than a bare
/// `.insert(...)`, or a republish silently resurrects the leak this issue
/// fixes.
fn insert_window_state(
    states: &Arc<Mutex<HashMap<ReceiveWindowKey, ReceiveWindowState>>>,
    key: ReceiveWindowKey,
    state: ReceiveWindowState,
) {
    let previous = states.lock_unpoisoned().insert(key.clone(), state);
    if let Some(previous) = previous {
        previous.cancel.cancel();
    }
    clear_window_frame_misses(&key);
}

/// Remove `key`'s entry, cancelling its decode loop as part of the same
/// operation (#682) -- so every removal site gets cancellation "for free" by
/// construction rather than needing to separately remember to call
/// `.cancel()` alongside `.remove()`. Returns what `.remove()` would have, so
/// call sites that branch on the `Option`/`is_none()` keep working unchanged.
fn remove_window_state(
    states: &Arc<Mutex<HashMap<ReceiveWindowKey, ReceiveWindowState>>>,
    key: &ReceiveWindowKey,
) -> Option<ReceiveWindowState> {
    let removed = states.lock_unpoisoned().remove(key);
    if let Some(ref state) = removed {
        state.cancel.cancel();
    }
    clear_window_frame_misses(key);
    removed
}

/// Outcome of racing a decode loop's per-window `CancellationToken` against
/// pulling the next frame off its stream (#682 item 1).
///
/// `pub(crate)` (not module-private): #694 reuses this unchanged for the
/// Windows decode loop (`spawn_windows_decode_loop` below) and its
/// `windows_compositor` tests, rather than hand-rolling the identical race a
/// second time -- the race itself is platform-agnostic (generic over the
/// stream), only the registry that owns the `CancellationToken` differs
/// between macOS's `ReceiveWindowState` and Windows'
/// `windows_compositor::decode_loop_tokens`.
#[derive(Debug)]
pub(crate) enum FrameOrCancelled<T> {
    /// `stream.next()` resolved first. `None` is the stream's own natural
    /// end -- see `next_frame_or_cancelled`'s doc comment for why this is not
    /// expected to happen in production.
    Frame(Option<T>),
    /// `cancel.cancelled()` resolved first: the window this loop feeds was
    /// removed from its owning registry, or replaced by a republish.
    Cancelled,
}

/// The exact race backing #682's (macOS) and #694's (Windows) structural
/// fix: a decode loop for a retired/replaced window must stop pulling
/// frames the moment its `CancellationToken` fires, not only when
/// `stream.next()` itself returns `None` -- which, per #682's mechanics
/// writeup (confirmed to apply identically to the Windows
/// `NativeVideoStream`/`VideoFrameQueue` pairing by #694), does not happen
/// while the task is parked here: the underlying frame queue is only closed
/// by this same stream's own `Drop`, which cannot run until this `await`
/// resolves and the loop that owns `stream` exits and drops it.
///
/// Generic over the stream (`S: Stream + Unpin`, matching what
/// `futures::StreamExt::next()` requires) rather than hard-coded to
/// `NativeVideoStream`/`RtcVideoTrack`, so this exact production logic --
/// not a hand-rolled restatement of it -- can be driven by a test with a
/// fake stream: `NativeVideoStream` needs a live `RtcVideoTrack` (a real SFU
/// connection) to construct at all, so it can never appear in a headless
/// unit test. `pub(crate)`: shared verbatim between the macOS and Windows
/// decode loops (see `FrameOrCancelled`'s doc comment).
pub(crate) async fn next_frame_or_cancelled<S>(
    stream: &mut S,
    cancel: &CancellationToken,
) -> FrameOrCancelled<S::Item>
where
    S: futures::Stream + Unpin,
{
    tokio::select! {
        biased;
        _ = cancel.cancelled() => FrameOrCancelled::Cancelled,
        item = stream.next() => FrameOrCancelled::Frame(item),
    }
}

#[derive(Debug, Clone, PartialEq)]
struct ReceiverFrameHealth {
    window_id: u32,
    owner_identity: String,
    total_frames: u64,
    fps: f64,
    gap_since_last_frame: Duration,
    /// #683: live count of this app's own `native_display::
    /// OwnedCVPixelBuffer` decode-output buffers (`platform::mem::
    /// live_pixel_buffer_count`) -- `None` on any platform where the
    /// counter isn't wired up (only macOS today; see that function's doc
    /// comment). This is the RECEIVE/decode->display path's own counter,
    /// deliberately placed on this receiver-side line rather than the
    /// sharer's `capture-diag` -- a sharer's own CVPixelBuffers live inside
    /// ScreenCaptureKit/libwebrtc and are invisible to this counter.
    live_pixel_buffers: Option<u32>,
}

fn format_receiver_frame_health(health: &ReceiverFrameHealth) -> String {
    let pixbufs_str = match health.live_pixel_buffers {
        Some(n) => n.to_string(),
        None => "n/a".to_string(),
    };
    format!(
        "compositor feed: window {} receiver frame health from '{}' -- frames={} compositor_fps={:.1} gap_since_last_frame_ms={} pixbufs={pixbufs_str}",
        health.window_id,
        health.owner_identity,
        health.total_frames,
        health.fps,
        health.gap_since_last_frame.as_millis()
    )
}

fn receiver_frame_health(
    key: &ReceiveWindowKey,
    state: &ReceiveWindowState,
    now: Instant,
) -> ReceiverFrameHealth {
    let elapsed = now.duration_since(state.last_health_log_at).as_secs_f64();
    let delta_frames = state
        .frames_received
        .saturating_sub(state.last_health_log_frames);
    let fps = if elapsed > 0.0 {
        delta_frames as f64 / elapsed
    } else {
        0.0
    };
    let gap_since_last_frame =
        now.duration_since(state.last_frame_at.unwrap_or(state.subscribed_at));
    ReceiverFrameHealth {
        window_id: key.window_id,
        owner_identity: state.owner_identity.clone(),
        total_frames: state.frames_received,
        fps,
        gap_since_last_frame,
        live_pixel_buffers: crate::platform::mem::live_pixel_buffer_count(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NoFrameDecision {
    Keep,
    Retire,
}

fn no_frame_decision(
    now: Instant,
    subscribed_at: Instant,
    last_frame_at: Option<Instant>,
    track_muted: bool,
    reconnecting: bool,
    already_held: bool,
    // #202: the owner is a browser sharer, whose silence is not a crash
    // signature -- see `STALE_PUBLICATION_RETIRE_AFTER`. A held (or muted)
    // window from such a sharer is never re-evaluated by this watchdog; the
    // publication going away is what retires it.
    hard_retire_exempt: bool,
) -> NoFrameDecision {
    let last_media_at = last_frame_at.unwrap_or(subscribed_at);
    let silence = now.duration_since(last_media_at);
    if reconnecting {
        return NoFrameDecision::Keep;
    }
    // A muted video publication may be an intentional transient state, but it
    // cannot be allowed to suppress the hard stale-source deadline forever:
    // a crashed source can remain advertised as muted with no sender able to
    // negotiate an unpublish.
    //
    // Today this arm is inert: nothing mutes a window/video track (Petal only
    // mutes the microphone track, via `LocalAudioTrack::mute()`), so window
    // tracks are never `track_muted`. It exists so the first sender-side video
    // mute -- for example an occlusion optimisation -- cannot silently
    // suppress this deadline; that change should revisit the bound below
    // rather than inherit it.
    if track_muted && (hard_retire_exempt || silence < STALE_PUBLICATION_RETIRE_AFTER) {
        return NoFrameDecision::Keep;
    }
    // A normal hold is one-shot so it does not repeatedly request repair, but
    // it must become eligible again at the hard stale-publication deadline.
    // Otherwise a source crash after the initial hold leaves the window held
    // forever because the receive state is intentionally retained.
    if already_held && (hard_retire_exempt || silence < STALE_PUBLICATION_RETIRE_AFTER) {
        return NoFrameDecision::Keep;
    }
    if silence >= NO_FRAME_RETIRE_AFTER {
        NoFrameDecision::Retire
    } else {
        NoFrameDecision::Keep
    }
}

fn stale_publication_should_retire(silence: Duration) -> bool {
    silence >= STALE_PUBLICATION_RETIRE_AFTER
}

/// The identities in the room that share from a browser (participant
/// metadata, `shared_window_sharer_client_from_metadata`); absent or native
/// metadata is not listed. Resolved once per watchdog tick, before the
/// receive-state lock is taken, because the watchdog only holds receive
/// state, not participants.
fn web_sharer_identities(room: &Room) -> HashSet<String> {
    room.remote_participants()
        .values()
        .filter(|participant| {
            matches!(
                crate::transport::publisher::shared_window_sharer_client_from_metadata(
                    &participant.metadata()
                ),
                crate::transport::publisher::SharerClientKind::Web
            )
        })
        .map(|participant| participant.identity().to_string())
        .collect()
}

/// Record that a frame arrived for `key`, or -- #682's item 3 -- signal that
/// it must be dropped without any further per-frame work. `None` means the
/// caller MUST `continue`/skip the rest of the loop body for this frame: the
/// diagnostics recording, glass-to-glass timing sample, CVBuffer color-profile
/// attach, and `compositor::push_frame` call that follow this call in the
/// decode loop are all real per-frame cost (a String alloc + a shared mutex
/// lock, a full-frame color-space conversion in the software-fallback path,
/// etc.) that a stateless frame -- one whose window has been retired or
/// replaced -- must never pay. Previously this returned a fallback color
/// profile on a miss and let the caller fall through and do that work anyway;
/// this bounds the damage in the window between "state removed" and "the
/// #682 cancellation token this state now carries actually takes effect",
/// independent of that fix.
fn mark_frame_received(
    states: &Arc<Mutex<HashMap<ReceiveWindowKey, ReceiveWindowState>>>,
    key: &ReceiveWindowKey,
) -> Option<VideoColorProfile> {
    // Piggyback the current color_profile read onto the same lock acquisition
    // this call already does every frame, rather than adding a second lock on
    // the hot per-frame decode path. `color_profile` here reflects whatever
    // `ParticipantMetadataChanged` most recently wrote (see that handler and
    // `update_receive_window_color_profile`) -- see #251: a >3s signaling
    // stall (fix #249) can publish the track before metadata arrives, so the
    // subscribe-time value can be a fallback default that only becomes
    // correct once metadata lands after the fact.
    if let Some(state) = states.lock_unpoisoned().get_mut(key) {
        state.last_frame_at = Some(Instant::now());
        state.frames_received = state.frames_received.saturating_add(1);
        // Media is flowing again: re-arm the watchdog for a future stall. The
        // header's paused label is cleared by the compositor when the frame
        // actually reaches the layer, not here.
        state.held_no_frames = false;
        Some(state.color_profile)
    } else {
        let misses = record_window_frame_miss(key);
        if misses == 1 || misses % 300 == 0 {
            log::warn!(
                "compositor feed: decoded frame arrived without receive state for window {} from '{}' (retired/replaced subscription); retired_receive_state_frame_misses={misses}",
                key.window_id,
                key.owner_identity,
            );
        }
        None
    }
}

#[cfg(target_os = "macos")]
fn log_receiver_frame_health(states: &Arc<Mutex<HashMap<ReceiveWindowKey, ReceiveWindowState>>>) {
    let now = Instant::now();
    let mut lines = Vec::new();
    {
        let mut guard = states.lock_unpoisoned();
        for (key, state) in guard.iter_mut() {
            if now.duration_since(state.last_health_log_at) < FRAME_HEALTH_LOG_INTERVAL {
                continue;
            }
            lines.push(format_receiver_frame_health(&receiver_frame_health(
                key, state, now,
            )));
            state.last_health_log_at = now;
            state.last_health_log_frames = state.frames_received;
        }
    }
    for line in lines {
        log::info!("{line}");
    }
}

/// Pure decision for whether a `ParticipantMetadataChanged` update should
/// change a window's tracked color_profile: only when the new metadata
/// genuinely carries a color_profile entry for this window -- a metadata
/// republish that doesn't include color info (e.g. a title-only update)
/// must never clobber an already-correct profile with the legacy default.
fn refreshed_color_profile_from_metadata(
    metadata: &str,
    window_id: u32,
) -> Option<VideoColorProfile> {
    crate::transport::publisher::shared_window_color_profile_from_metadata(metadata, window_id)
}

fn update_receive_window_color_profile(
    states: &Arc<Mutex<HashMap<ReceiveWindowKey, ReceiveWindowState>>>,
    key: &ReceiveWindowKey,
    new_profile: VideoColorProfile,
) -> bool {
    if let Some(state) = states.lock_unpoisoned().get_mut(key) {
        if state.color_profile != new_profile {
            state.color_profile = new_profile;
            return true;
        }
    }
    false
}

fn set_reconnecting(
    states: &Arc<Mutex<HashMap<ReceiveWindowKey, ReceiveWindowState>>>,
    reconnecting: bool,
) {
    for state in states.lock_unpoisoned().values_mut() {
        state.reconnecting = reconnecting;
    }
}

/// The compositor feed owns this state rather than deriving it from receive
/// entries: the latter can be empty while the SDK is reconnecting, and its
/// ordering emits participant disconnects before `RoomEvent::Reconnecting`.
#[derive(Debug, Default)]
struct ReconnectLifecycle {
    reconnecting: bool,
}

impl ReconnectLifecycle {
    fn set_reconnecting(&mut self, reconnecting: bool) {
        self.reconnecting = reconnecting;
    }

    fn is_reconnecting(&self) -> bool {
        self.reconnecting
    }
}

#[cfg(target_os = "macos")]
fn retire_no_frame_windows(
    app: &tauri::AppHandle,
    room: &Room,
    states: &Arc<Mutex<HashMap<ReceiveWindowKey, ReceiveWindowState>>>,
) {
    let now = Instant::now();
    let web_sharers = web_sharer_identities(room);
    let mut retire = Vec::new();
    {
        let guard = states.lock_unpoisoned();
        for (key, state) in guard.iter() {
            if no_frame_decision(
                now,
                state.subscribed_at,
                state.last_frame_at,
                state.track_muted,
                state.reconnecting,
                state.held_no_frames,
                web_sharers.contains(&state.owner_identity),
            ) == NoFrameDecision::Retire
            {
                retire.push((key.clone(), state.clone()));
            }
        }
    }

    for (key, state) in retire {
        let window_id = key.window_id;
        // #627: decide BEFORE touching the receive state. A stall is not an
        // ended share during the initial recovery window: while the SFU still
        // holds a publication the share may be real and merely not arriving,
        // so hiding it immediately would make a live share vanish. Hold its
        // last frame and KEEP the receive state, but only until the hard
        // stale-publication deadline. A source crash can leave the publication
        // present with no sender able to negotiate its removal.
        let publication_exists =
            window_publication_exists(room, &key.owner_identity, window_id, &[]);
        let silence = now.duration_since(state.last_frame_at.unwrap_or(state.subscribed_at));
        // #202: a browser sharer's silence never reaches the stale backstop --
        // hold for as long as the publication exists.
        let hard_retire_exempt = web_sharers.contains(&key.owner_identity);
        if publication_exists && (hard_retire_exempt || !stale_publication_should_retire(silence)) {
            let held = crate::compositor::hold_window_last_frame(
                app,
                &key.owner_identity,
                window_id,
                crate::compositor::HoldWindowReason::NoFrameWatchdog,
            );
            if held {
                let mut guard = states.lock_unpoisoned();
                if let Some(state) = guard.get_mut(&key) {
                    state.held_no_frames = true;
                }
                drop(guard);
                log::warn!(
                    "compositor feed: no frames for window {window_id} from '{}' for >= {}s; \
                     holding its last frame and asking the owner to repair the publication (#627)",
                    state.owner_identity,
                    NO_FRAME_RETIRE_AFTER.as_secs()
                );
                crate::diagnostics::journal_media(
                    app,
                    format!(
                        "stall: window {window_id} from '{}' held its last frame (no-frame watchdog, #627)",
                        state.owner_identity
                    ),
                );
                crate::diagnostics::record_native_video_stream_state(
                    app,
                    &state.owner_identity,
                    &state.track_name,
                    "stalled",
                    "native-no-frame-watchdog",
                );
                crate::viewer_demand::publish_window_repair_request(app, window_id);
                continue;
            }
        }
        if remove_window_state(states, &key).is_none() {
            continue;
        }
        if publication_exists {
            log::warn!(
                "compositor feed: no frames for window {window_id} from '{}' for >= {}s while the SFU \
                 still holds the publication; retiring stale frozen window without sender negotiation",
                state.owner_identity,
                STALE_PUBLICATION_RETIRE_AFTER.as_secs()
            );
        } else {
            log::warn!(
                "compositor feed: no frames for window {window_id} from '{}' for >= {}s and the SFU \
                 holds no publication; retiring frozen window",
                state.owner_identity,
                NO_FRAME_RETIRE_AFTER.as_secs()
            );
        }
        crate::diagnostics::record_native_video_stream_state(
            app,
            &state.owner_identity,
            &state.track_name,
            "stalled",
            "native-no-frame-watchdog",
        );
        // This is a watchdog retirement, not a user close. Keep the retired
        // compositor window reusable, but ask the owner to repair its live
        // publication over the existing viewer-demand channel. #417
        crate::viewer_demand::publish_window_repair_request(app, window_id);
        crate::compositor::remove_window(
            app,
            &key.owner_identity,
            window_id,
            crate::compositor::RemoveWindowReason::NoFrameWatchdog,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Metadata as a sharer writes it: Petal's title map with these windows.
    fn title_map(windows: &[(u32, &str)]) -> String {
        let titles: serde_json::Map<String, serde_json::Value> = windows
            .iter()
            .map(|(id, title)| (id.to_string(), serde_json::Value::from(*title)))
            .collect();
        let metadata = serde_json::json!({ "petalWindowTitles": titles }).to_string();
        // Tie the fixture to the production reader, not to a key spelled here.
        assert!(crate::transport::publisher::has_shared_window_title_metadata(&metadata));
        metadata
    }

    fn no_lookup() -> bool {
        panic!("a window the metadata still declares must not cost an SFU lookup")
    }

    #[test]
    fn a_second_window_starting_while_the_first_retitles_is_held_not_closed() {
        // Sharing A, then starting B: B is published and subscribed, and a
        // title refresh for A lands before B's own title entry is written. The
        // map omits B, but the SFU holds B's publication, so B must stay up.
        let a_retitled = title_map(&[(1, "A - edited")]);
        assert_eq!(
            metadata_window_verdict(&a_retitled, 2, || true),
            MetadataWindowVerdict::HoldForPublication
        );
        assert_eq!(
            metadata_window_verdict(&a_retitled, 1, no_lookup),
            MetadataWindowVerdict::Keep
        );
    }

    #[test]
    fn a_cleared_title_map_retires_a_window_only_when_no_publication_is_left() {
        // The sharer stopped and cleared the map, and the TrackUnpublished
        // never arrived: this is the case the fallback exists for.
        let cleared = title_map(&[]);
        assert_eq!(
            metadata_window_verdict(&cleared, 7, || false),
            MetadataWindowVerdict::Retire
        );
        // The same update while the SFU still reports the publication holds.
        assert_eq!(
            metadata_window_verdict(&cleared, 7, || true),
            MetadataWindowVerdict::HoldForPublication
        );
    }

    #[test]
    fn metadata_that_is_not_petals_title_map_never_touches_a_window() {
        for metadata in [
            "",
            "not json",
            "{}",
            r#"{"displayName":"legacy"}"#,
            r#"{"petalWindowTitles":[]}"#,
        ] {
            assert_eq!(
                metadata_window_verdict(metadata, 7, no_lookup),
                MetadataWindowVerdict::Keep,
                "{metadata:?}"
            );
        }
    }

    #[test]
    fn stale_publication_deadline_is_bounded_and_held_windows_rearm() {
        assert!(!stale_publication_should_retire(
            STALE_PUBLICATION_RETIRE_AFTER - Duration::from_millis(1)
        ));
        assert!(stale_publication_should_retire(
            STALE_PUBLICATION_RETIRE_AFTER
        ));

        // A muted or already-held window is protected for the normal hold
        // period, but both must still become eligible at the hard deadline:
        // otherwise a crashed source pins the window forever, because the
        // receive state is deliberately retained across a hold.
        let subscribed = Instant::now();
        let hard_stale = subscribed + STALE_PUBLICATION_RETIRE_AFTER;
        assert_eq!(
            no_frame_decision(hard_stale, subscribed, Some(subscribed), false, false, true, false),
            NoFrameDecision::Retire
        );
        assert_eq!(
            no_frame_decision(hard_stale, subscribed, Some(subscribed), true, false, false, false),
            NoFrameDecision::Retire
        );
        // A reconnect is never terminal, at any silence.
        assert_eq!(
            no_frame_decision(hard_stale, subscribed, Some(subscribed), false, true, false, false),
            NoFrameDecision::Keep
        );
    }

    #[test]
    fn low_fps_does_not_trigger_receiver_downgrade() {
        // A low decoded rate is ambiguous: capture, source adaptation, and
        // encoding can all cause it. Only a silent subscription is eligible
        // for the deliberate lower-layer fallback.
        assert_eq!(
            starvation_action(Duration::from_secs(4), false, None, 0),
            StarvationAction::Keep
        );
        assert_eq!(
            starvation_action(STARVATION_DOWNGRADE_AFTER, false, None, 0),
            StarvationAction::DowngradeToLow
        );
    }

    #[test]
    fn windows_media_lifecycle_acceptance_matrix_covers_weak_receiver_and_republish() {
        assert_eq!(
            teardown_decision(Some("old"), "old", true),
            TeardownDecision::HoldForReplacement
        );
        assert_eq!(
            teardown_decision(Some("old"), "old", false),
            TeardownDecision::RemoveWindow
        );
        assert_eq!(
            teardown_decision(Some("new"), "old", false),
            TeardownDecision::IgnoreSuperseded
        );
    }

    #[tokio::test]
    async fn windows_media_lifecycle_runtime_matrix_drives_terminal_events() {
        // Drive the production lifecycle helpers in the same order as the
        // Windows SDK events: delayed unpublish, replacement, terminal stop,
        // then reconnect/leave. This is intentionally an executable matrix,
        // not a source-shape assertion.
        let states: Arc<Mutex<HashMap<ReceiveWindowKey, ReceiveWindowState>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let key = ReceiveWindowKey::new("windows-runtime-owner".to_string(), 9001);
        let old_cancel = CancellationToken::new();
        insert_window_state(
            &states,
            key.clone(),
            ReceiveWindowState::new(
                "windows-runtime-owner".to_string(),
                "petal-window-9001".to_string(),
                VideoColorProfile::BT601_VIDEO,
                Instant::now(),
                old_cancel.clone(),
            ),
        );

        // A transient unsubscribe holds the state; it is not a terminal
        // removal while the SFU can still deliver a replacement publication.
        assert_eq!(
            teardown_decision(Some("sid-old"), "sid-old", true),
            TeardownDecision::HoldForReplacement
        );
        let old_task = tokio::spawn({
            let cancel = old_cancel.clone();
            async move {
                let mut stream = futures::stream::pending::<()>();
                assert!(matches!(
                    next_frame_or_cancelled(&mut stream, &cancel).await,
                    FrameOrCancelled::Cancelled
                ));
            }
        });
        tokio::task::yield_now().await;

        // The real replacement path inserts through this helper. It must
        // cancel the old decoder even when no explicit remove event arrived.
        let new_cancel = CancellationToken::new();
        insert_window_state(
            &states,
            key.clone(),
            ReceiveWindowState::new(
                "windows-runtime-owner".to_string(),
                "petal-window-9001-replacement".to_string(),
                VideoColorProfile::BT601_VIDEO,
                Instant::now(),
                new_cancel.clone(),
            ),
        );
        tokio::time::timeout(Duration::from_secs(2), old_task)
            .await
            .expect("replacement must cancel the old decoder")
            .expect("old decoder task must not panic");
        assert!(!new_cancel.is_cancelled());

        // A genuine terminal unpublish removes the successor and cancels its
        // decoder; a stale old event cannot remove it first.
        assert_eq!(
            teardown_decision(Some("sid-new"), "sid-old", false),
            TeardownDecision::IgnoreSuperseded
        );
        assert_eq!(
            teardown_decision(Some("sid-new"), "sid-new", false),
            TeardownDecision::RemoveWindow
        );
        assert!(remove_window_state(&states, &key).is_some());
        assert!(new_cancel.is_cancelled());
        assert!(states.lock_unpoisoned().is_empty());

        // Reconnect/leave drains every remaining decode loop through the same
        // production helper used by the feed loop.
        let mut handles = Vec::new();
        for window_id in [9002_u32, 9003_u32] {
            let reconnect_key =
                ReceiveWindowKey::new("windows-runtime-owner".to_string(), window_id);
            let cancel = CancellationToken::new();
            insert_window_state(
                &states,
                reconnect_key,
                ReceiveWindowState::new(
                    "windows-runtime-owner".to_string(),
                    format!("petal-window-{window_id}"),
                    VideoColorProfile::BT601_VIDEO,
                    Instant::now(),
                    cancel.clone(),
                ),
            );
            handles.push(tokio::spawn(async move {
                let mut stream = futures::stream::pending::<()>();
                assert!(matches!(
                    next_frame_or_cancelled(&mut stream, &cancel).await,
                    FrameOrCancelled::Cancelled
                ));
            }));
        }
        tokio::task::yield_now().await;
        cancel_all_window_states(&states);
        for handle in handles {
            tokio::time::timeout(Duration::from_secs(2), handle)
                .await
                .expect("reconnect must terminate every decoder")
                .expect("reconnect decoder task must not panic");
        }
        assert!(states.lock_unpoisoned().is_empty());
    }

    // ---- Starvation watchdog policy --------------------------------------
    //
    // Receiver-side fix for the observed "black remote window" failure:
    // the publisher's high simulcast layer got bandwidth-killed while its
    // low layer kept encoding live content, and a HIGH-subscribed receiver
    // held its last (black, capture-start) frame forever. The watchdog
    // downgrades to LOW on stall and re-probes HIGH on a backoff.

    #[test]
    fn starvation_keeps_while_frames_flow() {
        // Healthy share (sender idle-refresh delivers a frame every ~2s).
        assert_eq!(
            starvation_action(Duration::from_secs(1), false, None, 0),
            StarvationAction::Keep
        );
    }

    #[test]
    fn starvation_downgrades_after_threshold() {
        assert_eq!(
            starvation_action(STARVATION_DOWNGRADE_AFTER, false, None, 0),
            StarvationAction::DowngradeToLow
        );
        assert_eq!(
            starvation_action(
                STARVATION_DOWNGRADE_AFTER + Duration::from_secs(1),
                false,
                None,
                0
            ),
            StarvationAction::DowngradeToLow
        );
    }

    #[test]
    fn starvation_stays_low_during_probe_backoff() {
        // Starved but not yet at the probe deadline.
        assert_eq!(
            starvation_action(
                Duration::from_secs(60),
                true,
                Some(STARVATION_PROBE_BASE - Duration::from_secs(1)),
                0
            ),
            StarvationAction::Keep
        );
    }

    #[test]
    fn starvation_probes_high_at_deadline() {
        assert_eq!(
            starvation_action(
                Duration::from_secs(60),
                true,
                Some(STARVATION_PROBE_BASE),
                0
            ),
            StarvationAction::ProbeHigh
        );
    }

    #[test]
    fn starvation_probe_delay_backs_off_and_caps() {
        assert_eq!(starvation_probe_delay(0), STARVATION_PROBE_BASE);
        assert_eq!(
            starvation_probe_delay(1),
            STARVATION_PROBE_BASE.saturating_mul(2)
        );
        assert_eq!(
            starvation_probe_delay(2),
            STARVATION_PROBE_BASE.saturating_mul(4)
        );
        // 3+ failures saturate at the cap.
        assert_eq!(starvation_probe_delay(3), STARVATION_PROBE_MAX);
        assert_eq!(starvation_probe_delay(100), STARVATION_PROBE_MAX);
    }

    #[test]
    fn starvation_keeps_probing_past_the_failure_cap() {
        // Past the failure cap the policy no longer gives up: it keeps
        // returning ProbeHigh once each backoff-ceiling interval elapses,
        // indefinitely. A native sharer self-heals via its own
        // republish/reconnect path, but a browser sharer does not -- see
        // the decode loop's ProbeHigh handling, which pairs every post-cap
        // probe with a viewer-demand repair request instead of relying on
        // an external reconnect this policy cannot itself trigger.
        assert_eq!(
            starvation_action(
                Duration::from_secs(600),
                true,
                Some(STARVATION_PROBE_MAX),
                STARVATION_PROBE_FAILURE_CAP
            ),
            StarvationAction::ProbeHigh
        );
        // Still bounded by the backoff-ceiling cadence, not immediate: just
        // short of another STARVATION_PROBE_MAX since the last probe stays
        // Keep even with a very large failure count.
        assert_eq!(
            starvation_action(
                Duration::from_secs(600),
                true,
                Some(STARVATION_PROBE_MAX - Duration::from_secs(1)),
                1_000
            ),
            StarvationAction::Keep
        );
        // And a failure count far past the cap still probes once the
        // ceiling interval elapses -- there is no upper bound where it
        // silently stops again.
        assert_eq!(
            starvation_action(
                Duration::from_secs(600),
                true,
                Some(STARVATION_PROBE_MAX),
                1_000
            ),
            StarvationAction::ProbeHigh
        );
    }

    // ---- #408 LOW fallback: fail fast on a dead LOW, probe sooner on a live one

    const LOW_DEAD: LowFallbackProgress = LowFallbackProgress {
        frames_since_downgrade: 0,
        liveness_downgrade: true,
    };
    const LOW_ALIVE: LowFallbackProgress = LowFallbackProgress {
        frames_since_downgrade: 12,
        liveness_downgrade: true,
    };

    #[test]
    fn low_fallback_dead_low_re_requests_high_immediately() {
        // HIGH went quiet, we downgraded, and LOW has not produced a single
        // frame: LOW is a second dead layer, not a fallback. Re-request HIGH
        // as soon as the short trial elapses instead of waiting 30s.
        assert_eq!(
            starvation_action_with_low_fallback(
                Duration::from_secs(9),
                true,
                Some(LOW_FALLBACK_DEAD_AFTER - Duration::from_millis(1)),
                0,
                LOW_DEAD,
            ),
            StarvationAction::Keep
        );
        assert_eq!(
            starvation_action_with_low_fallback(
                Duration::from_secs(9),
                true,
                Some(LOW_FALLBACK_DEAD_AFTER),
                0,
                LOW_DEAD,
            ),
            StarvationAction::ProbeHigh
        );
        // Well under the old 30s probe delay.
        assert!(LOW_FALLBACK_DEAD_AFTER < STARVATION_PROBE_BASE);
    }

    #[test]
    fn low_fallback_live_low_probes_high_earlier_than_the_base_delay() {
        // LOW is delivering (the incident: 1-2.5 fps): stay on it, but probe
        // HIGH at LOW_FALLBACK_FIRST_PROBE rather than STARVATION_PROBE_BASE.
        assert_eq!(
            starvation_action_with_low_fallback(
                Duration::from_millis(400),
                true,
                Some(LOW_FALLBACK_DEAD_AFTER),
                0,
                LOW_ALIVE,
            ),
            StarvationAction::Keep,
            "a delivering LOW must not be abandoned on the dead-LOW deadline"
        );
        assert_eq!(
            starvation_action_with_low_fallback(
                Duration::from_millis(400),
                true,
                Some(LOW_FALLBACK_FIRST_PROBE - Duration::from_millis(1)),
                0,
                LOW_ALIVE,
            ),
            StarvationAction::Keep
        );
        assert_eq!(
            starvation_action_with_low_fallback(
                Duration::from_millis(400),
                true,
                Some(LOW_FALLBACK_FIRST_PROBE),
                0,
                LOW_ALIVE,
            ),
            StarvationAction::ProbeHigh
        );
        assert!(LOW_FALLBACK_DEAD_AFTER < LOW_FALLBACK_FIRST_PROBE);
        assert!(LOW_FALLBACK_FIRST_PROBE < STARVATION_PROBE_BASE);
    }

    #[test]
    fn low_fallback_repeated_probe_failures_keep_the_existing_backoff() {
        // Once a probe has failed in this episode, the shortcuts are off and
        // the 60s/120s backoff governs exactly as before -- for a dead LOW
        // and a live LOW alike.
        for low in [LOW_DEAD, LOW_ALIVE] {
            for failures in [1, 2, STARVATION_PROBE_FAILURE_CAP, 1_000] {
                let delay = starvation_probe_delay(failures);
                assert_eq!(
                    starvation_action_with_low_fallback(
                        Duration::from_secs(600),
                        true,
                        Some(delay - Duration::from_secs(1)),
                        failures,
                        low,
                    ),
                    StarvationAction::Keep,
                    "failures={failures} low={low:?} must wait the full backoff"
                );
                assert_eq!(
                    starvation_action_with_low_fallback(
                        Duration::from_secs(600),
                        true,
                        Some(delay),
                        failures,
                        low,
                    ),
                    starvation_action(Duration::from_secs(600), true, Some(delay), failures),
                    "failures={failures} low={low:?} must match the legacy policy"
                );
            }
        }
        assert_eq!(starvation_probe_delay(1), Duration::from_secs(60));
        assert_eq!(starvation_probe_delay(2), STARVATION_PROBE_MAX);
    }

    #[test]
    fn low_fallback_does_not_shorten_a_quality_triggered_downgrade() {
        // #907 QP downgrade: HIGH was delivering (just badly), LOW is the
        // better picture -- keep the regular probe delay.
        let quality = LowFallbackProgress {
            frames_since_downgrade: 0,
            liveness_downgrade: false,
        };
        assert_eq!(
            starvation_action_for_macos(
                Duration::from_secs(9),
                true,
                Some(LOW_FALLBACK_FIRST_PROBE),
                0,
                0,
                quality,
            ),
            StarvationAction::Keep
        );
        assert_eq!(
            starvation_action_for_macos(
                Duration::from_secs(9),
                true,
                Some(STARVATION_PROBE_BASE),
                0,
                0,
                quality,
            ),
            StarvationAction::ProbeHigh
        );
        // And the macOS wrapper does apply the early probe to a liveness one.
        assert_eq!(
            starvation_action_for_macos(
                Duration::from_secs(9),
                true,
                Some(LOW_FALLBACK_DEAD_AFTER),
                0,
                0,
                LOW_DEAD,
            ),
            StarvationAction::ProbeHigh
        );
    }

    #[test]
    fn low_fallback_not_starved_paths_are_unchanged() {
        for low in [LowFallbackProgress::default(), LOW_DEAD, LOW_ALIVE] {
            assert_eq!(
                starvation_action_with_low_fallback(Duration::from_secs(1), false, None, 0, low),
                StarvationAction::Keep
            );
            assert_eq!(
                starvation_action_with_low_fallback(STARVATION_DOWNGRADE_AFTER, false, None, 0, low),
                StarvationAction::DowngradeToLow
            );
        }
    }

    #[test]
    fn probe_restarts_the_liveness_clock() {
        // A probe sent while LOW was silent: the last frame is 9s old, but
        // the HIGH re-request is 1s old -- it must get the full downgrade
        // window to deliver, not be counted as failed on the next tick.
        let elapsed =
            starvation_liveness_elapsed(Duration::from_secs(9), Some(Duration::from_secs(1)));
        assert_eq!(elapsed, Duration::from_secs(1));
        assert_eq!(
            starvation_action(elapsed, false, None, 0),
            StarvationAction::Keep
        );
        // ...and a probe that stays silent for the full window still fails.
        let elapsed =
            starvation_liveness_elapsed(Duration::from_secs(13), Some(STARVATION_DOWNGRADE_AFTER));
        assert_eq!(
            starvation_action(elapsed, false, None, 0),
            StarvationAction::DowngradeToLow
        );
        // Frames after the probe win: the clock follows the newer event.
        assert_eq!(
            starvation_liveness_elapsed(Duration::from_millis(30), Some(Duration::from_secs(3))),
            Duration::from_millis(30)
        );
        assert_eq!(
            starvation_liveness_elapsed(Duration::from_secs(2), None),
            Duration::from_secs(2)
        );
    }

    #[test]
    fn low_fallback_incident_timeline_shrinks_the_freeze() {
        // The incident: HIGH gap ~5s, LOW then delivered 1-2.5 fps, HIGH
        // came straight back once re-requested. Old policy: HIGH back at
        // 5s + 30s = 35s. New policy: 5s + LOW_FALLBACK_FIRST_PROBE.
        let mut since_starved = Duration::ZERO;
        let probe_at = loop {
            if starvation_action_with_low_fallback(
                Duration::from_millis(500),
                true,
                Some(since_starved),
                0,
                LOW_ALIVE,
            ) == StarvationAction::ProbeHigh
            {
                break since_starved;
            }
            since_starved += STARVATION_CHECK_INTERVAL;
            assert!(since_starved <= STARVATION_PROBE_BASE, "never probed");
        };
        assert_eq!(probe_at, LOW_FALLBACK_FIRST_PROBE);
        assert!(STARVATION_DOWNGRADE_AFTER + probe_at <= Duration::from_secs(15));
    }

    // ---- #408 part 2: the sender's lower-rung verdict ---------------------

    /// Both decode loops' full decision for one tick: the receiver-only policy
    /// refined by the sender report, exactly as the call sites compose them.
    fn macos_decision(
        since_last_frame: Duration,
        starved: bool,
        since_starved: Option<Duration>,
        failures: u32,
        high_qp: u32,
        low: LowFallbackProgress,
        sender: SenderLowerRungs,
    ) -> StarvationAction {
        starvation_action_with_sender_report(
            starvation_action_for_macos(
                since_last_frame,
                starved,
                since_starved,
                failures,
                high_qp,
                low,
            ),
            since_last_frame,
            starved,
            failures,
            sender,
        )
    }

    #[test]
    fn sender_report_maps_delivery_not_funding() {
        use crate::pipeline_stats::LowerRungsReport;
        assert_eq!(SenderLowerRungs::from_report(None), SenderLowerRungs::Unknown);
        assert_eq!(
            SenderLowerRungs::from_report(Some(LowerRungsReport { funded: true, delivering: true })),
            SenderLowerRungs::Delivering
        );
        // Funded but silent is still no fallback (#107's `worth_protecting`).
        assert_eq!(
            SenderLowerRungs::from_report(Some(LowerRungsReport { funded: true, delivering: false })),
            SenderLowerRungs::NotDelivering
        );
        assert_eq!(
            SenderLowerRungs::from_report(Some(LowerRungsReport { funded: false, delivering: false })),
            SenderLowerRungs::NotDelivering
        );
    }

    #[test]
    fn high_stall_with_dark_lower_rungs_holds_high_instead_of_downgrading() {
        // The #408 incident's opening move: HIGH silent for 5s while the
        // sender logs `lower rungs funded=false delivering=false`.
        for low in [LowFallbackProgress::default(), LOW_DEAD] {
            assert_eq!(
                macos_decision(STARVATION_DOWNGRADE_AFTER, false, None, 0, 0, low, SenderLowerRungs::NotDelivering),
                StarvationAction::HoldHigh
            );
            // Windows composes the same refinement over the shared policy.
            assert_eq!(
                starvation_action_with_sender_report(
                    starvation_action_with_low_fallback(STARVATION_DOWNGRADE_AFTER, false, None, 0, low),
                    STARVATION_DOWNGRADE_AFTER,
                    false,
                    0,
                    SenderLowerRungs::NotDelivering,
                ),
                StarvationAction::HoldHigh
            );
        }
        // Before the liveness threshold nothing happens at all.
        assert_eq!(
            macos_decision(
                STARVATION_DOWNGRADE_AFTER - Duration::from_millis(1),
                false,
                None,
                0,
                0,
                LowFallbackProgress::default(),
                SenderLowerRungs::NotDelivering
            ),
            StarvationAction::Keep
        );
    }

    #[test]
    fn delivering_or_unknown_sender_keeps_the_existing_downgrade() {
        for sender in [SenderLowerRungs::Delivering, SenderLowerRungs::Unknown] {
            assert_eq!(
                macos_decision(STARVATION_DOWNGRADE_AFTER, false, None, 0, 0, LowFallbackProgress::default(), sender),
                StarvationAction::DowngradeToLow,
                "{sender:?}"
            );
            assert_eq!(
                macos_decision(
                    Duration::from_secs(1),
                    false,
                    None,
                    0,
                    QUALITY_DOWNGRADE_SUSTAINED_SAMPLES,
                    LowFallbackProgress::default(),
                    sender
                ),
                StarvationAction::DowngradeToLow,
                "{sender:?}"
            );
            // On LOW and still inside the LOW trial: keep.
            assert_eq!(
                macos_decision(Duration::from_secs(1), true, Some(Duration::from_secs(2)), 0, 0, LOW_ALIVE, sender),
                StarvationAction::Keep,
                "{sender:?}"
            );
        }
    }

    #[test]
    fn high_qp_with_dark_lower_rungs_keeps_high() {
        // HIGH is delivering (just at high QP); LOW has nothing to show.
        assert_eq!(
            macos_decision(
                Duration::from_secs(1),
                false,
                None,
                0,
                QUALITY_DOWNGRADE_SUSTAINED_SAMPLES,
                LowFallbackProgress::default(),
                SenderLowerRungs::NotDelivering
            ),
            StarvationAction::Keep
        );
    }

    #[test]
    fn already_on_low_with_dark_lower_rungs_probes_high_now() {
        // A downgrade issued before the verdict arrived: do not wait out the
        // LOW trial (4s dead / 10s alive) or the 30s probe -- go back now.
        for low in [LOW_DEAD, LOW_ALIVE] {
            assert_eq!(
                macos_decision(
                    Duration::from_secs(6),
                    true,
                    Some(Duration::from_secs(1)),
                    0,
                    0,
                    low,
                    SenderLowerRungs::NotDelivering
                ),
                StarvationAction::ProbeHigh
            );
        }
        // Even deep into the backoff after failed probes.
        assert_eq!(
            macos_decision(
                Duration::from_secs(6),
                true,
                Some(Duration::from_secs(1)),
                4,
                0,
                LOW_ALIVE,
                SenderLowerRungs::NotDelivering
            ),
            StarvationAction::ProbeHigh
        );
    }

    #[test]
    fn held_high_rerequests_back_off_and_reach_the_repair_cap() {
        assert_eq!(held_high_rerequest_delay(0), STARVATION_DOWNGRADE_AFTER);
        assert_eq!(held_high_rerequest_delay(1), Duration::from_secs(10));
        assert_eq!(held_high_rerequest_delay(3), Duration::from_secs(40));
        assert_eq!(held_high_rerequest_delay(50), STARVATION_PROBE_MAX);

        // Inside the current backoff window a stalled HIGH stays put (no
        // downgrade, no re-request spam every tick).
        assert_eq!(
            macos_decision(
                Duration::from_secs(6),
                false,
                None,
                1,
                0,
                LowFallbackProgress::default(),
                SenderLowerRungs::NotDelivering
            ),
            StarvationAction::Keep
        );
        assert_eq!(
            macos_decision(
                Duration::from_secs(10),
                false,
                None,
                1,
                0,
                LowFallbackProgress::default(),
                SenderLowerRungs::NotDelivering
            ),
            StarvationAction::HoldHigh
        );

        // Simulate a HIGH that never comes back: tick at 1s, the caller's
        // accounting (failure +1 per re-request after the first, liveness
        // clock restarted by each re-request). The repair-request cap is
        // reached in bounded time and the policy never downgrades.
        let mut failures = 0u32;
        let mut outstanding = false;
        let mut since_probe: Option<Duration> = None;
        let mut elapsed = STARVATION_DOWNGRADE_AFTER;
        let mut cap_reached_at = None;
        while elapsed <= Duration::from_secs(300) {
            let liveness = starvation_liveness_elapsed(elapsed, since_probe);
            let action = macos_decision(
                liveness,
                false,
                None,
                failures,
                0,
                LowFallbackProgress::default(),
                SenderLowerRungs::NotDelivering,
            );
            assert_ne!(action, StarvationAction::DowngradeToLow);
            if action == StarvationAction::HoldHigh {
                if outstanding {
                    failures += 1;
                }
                outstanding = true;
                since_probe = Some(Duration::ZERO);
                if failures >= STARVATION_PROBE_FAILURE_CAP && cap_reached_at.is_none() {
                    cap_reached_at = Some(elapsed);
                }
            }
            elapsed += STARVATION_CHECK_INTERVAL;
            since_probe = since_probe.map(|d| d + STARVATION_CHECK_INTERVAL);
        }
        let cap_reached_at = cap_reached_at.expect("repair cap never reached");
        assert!(cap_reached_at <= Duration::from_secs(60), "{cap_reached_at:?}");
    }

    #[test]
    fn incident_episode_with_sender_report_never_lands_on_low() {
        // #408 timeline with the sender verdict available: HIGH stalls for
        // ~5s and comes back after one re-request. The receiver never asks
        // for LOW, so the ~30s on a 1-2.5 fps LOW cannot happen.
        let action = macos_decision(
            STARVATION_DOWNGRADE_AFTER,
            false,
            None,
            0,
            0,
            LowFallbackProgress::default(),
            SenderLowerRungs::NotDelivering,
        );
        assert_eq!(action, StarvationAction::HoldHigh);
    }

    // ---- #907 macOS quality-based trigger: QP sampling + hysteresis -------

    #[test]
    fn inbound_qp_sample_distinguishes_no_new_frames_unsupported_and_average() {
        // No frames decoded since the last poll: no evidence either way.
        assert_eq!(inbound_qp_sample(0, 10, 0, 10), QpSample::NoNewFrames);
        // Frames advanced but qp_sum never moved: the decoder path does not
        // report QP at all -- NOT "avg QP 0" (a starved layer can never
        // truly average QP 0).
        assert_eq!(inbound_qp_sample(0, 10, 0, 20), QpSample::Unsupported);
        // Genuine average: 300 qp over 10 frames = 30.0.
        assert_eq!(inbound_qp_sample(0, 10, 300, 20), QpSample::Average(30.0));
    }

    #[test]
    fn quality_downgrade_due_requires_the_full_sustained_streak() {
        for count in 0..QUALITY_DOWNGRADE_SUSTAINED_SAMPLES {
            assert!(
                !quality_downgrade_due(count),
                "must not fire before {QUALITY_DOWNGRADE_SUSTAINED_SAMPLES} consecutive samples (got count={count})"
            );
        }
        assert!(quality_downgrade_due(QUALITY_DOWNGRADE_SUSTAINED_SAMPLES));
        assert!(quality_downgrade_due(QUALITY_DOWNGRADE_SUSTAINED_SAMPLES + 5));
    }

    #[test]
    fn starvation_action_for_macos_downgrades_on_sustained_high_qp_alone() {
        // The exact #907 mechanism: frames ARE arriving (since_last_frame is
        // small, well under the liveness threshold) but quality has been
        // sustained-bad -- the liveness-only `starvation_action` would say
        // Keep forever here; the macOS wrapper must not.
        assert_eq!(
            starvation_action_for_macos(
                Duration::from_millis(100),
                false,
                None,
                0,
                QUALITY_DOWNGRADE_SUSTAINED_SAMPLES,
                LowFallbackProgress::default(),
            ),
            StarvationAction::DowngradeToLow
        );
        // Below the sustained-sample threshold: no action from quality alone.
        assert_eq!(
            starvation_action_for_macos(
                Duration::from_millis(100),
                false,
                None,
                0,
                QUALITY_DOWNGRADE_SUSTAINED_SAMPLES - 1,
                LowFallbackProgress::default(),
            ),
            StarvationAction::Keep
        );
        // Already starved: quality signal is ignored (the shared
        // probe/backoff machinery governs, not a fresh quality trigger).
        assert_eq!(
            starvation_action_for_macos(
                Duration::from_millis(100),
                true,
                Some(Duration::from_secs(1)),
                0,
                QUALITY_DOWNGRADE_SUSTAINED_SAMPLES,
                LowFallbackProgress::default(),
            ),
            StarvationAction::Keep
        );
    }

    // ---- #907 review finding 1: persistent watchdog tick vs. a recreated
    // sleep --------------------------------------------------------------
    //
    // The original bug (both the macOS and Windows decode loops shared it):
    // `tokio::select! { _ = tokio::time::sleep(INTERVAL) => {...}, frame =
    // ... => {...} }` builds a BRAND NEW `sleep` future every loop
    // iteration. At any frame rate faster than `INTERVAL`, the frame branch
    // wins the race every single time and the sleep never gets a chance to
    // elapse -- the watchdog tick never fires while frames keep flowing,
    // which is exactly the #907 field scenario (frames arriving
    // continuously at QP 31.1). These two tests exercise the actual
    // `select!` wiring under tokio's paused virtual clock (deterministic:
    // with time paused, `select!` between two timers always resolves the
    // shorter one, so this is not a flaky race) -- not just the pure
    // decision functions above, which stayed green even while this bug was
    // live in production code (see CLAUDE.md's own documented lesson: a
    // green unit test on extracted pure logic proves nothing about whether
    // the real event/timer wiring actually drives it).

    #[tokio::test(start_paused = true)]
    async fn a_persistent_interval_still_ticks_against_a_faster_repeating_future() {
        let mut watchdog_tick = tokio::time::interval(Duration::from_secs(1));
        watchdog_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut watchdog_fires = 0u32;
        let mut fast_ticks = 0u32;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(3_500);
        while tokio::time::Instant::now() < deadline {
            tokio::select! {
                _ = watchdog_tick.tick() => { watchdog_fires += 1; }
                _ = tokio::time::sleep(Duration::from_millis(33)) => { fast_ticks += 1; }
            }
        }
        assert!(fast_ticks > 0, "the fast branch must actually be racing, or this test proves nothing");
        assert!(
            watchdog_fires >= 3,
            "a persistent `Interval` created once outside the loop must keep firing on its own \
             schedule even when raced against a much faster repeating future every iteration; got {watchdog_fires} fires in 3.5s"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_sleep_recreated_inside_select_never_fires_against_a_faster_repeating_future() {
        // Documents the bug pattern this fix replaced -- does NOT recommend
        // reintroducing it. If this assertion ever starts failing, it means
        // tokio's `select!`/timer semantics changed underneath this
        // codebase's assumptions, not that the bug got fixed by accident.
        let mut watchdog_fires = 0u32;
        let mut fast_ticks = 0u32;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(3_500);
        while tokio::time::Instant::now() < deadline {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(1)) => { watchdog_fires += 1; }
                _ = tokio::time::sleep(Duration::from_millis(33)) => { fast_ticks += 1; }
            }
        }
        assert!(fast_ticks > 0);
        assert_eq!(
            watchdog_fires, 0,
            "a `sleep` recreated fresh inside a `select!` arm loses to a persistently faster \
             competing branch every time -- this is the exact #907 review finding 1 bug"
        );
    }

    // ---- SIGABRT guard: invalid decoded-frame dimensions ------------------
    //
    // desktop-2026-08-06-130423.ips: a remote frame with dimensions webrtc's
    // CheckValidDimensions rejects reached `to_i420()` and abort()ed the
    // process. Both decode loops now gate every frame on
    // `decoded_frame_dimensions_valid` before any conversion or push.

    #[test]
    fn decoded_frame_dimensions_accept_normal_sizes() {
        assert!(decoded_frame_dimensions_valid(1920, 1080));
        assert!(decoded_frame_dimensions_valid(1, 1));
        assert!(decoded_frame_dimensions_valid(
            MAX_DECODED_FRAME_DIMENSION,
            MAX_DECODED_FRAME_DIMENSION
        ));
    }

    #[test]
    fn decoded_frame_dimensions_reject_zero() {
        assert!(!decoded_frame_dimensions_valid(0, 1080));
        assert!(!decoded_frame_dimensions_valid(1920, 0));
        assert!(!decoded_frame_dimensions_valid(0, 0));
    }

    #[test]
    fn decoded_frame_dimensions_reject_negative_reinterpreted_as_u32() {
        // A negative C int dimension crossing the FFI boundary shows up
        // here as a huge u32 (e.g. -1 -> u32::MAX).
        assert!(!decoded_frame_dimensions_valid(u32::MAX, 1080));
        assert!(!decoded_frame_dimensions_valid(1920, i32::MIN as u32));
    }

    #[test]
    fn decoded_frame_dimensions_reject_oversized() {
        assert!(!decoded_frame_dimensions_valid(
            MAX_DECODED_FRAME_DIMENSION + 1,
            1080
        ));
        assert!(!decoded_frame_dimensions_valid(
            1920,
            MAX_DECODED_FRAME_DIMENSION + 1
        ));
    }

    // ---- #682: decode loop cancellation -----------------------------------
    //
    // These tests are grouped up front, ahead of the pre-existing suite
    // below, because several of them exercise the ACTUAL production
    // functions every removal/replacement site calls (`insert_window_state`,
    // `remove_window_state`, `next_frame_or_cancelled`) rather than a pure
    // helper extracted just for testability -- per CLAUDE.md's native-
    // lifecycle rule, a unit test on an isolated pure function is not
    // sufficient evidence that a real removal actually stops a real running
    // task.

    #[tokio::test]
    async fn decode_loop_task_terminates_when_state_is_removed() {
        // The real teardown path: `remove_window_state` is exactly what
        // `apply_teardown_decision` (TrackUnsubscribed/TrackUnpublished) and
        // `retire_no_frame_windows` (the no-frame watchdog) call. This spawns
        // a task that runs the SAME `next_frame_or_cancelled` race the real
        // decode loop in `start_compositor_feed` awaits every iteration, fed
        // by a stream that never yields on its own (`futures::stream::
        // pending`) -- so the ONLY way this task can ever end is
        // cancellation -- then calls `remove_window_state` and asserts the
        // task is actually gone (joined with a bounded timeout) and reached
        // its post-cancellation completion marker, not merely that a token
        // object was flipped.
        let states: Arc<Mutex<HashMap<ReceiveWindowKey, ReceiveWindowState>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let key = ReceiveWindowKey::new("issue682-terminate-owner".to_string(), 682);
        let cancel_token = CancellationToken::new();
        insert_window_state(
            &states,
            key.clone(),
            ReceiveWindowState::new(
                "issue682-terminate-owner".to_string(),
                "petal-window-682".to_string(),
                VideoColorProfile::BT601_VIDEO,
                Instant::now(),
                cancel_token.clone(),
            ),
        );

        let completed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let completed_for_task = completed.clone();
        let handle = tokio::spawn(async move {
            let mut stream = futures::stream::pending::<()>();
            loop {
                match next_frame_or_cancelled(&mut stream, &cancel_token).await {
                    FrameOrCancelled::Cancelled => break,
                    FrameOrCancelled::Frame(_) => continue,
                }
            }
            completed_for_task.store(true, std::sync::atomic::Ordering::SeqCst);
        });

        // Give the spawned task a chance to actually start awaiting the
        // race before we cancel it -- otherwise a pass could be a false
        // positive (the task ending before it ever raced anything).
        tokio::task::yield_now().await;

        assert!(
            remove_window_state(&states, &key).is_some(),
            "remove_window_state must find and remove the entry we just inserted"
        );

        let joined = tokio::time::timeout(Duration::from_secs(2), handle).await;
        assert!(
            joined.is_ok(),
            "decode loop task did not terminate within 2s of its state being removed -- \
             this is exactly the #682 leak (a task that outlives its window_states entry)"
        );
        assert!(joined.unwrap().is_ok(), "decode loop task panicked");
        assert!(
            completed.load(std::sync::atomic::Ordering::SeqCst),
            "task exited without reaching its post-cancellation completion marker, so it did \
             not exit via the Cancelled arm"
        );
    }

    #[tokio::test]
    async fn feed_loop_exit_drains_and_cancels_every_remaining_decode_loop() {
        // Counselors review of #682 (Fable): every `break` out of
        // `start_compositor_feed`'s event loop (stale generation, closed
        // events channel -- i.e. ordinary room leave/rejoin, not just a
        // republish) drops `window_states` with no cleanup, and dropping a
        // `CancellationToken` does NOT fire `cancelled()`. Without the
        // drain-and-cancel this test exercises, every decode loop still
        // parked in `stream.next()` at leave time would leak forever --
        // reproducing #682's exact defect on the MOST common path (leaving a
        // room), not only the republish path the rest of this fix targets.
        // This drives the same drain-and-cancel this file's feed loop now
        // runs on every exit, against TWO windows at once, and asserts both
        // real spawned tasks actually terminate (joined with a bounded
        // timeout) -- not merely that their tokens were flipped.
        let states: Arc<Mutex<HashMap<ReceiveWindowKey, ReceiveWindowState>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let mut handles = Vec::new();
        let mut completions = Vec::new();
        for window_id in [682u32, 683u32] {
            let key = ReceiveWindowKey::new("issue682-feed-exit-owner".to_string(), window_id);
            let cancel_token = CancellationToken::new();
            insert_window_state(
                &states,
                key,
                ReceiveWindowState::new(
                    "issue682-feed-exit-owner".to_string(),
                    format!("petal-window-{window_id}"),
                    VideoColorProfile::BT601_VIDEO,
                    Instant::now(),
                    cancel_token.clone(),
                ),
            );
            let completed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let completed_for_task = completed.clone();
            let handle = tokio::spawn(async move {
                let mut stream = futures::stream::pending::<()>();
                loop {
                    match next_frame_or_cancelled(&mut stream, &cancel_token).await {
                        FrameOrCancelled::Cancelled => break,
                        FrameOrCancelled::Frame(_) => continue,
                    }
                }
                completed_for_task.store(true, std::sync::atomic::Ordering::SeqCst);
            });
            handles.push(handle);
            completions.push(completed);
        }

        tokio::task::yield_now().await;

        // The REAL function `start_compositor_feed` calls on every exit from
        // its `loop { ... }` -- not a duplicated restatement of its logic.
        cancel_all_window_states(&states);

        for (i, handle) in handles.into_iter().enumerate() {
            let joined = tokio::time::timeout(Duration::from_secs(2), handle).await;
            assert!(
                joined.is_ok(),
                "decode loop task {i} did not terminate within 2s of the feed loop's \
                 drain-and-cancel -- a leave/rejoin would leak it forever (#682)"
            );
            assert!(joined.unwrap().is_ok(), "decode loop task {i} panicked");
        }
        for (i, completed) in completions.into_iter().enumerate() {
            assert!(
                completed.load(std::sync::atomic::Ordering::SeqCst),
                "task {i} exited without reaching its post-cancellation completion marker"
            );
        }
    }

    #[test]
    fn insert_window_state_cancels_prior_entrys_decode_loop() {
        // #682's own log evidence points at the replacement-insert path (a
        // republish's `insert_window_state` call overwriting the map entry
        // directly, with NO removal call in between) as the likely actual
        // defect. `insert_window_state` must cancel whatever it displaces on
        // its own -- this is the regression test for exactly that path,
        // independent of any explicit `remove_window_state` call.
        let states: Arc<Mutex<HashMap<ReceiveWindowKey, ReceiveWindowState>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let key = ReceiveWindowKey::new("issue682-republish-owner".to_string(), 683);

        let old_token = CancellationToken::new();
        insert_window_state(
            &states,
            key.clone(),
            ReceiveWindowState::new(
                "issue682-republish-owner".to_string(),
                "petal-window-683".to_string(),
                VideoColorProfile::BT601_VIDEO,
                Instant::now(),
                old_token.clone(),
            ),
        );
        assert!(!old_token.is_cancelled());

        let new_token = CancellationToken::new();
        // Simulates the production `TrackSubscribed` arm's republish path: a
        // second `TrackSubscribed` for the SAME (owner, window_id) calls
        // `insert_window_state` again -- no `remove_window_state` runs
        // in between, exactly like the real event handler.
        insert_window_state(
            &states,
            key.clone(),
            ReceiveWindowState::new(
                "issue682-republish-owner".to_string(),
                "petal-window-683-v2".to_string(),
                VideoColorProfile::BT601_VIDEO,
                Instant::now(),
                new_token.clone(),
            ),
        );

        assert!(
            old_token.is_cancelled(),
            "the OLD decode loop's token must be cancelled by the replacement insert alone"
        );
        assert!(
            !new_token.is_cancelled(),
            "the NEW decode loop's token must still be live"
        );
        assert_eq!(states.lock_unpoisoned().len(), 1);
    }

    #[test]
    fn republish_regression_miss_counter_stays_flat_after_replacement() {
        // The scenario #682 flags as most likely to be the actual defect
        // behind its own log evidence: publish -> unpublish -> republish
        // (the quality-switch shape). Misses recorded while the window was
        // genuinely unpublished must not keep accumulating once a fresh
        // subscription exists for the same key, and frames delivered to the
        // NEW subscription must never be misread as misses.
        let states: Arc<Mutex<HashMap<ReceiveWindowKey, ReceiveWindowState>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let key = ReceiveWindowKey::new("issue682-flat-owner".to_string(), 684);

        // Publish #1.
        insert_window_state(
            &states,
            key.clone(),
            ReceiveWindowState::new(
                "issue682-flat-owner".to_string(),
                "petal-window-684".to_string(),
                VideoColorProfile::BT601_VIDEO,
                Instant::now(),
                CancellationToken::new(),
            ),
        );
        assert!(mark_frame_received(&states, &key).is_some());

        // Unpublish (the real removal call).
        remove_window_state(&states, &key);

        // A stray/leaked frame lands after unpublish but before republish --
        // legitimately a miss (the state really is gone at this instant).
        assert!(mark_frame_received(&states, &key).is_none());
        assert_eq!(
            *retired_receive_state_frame_misses()
                .lock_unpoisoned()
                .get(&key)
                .expect("a miss must have been recorded"),
            1
        );

        // Republish under the same (owner, window_id).
        insert_window_state(
            &states,
            key.clone(),
            ReceiveWindowState::new(
                "issue682-flat-owner".to_string(),
                "petal-window-684".to_string(),
                VideoColorProfile::BT601_VIDEO,
                Instant::now(),
                CancellationToken::new(),
            ),
        );
        // The pre-republish miss must be gone, not carried forward.
        assert!(
            retired_receive_state_frame_misses()
                .lock_unpoisoned()
                .get(&key)
                .is_none(),
            "a republish must clear the prior subscription's miss count"
        );

        // Frames from the NEW loop are hits and must never touch the miss
        // counter -- this is the double-feed/corruption hazard #682 flags: a
        // leaked old loop that finds the NEW entry and "successfully" marks
        // frames received under it.
        for _ in 0..5 {
            assert!(mark_frame_received(&states, &key).is_some());
        }
        assert!(
            retired_receive_state_frame_misses()
                .lock_unpoisoned()
                .get(&key)
                .is_none(),
            "misses must stay flat (absent) once the republished subscription is receiving"
        );
    }

    /// #360: a stale feed (it only notices the invalidated generation on its
    /// next 5s tick) must not wipe a newer feed's registry -- that would
    /// untrack a window the rejoin just re-bound.
    #[test]
    fn issue_360_stale_feed_exit_leaves_a_newer_feeds_registry_alone() {
        assert!(feed_exit_owns_registry(7, 7));
        assert!(!feed_exit_owns_registry(7, 8));
        let source = include_str!("subscriber.rs");
        let mac_feed = source
            .split_once("#[cfg(target_os = \"macos\")]\npub(crate) fn start_compositor_feed(")
            .and_then(|(_, rest)| rest.split_once("fn cancel_all_window_states("))
            .map(|(body, _)| body)
            .expect("macOS feed precedes cancel_all_window_states");
        assert!(mac_feed.contains("if forget_all_window_publications_if_feed_current(feed_epoch) {"));
        let guard = source
            .split_once("fn forget_all_window_publications_if_feed_current(")
            .and_then(|(_, rest)| rest.split_once("\n}\n"))
            .map(|(body, _)| body)
            .expect("guarded clear exists");
        let lock = guard.find("window_publications().lock_unpoisoned()").expect("locks first");
        let check = guard.find("COMPOSITOR_FEED_EPOCH.load(").expect("checks the epoch");
        assert!(lock < check, "the epoch must be read under the registry lock");
        let feed_start = mac_feed
            .find("COMPOSITOR_FEED_EPOCH\n        .fetch_add(")
            .expect("a feed bumps the epoch");
        let spawn = mac_feed.find("tauri::async_runtime::spawn(").expect("feed task");
        assert!(feed_start < spawn, "the bump precedes any registration by the feed task");
        // The TrackSubscribed arm re-binds a held window: it registers the
        // publication, claims the hold, then takes the already-open path.
        let register = mac_feed
            .find("register_and_request_shared_window_subscription(")
            .expect("arm registers the publication");
        let claim = mac_feed
            .find("crate::compositor::claim_rejoin_hold(\n                        &owner_identity,\n                        window_id,\n                        generation.value(),")
            .expect("arm claims a rejoin hold with its own generation");
        let already_open = mac_feed
            .find("crate::compositor::is_open_for_owner(&owner_identity, window_id);")
            .expect("arm checks for an open window");
        assert!(register < claim && claim < already_open);
    }

    #[test]
    fn mark_frame_received_is_none_for_untracked_window() {
        // #682 item 3: the miss case must be an early exit the caller can
        // detect and skip all further per-frame work on, not a fall-through
        // with a fallback value. See this file's mutation-check note in the
        // commit message for how this was manually verified to actually gate
        // the caller's `continue`.
        let states: Arc<Mutex<HashMap<ReceiveWindowKey, ReceiveWindowState>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let key = ReceiveWindowKey::new("issue682-miss-owner".to_string(), 685);
        assert_eq!(mark_frame_received(&states, &key), None);
    }

    #[test]
    fn mark_frame_received_is_some_for_tracked_window() {
        let states: Arc<Mutex<HashMap<ReceiveWindowKey, ReceiveWindowState>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let key = ReceiveWindowKey::new("issue682-hit-owner".to_string(), 686);
        insert_window_state(
            &states,
            key.clone(),
            ReceiveWindowState::new(
                "issue682-hit-owner".to_string(),
                "petal-window-686".to_string(),
                VideoColorProfile::BT601_VIDEO,
                Instant::now(),
                CancellationToken::new(),
            ),
        );
        assert_eq!(
            mark_frame_received(&states, &key),
            Some(VideoColorProfile::BT601_VIDEO)
        );
    }

    #[test]
    fn window_frame_miss_counters_are_independent_per_window() {
        // #682 item 4: the counter must be per-window, not a shared/global
        // aggregate, so two different leaking windows don't corrupt each
        // other's counts (and so a log line can name the actual offender).
        let states: Arc<Mutex<HashMap<ReceiveWindowKey, ReceiveWindowState>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let key_a = ReceiveWindowKey::new("issue682-owner-a".to_string(), 687);
        let key_b = ReceiveWindowKey::new("issue682-owner-b".to_string(), 688);

        for _ in 0..3 {
            assert!(mark_frame_received(&states, &key_a).is_none());
        }
        assert!(mark_frame_received(&states, &key_b).is_none());

        let misses = retired_receive_state_frame_misses().lock_unpoisoned();
        assert_eq!(*misses.get(&key_a).unwrap(), 3);
        assert_eq!(*misses.get(&key_b).unwrap(), 1);
    }

    // ---- pre-existing suite -------------------------------------------------

    #[test]
    fn playout_delay_unset_is_disabled() {
        assert_eq!(parse_playout_delay_ms(None), Ok(None));
    }

    #[test]
    fn playout_delay_zero_is_valid() {
        assert_eq!(parse_playout_delay_ms(Some("0")), Ok(Some(0)));
    }

    #[test]
    fn playout_delay_positive_value_is_valid() {
        assert_eq!(parse_playout_delay_ms(Some("125")), Ok(Some(125)));
    }

    #[test]
    fn playout_delay_negative_value_is_rejected() {
        let error = parse_playout_delay_ms(Some("-1")).unwrap_err();
        assert!(error.contains(PLAYOUT_DELAY_ENV));
        assert!(error.contains("non-negative integer"));
    }

    #[test]
    fn playout_delay_non_numeric_value_is_rejected() {
        let error = parse_playout_delay_ms(Some("fast")).unwrap_err();
        assert!(error.contains(PLAYOUT_DELAY_ENV));
        assert!(error.contains("non-negative integer"));
    }

    #[test]
    fn playout_delay_empty_value_is_rejected() {
        let error = parse_playout_delay_ms(Some("")).unwrap_err();
        assert!(error.contains(PLAYOUT_DELAY_ENV));
        assert!(error.contains("non-negative integer"));
    }

    #[test]
    fn playout_delay_whitespace_value_is_rejected() {
        let error = parse_playout_delay_ms(Some(" 75 ")).unwrap_err();
        assert!(error.contains(PLAYOUT_DELAY_ENV));
        assert!(error.contains("non-negative integer"));
    }

    #[test]
    fn shared_window_subscription_policy_is_gated_to_window_tracks() {
        // The HIGH layer + canonical-dimension hint policy is only for
        // recognized shared-WINDOW tracks; camera tracks must never receive
        // it. The gate lives in the feeds' track-name classification, which
        // is the only path into
        // `register_and_request_shared_window_subscription`.
        assert!(
            crate::transport::publisher::window_id_from_track_name("petal-window-42").is_some()
        );
        assert!(
            crate::transport::publisher::window_id_from_track_name("petal-camera-alice").is_none()
        );
    }

    #[test]
    fn canonical_dimension_hint_ignores_zero_sizes() {
        // The shared policy's dimension hint must refuse degenerate sizes:
        // a zero-sized canonical hint is meaningless to the SFU and would
        // only churn the subscription settings. `update_window_subscription_dimensions`
        // guards the same invariant the helper relies on.
        // (No publication is constructible in a unit test; the guard itself
        // is the observable contract.)
        assert_eq!(canonical_subscription_dimensions(0, 1215), None);
        assert_eq!(canonical_subscription_dimensions(1215, 0), None);
        assert_eq!(
            canonical_subscription_dimensions(1215, 719),
            Some((1215, 719))
        );
    }

    #[test]
    fn no_frame_watchdog_retires_unmuted_non_reconnecting_stall() {
        let subscribed = Instant::now();
        let now = subscribed + NO_FRAME_RETIRE_AFTER + Duration::from_secs(1);
        assert_eq!(
            no_frame_decision(now, subscribed, Some(subscribed), false, false, false, false),
            NoFrameDecision::Retire
        );
    }

    #[test]
    fn no_frame_watchdog_keeps_recent_or_intentional_silence() {
        let subscribed = Instant::now();
        let recent = subscribed + Duration::from_secs(10);
        assert_eq!(
            no_frame_decision(recent, subscribed, Some(subscribed), false, false, false, false),
            NoFrameDecision::Keep
        );
        let stale = subscribed + NO_FRAME_RETIRE_AFTER + Duration::from_secs(1);
        assert_eq!(
            no_frame_decision(stale, subscribed, Some(subscribed), true, false, false, false),
            NoFrameDecision::Keep
        );
        assert_eq!(
            no_frame_decision(stale, subscribed, Some(subscribed), false, true, false, false),
            NoFrameDecision::Keep
        );
    }

    #[test]
    fn stale_unpublish_does_not_remove_replacement_window() {
        assert!(!should_remove_window(Some("new-sid"), "old-sid"));
        assert!(should_remove_window(Some("current-sid"), "current-sid"));
        assert!(!should_remove_window(None, "old-sid"));
    }

    /// #627: the case the sid guard cannot answer. Measured against a real SFU
    /// (`examples/share_lifecycle_probe`, 10/10 runs) `TrackSubscribed(new)`
    /// arrives 84-135ms BEFORE `TrackUnpublished(old)`, so the guard usually
    /// holds -- but when it loses, hiding a live share is the #627 failure.
    /// The replacement check does not depend on that ordering: the sender
    /// awaits its new publish before unpublishing the old track, so the SFU
    /// holds the replacement whenever the unpublish exists at all.
    #[test]
    fn republish_holds_the_window_when_the_sfu_still_has_a_publication() {
        assert_eq!(
            teardown_decision(Some("old-sid"), "old-sid", true),
            TeardownDecision::HoldForReplacement
        );
    }

    #[test]
    fn a_genuinely_ended_share_still_removes_its_window() {
        assert_eq!(
            teardown_decision(Some("old-sid"), "old-sid", false),
            TeardownDecision::RemoveWindow
        );
    }

    /// Exercise the decision used by the real `RoomEvent::TrackUnsubscribed`
    /// arm. A full reconnect delivers this event before it has published the
    /// replacement or announced `Reconnecting`, so it must retain the exact
    /// tracked SID that `TrackSubscribed`/reconciliation need to resume or
    /// eventually retire the window.
    #[test]
    fn track_unsubscribe_event_holds_the_tracked_window_until_terminal_evidence() {
        let tracked_sid = Some("TR_old");
        let decision = track_unsubscribe_decision(tracked_sid, "TR_old");

        assert_eq!(decision, TeardownDecision::HoldForTransientUnsubscribe);
        assert_eq!(registry_update_for(decision), RegistryUpdate::Keep);
        assert_eq!(
            teardown_decision(tracked_sid, "TR_old", false),
            TeardownDecision::RemoveWindow,
            "the later TrackUnpublished remains the terminal event"
        );
    }

    /// #840, live 2026-08-20: a sharer republishing every ~300ms made this
    /// receiver hide and re-reveal a live remote window 94 times in 73s. The
    /// hold failed every cycle (pool reuse clears `revealed_first_frame`), and
    /// the failure was wrongly treated as authority to hide -- while the SFU
    /// held a publication throughout, which the same log line asserted.
    #[test]
    fn a_failed_hold_on_a_non_terminal_teardown_never_hides_an_open_window() {
        assert_eq!(
            undisplayable_hold_fallback(true),
            UndisplayableHoldFallback::KeepTracked,
            "an open window behind the reveal gate must stay tracked, never be torn down"
        );
        assert_eq!(
            undisplayable_hold_fallback(false),
            UndisplayableHoldFallback::Remove,
            "with no compositor window there is stale receive state to clean up"
        );
    }

    #[test]
    fn stale_track_unsubscribe_cannot_hold_or_remove_a_replacement_generation() {
        let decision = track_unsubscribe_decision(Some("TR_replacement"), "TR_old");
        assert_eq!(decision, TeardownDecision::IgnoreSuperseded);
        assert_eq!(registry_update_for(decision), RegistryUpdate::Keep);
    }

    #[test]
    fn a_superseded_unpublish_is_ignored_regardless_of_replacement_state() {
        // Pre-existing #355 behaviour is preserved on both branches: if the
        // sid is already superseded there is nothing to decide.
        assert_eq!(
            teardown_decision(Some("new-sid"), "old-sid", true),
            TeardownDecision::IgnoreSuperseded
        );
        assert_eq!(
            teardown_decision(Some("new-sid"), "old-sid", false),
            TeardownDecision::IgnoreSuperseded
        );
        assert_eq!(
            teardown_decision(None, "old-sid", false),
            TeardownDecision::IgnoreSuperseded
        );
    }

    /// #627 regression, and the nastier half of the bug: a HELD window must
    /// stay in the publication registry.
    ///
    /// Every path that can retire a compositor window is keyed off that entry
    /// -- the teardown arms (a missing entry decides `IgnoreSuperseded`
    /// forever) and, critically, `reconcile`'s `Divergence::Orphaned`, which is
    /// only reported for keys present in `tracked`. Dropping it on a hold left
    /// the window frozen on screen with NOTHING able to remove it once the
    /// share really ended: a permanent phantom, worse than the vanishing this
    /// change fixes.
    #[test]
    fn a_held_window_stays_tracked_so_reconciliation_can_still_retire_it() {
        assert_eq!(
            registry_update_for(TeardownDecision::HoldForReplacement),
            RegistryUpdate::Keep
        );
        assert_eq!(
            registry_update_for(TeardownDecision::HoldForTransientUnsubscribe),
            RegistryUpdate::Keep
        );
        assert_eq!(
            registry_update_for(TeardownDecision::IgnoreSuperseded),
            RegistryUpdate::Keep
        );
        // Only a real teardown drops the entry, and even then conditionally --
        // see `resolve_teardown`.
        assert_eq!(
            registry_update_for(TeardownDecision::RemoveWindow),
            RegistryUpdate::RemoveIfUnchanged
        );
    }

    /// #631 is lifecycle wiring, not a pure decision-table change. The same
    /// production helper used by the SDK event arm must hold the participant's
    /// panel while leaving both tracking stores intact for a later
    /// `Divergence::Orphaned` genuine-departure verdict.
    #[test]
    #[cfg(target_os = "macos")]
    fn participant_disconnect_event_holds_without_forgetting_tracking() {
        let receive_key = ReceiveWindowKey::new("bob".into(), 7);
        let publication_key = ("bob".to_string(), 7);
        let receive_states = HashMap::from([(receive_key, "still-decoding")]);
        let publications = HashMap::from([(publication_key, "TR_bob_7")]);
        let receive_before = receive_states.clone();
        let publications_before = publications.clone();
        let mut held_identities = Vec::new();

        handle_participant_disconnected("Bob", "bob", |identity| {
            held_identities.push(identity.to_string());
        });

        assert_eq!(held_identities, ["bob"]);
        assert_eq!(receive_states, receive_before);
        assert_eq!(publications, publications_before);
    }

    /// A full reconnect can exceed `ORPHANED_GRACE`. The feed's actual
    /// lifecycle state must keep the real tracked entry alive throughout that
    /// interval, then restart the grace after `Reconnected` so a participant
    /// who genuinely left still reaches the terminal retirement step.
    #[test]
    fn reconnect_defers_orphan_retirement_then_a_real_departure_retires() {
        use crate::transport::reconcile::{
            plan_recovery_steps_for_connection, reconcile, RecoveryStep, TrackedWindow,
            ORPHANED_GRACE,
        };

        let tracked = vec![TrackedWindow {
            owner_identity: "bob".into(),
            window_id: 7,
            sid: "TR_bob_7".into(),
        }];
        let findings = reconcile(&[], &tracked);
        let start = Instant::now();
        let mut ledger = crate::transport::reconcile::RecoveryLedger::new();
        let mut lifecycle = ReconnectLifecycle::default();

        lifecycle.set_reconnecting(true);
        let during_long_reconnect = plan_recovery_steps_for_connection(
            lifecycle.is_reconnecting(),
            &findings,
            &tracked,
            &mut ledger,
            start + ORPHANED_GRACE * 10,
        );
        assert_eq!(during_long_reconnect, vec![RecoveryStep::Wait]);
        assert_eq!(ledger.orphan_sighting_count(), 0);
        assert_eq!(tracked.len(), 1, "the real registry entry stays retirable");

        lifecycle.set_reconnecting(false);
        let first_absent_after_resume = plan_recovery_steps_for_connection(
            lifecycle.is_reconnecting(),
            &findings,
            &tracked,
            &mut ledger,
            start + ORPHANED_GRACE * 11,
        );
        assert_eq!(first_absent_after_resume, vec![RecoveryStep::Wait]);
        let genuine_departure = plan_recovery_steps_for_connection(
            lifecycle.is_reconnecting(),
            &findings,
            &tracked,
            &mut ledger,
            start + ORPHANED_GRACE * 12,
        );
        assert_eq!(genuine_departure, vec![RecoveryStep::ReportTruth]);
    }

    /// A held window must not re-trigger the watchdog on every 5s tick: the
    /// receive state is kept (so the watchdog can re-arm later), which without
    /// this flag would re-request repair and re-log forever.
    #[test]
    fn a_held_stall_does_not_re_fire_the_watchdog() {
        let subscribed = Instant::now();
        let stale = subscribed + NO_FRAME_RETIRE_AFTER + Duration::from_secs(1);
        assert_eq!(
            no_frame_decision(stale, subscribed, Some(subscribed), false, false, true, false),
            NoFrameDecision::Keep
        );
        // ...and still fires the first time.
        assert_eq!(
            no_frame_decision(stale, subscribed, Some(subscribed), false, false, false, false),
            NoFrameDecision::Retire
        );
    }

    /// #202: a browser sharer's media silence is its normal parked state
    /// (no static re-push, throttled tabs), so once held it is never handed
    /// back to the retire path by this watchdog -- at the hard deadline or
    /// long past it -- while a native sharer still is. The first stall still
    /// fires (so the hold + repair request happen); the publication going
    /// away is what retires a web window.
    #[test]
    fn a_web_sharer_held_window_outlives_the_hard_stale_deadline() {
        let subscribed = Instant::now();
        let hard_stale = subscribed + STALE_PUBLICATION_RETIRE_AFTER;
        let hours_later = subscribed + Duration::from_secs(4 * 3600);
        for now in [hard_stale, hours_later] {
            assert_eq!(
                no_frame_decision(now, subscribed, Some(subscribed), false, false, true, true),
                NoFrameDecision::Keep,
                "held web window must stay held"
            );
            assert_eq!(
                no_frame_decision(now, subscribed, Some(subscribed), true, false, false, true),
                NoFrameDecision::Keep,
                "muted web window must stay"
            );
            assert_eq!(
                no_frame_decision(now, subscribed, Some(subscribed), false, false, true, false),
                NoFrameDecision::Retire,
                "a native sharer is still bounded by the backstop"
            );
        }
        // The first observation of the stall still fires for a web sharer, so
        // the hold + repair request happen at NO_FRAME_RETIRE_AFTER as before.
        let first_stall = subscribed + NO_FRAME_RETIRE_AFTER + Duration::from_secs(1);
        assert_eq!(
            no_frame_decision(first_stall, subscribed, Some(subscribed), false, false, false, true),
            NoFrameDecision::Retire
        );
    }

    #[test]
    fn receiver_frame_health_log_contract_includes_fps_and_gap() {
        let line = format_receiver_frame_health(&ReceiverFrameHealth {
            window_id: 42,
            owner_identity: "alice".to_string(),
            total_frames: 150,
            fps: 29.94,
            gap_since_last_frame: Duration::from_millis(1234),
            live_pixel_buffers: Some(3),
        });
        assert_eq!(
            line,
            "compositor feed: window 42 receiver frame health from 'alice' -- frames=150 compositor_fps=29.9 gap_since_last_frame_ms=1234 pixbufs=3"
        );
    }

    #[test]
    fn receiver_frame_health_log_contract_reports_pixbufs_na_when_not_tracked() {
        let line = format_receiver_frame_health(&ReceiverFrameHealth {
            window_id: 42,
            owner_identity: "alice".to_string(),
            total_frames: 150,
            fps: 29.94,
            gap_since_last_frame: Duration::from_millis(1234),
            live_pixel_buffers: None,
        });
        assert!(
            line.ends_with("pixbufs=n/a"),
            "a platform without the counter wired up must report n/a, not a \
             plausible-looking zero: {line}"
        );
    }

    #[test]
    fn receiver_frame_health_uses_the_actual_elapsed_sample_window() {
        let subscribed_at = Instant::now();
        let sampled_at = subscribed_at + Duration::from_millis(9_900);
        let key = ReceiveWindowKey::new("alice".to_string(), 42);
        let mut state = ReceiveWindowState::new(
            "alice".to_string(),
            "petal-window-42".to_string(),
            VideoColorProfile::BT601_VIDEO,
            subscribed_at,
            CancellationToken::new(),
        );
        // A 4.9s timer tick was too early for the 5s gate, so this sample
        // covers the full 9.9s since the last emitted health line.
        state.frames_received = 300;
        state.last_health_log_frames = 3;

        let health = receiver_frame_health(&key, &state, sampled_at);

        assert!((health.fps - 30.0).abs() < 1e-9, "got {}", health.fps);
        // #683: confirms this is actually wired to `platform::mem`, not
        // just always `None` -- see `platform::mem::live_pixel_buffer_count`
        // for why it's `Some` only on macOS.
        #[cfg(target_os = "macos")]
        assert!(health.live_pixel_buffers.is_some());
        #[cfg(not(target_os = "macos"))]
        assert!(health.live_pixel_buffers.is_none());
    }

    #[test]
    fn receiver_color_profile_uses_metadata_when_available() {
        let metadata = r#"{"petalWindowColorProfiles":{"42":{"primaries":"display-p3","transfer":"srgb","matrix":"bt709","range":"full"}}}"#;
        assert_eq!(
            shared_window_color_profile_or_default(metadata, 42),
            VideoColorProfile::DISPLAY_P3_BT709_FULL
        );
    }

    #[test]
    fn receiver_color_profile_falls_back_for_missing_or_bad_metadata() {
        assert_eq!(
            shared_window_color_profile_or_default("{}", 42),
            VideoColorProfile::BT601_VIDEO
        );
        assert_eq!(
            shared_window_color_profile_or_default(
                r#"{"petalWindowColorProfiles":{"42":{"primaries":"display-p3","transfer":"srgb","matrix":"bogus","range":"full"}}}"#,
                42,
            ),
            VideoColorProfile::BT601_VIDEO
        );
    }

    #[test]
    fn refreshed_color_profile_picked_up_when_metadata_carries_it() {
        // #251: a metadata update that now carries a color_profile entry
        // (e.g. arriving after #249's >3s stall published the track first)
        // must be picked up as a change.
        let metadata = r#"{"petalWindowColorProfiles":{"42":{"primaries":"display-p3","transfer":"srgb","matrix":"bt709","range":"full"}}}"#;
        assert_eq!(
            refreshed_color_profile_from_metadata(metadata, 42),
            Some(VideoColorProfile::DISPLAY_P3_BT709_FULL)
        );
    }

    #[test]
    fn refreshed_color_profile_is_none_when_metadata_omits_it() {
        // A metadata republish that doesn't carry color info (e.g. a
        // title-only update, or a different window_id's entry) must return
        // None so the caller never clobbers an already-correct profile with
        // the legacy default.
        assert_eq!(refreshed_color_profile_from_metadata("{}", 42), None);
        assert_eq!(
            refreshed_color_profile_from_metadata(r#"{"petalWindowTitles":{"42":"Terminal"}}"#, 42,),
            None
        );
    }

    #[test]
    fn update_receive_window_color_profile_only_writes_on_change() {
        let states: Arc<Mutex<HashMap<ReceiveWindowKey, ReceiveWindowState>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let key = ReceiveWindowKey::new("owner-1".to_string(), 42);
        states.lock_unpoisoned().insert(
            key.clone(),
            ReceiveWindowState::new(
                "owner-1".to_string(),
                "petal-window-42".to_string(),
                VideoColorProfile::BT601_VIDEO,
                Instant::now(),
                CancellationToken::new(),
            ),
        );

        // Same profile: no-op, reports unchanged.
        assert!(!update_receive_window_color_profile(
            &states,
            &key,
            VideoColorProfile::BT601_VIDEO
        ));

        // Different profile: applied, reports changed.
        assert!(update_receive_window_color_profile(
            &states,
            &key,
            VideoColorProfile::DISPLAY_P3_BT709_FULL
        ));
        assert_eq!(
            states.lock_unpoisoned().get(&key).unwrap().color_profile,
            VideoColorProfile::DISPLAY_P3_BT709_FULL
        );

        // Unknown key: no-op, doesn't panic.
        let missing_key = ReceiveWindowKey::new("owner-2".to_string(), 7);
        assert!(!update_receive_window_color_profile(
            &states,
            &missing_key,
            VideoColorProfile::DISPLAY_P3_BT709_FULL
        ));
    }

    #[test]
    fn display_source_titles_are_prefixed_for_headers() {
        assert_eq!(
            source_title_for_kind(
                crate::transport::publisher::SharedSourceKind::Display,
                "Built-in Retina Display"
            ),
            "Screen - Built-in Retina Display"
        );
        assert_eq!(
            source_title_for_kind(
                crate::transport::publisher::SharedSourceKind::Display,
                "Screen 1"
            ),
            "Screen 1"
        );
        assert_eq!(
            source_title_for_kind(
                crate::transport::publisher::SharedSourceKind::Window,
                "Terminal"
            ),
            "Terminal"
        );
        assert_eq!(
            source_title_for_kind(
                crate::transport::publisher::SharedSourceKind::DisplayRegion,
                "ignored native title"
            ),
            "Petal View"
        );
    }

    #[test]
    fn receive_window_state_key_includes_owner_identity() {
        let window_id = 96;
        let alice = ReceiveWindowKey::new("alice".to_string(), window_id);
        let bob = ReceiveWindowKey::new("bob".to_string(), window_id);
        let mut states = HashMap::new();

        states.insert(
            alice.clone(),
            ReceiveWindowState::new(
                "alice".to_string(),
                "petal-window-96".to_string(),
                VideoColorProfile::BT601_VIDEO,
                Instant::now(),
                CancellationToken::new(),
            ),
        );
        states.insert(
            bob.clone(),
            ReceiveWindowState::new(
                "bob".to_string(),
                "petal-window-96".to_string(),
                VideoColorProfile::BT601_VIDEO,
                Instant::now(),
                CancellationToken::new(),
            ),
        );

        assert_eq!(states.len(), 2);
        states.remove(&alice);
        assert!(!states.contains_key(&alice));
        assert!(states.contains_key(&bob));
    }

    /// #357 regression, driven against a real SFU rather than a pure helper.
    ///
    /// The bug: a participant who joins *after* someone already started
    /// sharing never saw that window. The cause was ordering, not logic --
    /// `RoomConnection::connect` dropped the event receiver `Room::connect`
    /// had already registered, and `start_compositor_feed` registered a
    /// fresh one a signaling round trip later. LiveKit's dispatcher does no
    /// replay (`Dispatcher::dispatch` is pure fan-out to currently-
    /// registered senders), so every join-time event -- the `Connected`
    /// snapshot and the `TrackSubscribed` the SDK's room task emits for each
    /// already-published track -- landed in the dropped receiver.
    ///
    /// No unit test on an extracted helper can catch that class of bug: none
    /// of the helpers were ever wrong, they were simply never called,
    /// because the events carrying their inputs had already been discarded.
    /// So this test asserts on the ordering itself, through the real
    /// functions the app calls: `RoomConnection::connect` and
    /// `RoomConnection::take_compositor_events`, the exact pair
    /// `session::join_room` hands to `start_compositor_feed`.
    ///
    /// Scope boundary, stated honestly: this covers join -> subscribe ->
    /// decode. It stops short of the AppKit render, which needs a real
    /// `tauri::AppHandle` and a main-thread native window and therefore
    /// cannot run under the test harness. `examples/share_lifecycle_probe
    /// --late-joiner` covers the same seam with two positive controls and a
    /// trial count; this test is the CI-runnable core of it.
    ///
    /// Gated on a LiveKit server because it needs one:
    ///
    /// ```sh
    /// LIVEKIT_URL=ws://localhost:7880 LIVEKIT_API_KEY=devkey \
    /// LIVEKIT_API_SECRET=secretsecretsecretsecretsecretsecret \
    ///   cargo test --lib late_joiner_receives -- --ignored --nocapture
    /// ```
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "needs a local LiveKit server (LIVEKIT_URL) -- see doc comment"]
    async fn late_joiner_receives_an_already_active_window_share() {
        use crate::transport::RoomConnection;
        use futures::StreamExt;
        use livekit::options::{TrackPublishOptions, VideoCodec};
        use livekit::prelude::*;
        use livekit::track::{LocalTrack, LocalVideoTrack, RemoteTrack};
        use livekit::webrtc::video_frame::{I420Buffer, VideoFrame, VideoRotation};
        use livekit::webrtc::video_source::native::NativeVideoSource;
        use livekit::webrtc::video_source::{RtcVideoSource, VideoResolution};
        use livekit::webrtc::video_stream::native::NativeVideoStream;
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        use std::time::Duration;

        const W: u32 = 640;
        const H: u32 = 400;
        const WINDOW_ID: u32 = 357;
        /// The share is already live and present in the SFU's join offer, so
        /// this budget is generous by orders of magnitude. It exists to fail
        /// the test rather than hang it.
        const DISCOVERY_BUDGET: Duration = Duration::from_secs(10);

        let Ok(url) = crate::transport::token::livekit_url() else {
            panic!("LIVEKIT_URL must be set for this #[ignore]d test");
        };
        let room_name = format!(
            "petal-357-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        );
        let token = |identity: &str, publish: bool| {
            crate::transport::mint_access_token(identity, &room_name, publish, !publish)
                .expect("mint token")
        };

        let stop = Arc::new(AtomicBool::new(false));

        /// Watch one joiner's event receiver for the already-active window
        /// share, counting decoded frames. Frames rather than the event
        /// alone: an event with no media behind it still leaves the user
        /// looking at nothing, which is the symptom #357 reports.
        fn watch(
            mut events: tokio::sync::mpsc::UnboundedReceiver<RoomEvent>,
            stop: Arc<AtomicBool>,
        ) -> Arc<AtomicU64> {
            let frames = Arc::new(AtomicU64::new(0));
            let out = frames.clone();
            tokio::spawn(async move {
                while let Some(event) = events.recv().await {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let RoomEvent::TrackSubscribed { track, .. } = event else {
                        continue;
                    };
                    let RemoteTrack::Video(video) = track else {
                        continue;
                    };
                    // Same classification `start_compositor_feed` applies.
                    if crate::transport::publisher::window_id_from_track_name(&video.name())
                        != Some(WINDOW_ID)
                    {
                        continue;
                    }
                    let f = frames.clone();
                    let s = stop.clone();
                    tokio::spawn(async move {
                        let mut stream = NativeVideoStream::new(video.rtc_track());
                        while stream.next().await.is_some() {
                            if s.load(Ordering::Relaxed) {
                                break;
                            }
                            f.fetch_add(1, Ordering::Relaxed);
                        }
                    });
                }
            });
            out
        }

        // --- in-run positive control ------------------------------------
        // This peer joins BEFORE anything is published, so #357 cannot
        // affect it. If it fails to see the share, the environment or the
        // harness is broken and the late joiner's result below means
        // nothing -- so it is asserted first, separately.
        let early = RoomConnection::connect(&url, &token("petal-357-early", false))
            .await
            .expect("early observer connects");
        let early_frames = watch(
            early
                .take_compositor_events()
                .expect("connect-time receiver present"),
            stop.clone(),
        );

        // --- publisher ---------------------------------------------------
        let publisher = RoomConnection::connect(&url, &token("petal-357-pub", true))
            .await
            .expect("publisher connects");
        publisher.discard_compositor_events();
        let source = NativeVideoSource::new(
            VideoResolution {
                width: W,
                height: H,
            },
            true,
        );
        let track = LocalVideoTrack::create_video_track(
            &format!("petal-window-{WINDOW_ID}"),
            RtcVideoSource::Native(source.clone()),
        );
        publisher
            .room()
            .local_participant()
            .publish_track(
                LocalTrack::Video(track),
                TrackPublishOptions {
                    source: TrackSource::Screenshare,
                    video_codec: VideoCodec::H264,
                    ..Default::default()
                },
            )
            .await
            .expect("publish window share");

        let feed_stop = stop.clone();
        tokio::spawn(async move {
            // Changing content, so the encoder cannot coast and stop
            // producing packets while the late joiner is still connecting.
            let mut tick = tokio::time::interval(Duration::from_millis(33));
            let mut n = 0u32;
            while !feed_stop.load(Ordering::Relaxed) {
                tick.tick().await;
                let mut buf = I420Buffer::new(W, H);
                {
                    let (y, u, v) = buf.data_mut();
                    let band = (n * 7) % H;
                    for row in 0..H as usize {
                        let luma = if row.abs_diff(band as usize) < 40 {
                            235
                        } else {
                            16
                        };
                        let start = row * W as usize;
                        y[start..start + W as usize].fill(luma);
                    }
                    u.fill(128);
                    v.fill(128);
                }
                // S0: decoder-side feed, not camera capture. Source acceptance
                // is not meaningful for this path, so it is discarded explicitly.
                let _ = source.capture_frame(&VideoFrame {
                    rotation: VideoRotation::VideoRotation0,
                    timestamp_us: 0,
                    frame_metadata: None,
                    buffer: &buf,
                });
                n = n.wrapping_add(1);
            }
        });

        let reached = |frames: &Arc<AtomicU64>| frames.load(Ordering::Relaxed) > 0;
        let await_frames = |frames: Arc<AtomicU64>| async move {
            let deadline = tokio::time::Instant::now() + DISCOVERY_BUDGET;
            while tokio::time::Instant::now() < deadline {
                if frames.load(Ordering::Relaxed) > 0 {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            false
        };

        assert!(
            await_frames(early_frames.clone()).await,
            "positive control failed: a peer that joined BEFORE the share -- which #357 \
             cannot affect -- decoded no frames either. The SFU or this harness is broken, \
             so the late-joiner result below would be uninterpretable."
        );

        // The share is now unambiguously established, not racing the join.
        tokio::time::sleep(Duration::from_secs(2)).await;

        // --- the late joiner: the actual regression ----------------------
        let late = RoomConnection::connect(&url, &token("petal-357-late", false))
            .await
            .expect("late joiner connects");
        let late_frames = watch(
            late.take_compositor_events()
                .expect("connect-time receiver present"),
            stop.clone(),
        );

        let late_ok = await_frames(late_frames.clone()).await;

        stop.store(true, Ordering::Relaxed);
        late.room().close().await.ok();
        early.room().close().await.ok();
        publisher.room().close().await.ok();

        assert!(
            late_ok,
            "#357 reproduces: a peer joining after the share started decoded no frames \
             from the already-active window within {DISCOVERY_BUDGET:?}, while the \
             positive control (early joiner, same room, same run) decoded {}. The \
             connect-time event receiver is not reaching the compositor feed.",
            early_frames.load(Ordering::Relaxed)
        );
        assert!(reached(&early_frames));
    }
}
