import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

// #275: on Windows every camera publication takes a startup allocation floor
// (`camera_publish_options` -> `startup_allocation_floor`). The reconnect
// republish builds a NEW sender with a new floor, so it must arm its own
// `release_startup_min_bitrate`; the initial publish's task may already have
// exited (it holds at most STARTUP_MIN_BITRATE_MAX_HOLD), leaving the new
// floor pinned for the rest of the call.

const publisher = readFileSync(
  new URL('../src-tauri/src/transport/publisher.rs', import.meta.url),
  'utf8'
);

function methodBody(signature: string): string {
  const start = publisher.indexOf(signature);
  assert.notEqual(start, -1, `could not locate ${signature}`);
  const end = publisher.indexOf('\n    }\n', start);
  assert.notEqual(end, -1, `could not locate the end of ${signature}`);
  return publisher.slice(start, end);
}

test('#275: the camera reconnect republish releases the floor it publishes with', () => {
  const body = methodBody('pub(crate) async fn republish_camera_after_reconnect(');
  const optsAt = body.indexOf('camera_publish_options(');
  const floorAt = body.indexOf('.min_bitrate');
  const publishAt = body.indexOf('.publish_track(');
  const releaseAt = body.indexOf('release_startup_min_bitrate(');
  assert.ok(optsAt !== -1 && floorAt > optsAt, 'the floor must be read from the publish options');
  assert.ok(publishAt > floorAt, 'the floor must be captured before publish_track consumes the options');
  assert.ok(releaseAt > publishAt, 'the release must be armed after a successful republish');
  assert.match(body, /self\.background_cancel\.clone\(\)/);
});

test('#323: camera reconnect republish reconciles share-live coexistence bounds', () => {
  const body = methodBody('pub(crate) async fn republish_camera_after_reconnect(');
  const applyAt = body.indexOf('camera_share_coexistence');
  const publishAt = body.indexOf('.publish_track(');
  const reconcileAt = body.indexOf('reconcile_camera_after_publish(');
  assert.ok(
    applyAt !== -1 && applyAt < publishAt,
    'share-live bounds must be applied to publish options before publish_track'
  );
  assert.ok(
    reconcileAt > publishAt,
    'share-live coexistence bounds must be reconciled after publish_track in case shares toggled mid-await'
  );
});

test('#323: share-live bounds FFI never runs on the room event fanout or in Drop', () => {
  // `set_publishing_bitrate_bounds` is a synchronous libwebrtc call made
  // under `apply_lock`; on the fanout loop it would hold back RoomEvent
  // delivery, and in Drop it would block whichever thread drops the track.
  const fanoutStart = publisher.indexOf('async fn fanout_connect_events(');
  assert.notEqual(fanoutStart, -1, 'fanout_connect_events must exist');
  const fanout = publisher.slice(fanoutStart, publisher.indexOf('\n}\n', fanoutStart));
  const offloadAt = fanout.indexOf('offload_camera_bounds_ffi(move ||');
  const republishAt = fanout.indexOf('.on_local_video_track_republished(');
  assert.ok(offloadAt !== -1, 'the fanout must offload the republish handler');
  assert.ok(republishAt > offloadAt, 'the republish handler must run inside the offloaded closure');

  const coexistence = publisher.slice(
    publisher.indexOf('impl CameraShareCoexistence {'),
    publisher.indexOf('fn log_camera_share_live_engaged(')
  );
  for (const transition of [
    'fn on_window_share_started(',
    'fn on_window_share_stopped(',
    'fn register_camera(',
    'fn reconcile_camera_after_publish(',
  ]) {
    const start = coexistence.indexOf(transition);
    assert.notEqual(start, -1, `${transition} must exist`);
    const body = coexistence.slice(start, coexistence.indexOf('\n    }\n', start));
    assert.doesNotMatch(
      body,
      /self\.apply_current_camera_bounds\(/,
      `${transition} must schedule the apply off-thread, not call it inline`
    );
  }
});

test('#225/#275: an SDK republish with no share live keeps the camera startup floor', () => {
  const start = publisher.indexOf('fn camera_republish_action(');
  assert.notEqual(start, -1, 'camera_republish_action must exist');
  const body = publisher.slice(start, publisher.indexOf('\n}\n', start));
  assert.match(body, /active_window_shares > 0 \|\| published_with_share_live/);
  assert.match(body, /CameraRepublishAction::RestartStartupFloorRelease\(floor_bps\)/);
});
