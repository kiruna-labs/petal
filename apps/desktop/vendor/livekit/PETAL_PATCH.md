# Petal patch: roll back a rejected publisher answer and re-offer (#169)

## Why this exists

`PeerTransport::set_remote_description` propagated any libwebrtc rejection of
an answer and left the transport in `HaveLocalOffer`. Every later
`create_and_send_offer` then saw that state, set `renegotiate = true` and
returned `Ok` without sending, and `renegotiate` was consumed only after a
SUCCESSFUL remote description -- which never came. Reconnect triggers only on
ICE failure or signal close, so with healthy ICE the publisher was wedged for
the rest of the call: every later share or camera publish returned Ok and sent
nothing (Sentry PETAL-DESKTOP-19; the trigger was a pruned-simulcast answer on
a just-stopped sender, "Cannot disable encodings on a stopped sender").

The pre-patch `renegotiate` branch also called `create_and_send_offer` with the
transport's async mutex still held, and that function locks the same mutex --
a self-deadlock the first time the branch ran.

## The fix

`set_remote_description` returns `RemoteDescriptionOutcome`. When libwebrtc
rejects a description while a local offer is outstanding, the offer is rolled
back (`SdpType::Rollback`; Unified Plan keeps locally added transceivers) and
one replacement offer is created and sent through `on_offer`; the caller gets
`RolledBackAndRenegotiating` and `RtcSession` keeps waiting for the
replacement's answer instead of treating the rejection as "answer received".
Recovery is bounded (`MAX_CONSECUTIVE_ROLLBACKS`); past it the error
propagates and the session's reconnect owns it. The lock is released before
every re-offer. `peer_transport` is `pub` so the desktop crate's test suite
drives the real transport against two in-process peer connections
(`transport::negotiation_recovery` tests).

## Updating

Drop this patch once upstream rolls back and re-offers on a rejected answer
(or otherwise never leaves the publisher in `HaveLocalOffer` after a failure).

# Petal patch: transceiver direction for unpublish teardown

## Why this exists

`LocalParticipant::unpublish_track` caught the track's transceiver and called
`StopStandard` on it *before* the unpublish offer/answer had been negotiated.
Marking the sender stopped that early makes simulcast answer processing fail
with `Cannot disable encodings on a stopped sender`, so the remote publication
stayed visible while the old send stream -- with its MF/NVENC encoder session --
survived repeated unpublish/republish cycles.

## The fix

`libwebrtc`'s `RtpTransceiver` now exposes `set_direction`, and `unpublish_track`
removes the track while the sender is still live and then negotiates the
transceiver `Inactive`. An inactive m-line produces the same media teardown --
WebRTC retires the send stream and runs `VideoEncoder::Release()` on its
encoder -- without invalidating the sender before the answer is processed.

## Updating

Drop this patch once the SDK negotiates an inactive sender on unpublish itself.

# Petal patch: H.264 profile preference for native screenshares

Vendored from `livekit` 0.7.49 (crates.io), pinned via `[patch.crates-io]` in
`apps/desktop/src-tauri/Cargo.toml`.

## Why this exists

Petal window shares already publish native `is_screencast=true` video through
VideoToolbox. LiveKit's webrtc fork only enables its low-latency H.264
screenshare path (`EnableLowLatencyRateControl`, speed-over-quality, and the QP
cap) when the negotiated H.264 profile is in the High family.

The upstream Rust SDK hard-coded H.264 sender codec preferences to put
`profile-level-id=42e01f` first for browser compatibility. That is a good
default, but it prevents Mac-to-Mac Petal shares from preferring High while
retaining Constrained Baseline as a fallback.

## The fix

This patch adds a small public option:

- `H264ProfilePreference::ConstrainedBaselineFirst` (default, upstream behavior)
- `H264ProfilePreference::HighFirst`

`TrackPublishOptions` now carries that preference, and sender codec preference
selection uses it to order H.264 capabilities. High-first keeps `42e01f` after
High, so browsers that cannot decode High can still answer with the existing
Constrained Baseline profile.

Petal sets `HighFirst` only for shared-window/screen tracks. Camera tracks and
all default SDK callers keep baseline-first behavior.

