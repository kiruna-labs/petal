# PostHog event allowlist

Closed list of product events. Sentry stays the crash tool (`log::error!` →
issue). These events are how we answer “are users having a bad time?”
without opening an issue per stall sample.

Implemented in `apps/desktop/src-tauri/src/analytics.rs` (native) and
`web-harness/src/analytics.ts` (browser). Local and CI builds are keyless
and no-op; a desktop release bakes `PETAL_POSTHOG_KEY`, and a production
web-harness build bakes `VITE_PETAL_POSTHOG_KEY` (never commit the token).
The ingest host can be overridden the same way (`PETAL_POSTHOG_HOST` /
`VITE_PETAL_POSTHOG_HOST`); `scripts/publish-blob.mjs` checks the baked
key per slice before publishing.
Do not add events from the backend. Do not add `posthog-js`.

**Consent (#377):** every client honors the "Share anonymous usage and
performance statistics" switch (default on, opt-out). Producers check the one
consent function before doing work: `analytics::usage_stats_enabled()` in
Rust and `usageStatsEnabled()` from `shared/logic/usageStats.ts` on the web.
Native events captured before the frontend syncs the stored choice wait in
the bounded queue and are sent or discarded once it is known.

Dedicated project: **Petal** (id `317298`) in org Kiruna Labs, US cloud —
[project home](https://us.posthog.com/project/317298/home). Project token
lives in PostHog project settings, never in git.

Locked project settings (2026-08-17): session replay off, autocapture opt
out, JS exception autocapture off, heatmaps/surveys off, IPs anonymized,
timezone `America/Los_Angeles`, authorized URLs `petal.live` /
`app.petal.live` / `meet.petal.live`. Same PII posture as Sentry:
allowlist-first, no meeting content.

## Tooling

- **MCP (authenticated):** `posthog` in `~/.cursor/mcp.json` →
  `https://mcp.posthog.com/mcp`. Before any Petal query, `switch-project`
  to `317298` (the server defaults to whichever project last used OAuth).
- **CLI (installed, login still needed):** `posthog-cli` 0.11.3. One-time
  `posthog-cli login` (opens [CLI authorize](https://us.posthog.com/cli/authorize)),
  then `POSTHOG_CLI_PROJECT_ID=317298`. Personal API keys stay out of the
  repo.

## Properties allowed on every event

`build_version`, `os`, `os_version`, `arch`, `client` (`native` \| `web`)

Plus only the extra columns named on the event below. Duration values are
buckets (`0_10s`, `10_30s`, `30_120s`, `120s_plus`), never raw milliseconds.

**Exception (#370): `remote_control_latency_summary`'s latency percentiles
are integer milliseconds.** The bucket rule exists for user-behaviour
durations (how long a meeting or a stall lasted), where a raw value could
help fingerprint a user. These are aggregate performance measurements of
Petal itself (p50/p95/max over a 60 s window of remote control), carry no
identity, and are useless as buckets. The exception covers only the
`<stage>_p50/_p95/_max/_n` columns and the integer counters (#371/#375) on
that one event.

`dropped_since_last` (integer, native only, added #908): present only when
greater than 0. `analytics.rs`'s `try_send` onto the bounded `QUEUE_CAP`
channel previously discarded an overflow with no counter and no trace; the
accumulated count is now embedded on the next event that actually reaches
the queue, so loss is visible in PostHog itself instead of only in a local
counter nobody looks at. The count is restored to the running total (for a
later event to carry instead) if EITHER the carrying event fails to enqueue
(`try_send` onto a still-full channel) OR it enqueues but then fails HTTP
delivery after retries are exhausted (the worker reads the value back out
of the body it just failed to send) — so it is not lost by either of those
paths, though it can lag by more than one event under sustained overflow.

It IS still lost if the process exits before a carrying event's count is
ever reported — a crash, a force-quit, or an OS-level quit (Cmd-Q, Dock →
Quit) that bypasses `quit_app`'s `analytics::flush()` (only the in-app Quit
menu item currently routes through that command; wiring the OS-level quit
paths is tracked separately, not part of #908). Do not read this property
as a complete loss-free guarantee — it closes the two most likely loss
paths (queue overflow and HTTP failure), not every path.

## Properties never allowed

Room name/slug, participant identity, window title, track sid, IP, DSN,
tokens, file paths, SDP, PCM, pixels, device names/ids/serials, display
ids, key codes/glyphs, clipboard contents, pointer coordinates, wheel
deltas.

## The events

| Event | Extra properties | Fires when |
|---|---|---|
| `meeting_joined` | `lk_region` (token, #372): the SFU edge's region, `unknown` for a self-hosted SFU; omitted when the room reported no server info | Room connect succeeded |
| `meeting_left` | `duration_bucket`, `reconnect_count_bucket` | Leave or disconnect |
| `join_failed` | `reason`: `network` \| `no_backend` \| `token` \| `timeout` | Join did not connect. `no_backend` is native-only (a build with no baked `PETAL_BACKEND_URL`); the web classifier only yields `timeout` \| `token` \| `network`. |
| `share_started` | `source`: `window` \| `display` \| `picker` | A share published |
| `share_stopped` | `reason`: `user` \| `window_gone` \| `capture_failed` | A share ended |
| `remote_audio_silent` | `duration_bucket` | Remote-track watchdog `EnteredAlarm` (#787 class) |
| `remote_video_stalled` | `source`: `stats` \| `gallery` \| `native`; native also sends `sharer_kind`: `native` \| `web` \| `unknown` | Video stall watchdog, after debounce, not per flap. No `duration_bucket`: the emit site has no real duration, and a hardcoded `0_10s` was a fabricated dimension. |
| `capture_restarted` | `outcome`: `recovered` \| `failed` | In-place capture restart finished. Native only today (ScreenCaptureKit). Web has no in-place restart; the function exists for lockstep and has no production call site. |
| `reconnect` | `outcome`: `recovered` \| `failed` | LiveKit reconnect finished (not each attempt) |
| `permission_denied` | `kind`: `screen` \| `mic` \| `camera` | User denied or lost a capture/mic/camera grant. Web screen-picker dismiss (`getDisplayMedia` `NotAllowedError`) is not this event. |
| `remote_control_input` | `kind`: `click` \| `type` \| `paste` \| `scroll`; native host also sends `route` and, for an AX text click, `focus_moved` (see below) | Host applied a coalesced remote-control input (see below). Web cannot inject OS input; the coalescer is tested but the host emulator must not emit. |
| `device_changed` | `kind`: `display` \| `camera` \| `mic`, `change`: `switched` \| `failed` \| `reconfigured` \| `sleep` \| `wake` | Display / webcam / mic actually changed (see below) |
| `remote_control_latency_summary` | see [below](#remote_control_latency_summary) | One per 60 s of active remote control that produced samples, plus a final partial on stop when any stage has at least 5 samples. Empty intervals never emit. Capped at 120 per control session. Never per input. Native host and native controller (#371); web controller (#375). |
| `annotation_toggled` | `state`: `on` \| `off` | #872. `draw_active` is the ONLY thing that makes the sharer overlay capture the cursor. Nothing recorded it, so a report of "I cannot click on buttons in my apps" was undiagnosable from telemetry. Emitted on a real state change only. No strokes, coordinates, or window titles. Native only today: the web client's `EVENT_NAMES` has thirteen of the others and does not emit this one. |

| `video_encoder_recovery` | `track_kind`: `camera`; `outcome`: `recreated` \| `recovered` \| `recreate_failed` \| `gave_up`; `failure_class`: `parameter` \| `invalid_session` \| `malfunction_12911` \| `encoder_malfunction` \| `not_available_now` \| `other`; `failure_count_bucket`: `0` \| `1_99` \| `100_999` \| `1000_plus`; `attempt_bucket`: `0` \| `1` \| `2` \| `3_plus` | #411. The camera's VideoToolbox H.264 encoder stopped producing frames while libwebrtc logged encode failures, and the publisher re-created it (republished the track), saw it recover, could not republish, or gave up after the flap budget. One event per transition, never per sample. `failure_class` is the dominant VideoToolbox status class of the failing streak; counts are buckets. Native macOS only. |

No new event without an explicit add to this table.

### `remote_control_latency_summary`

Native: `rc_latency_telemetry.rs`. The host is fed by the replay stages
(`replay_inject_ms`, `replay_complete_ms`), `window_codec`, and the
head-of-line stall detector in `rc_input_timing.rs` (`input_excess_delay_ms`,
`input_stall_count`), and the offset-corrected one-way input leg
(`input_leg_ms`, `input_leg_lossy_ms`, `offset_err_ms`); the controller by
`input_rtt_ms` (#371) and, for the window it controls, the receive path
in `rc_receiver_timing.rs` (#374): `capture_to_receive_ms`, `decode_ms`, the
stats-delta stages and counters, `sub_rtt_ms` and the estimated
`receive_to_present_ms`. Web (#375): `shared/logic/rcLatencyAggregator.ts`,
fed by the web controller's receive path for the controlled window only
(`web-harness/src/rcReceiverTiming.ts`): the stats-delta stages and counters,
`sub_rtt_ms` / `pub_rtt_ms`, `receive_to_present_ms`, and the probe-offset
`capture_to_receive_ms` / `capture_to_present_ms`; both controllers record
press-to-photon `photon_ms` / `photon_timeout` (#376, `rc_photon.rs` and
`shared/logic/photonCorrelator.ts`) on their own clock, with `content_change`
from the host's `inputFrame`; the event's common
`client` property says which client sent it. Both native roles get the edge dimensions from
`sfu_edge.rs` (`lk_region`, `same_edge`, `self_hosted_sfu`,
`ice_candidate_type`, `ice_protocol`, #372); the web controller gets
`lk_region`, `same_edge` and `self_hosted_sfu` (`edgeDimensions` in
`shared/logic/lkNodeHash.ts`), no ICE yet. The schema is
pinned by `contracts/petal-contracts.json` -> `remoteControlLatencySummary`;
tracking issue #369 says which phase feeds which stage. The same fields go
to `petal.log` as one `remote-control-latency-summary:` line per interval.

Dashboard (#379): the "Remote-control latency" insights are checked in as
HogQL in `docs/telemetry/remote-control-latency-dashboard.sql`;
`scripts/posthog-sync-latency-dashboard.mjs` prints the dry-run plan for
project 317298. How to read it: `docs/VALIDATION.md`, "Remote-control latency
dashboard".

| Property | Type | Meaning |
|---|---|---|
| `role` | `host` \| `controller` | Which side measured it |
| `rc_session_id` | 32 hex chars | Random per control session, minted locally. Never derived from room, identity, grant token or `controlSessionId`. |
| `interval_s` | integer | Seconds this summary covers (60, or less for the final partial) |
| `final` | boolean | The partial emitted when control ended |
| `<stage>_p50`, `<stage>_p95`, `<stage>_max`, `<stage>_n` | integer ms / count | Per stage: `input_leg_ms`, `input_leg_lossy_ms`, `input_rtt_ms`, `input_excess_delay_ms`, `replay_inject_ms`, `replay_complete_ms`, `inject_to_capture_ms`, `capture_interval_ms`, `capture_to_encoded_ms`, `encoded_to_packetized_ms`, `pub_rtt_ms`, `sub_rtt_ms`, `video_net_ms`, `capture_to_receive_ms`, `jb_delay_ms`, `jb_target_ms`, `decode_ms`, `processing_ms`, `receive_to_present_ms`, `capture_to_present_ms`, `photon_ms`. A stage with no samples is omitted, never sent as 0. |
| `input_stall_count` | integer | Sum over the interval (#371): ordered controller inputs that arrived more than 50 ms later than their send spacing while the controller was actively sending. Omitted when 0; an interval with only a non-zero counter still emits. |
| `frames_dropped`, `freeze_count`, `nack_count`, `pli_count` | integer | Sum over the interval (#375, native #374): the controlled window's inbound-rtp counter deltas. Omitted when 0; a counter that went backwards (resubscribe) contributes nothing. |
| `freeze_duration_ms` | integer ms | Sum over the interval (#374): Δ`totalFreezesDuration` of the controlled window, rounded. Omitted when 0. |
| `photon_timeout` | integer | Sum over the interval (#376, controller): inputs the host announced with `inputFrame` whose frame was not presented within 1 s. They are never scored as a `photon_ms` sample. Omitted when 0. |
| `offset_err_ms` | integer ms | Max over the interval (#371): the clock-offset error bound (half the best probe round trip) of the offset-corrected samples (`input_leg_ms` / `input_leg_lossy_ms` on the host, `capture_to_receive_ms` / `capture_to_present_ms` on the web controller, `capture_to_receive_ms` on the native controller, #374). Sent whenever such a sample was recorded, 0 included; never emits an interval on its own. |
| `packets_lost_pct_x100` | integer | Max over the interval (#375, native #374): the worst 1 s packet loss on the controlled window, in hundredths of a percent. Never emits an interval on its own. |
| `lk_region` | token | SFU edge region (coarse, not the user's location); `unknown` for a self-hosted SFU; removed from the session if a reconnect's server sends no info (#372) |
| `same_edge`, `self_hosted_sfu` | `true` \| `false` \| `unknown` | `same_edge` compares the two sides' salted node hashes (`lkNodeHash`, never the node id); `self_hosted_sfu` is `false` only for a `*.livekit.cloud` URL (#372) |
| `ice_candidate_type` | `host` \| `srflx` \| `prflx` \| `relay` \| `unknown` | Local candidate of the selected pair, worst of the publisher and subscriber PCs, resampled every 10 s and right after a reconnect; `unknown` while no pair is selected or a reconnect awaits its first sample (#372) |
| `ice_protocol` | `udp` \| `tcp` \| `unknown` | Same pair; a relay reports its client-to-TURN protocol (TLS counts as `tcp`) (#372) |
| `window_codec` | `h264` \| `h265` \| `vp8` \| `vp9` \| `av1` \| `unknown` | |
| `content_change` | `detected` \| `unknown` | |
| `jb_min_ms` | `0` \| `1_19` \| `20_49` \| `50_99` \| `100_199` \| `200_plus` | Bucket of the latest 1 s average of the controlled window's `jitterBufferMinimumDelay` (#374/#375). A bucket, never raw ms. |
| `frame_metadata` | `available` \| `unavailable` | Whether the host's capture stamp could be joined to presented frames (#375). `unavailable` without the worker or an encoded-transform API, or until the first frame joins. Native (#374): `available` once a timing event carried the capture stamp. |
| `present_timing` | `estimated` | Native controller only (#374): `receive_to_present_ms` is the compositor hand-off plus one display refresh, not a measured present. |

Dimensions appear only once a producer sets them. Histograms are fixed
log-spaced buckets (about 5%) over 0-5000 ms; percentiles are nearest-rank.
Every send passes the single consent check (#377's usage-stats opt-out):
`usage_stats_enabled()` in `analytics.rs`, `usageStatsEnabled()` in the web
`analytics.ts`.
Sentry gets one closed-tag diagnostic, `remote-control-latency-degraded`
(native only, #376), when an interval has `photon_ms_p95 > 400` or
`input_stall_count >= 5`. Do not map
`log::error!` onto these; emit from the same call sites that today `warn!`
the watchdog, once per transition, with the buckets above.

### `remote_control_input`

Emit on the **host** when input is applied or submitted, not on the
controller send path (avoids double-count). Never pointer-`move`, never
separate `down`/`up`, never key names.

| `kind` | Coalesce | Maps from |
|---|---|---|
| `click` | Once per discrete click (`pointer` `click`, or a completed down+up). Not every mouse-down. | `petal.remote-control` `pointer` |
| `type` | Once per typing burst (idle ≥1s). A held-key repeat is still one burst. | `key` `down` packets the host actually delivered (#404). Never a release, a host-synthesized release, an unmapped key or a cancelled injection. |
| `paste` | Once per paste. | `text` paste packets (#375) |
| `scroll` | Once per wheel burst (idle ≥500ms). Not per wheel tick. | `wheel` packets |

Route dimensions (native host only, #404 follow-up). They describe the input
that emitted the event: the click itself, or the first input of a `type` /
`scroll` burst. A route the injection did not report is omitted, never
guessed.

| Property | Values | Meaning |
|---|---|---|
| `route` | `ax_pressable` \| `ax_text` \| `ax_scroll` \| `ax_shortcut` \| `session_tap` \| `skylight` \| `pid_post` \| `send_input` \| `post_message` \| `uia` | Which host injection route delivered it. macOS: AX press / show-menu, AX caret or selection, AX scroll, AX-serviced Cmd+A/C/V, the HID session tap, `SLEventPostToPid`, `CGEventPostToPid`. Windows: `SendInput`, a message posted to the target window, UI Automation invoke. |
| `focus_moved` | `yes` \| `no` | Only on an `ax_pressable` / `ax_text` click on a text element: whether the host also moved the app's keyboard focus onto it (#404). Absent when focus was not attempted. |

Route names only: never an element role, title, key, text or coordinate.
`petal.log`'s sampled `remote-control-latency: host replay complete` line
carries the same `route=` / `focus_moved=` for every input it samples.

### `device_changed`

Once per real transition, in a meeting. Never device names. Display
reconfiguration is already bursty (`CGDisplayRegisterReconfigurationCallback`)
— coalesce like the network-change 1s debounce.

| `kind` | `change` | Call site today |
|---|---|---|
| `display` | `reconfigured` | Display hot-plug / resolution (`resilience` display monitor) |
| `display` | `sleep` / `wake` | `screensDidSleep` / `screensDidWake` |
| `camera` | `switched` | `set_camera_device` applied a different webcam |
| `camera` | `failed` | Selected / default webcam could not start |
| `mic` | `switched` | `MicDeviceChanged` (hot-plug or picker) |
| `mic` | `failed` | `MicDeviceFailed` |

Join-path hard fails (mic/speaker never came up) stay Sentry `error!` —
those are “this code path broke,” not a rate. Panic and ObjC exceptions
stay Sentry. The two structured diagnostic classes
(`capture-layout-invalid`, `camera-health`) stay the rate-limited Sentry
diagnostics they already are.