## Updating

Drop this vendor patch once LiveKit exposes an upstream profile/codec-preference
API that lets callers prefer H.264 High while retaining Constrained Baseline as
fallback.

# Petal patch: live sender layer parameter read/write

## Why this exists

LiveKit's dynacast implementation already reads and writes
`RtpSender::parameters().encodings` through `LocalVideoTrack`, but the
transceiver and sender accessors were crate-private. Petal's focus policy was
therefore forced to unpublish and republish a window whenever only bitrate or
frame rate changed.

## The fix

This patch adds the public `PublishingLayerParameters` value and exposes
`LocalVideoTrack::publishing_layer_parameters` plus
`set_publishing_layer_parameters`. The setter updates only matching RID
`max_bitrate` and `max_framerate` fields, preserving the existing simulcast
layout and all other RTP parameters. Petal keeps a stable q/h/f screenshare
layout and uses these methods for Full/Reduced quality flips.

## Updating

Drop this patch once LiveKit provides an upstream public live-encoding
parameter API with equivalent per-RID bitrate/frame-rate updates. Do not
rebase it by changing the dynacast implementation: that implementation is the
behavioral precedent and must keep its existing layer-activation semantics.

# Petal patch: sender-parameter and VideoToolbox readback diagnostics

## Why this exists

Petal needs to distinguish sender limits from encoder-backend behavior while
investigating low-latency VideoToolbox settings. The pinned `libwebrtc`
bindings expose sender encoding limits and encoder implementation stats, but
do not expose VideoToolbox GOP, frame-reordering, or rate-control properties.

## The fix

Petal logs the live sender q/h/f parameter readback alongside the existing
encoder implementation/profile stats after publish starts. The log explicitly
records the unavailable backend-specific fields instead of fabricating values.

## Updating

Replace this diagnostic with direct VideoToolbox property readback when the
underlying libwebrtc binding exposes it. Until then, the sender-parameter log
is not evidence that `RealTime`, `AllowFrameReordering`, low-latency rate
control, or GOP/IDR intervals were applied.

# Documented gap: force-keyframe/PLI trigger wiring

The pinned `libwebrtc 0.3.38` and `webrtc-sys 0.3.35` surfaces were inspected
for sender/receiver keyframe, PLI, and FIR requests. They expose PLI counters
in stats but no operation that emits a request, and the vendored LiveKit API
has no lower-level escape hatch. Petal therefore does not pretend that an
`active` toggle or a sender-parameter no-op is an on-demand IDR request.

When the underlying binding gains a real request operation, add one small
public `LocalVideoTrack` method and wire it from the static-pacer resume,
`screensDidWake`, `RoomEvent::Reconnected`, and late-joiner subscription
call-sites. Validate the receiver's first-keyframe gap with the existing
native compositor stream diagnostics before removing this gap entry.

# Petal patch: remote-video transceiver accessor

## Why this exists

Petal's subscriber needs the receiver associated with a subscribed remote video
track to configure its playout delay. The SDK retains that transceiver when the
track is created, but exposed its accessor only inside the crate.

## The fix

This patch makes `RemoteVideoTrack::transceiver` public. It is purely additive
and returns the same optional cloned transceiver the SDK already stores.

## Updating

Drop this patch once the SDK exposes an equivalent public remote-video
transceiver accessor.

# Petal patch: safe remote subscription settings

## Why this exists

The upstream dimension callback sends `UpdateTrackSettings` with protobuf
defaults. `quality = 0` means Low, so a receiver's repeated geometry heartbeat
could repeatedly request Low after Petal's explicit High request. It also wrote
the receiver's requested dimensions into the remote publication's `TrackInfo`,
where callers use them as the publisher's canonical encode resolution.

## The fix

The dimension sender now suppresses an unchanged hint immediately before it
schedules its request, logs each request's actual dimensions, quality, and
disabled state, and explicitly sends `High`. The enabled-state settings path
also explicitly sends `High`; the dedicated quality path already sets its
quality. Receiver hints no longer mutate the publication `TrackInfo`.

## Updating

Drop this patch once upstream makes dimensions and quality one atomic,
non-defaulted subscription-setting operation while keeping publisher metadata
separate from receiver hints.

# Petal patch: dimension/enabled-state settings honor the last requested quality (#907)

## Why this exists

The "safe remote subscription settings" patch above made the dimension and
enabled-state `UpdateTrackSettings` senders explicitly send `High` (instead of
a protobuf-default `Low`) so a repeated geometry heartbeat could never
accidentally downgrade a subscription. That fixed one bug but created
another: #907 added a receiver-side starvation guard that deliberately
downgrades a subscription to `Low` when its requested (HIGH) simulcast layer
is starved or unreadable (QP >30). Because the dimension and enabled-state
paths hard-coded `High` unconditionally, ANY later dimension change (e.g. a
viewer resizing the remote window) or enabled-state flip (e.g. hide/show)
silently re-requested `High` and undid the downgrade -- the receiver's local
`starved` bookkeeping would say "downgraded to Low" while the SFU was
actually serving HIGH again, permanently desynced until a republish/reconnect
reset everything.

## The fix

`RemoteTrackPublication` now stores the quality last explicitly requested via
`set_video_quality` (`RemoteInner::desired_video_quality`, defaulting to
`High` so any publication that never calls `set_video_quality` keeps the
prior always-High behavior). `set_video_quality` writes it BEFORE invoking
its callback. The dimension-changed and enabled-status-changed callbacks in
`RemoteParticipant::add_publication` (`remote_participant.rs`) now read
`publication.desired_video_quality()` at send time instead of hard-coding
`proto::VideoQuality::High`, so every `UpdateTrackSettings` request this
publication sends agrees on one desired quality regardless of which trigger
(quality change, dimension change, enabled-state change) fired it.

## Updating

Drop this patch once upstream sends dimensions, enabled-state, and quality as
one atomic subscription-setting operation with an application-supplied
desired quality (superseding the "safe remote subscription settings" patch's
premise too, at that point).

## Patch: release the send-stream encoder on unpublish (Windows MF/NVENC)

Vendored from `livekit` 0.7.49; part of Petal's Windows hardware-acceleration
work (root-cause fix for the resize/republish freeze).

**Problem:** `unpublish_track` only called `rtc_engine.remove_track(sender)`
(which maps to webrtc `RemoveTrackOrError` = `RtpSenderBase::SetTrack(null)`).
The old `VideoSendStream` — and its video encoder, an async NVENC-backed MF
H.264 MFT holding a GPU encoder session — stayed alive until the PC closed.
Repeated unpublish/republish (or sequential shares) therefore accumulated GPU
sessions until MFT creation failed (GeForce 12-session cap) -> OpenH264
fallback -> 0 RTP -> receiver freeze.

**Fix:** `unpublish_track` calls `remove_track` while the sender is still live,
then sets the transceiver direction to `Inactive`, so the unpublish offer/answer
negotiates the m-line teardown without invalidating the sender first. (Stopping
the transceiver up front makes WebRTC reject simulcast answer processing with
`Cannot disable encodings on a stopped sender`, which left the remote
publication visible and kept the old send stream alive.) WebRTC then retires the
old VideoSendStream as part of applying the inactive m-line, running
`VideoEncoder::Release()` on the encoder. `remove_track` errors
(engine-closed/timing race) are logged and ignored, matching `rtc_engine`'s own
TODO.

**Updating:** keep this patch while the vendored livekit tears the send stream
down only through an explicitly negotiated inactive/unpublished transceiver;
drop it once upstream does that on its own.

# Petal patch 2: `PlatformAudio::reassert_playout` (#787)

`set_adm_playout_enabled` early-returns when the value is unchanged, so once
`AdmProxy::SwitchPlayoutModeIfNeeded` fails its platform `InitPlayout`/
`StartPlayout` pair, no Rust-side call could ever reach that code again — a
meeting that joined into the failure stayed silent forever, including across
the app's own rejoin repair. `reassert_playout()` toggles the enable off/on,
which re-drives the full switch (and with the webrtc-sys #787 patch, that
switch now checks, retries, and logs its return codes). Used by
`session::room`'s no-op-rejoin path so a user rejoin is a real recovery
action.

# Petal patch: reconnect-attempt logs are warn, not error

## Why this exists

`sentry-log` maps `log::error!` to a Sentry *issue*. LiveKit logs
`restarting connection... attempt: N` and `resuming connection... attempt: N`
at error on every reconnect try, plus 10s "taking too much time" monitors
that dump SDP. Those opened a Sentry backlog of lifecycle noise and drowned
real failures (`failed to handle signal`, `pc state failed`).

## The fix

Those attempt/slow-path lines are `log::warn!`. Actual failures stay
`log::error!`: `restarting/resuming connection failed`, `failed to handle
signal`, `pc state failed`.

## Updating

Keep while Petal uses `sentry-log`'s Error→event default. Drop if upstream
LiveKit logs reconnect attempts at warn/info.


## #883: Room self-cycle -- every Room connect/close leaked ~320KB forever

`room/mod.rs` registered `e2ee_manager.on_state_changed` with a closure
capturing a STRONG `Arc<RoomSession>`; `RoomSession` owns `e2ee_manager`,
which stores that closure -- a self-cycle, so no `RoomSession` (nor its
`RtcEngine`/`EngineInner`, `RtcSession`, EngineEvent/SessionEvent unbounded
channels, or either `PeerConnection`) was EVER dropped. Measured: ~320KB of
still-reachable memory per Room connect/close, linear to 1000 cycles
(+31MB/100), ~90KB more per track republish; at #841-storm rates ~1GB/hour
into the receiving client, feeding the #878 memory-pressure session deaths.
Diagnosed with temporary Drop instrumentation: `RoomSession strong=2` at
`Room` drop, and zero `RoomSession`/`SessionInner`/`EngineInner` drops
across cycles; with the fix, all three drop once per cycle and
`RoomSession strong=1` at Room drop.

Fix (two halves): the closure now captures `Arc::downgrade` and upgrades
per event (mirroring `set_session`'s existing Weak pattern three lines
above), and `E2eeManager::cleanup()` additionally clears the stored
handler. Known residual (documented in petal#883): with zero Rooms alive,
the Weak `LK_RUNTIME` singleton dies, so each later connect builds a fresh
`RtcRuntime` whose webrtc `Thread::Start` heap state is partially retained
(~123KB/room-cycle) -- an order of magnitude smaller, and per-reconnect
rather than per-republish in production.

Upstream: report both to livekit/rust-sdks (same FFI core as
livekit/python-sdks#449's report).

# Petal patch: native screen-share quality policy

The native sender needs the two WebRTC controls the web sender already uses on a
screen share: `RtcVideoTrack::set_content_hint(ContentHint::Detailed)` (this is
text and UI, so detail beats smoothness) and
`RtpSender::set_degradation_preference(DegradationPreference::MaintainResolution)`
(when a sender is constrained, drop frame rate before resolution -- a blurry
window is worse than a stuttering one). LiveKit applies both only when creating a
native `Screenshare` sender; cameras and audio retain their existing behavior.

Revert: `git checkout -- src/rtc_engine/rtc_session.rs`, or stop publishing with
`TrackSource::Screenshare`. Updating: remove this patch when the upstream Rust SDK
exposes equivalent screen-share publishing options.

# Petal patch: `TrackPublishOptions::min_bitrate`

## Why this exists

The floor has to reach the encodings `into_rtp_encodings` builds, but
`VideoEncoding` is constructed as a field-exhaustive literal at several sites,
and `PublishingLayerParameters` is documented as live-tunable for only two
fields. Adding the field to either would have forced unrelated edits.

## The fix

Put `min_bitrate: Option<u64>` on `TrackPublishOptions` (which every caller
already builds with `..Default::default()`), rename the existing
`compute_video_encodings` body to `compute_video_encodings_inner`, and apply the
floor in a thin wrapper to the top encoding (the one with the largest
`max_bitrate`). `None` leaves the computed encodings untouched.
`LocalVideoTrack::clear_publishing_min_bitrate` releases it again, which is the
only way back to an unconstrained allocator once a floor has been applied.
`LocalVideoTrack::set_publishing_bitrate_bounds` updates the single/top
encoding's `max_bitrate` and optional `min_bitrate` (clamped to `max_bitrate`)
atomically in one `sender.set_parameters` call, returning `Ok(false)` when
nothing changed, so live camera ceiling + floor transitions avoid intermediate
`min_bitrate > max_bitrate` rejections and double reconfiguration.

## Updating

Revert with `git checkout -- src/room/options.rs
src/room/track/local_video_track.rs`, or stop setting
`TrackPublishOptions::min_bitrate`, which alone restores prior behaviour. Drop
once upstream exposes an allocation floor on the publish path.

# Petal patch: caller-chosen degradation preference for non-screen video (#456)

## Why this exists

The SDK sets a degradation preference only for `TrackSource::Screenshare`
(MAINTAIN_RESOLUTION, see the screen-share sender controls above). Every other
video sender gets libwebrtc's default, which for a non-screencast source is
MAINTAIN_FRAMERATE: the initial frame dropper and the quality scaler resize the
stream. On macOS each resize re-creates the VideoToolbox H.264 encoder (a new
compression session and a keyframe), and a realtime-video camera re-created it
continuously; receivers saw repeated freezes (#456).

## The fix

`TrackPublishOptions::degradation_preference` (default `None`, i.e. upstream
behaviour). `RtcSession::create_sender` applies it to the new sender for
any non-Screenshare video track before the first frame is encoded.

## Updating

Drop this patch once upstream exposes a per-publication degradation preference.

# Petal patch: RPC server-version gate (#372)

## Why this exists

`RpcTransport::server_version` for `Room` had its test inverted
(`info.version.is_empty().then(|| info.version)`): a real version read as
`None`, so the `>= 1.8.0` gate in `perform_rpc` never ran, and an empty one
read as `Some("")`, which `Version::parse("").unwrap()` turned into a panic.
Petal does not call `perform_rpc` today, so this was latent.

## The fix

`reported_server_version` returns the version only when it is non-empty, and
`perform_rpc` treats an unparseable version as unknown instead of unwrapping.
Tests in `room/rpc/tests.rs`: the helper both ways, an old server rejected
with `UnsupportedServer`, and an empty or garbage version not panicking.
The vendored crate is not a workspace member, so run them from
`apps/desktop/vendor/livekit` with the app's lockfile and patches:

    cp ../../src-tauri/Cargo.lock . && cargo test --lib \
      --config 'patch.crates-io.webrtc-sys.path="<abs>/vendor/webrtc-sys"' \
      --config 'patch.crates-io.libwebrtc.path="<abs>/vendor/libwebrtc"' rpc:: \
      && rm Cargo.lock

## Updating

Drop this patch once upstream's `server_version` returns the version when it
is present and `perform_rpc` no longer unwraps the parse.

# Petal patch: `Room::server_info()` (#372)

## Why this exists

Remote-control latency telemetry needs to know which LiveKit edge a
participant is on (`lk_region`) and whether controller and host share a node
(`same_edge`). The engine already keeps the `JoinResponse`, whose
`server_info` carries `region` and `node_id`, but `Room` exposed none of it.

## The fix

`Room::server_info() -> Option<ServerInfoSummary { region, node_id }>` (only
what Petal reads), read live from the current signal session's
`JoinResponse`, so a full reconnect (new session) is reflected on the next
call and a resume keeps its node. Purely additive. Petal reads it on connect
and on `RoomEvent::Reconnected` (`sfu_edge.rs`) and never sends the raw
`node_id`: peers exchange only a salted hash. Test:
`room/rpc/tests.rs::server_info_summary_maps_join_response_server_info`, run
the same way as the RPC tests above plus
`--config 'patch.crates-io.webrtc-sys-build.path="<abs>/vendor/webrtc-sys-build"'`
(without it the standalone build fetches a newer prebuilt libwebrtc whose
headers do not compile against the vendored `webrtc-sys`).

## Updating

Drop this patch once upstream exposes the server info (region and node id)
on `Room`.
