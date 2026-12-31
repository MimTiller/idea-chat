//! The web implementation: WebCodecs, the camera crate, and `<video>`.
//!
//! **The codec is the browser's**, through WebCodecs: hardware where there is
//! some, and nothing in the SDK wraps a video encoder yet. Audio stays on
//! `rusty-opus` in the page; there is no pure-Rust video encoder that keeps
//! up in wasm. The calls go through `web_glue::import!`, the framework's own
//! JS boundary, the way the `camera` crate's web backend does.
//!
//! **Frames are cut to fit datagrams** and put back by `call_proto::video`,
//! which also decides what may be decoded. A frame missing a piece is gone,
//! and so is everything after it until a keyframe: the receiver asks for one
//! over the control channel (`key #N`, which the relay forwards to everyone
//! as `#me: key #N`), and the sender named makes one.
//!
//! **Display is the SDK's `Video`**, which on the web plays a stream that
//! carries a browser `MediaStream`. The camera's own is used for the local
//! preview; for the far end, decoded frames are drawn onto a canvas and its
//! `captureStream()` is that stream.
//!
//! The capture clock ticks in a worker, and frames come straight from the
//! track where the browser can (`MediaStreamTrackProcessor`): a hidden page's
//! own timers are slowed to one a second and then one a minute, and its
//! detached `<video>` stops, so someone who shared a window and then covered
//! this one froze for everybody.
//!
//! # Codecs
//!
//! A camera is VP8. A screen share is the best codec everyone in the room can
//! show and this browser can encode: each says what it decodes
//! ([`Announce::Decodes`]), hardware is asked for first, and VP8 is what is
//! left when somebody never says or nothing else works.
//!
//! # Keeping up
//!
//! A codec cannot go below a certain size for a given picture, however low
//! the bitrate asked for. When it runs over, or the encoder falls behind, a
//! share made for smoothness ([`Video::set_screen_smooth`]) goes a size down
//! and one made for quality drops frames; both come back when there is room.
//!
//! # Lip sync
//!
//! `av_sync` decides it; this module carries it out. The receive loop reports
//! each audio track's clock ([`Video::set_audio_clock`]); decoded frames queue
//! in the decoder's JS, and a frame loop here shows whichever `av_sync::due`
//! says, waiting at most [`MAX_HOLD_MS`].

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::rc::{Rc, Weak};

use futures::channel::mpsc;
use idea_ui::IdeaThemeRef;
use media_stream::{FrameWriter, MediaStream};
use runtime_core::{stylesheet, Element, Length, StyleApplication};
use web_glue::{Closure, JsCast, JsValue};

use call_proto::relay::{Again, Announce, FromRelay, KeyRequest};
use call_proto::video::{self as frames, Assembler, Fragment};
use call_proto::{TRACK_MAIN, TRACK_SCREEN};

/// What the camera is asked for. It answers with what it has, and the encoder
/// follows whatever size actually arrives.
const WIDTH: u32 = 1280;
const HEIGHT: u32 = 720;
const FPS: u32 = 30;
/// VP8 at 1280×720, 30 fps: a face is sharp at 2 Mb/s. Where a link or a
/// machine carries less the picture gets smaller, as a smooth screen share's
/// does (`adapt` below), down to about 512×288, which bitrate control may take
/// to the floor: blocky, but a face.
const BITRATE: u32 = 2_000_000;
const BITRATE_MIN: u32 = 100_000;
/// A screen share: text wants pixels more than it wants motion, so fewer
/// frames at a higher rate, capped at 1080p (the browser is asked for no
/// more, and the encoder follows what arrives). Its floor is higher than the
/// camera's: below it, text smears.
const SCREEN_BITRATE_MIN: u32 = 250_000;
/// A full frame is the expensive packet (6-10x a delta); a share that is mostly still sends one this often, and a late
/// joiner asks for one on demand.
const SCREEN_KEY_MS: u32 = 20_000;

/// What a screen share is sent at: the picture height the browser is asked for (720 or 1080), the frame rate (15, 30 or 60)
/// and, from the two, the bitrate ceiling. The relay's temporal layers still halve and quarter the rate for a viewer whose
/// link cannot carry it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScreenQuality {
    pub height: u32,
    pub fps: u32,
}

impl ScreenQuality {
    /// A request, snapped to what is offered: 720 or 1080 high, 15, 30 or 60 frames per second.
    pub fn new(height: u32, fps: u32) -> ScreenQuality {
        ScreenQuality {
            height: if height >= 1080 { 1080 } else { 720 },
            fps: if fps >= 60 { 60 } else if fps >= 30 { 30 } else { 15 },
        }
    }
    pub fn width(self) -> u32 { if self.height >= 1080 { 1920 } else { 1280 } }
    /// The ceiling, bits per second: 720p30 2.5 Mb/s and 1080p30 4.5 Mb/s, and 1.4 times that for smoothness, scaled by the frame rate (a still page needs
    /// little more at 60; a scrolling one needs it).
    pub fn bitrate(self) -> u32 {
        let base = if self.height >= 1080 { 4_500_000.0 } else { 2_500_000.0 };
        let scale = match self.fps { 15 => 0.7, 60 => 1.5, _ => 1.0 };
        (base * scale) as u32
    }
    /// "720p · 30 fps", for the picker.
    pub fn label(self) -> String { format!("{}p · {} fps", self.height, self.fps) }
}

/// The least time between bitrate changes on one track. A change reconfigures
/// the encoder, which costs a keyframe.
const RATE_GAP_MS: f64 = 2_000.0;
/// Datagrams waiting for the video send task: the biggest frame there can
/// be. A frame goes in whole or is lost, and a keyframe of a
/// screen full of text is 150 to 300 kB: with room for less than that, every
/// one was dropped and someone joining a share saw nothing. Separate from
/// audio's queue, so a keyframe's burst never delays voice.
pub const SEND_QUEUE: usize = frames::MAX_KEY_FRAGMENTS + 64;
/// The fewest milliseconds between keyframes made on request — everyone who
/// lost the same frame asks at once.
const KEY_GAP_MS: f64 = 300.0;
/// The same for a screen share, whose keyframe is still on its way that soon
/// after.
const SCREEN_KEY_GAP_MS: f64 = 1_000.0;
/// How often a stuck receiver repeats its request, in case the request or the
/// keyframe was lost too.
const ASK_GAP_MS: f64 = 500.0;
/// How long a keyframe that has begun to arrive may take before another is
/// asked for: its missing pieces are being sent again meanwhile.
const KEY_PATIENCE_MS: f64 = 1_200.0;
/// How long a piece may be late before it is asked for again, how often it is
/// asked for, and how many times.
const AGAIN_AFTER_MS: f64 = 15.0;
const AGAIN_GAP_MS: f64 = 120.0;
const AGAIN_TRIES: u8 = 6;
/// Frames kept to send again: a second or so. The relay keeps its own, so
/// these are for what was lost before it.
const KEEP_FRAMES: usize = 40;
/// Bytes that may be sent again in a second however low the bitrate: a
/// keyframe's worth of holes.
const REPEAT_LEAST: usize = 60_000;
/// How long someone new may take to say what they can show before they are
/// taken for a client that never does.
const SILENT_MS: f64 = 3_000.0;
/// The longest a decoded frame waits for the audio to catch up.
pub const MAX_HOLD_MS: f64 = 600.0;
/// How far behind the sender a screen share is shown: enough to ride out a
/// stalled Wi-Fi and a piece sent again without a stutter. Its sound is held
/// as long (`call_audio`'s SHARE_CUSHION_MS and SHARE_BUFFER_MS).
pub const SHARE_DELAY_MS: f64 = 1_000.0;
/// How long before its turn a share's frame is decoded. They wait compressed:
/// a second of decoded 1080p is more than some decoders have room for.
const DECODE_AHEAD_MS: f64 = 150.0;
/// Frames waiting past this many are decoded whether due or not: a hidden tab
/// draws nothing, and its queue must not grow for ever.
const PENDING_MOST: usize = 240;
/// A remote track that has sent nothing for this long has stopped — a camera
/// turned off, a share ended — and its tile goes. Senders produce frames at
/// a steady rate however still the picture, so silence this long is not a
/// static scene.
const STALE_MS: f64 = 2000.0;

web_glue::import! {
    // The encoder. Frames come from the track itself where the browser gives
    // them, else from a detached <video>; a clock in a worker says when to
    // encode one (see the module docs). Each encoded chunk is queued and
    // `wake` is called; Rust drains the queue with `js_enc_len`/`js_enc_take`.
    // A keyframe is made when asked (`key`) and every `keyms` regardless. A
    // picture that has not changed for a second is sent twice a second.
    //
    // A frame is stamped with when it was captured, by the track's own clock:
    // when it got here says how busy the machine is. `ahead` is how far ours
    // is in front of that one, by the quickest frame of late.
    //
    // `mode`: 0 a camera, 1 a share for quality, 2 a share for smoothness.
    // `choose` picks the codec from what `allow` (a bit per codec) and the
    // browser support, in temporal layers (L1T3) where it can, so a
    // throttling relay can hold layers back from a weak download. An encoder
    // that errors is struck off and the next one tried, and so is one made by
    // the hardware that cannot keep up. `plain`: a browser that hands over no
    // frames from the track is Firefox, whose VP8 is twice as fast as the rest
    // of what it makes itself; the picture is only shrunk when that is slow too.
    #[catch]
    fn js_enc_open(s: u32, wake: u32, bitrate: u32, fps: u32, keyms: u32, mode: u32) -> u32 =
        "(s, w, bitrate, fps, keyms, mode) => { \
           if (typeof VideoEncoder === 'undefined') throw new Error('this browser has no WebCodecs VideoEncoder'); \
           const track = G.get(s).getVideoTracks()[0]; \
           if (!track) throw new Error('the camera stream has no video track'); \
           const wake = G.get(w); const clock = () => performance.now(); \
           const st = { q: [], key: true, done: false, failed: false, ended: false, w: 0, h: 0, lastKey: 0, cap: null, \
             bitrate, fps, scale: 1, skip: 1, allow: 1, bad: {}, pick: null, turn: 0, out: 0, frame: null, fresh: false, still: 0, sent: 0, \
             n: 0, bytes: 0, busy: 0, ticks: 0, since: clock(), over: 0, good: 0, patience: 3, raised: 0, tired: false, \
             plain: typeof MediaStreamTrackProcessor === 'undefined' }; \
           const even = (n) => Math.max(2, Math.round(n * st.scale / 2) * 2); \
           const names = ['vp8', 'avc1', 'av01', 'vp09']; \
           st.cfg = (p, vw, vh) => { \
             const c = { codec: p.codec, width: even(vw), height: even(vh), bitrate: st.bitrate, framerate: Math.max(1, Math.round(fps / st.skip)), latencyMode: 'realtime' }; \
             if (p.hw) c.hardwareAcceleration = 'prefer-hardware'; \
             if (mode) c.contentHint = mode === 1 ? 'detail' : 'motion'; \
             if (p.id === 1) c.avc = { format: 'annexb' }; \
             if (p.svc) c.scalabilityMode = p.svc; \
             return c; }; \
           st.choose = async () => { \
             const turn = ++st.turn; const list = []; \
             const add = (id, codec, hw) => list.push({ id, codec, hw }); \
             const h264 = ['avc1.64002a', 'avc1.4d002a', 'avc1.42002a']; \
             if (mode) { \
               add(2, 'av01.0.09M.08', true); h264.forEach((c) => add(1, c, true)); add(3, 'vp09.00.41.08', true); \
               if (mode === 1) { add(2, 'av01.0.09M.08'); add(3, 'vp09.00.41.08'); h264.forEach((c) => add(1, c)); } \
               else if (st.plain) add(0, 'vp8'); \
               else { h264.forEach((c) => add(1, c)); add(2, 'av01.0.09M.08'); add(3, 'vp09.00.41.08'); } } \
             add(0, 'vp8'); \
             const only = mode ? new URLSearchParams(location.search).get('codec') : null; \
             let pick = { id: 0, codec: 'vp8' }; \
             outer: for (const p of list) { \
               if (!(st.allow >> p.id & 1) || st.bad[p.codec + !!p.hw]) continue; \
               if (only && p.id && !p.codec.startsWith(only)) continue; \
               for (const svc of ['L1T3', 'L1T2', '']) { \
                 try { const t = { ...p, svc }; \
                   if ((await VideoEncoder.isConfigSupported(st.cfg(t, st.vw || 1280, st.vh || 720))).supported) { pick = t; break outer; } } catch (_) {} } } \
             if (turn !== st.turn || st.done) return; \
             const old = st.pick; \
             if (old && old.codec === pick.codec && !old.hw === !pick.hw && old.svc === pick.svc) return; \
             st.pick = pick; st.w = 0; \
             if (mode) console.log('[call-video] sharing with ' + pick.codec + (pick.hw ? ' (hardware)' : '') + (pick.svc ? ' ' + pick.svc : '')); }; \
           st.make = () => { \
             const enc = new VideoEncoder({ \
               output: (c, meta) => { if (st.done) return; const b = new Uint8Array(c.byteLength); c.copyTo(b); \
                 const layer = meta && meta.svc ? meta.svc.temporalLayerId : 0; const key = c.type === 'key'; \
                 if (key && meta && meta.decoderConfig) st.out = Math.max(0, names.indexOf(meta.decoderConfig.codec.slice(0, 4))); \
                 st.bytes += b.length; st.q.push([b, key, c.timestamp / 1000, layer, st.out]); wake(); }, \
               error: (e) => { if (enc !== st.enc || st.done) return; console.error('[call-video] video encoder', e); \
                 if (st.pick && (st.pick.id || st.pick.svc)) { st.bad[st.pick.codec + !!st.pick.hw] = 1; st.pick = null; st.make(); st.choose(); } \
                 else st.failed = true; } }); \
             st.enc = enc; st.w = 0; st.key = true; }; \
           const take = (f) => { if (st.frame) st.frame.close(); st.frame = f; st.fresh = true; \
             const now = clock(), at = f.timestamp / 1000; \
             if (st.ahead === undefined || now - at < st.ahead || now - at > st.ahead + 5000) st.ahead = now - at; else st.ahead += 0.02; \
             st.cap = at + st.ahead; st.vw = f.displayWidth; st.vh = f.displayHeight; }; \
           if (typeof MediaStreamTrackProcessor !== 'undefined') { \
             st.reader = new MediaStreamTrackProcessor({ track, maxBufferSize: 1 }).readable.getReader(); \
             (async () => { for (;;) { let r; try { r = await st.reader.read(); } catch (_) { break; } \
               if (r.done) break; if (st.done) { r.value.close(); break; } take(r.value); } })(); \
             st.grab = (timestamp) => st.frame && new VideoFrame(st.frame, { timestamp }); \
           } else { \
             const v = st.v = document.createElement('video'); v.muted = true; v.setAttribute('playsinline', ''); \
             v.srcObject = new MediaStream([track]); const p = v.play(); if (p) p.catch(() => {}); \
             st.look = () => { st.vw = v.videoWidth; st.vh = v.videoHeight; st.fresh = true; }; \
             if (v.requestVideoFrameCallback) { \
               const seen = (_, meta) => { if (st.done) return; \
                 st.cap = meta.captureTime !== undefined ? meta.captureTime : null; \
                 v.requestVideoFrameCallback(seen); }; \
               v.requestVideoFrameCallback(seen); } \
             st.grab = (timestamp) => new VideoFrame(v, { timestamp }); } \
           track.addEventListener('ended', () => { st.ended = true; }); \
           const least = [0.035, 0.03, 0.018, 0.022]; \
           const adapt = (now) => { \
             const secs = (now - st.since) / 1000; if (secs < 2) return; \
             const rate = st.bytes * 8 / secs, slow = st.busy / Math.max(1, st.ticks); \
             const area = even(st.vw) * even(st.vh) * fps / st.skip; \
             const thin = mode !== 1 && st.scale > 0.5 && st.bitrate / area < least[st.pick.id]; \
             st.bytes = 0; st.busy = 0; st.ticks = 0; st.since = now; \
             if (slow > 0.25) st.tired = true; \
             if (rate > st.bitrate * 1.35 || slow > 0.25 || thin) { st.over++; st.good = 0; } \
             else { st.over = 0; if (rate < st.bitrate * 1.1 && slow < 0.05) st.good++; } \
             const set = (scale, skip) => { st.scale = scale; st.skip = skip; st.over = 0; st.good = 0; st.w = 0; }; \
             if (st.over >= 2 && slow > 0.25 && st.pick.id && (st.pick.hw || st.plain)) { \
               console.log('[call-video] ' + st.pick.codec + ' cannot keep up here: trying another'); \
               st.bad[st.pick.codec + !!st.pick.hw] = 1; st.over = 0; st.good = 0; st.tired = false; st.choose(); \
             } else if (st.over >= 2) { \
               if (now - st.raised < 12000) st.patience = Math.min(60, st.patience * 2); \
               if (mode !== 1 ? st.scale > 0.4 : st.skip >= 3 && st.scale > 0.4) set(st.scale * 0.8, st.skip); \
               else if (mode === 1 && st.skip < 3) set(st.scale, st.skip + 1); \
               else st.over = 0; \
             } else if (st.good >= st.patience && (st.scale < 1 || st.skip > 1)) { \
               const room = st.bitrate / (st.vw * st.vh * fps) > least[st.pick.id] * 1.3; \
               const up = mode !== 1 && room && !st.tired ? 1 : Math.min(1, st.scale / 0.8), more = area * (up / st.scale) ** 2; \
               if (st.skip > 1) { st.raised = now; set(st.scale, st.skip - 1); } \
               else if (mode === 1 || st.bitrate / more > least[st.pick.id] * 1.1) { st.raised = now; set(up, 1); } \
               else st.good = 0; } }; \
           const tick = () => { \
             if (st.look) st.look(); \
             const vw = st.vw, vh = st.vh, now = clock(); \
             if (st.done || !st.pick || !vw || !vh || st.enc.state === 'closed') return; \
             if (st.n++ % st.skip) return; \
             adapt(now); \
             if (st.rate && vw === st.w && vh === st.h) { \
               try { st.enc.configure(st.cfg(st.pick, vw, vh)); } catch (e) { console.error('[call-video] video encoder', e); } } \
             st.rate = false; \
             if (vw !== st.w || vh !== st.h) { \
               try { st.enc.configure(st.cfg(st.pick, vw, vh)); } catch (e) { console.error('[call-video] video encoder', e); } \
               st.w = vw; st.h = vh; st.key = true; } \
             st.ticks++; \
             if (st.enc.encodeQueueSize > 2) { st.busy++; return; } \
             if (now - st.lastKey > keyms) st.key = true; \
             st.still = st.fresh ? 0 : st.still + 1; st.fresh = false; \
             if (!st.key && st.still > fps && now - st.sent < 500) return; \
             const f = st.grab(Math.round((st.cap !== null && !st.still ? st.cap : now) * 1000)); if (!f) return; \
             if (st.key) st.lastKey = now; \
             st.enc.encode(f, { keyFrame: st.key }); st.key = false; st.sent = now; f.close(); }; \
           const plain = () => { if (!st.done && !st.timer) st.timer = setInterval(tick, 1000 / fps); }; \
           try { \
             const url = URL.createObjectURL(new Blob(['let t; onmessage = (e) => { clearInterval(t); if (e.data) t = setInterval(() => postMessage(0), e.data); }'], { type: 'text/javascript' })); \
             st.worker = new Worker(url); URL.revokeObjectURL(url); \
             st.worker.onmessage = tick; st.worker.onerror = () => { st.worker = null; plain(); }; st.worker.postMessage(1000 / fps); \
           } catch (_) { plain(); } \
           st.make(); st.choose(); \
           return G.add(st); }";
    // Which codecs everyone can show, a bit each.
    fn js_enc_allow(s: u32, mask: u32) = "(s, m) => { const t = G.get(s); if (t.allow !== m) { t.allow = m; t.choose(); } }";
    // The codec, plus 8 when it is hardware, plus 16 a step for how far the
    // picture is scaled down (in tenths).
    fn js_enc_codec(s: u32) -> u32 = "(s) => { const t = G.get(s), p = t.pick || { id: 0 }; return p.id | (p.hw ? 8 : 0) | Math.round(t.scale * 10) << 4; }";
    fn js_enc_len(s: u32) -> u32 =
        "(s) => { const q = G.get(s).q; return q.length ? q[0][0].length : 0; }";
    // Copy the oldest chunk to `out` (which has room for `js_enc_len` bytes).
    // 1 for a keyframe.
    fn js_enc_take(s: u32, out: usize) -> u32 =
        "(s, o) => { const [b, k] = G.get(s).q.shift(); G.u8().set(b, o >>> 0); return k ? 1 : 0; }";
    fn js_enc_key(s: u32) = "(s) => { G.get(s).key = true; }";
    // Encode at three quarters of the size from the next frame on, which is a
    // keyframe. Down to a third; 0 when it is there already.
    fn js_enc_shrink(s: u32) -> u32 =
        "(s) => { const t = G.get(s); if (t.scale < 0.45) return 0; t.scale *= 0.75; t.w = 0; return 1; }";
    // A new bitrate: the timer reconfigures at the next frame. No keyframe:
    // only a new size needs one, and one per change is a burst per change.
    // Firefox makes one anyway, so there only a change worth it is passed on.
    fn js_enc_rate(s: u32, b: u32) = "(s, b) => { const t = G.get(s); if (t.bitrate !== b && !(t.plain && Math.abs(b - t.bitrate) < t.bitrate / 4)) { t.bitrate = b; t.rate = true; } }";
    // The oldest chunk's capture time, ms on performance.now() — the
    // VideoFrame's timestamp: the camera's own capture time for the frame on
    // show (`requestVideoFrameCallback`'s `captureTime`, which Chromium gives
    // for camera tracks), or failing that the moment the timer grabbed it.
    fn js_enc_capture(s: u32) -> f64 = "(s) => G.get(s).q[0][2]";
    // The oldest chunk's temporal layer: 0 without layers.
    fn js_enc_layer(s: u32) -> u32 = "(s) => G.get(s).q[0][3] >>> 0";
    fn js_enc_id(s: u32) -> u32 = "(s) => G.get(s).q[0][4] >>> 0";
    fn js_enc_failed(s: u32) -> u32 = "(s) => G.get(s).failed ? 1 : 0";
    // Whether the source's track ended on its own — a screen share stopped
    // from the browser's own "Stop sharing" control.
    fn js_enc_ended(s: u32) -> u32 = "(s) => G.get(s).ended ? 1 : 0";

    // A screen share: getDisplayMedia, asking for the screen's (or tab's)
    // audio too, which the browser may or may not give. As it is: what cleans
    // a voice takes music and games apart. And without what this page plays,
    // which is the call: the others would hear themselves. `done` is called once,
    // with the stream or with null (refused, or no browser support).
    fn js_screen_open(done: u32, fps: u32, w: u32, h: u32, smooth: u32) =
        "(d, fps, w, h, smooth) => { const done = G.get(d); \
           if (!navigator.mediaDevices || !navigator.mediaDevices.getDisplayMedia) { done(null); return; } \
           navigator.mediaDevices.getDisplayMedia({ \
               video: { width: { max: w }, height: { max: h }, frameRate: { ideal: fps, max: fps } }, \
               audio: { echoCancellation: false, noiseSuppression: false, autoGainControl: false, restrictOwnAudio: true } }) \
             .then((s) => { s.getVideoTracks().forEach((t) => { t.contentHint = smooth ? 'motion' : 'detail'; }); done(s); }, (e) => { console.warn('[call-video] screen share', e); done(null); }); }";
    fn js_stream_has_audio(s: u32) -> u32 = "(s) => G.get(s).getAudioTracks().length ? 1 : 0";
    fn js_stream_stop(s: u32) = "(s) => G.get(s).getTracks().forEach((t) => t.stop())";
    // What is being encoded, as width << 16 | height.
    fn js_enc_size(s: u32) -> u32 = "(s) => { const t = G.get(s); const n = (v) => Math.round(v * t.scale / 2) * 2; return (((n(t.w) & 0xffff) << 16) | (n(t.h) & 0xffff)) >>> 0; }";
    fn js_enc_close(s: u32) =
        "(s) => { const t = G.get(s); t.done = true; clearInterval(t.timer); if (t.worker) t.worker.terminate(); \
           try { if (t.enc.state !== 'closed') t.enc.close(); } catch (_) {} \
           if (t.reader) t.reader.cancel().catch(() => {}); if (t.frame) { t.frame.close(); t.frame = null; } \
           if (t.v) { t.v.pause(); t.v.srcObject = null; } }";

    // What this browser can show, a bit per codec, once it has been asked:
    // `done` is called when it has. On a phone AV1 and VP9 count only where
    // the chip does the work.
    fn js_decodes_ask(done: u32) =
        "(d) => { const done = G.get(d); let mask = 1; \
           const phone = /Android|iPhone|iPad|Mobile/i.test(navigator.userAgent); \
           const can = async (id, codec, type) => { try { \
             if (!(await VideoDecoder.isConfigSupported({ codec, codedWidth: 1920, codedHeight: 1080 })).supported) return; \
             if (phone && id !== 1 && navigator.mediaCapabilities) { \
               const r = await navigator.mediaCapabilities.decodingInfo({ type: 'media-source', video: { contentType: type, width: 1920, height: 1080, bitrate: 4000000, framerate: 30 } }); \
               if (!r.powerEfficient) return; } \
             mask |= 1 << id; } catch (_) {} }; \
           if (typeof VideoDecoder === 'undefined') { done(0); return; } \
           Promise.all([can(1, 'avc1.64002a'), can(2, 'av01.0.09M.08', 'video/mp4; codecs=\"av01.0.09M.08\"'), can(3, 'vp09.00.41.08', 'video/webm; codecs=\"vp09.00.41.08\"')]) \
             .then(() => done(mask)); }";

    // The decoder, drawing onto a canvas whose captureStream is what plays.
    // A decoder that errors closes itself; the next decode rebuilds it and
    // answers 0, which tells Rust a keyframe is needed.
    //
    // Decoded frames are not drawn on arrival: they queue, each with when it
    // came out of the decoder, and `js_dec_show` draws the one the frame loop
    // in Rust says is due (see the module docs on lip sync). A long queue —
    // nothing being shown — sheds its oldest.
    #[catch]
    fn js_dec_open() -> u32 =
        "() => { \
           if (typeof VideoDecoder === 'undefined') throw new Error('this browser has no WebCodecs VideoDecoder'); \
           const c = document.createElement('canvas'); c.width = 640; c.height = 480; \
           const x = c.getContext('2d'); \
           const st = { c, x, q: [], done: false, id: 0 }; \
           st.make = () => { \
             st.dec = new VideoDecoder({ \
               output: (f) => { \
                 if (st.done) { f.close(); return; } \
                 st.q.push([f, performance.now()]); \
                 while (st.q.length > 30) st.q.shift()[0].close(); }, \
               error: (e) => console.error('[call-video] video decoder', e), \
             }); \
             st.dec.configure({ codec: ['vp8', 'avc1.64002a', 'av01.0.09M.08', 'vp09.00.41.08'][st.id], optimizeForLatency: true }); }; \
           st.make(); st.stream = c.captureStream(); \
           return G.add(st); }";
    fn js_dec_queued(s: u32) -> u32 = "(s) => G.get(s).q.length >>> 0";
    // Queued frame `i`: its capture time (ms, from the chunk's timestamp in µs)
    // and when it was decoded.
    fn js_dec_capture(s: u32, i: u32) -> f64 = "(s, i) => G.get(s).q[i][0].timestamp / 1000";
    fn js_dec_decoded(s: u32, i: u32) -> f64 = "(s, i) => G.get(s).q[i][1]";
    // Take `n` frames off the front and draw the last of them.
    fn js_dec_show(s: u32, n: u32) =
        "(s, n) => { const st = G.get(s); const taken = st.q.splice(0, n); const f = taken.pop()[0]; \
           taken.forEach(([g]) => g.close()); \
           if (st.c.width !== f.displayWidth) st.c.width = f.displayWidth; \
           if (st.c.height !== f.displayHeight) st.c.height = f.displayHeight; \
           st.x.drawImage(f, 0, 0); f.close(); }";
    fn js_dec_stream(s: u32) -> u32 = "(s) => G.add(G.get(s).stream)";
    // A keyframe in another codec, or after an error, starts a new decoder.
    fn js_dec_decode(s: u32, p: usize, l: usize, key: u32, ts: f64, codec: u32) -> u32 =
        "(s, p, l, k, ts, id) => { const t = G.get(s); \
           if (t.dec.state === 'closed' || (k && id !== t.id)) { \
             if (k) t.id = id; try { t.dec.close(); } catch (_) {} t.make(); } \
           if (t.fresh !== t.dec) { if (!k) return 0; t.fresh = t.dec; } \
           if (id !== t.id) return 0; \
           try { t.dec.decode(new EncodedVideoChunk({ type: k ? 'key' : 'delta', timestamp: ts, \
                   data: G.u8().slice(p >>> 0, (p >>> 0) + l) })); return 1; } \
           catch (e) { console.error('[call-video] video decode', e); \
             try { t.dec.close(); } catch (_) {} t.make(); return 0; } }";
    fn js_dec_close(s: u32) =
        "(s) => { const t = G.get(s); t.done = true; t.q.forEach(([f]) => f.close()); t.q = []; \
           try { if (t.dec.state !== 'closed') t.dec.close(); } catch (_) {} \
           t.stream.getTracks().forEach((k) => k.stop()); }";
}

/// Counters for the page. Cumulative unless noted.
#[derive(Debug, Default, Clone, Copy)]
pub struct VideoStats {
    pub frames_sent: u64,
    pub keys_sent: u64,
    /// Frames not sent whole: the send queue was full, or one was too big.
    pub frames_dropped: u64,
    pub datagrams_sent: u64,
    /// Which codec our screen share is in (`call_proto::video::CODEC_*`) and
    /// whether the graphics hardware makes it.
    pub screen_codec: u8,
    pub screen_hardware: bool,
    /// Across everyone we can see.
    pub frames_shown: u64,
    pub keys_asked: u64,
    /// How long decoded frames have been held for lip sync, on average across
    /// everyone we can see, in ms.
    pub sync_hold_ms: f64,
    /// How far behind its arrival the screen share we watch is shown, in ms.
    pub share_delay_ms: f64,
    /// What our screen share is being encoded at, right now. 0×0 when off.
    pub screen_width: u32,
    pub screen_height: u32,
    /// What our camera is being encoded at, right now. 0×0 when off.
    pub width: u32,
    pub height: u32,
}

/// One of our video tracks — the camera or a screen share — on its way out.
struct Sender {
    /// The encoder's state, a web-glue handle.
    enc: JsValue,
    /// What the preview plays. For the camera it also holds the device open.
    preview: MediaStream,
    /// A screen share's own browser stream: stopped on drop, which ends the
    /// share and the browser's "sharing" indicator. `None` for the camera,
    /// whose stream the `camera` crate owns.
    screen: Option<JsValue>,
    /// This track's frame counter; each track numbers its own frames.
    frame: Cell<u32>,
    /// The latest frame of each layer since the last keyframe — what the next
    /// frame of a layer needs is the latest of its own or below.
    latest: Cell<[Option<u32>; frames::LAYERS as usize]>,
    _wake: Closure,
    last_key: Cell<f64>,
    /// The range bitrate control may set, and what it is now, bps.
    min: u32,
    max: u32,
    bitrate: Cell<u32>,
    /// When the bitrate last changed.
    rated: Cell<f64>,
    /// The least time between keyframes made on request, ms.
    key_gap: f64,
    /// A frame was lost here, so nobody can use another before a keyframe.
    broken: Cell<bool>,
    /// The last frames sent, by number, to send again what the relay never got.
    sent: RefCell<VecDeque<(u32, Vec<Vec<u8>>)>>,
    /// What has been sent again this second: since when, and how many bytes.
    repeated: Cell<(f64, usize)>,
}

impl Drop for Sender {
    fn drop(&mut self) {
        // Stopped before `_wake` drops, so the encoder cannot call into a
        // closure that is gone.
        // SAFETY: live handles from `js_enc_open` / `js_screen_open`.
        unsafe { js_enc_close(self.enc.raw()) };
        if let Some(screen) = &self.screen {
            unsafe { js_stream_stop(screen.raw()) };
        }
    }
}

impl Sender {
    /// What frame `n` needs, and note it as its layer's latest.
    fn deps(&self, n: u32, key: bool, layer: u8) -> frames::Deps {
        let mut latest = self.latest.get();
        let back = if key {
            latest = [None; frames::LAYERS as usize];
            0
        } else {
            // The latest of its own layer or below. Without one since the last
            // keyframe — a stream without layers, or one just restarted — the
            // frame before.
            latest[..=layer as usize]
                .iter()
                .flatten()
                .map(|&f| n.wrapping_sub(f))
                .min()
                .unwrap_or(1)
                .clamp(1, u8::MAX as u32) as u8
        };
        latest[layer as usize] = Some(n);
        self.latest.set(latest);
        frames::Deps { key, layer, back }
    }

    fn key(&self) {
        let now = now_ms();
        if now - self.last_key.get() >= self.key_gap {
            self.last_key.set(now);
            // SAFETY: a live handle.
            unsafe { js_enc_key(self.enc.raw()) };
        }
    }
}

/// Someone we can see.
struct Remote {
    assembler: Assembler,
    dec: JsValue,
    stream: MediaStream,
    _writer: FrameWriter,
    asked: f64,
    /// When the last piece of this track arrived, ms.
    last: f64,
    /// Frames with pieces missing: since when, when they were last asked
    /// for again, and how often.
    again: BTreeMap<u32, (f64, f64, u8)>,
    /// The keyframe now arriving, and since when.
    key_since: Option<(u32, f64)>,
    /// A screen share's frames waiting for their turn to be decoded, and the
    /// clock that says when that is.
    pending: VecDeque<frames::Frame>,
    playout: av_sync::Playout,
    /// Whether any of them has been decoded.
    begun: bool,
    /// Frames drawn, and a running mean of how long they waited (ms).
    shown: u64,
    hold: f64,
}

impl Drop for Remote {
    fn drop(&mut self) {
        // SAFETY: a live handle from `js_dec_open`.
        unsafe { js_dec_close(self.dec.raw()) };
    }
}

impl Remote {
    fn open() -> Result<Remote, String> {
        // SAFETY: fresh handles, owned by the `JsValue`s that wrap them.
        let dec = unsafe { js_dec_open() }
            .map(|h| unsafe { JsValue::from_raw(h) })
            .map_err(|e| e.to_string())?;
        let native = unsafe { JsValue::from_raw(js_dec_stream(dec.raw())) }
            .unchecked_into::<web_glue::dom::MediaStream>();
        // No CPU frames: the native stream is the whole of it, and `Video`
        // plays that.
        let (stream, writer) = MediaStream::new();
        stream.set_native_source(Rc::new(native));
        Ok(Remote {
            assembler: Assembler::default(),
            dec,
            stream,
            _writer: writer,
            asked: f64::NEG_INFINITY,
            last: now_ms(),
            again: BTreeMap::new(),
            key_since: None,
            pending: VecDeque::new(),
            playout: av_sync::Playout::default(),
            begun: false,
            shown: 0,
            hold: 0.0,
        })
    }

    /// What to ask the sender for again, now.
    fn ask_again(&mut self, now: f64) -> Vec<(u32, Vec<u16>)> {
        let missing = self.assembler.missing();
        self.again.retain(|n, _| missing.iter().any(|(m, _)| m == n));
        let mut left = call_proto::relay::AGAIN_MAX;
        let mut out = Vec::new();
        for (frame, pieces) in missing {
            let (since, asked, tries) = self.again.entry(frame).or_insert((now, f64::NEG_INFINITY, 0));
            let cost = pieces.len().max(1);
            if now - *since < AGAIN_AFTER_MS || now - *asked < AGAIN_GAP_MS || *tries >= AGAIN_TRIES || cost > left {
                continue;
            }
            (*asked, *tries) = (now, *tries + 1);
            left -= cost;
            out.push((frame, pieces));
        }
        out
    }

    /// Whether to wait for the keyframe that has begun to arrive.
    fn key_on_its_way(&mut self, now: f64) -> bool {
        let Some(n) = self.assembler.key_coming() else {
            self.key_since = None;
            return false;
        };
        let since = match self.key_since {
            Some((k, since)) if k == n => since,
            _ => {
                self.key_since = Some((n, now));
                now
            }
        };
        now - since < KEY_PATIENCE_MS
    }

    /// Hand a frame to the decoder. False when it needs a keyframe first.
    fn decode(&mut self, frame: &frames::Frame) -> bool {
        // The capture time, in µs: it comes back out on the decoded
        // VideoFrame, which is how the frame loop knows when to show it.
        let ts = frame.capture as f64 * 1000.0;
        // SAFETY: a live handle and a live slice for the call's duration.
        let ok = unsafe {
            js_dec_decode(self.dec.raw(), frame.data.as_ptr() as usize, frame.data.len(), frame.key as u32, ts, frame.codec as u32)
        };
        if ok == 0 {
            self.assembler.reset();
            self.pending.clear();
        }
        ok != 0
    }

    /// A screen share's turn of the frame loop: decode what is nearly due and
    /// draw what is.
    fn play_share(&mut self, sound: Option<av_sync::AudioClock>, now: f64) {
        let Some(at) = self.playout.shows(sound, now, SHARE_DELAY_MS) else { return };
        while let Some(frame) = self.pending.front() {
            let due = frame.capture as f64 <= at + DECODE_AHEAD_MS;
            // The very first is shown at once, to have something to look at.
            if !due && self.begun && self.pending.len() <= PENDING_MOST {
                break;
            }
            let frame = self.pending.pop_front().expect("just seen");
            self.begun = true;
            if !self.decode(&frame) {
                break;
            }
        }
        // SAFETY: a live handle throughout.
        let waiting = unsafe { js_dec_queued(self.dec.raw()) };
        let n = (0..waiting).take_while(|&i| unsafe { js_dec_capture(self.dec.raw(), i) } <= at).count();
        let n = if self.shown == 0 && waiting > 0 { n.max(1) } else { n };
        if n > 0 {
            unsafe { js_dec_show(self.dec.raw(), n as u32) };
            self.shown += 1;
        }
    }

    /// Draw whatever is due now.
    fn show_due(&mut self, clock: Option<av_sync::AudioClock>, now: f64) {
        // SAFETY: a live handle throughout.
        let queue: Vec<av_sync::Queued> = (0..unsafe { js_dec_queued(self.dec.raw()) })
            .map(|i| unsafe {
                av_sync::Queued { capture: js_dec_capture(self.dec.raw(), i), decoded: js_dec_decoded(self.dec.raw(), i) }
            })
            .collect();
        let n = av_sync::due(&queue, clock, now, MAX_HOLD_MS);
        if n > 0 {
            unsafe { js_dec_show(self.dec.raw(), n as u32) };
            self.shown += 1;
            self.hold = self.hold * 0.9 + (now - queue[n - 1].decoded) * 0.1;
        }
    }
}

struct Shared {
    /// Key requests out, as control messages; see [`Video::new`].
    control: Rc<dyn Fn(String)>,
    /// Our id, from the relay's "you are #N". 0 until it says.
    me: Cell<u32>,
    /// Ours, by track.
    senders: RefCell<HashMap<u8, Sender>>,
    /// What the next screen share is sent at, and whether it is for
    /// smoothness rather than quality.
    screen_quality: Cell<ScreenQuality>,
    screen_smooth: Cell<bool>,
    /// What we can show, a bit per codec; 0 until the browser has said.
    decodes: Cell<u8>,
    /// Everyone else in the room: since when, and what they can show once
    /// they have said.
    room: RefCell<HashMap<u32, (f64, Option<u8>)>>,
    /// Everyone else's, by (sender, track).
    remotes: RefCell<HashMap<(u32, u8), Remote>>,
    /// The audio clocks reported for each (sender, audio track).
    clocks: RefCell<av_sync::Clocks>,
    /// Shows due frames, once a display frame.
    frames: RefCell<Option<runtime_core::RafLoop>>,
    queue: mpsc::Sender<Vec<u8>>,
    /// The biggest datagram we may send, header included.
    payload: usize,
    stats: RefCell<VideoStats>,
}

/// The call's video. Cheap to clone; the call holds one and so does its
/// receive loop.
#[derive(Clone)]
pub struct Video(Rc<Shared>);

impl Video {
    /// Video for a call. Datagrams go into `datagrams`, each at most
    /// `payload` bytes; keyframe requests go to `control`, for every other
    /// client to see. Whoever owns the connection carries both.
    pub fn new(datagrams: mpsc::Sender<Vec<u8>>, control: Rc<dyn Fn(String)>, payload: usize) -> Video {
        let video = Video(Rc::new(Shared {
            control,
            me: Cell::new(0),
            senders: RefCell::new(HashMap::new()),
            screen_quality: Cell::new(ScreenQuality::new(720, 30)),
            screen_smooth: Cell::new(false),
            decodes: Cell::new(0),
            room: RefCell::new(HashMap::new()),
            remotes: RefCell::new(HashMap::new()),
            clocks: RefCell::new(av_sync::Clocks::default()),
            frames: RefCell::new(None),
            queue: datagrams,
            payload,
            stats: RefCell::new(VideoStats::default()),
        }));
        let shared = Rc::downgrade(&video.0);
        let frames = runtime_core::raf_loop(move || {
            let Some(shared) = shared.upgrade() else { return };
            let now = now_ms();
            let clocks = shared.clocks.borrow();
            for (&(sender, track), remote) in shared.remotes.borrow_mut().iter_mut() {
                if track == TRACK_SCREEN {
                    remote.play_share(clocks.own(sender, track), now);
                } else {
                    remote.show_due(clocks.for_video(sender, track), now);
                }
            }
        });
        *video.0.frames.borrow_mut() = Some(frames);
        let shared = Rc::downgrade(&video.0);
        runtime_core::driver::spawn_async(async move {
            let (tx, rx) = futures::channel::oneshot::channel::<u8>();
            let tx = RefCell::new(Some(tx));
            let done = Closure::new(move |mask: JsValue| {
                if let Some(tx) = tx.borrow_mut().take() {
                    let _ = tx.send(mask.as_f64().unwrap_or(0.0) as u8);
                }
            });
            // SAFETY: a live closure handle, kept alive across the await.
            unsafe { js_decodes_ask(done.as_js().raw()) };
            let mask = rx.await.unwrap_or(0);
            drop(done);
            if let Some(shared) = shared.upgrade().filter(|_| mask != 0) {
                shared.decodes.set(mask);
                (shared.control)(Announce::Decodes(mask).to_text());
            }
        });
        video
    }

    /// What everyone else here can show, a bit per codec, and whether they
    /// all read wide keyframes — which is to say, whether they all told us.
    fn everyone_shows(&self) -> (u8, bool) {
        let now = now_ms();
        let room = self.0.room.borrow();
        let mask = room.values().fold(u8::MAX, |mask, (since, said)| {
            mask & said.unwrap_or(if now - since < SILENT_MS { u8::MAX } else { 1 })
        });
        (mask | 1, room.values().all(|(_, said)| said.is_some()))
    }

    /// Whether someone has just come and not yet said what they can show.
    fn someone_new(&self) -> bool {
        let now = now_ms();
        self.0.room.borrow().values().any(|(since, said)| said.is_none() && now - since < SILENT_MS)
    }

    /// Tell the screen share's encoder what it may use.
    fn choose_codec(&self) {
        let (mask, _) = self.everyone_shows();
        if let Some(sender) = self.0.senders.borrow().get(&TRACK_SCREEN) {
            // SAFETY: a live handle.
            unsafe { js_enc_allow(sender.enc.raw(), mask as u32) };
        }
    }

    /// Whether the camera is on.
    pub fn camera_on(&self) -> bool {
        self.0.senders.borrow().contains_key(&TRACK_MAIN)
    }

    /// Whether we are sharing a screen.
    pub fn screen_on(&self) -> bool {
        self.0.senders.borrow().contains_key(&TRACK_SCREEN)
    }

    /// What the next screen share is sent at (a share already running keeps what it started with).
    pub fn set_screen_quality(&self, quality: ScreenQuality) {
        self.0.screen_quality.set(quality);
    }

    pub fn screen_quality(&self) -> ScreenQuality {
        self.0.screen_quality.get()
    }

    /// Whether the next screen share is for smoothness — a game, a film —
    /// and gives up size before motion, or for quality, and gives up frames
    /// before sharpness.
    pub fn set_screen_smooth(&self, smooth: bool) {
        self.0.screen_smooth.set(smooth);
    }

    /// The same by numbers, for callers that do not name the type: 720 or 1080 high, 15, 30 or 60 frames per second.
    pub fn set_screen_options(&self, height: u32, fps: u32) {
        self.set_screen_quality(ScreenQuality::new(height, fps));
    }

    /// Turn the camera on or off.
    pub async fn set_camera(&self, on: bool) -> Result<(), String> {
        if !on {
            self.0.senders.borrow_mut().remove(&TRACK_MAIN);
            return Ok(());
        }
        if self.camera_on() {
            return Ok(());
        }
        let camera = camera::Camera::new()
            .open(camera::CameraConfig::new().with_resolution(WIDTH, HEIGHT).with_fps(FPS))
            .await
            .map_err(|e| format!("camera: {e}"))?;
        // Turned on twice while the first was opening: keep that one.
        if self.camera_on() {
            return Ok(());
        }
        let native = camera
            .native_source()
            .and_then(|n| n.downcast_ref::<web_glue::dom::MediaStream>().map(|s| s.as_js().raw()))
            .ok_or_else(|| "the camera did not give a browser stream".to_string())?;
        self.start(TRACK_MAIN, native, camera, None, (BITRATE_MIN, BITRATE), FPS, 10_000)?;
        log("[call-video] camera on");
        Ok(())
    }

    /// Start or stop sharing a screen. Starting asks the browser, which shows
    /// its own picker; refusing it is an `Err`. The screen's (or tab's) audio,
    /// when the browser gives it, is [`screen_audio`](Self::screen_audio)'s to
    /// send.
    pub async fn set_screen(&self, on: bool) -> Result<(), String> {
        if !on {
            self.0.senders.borrow_mut().remove(&TRACK_SCREEN);
            return Ok(());
        }
        if self.screen_on() {
            return Ok(());
        }
        let (tx, rx) = futures::channel::oneshot::channel::<JsValue>();
        let tx = RefCell::new(Some(tx));
        let done = Closure::new(move |stream: JsValue| {
            if let Some(tx) = tx.borrow_mut().take() {
                let _ = tx.send(stream);
            }
        });
        // SAFETY: a live closure handle, kept alive across the await below.
        let q = self.0.screen_quality.get();
        unsafe { js_screen_open(done.as_js().raw(), q.fps, q.width(), q.height, self.0.screen_smooth.get() as u32) };
        let stream = rx.await.map_err(|_| "screen share: the browser never answered".to_string())?;
        drop(done);
        if stream.is_null() || stream.is_undefined() {
            return Err("screen share: not shared (refused, or this browser cannot)".to_string());
        }
        if self.screen_on() {
            // SAFETY: a live handle.
            unsafe { js_stream_stop(stream.raw()) };
            return Ok(());
        }
        let native = stream.clone().unchecked_into::<web_glue::dom::MediaStream>();
        let (preview, writer) = MediaStream::new();
        preview.set_native_source(Rc::new(native));
        drop(writer);
        let q = self.0.screen_quality.get();
        self.start(TRACK_SCREEN, stream.raw(), preview, Some(stream), (SCREEN_BITRATE_MIN, if self.0.screen_smooth.get() { q.bitrate() / 5 * 7 } else { q.bitrate() }), q.fps, SCREEN_KEY_MS)?;
        self.choose_codec();
        log("[call-video] screen share on");
        Ok(())
    }

    /// The screen share's browser stream, when it carries audio, for the
    /// audio path to send as [`TRACK_SCREEN`]'s audio.
    pub fn screen_audio(&self) -> Option<web_sys::MediaStream> {
        let senders = self.0.senders.borrow();
        let screen = senders.get(&TRACK_SCREEN)?.screen.as_ref()?;
        // SAFETY: a live handle.
        if unsafe { js_stream_has_audio(screen.raw()) } == 0 {
            return None;
        }
        js_sys::wasm_bindgen::JsCast::dyn_into::<web_sys::MediaStream>(web_glue::bridge::to_bindgen(screen)).ok()
    }

    /// Whether the screen share was stopped from the browser's own control.
    /// The caller turns its switch off; `set_screen(false)` cleans up.
    pub fn screen_ended(&self) -> bool {
        // SAFETY: a live handle.
        self.0.senders.borrow().get(&TRACK_SCREEN).is_some_and(|t| unsafe { js_enc_ended(t.enc.raw()) } == 1)
    }

    /// Open an encoder on `native` (a web-glue stream handle) as `track`.
    fn start(
        &self,
        track: u8,
        native: u32,
        preview: MediaStream,
        screen: Option<JsValue>,
        (min, max): (u32, u32),
        fps: u32,
        key_ms: u32,
    ) -> Result<(), String> {
        // A new track starts at its ceiling, or as near as bitrate control
        // starts it (`call_rate`'s START_MOST); that moves it from there.
        let bitrate = max.min(3_500_000);
        let mode = if track != TRACK_SCREEN { 0 } else if self.0.screen_smooth.get() { 2 } else { 1 };
        let handle = Rc::new(Cell::new(0u32));
        let wake = {
            let (handle, shared) = (handle.clone(), Rc::downgrade(&self.0));
            Closure::new(move |_: JsValue| drain(&shared, handle.get(), track))
        };
        // SAFETY: live handles; the result is a fresh one, owned below.
        let enc = unsafe { js_enc_open(native, wake.as_js().raw(), bitrate, fps, key_ms, mode) }
            .map(|h| unsafe { JsValue::from_raw(h) })
            .map_err(|e| format!("video encoder: {e}"))?;
        handle.set(enc.raw());
        self.0.senders.borrow_mut().insert(
            track,
            Sender {
                enc,
                preview,
                screen,
                frame: Cell::new(0),
                latest: Cell::new([None; frames::LAYERS as usize]),
                _wake: wake,
                last_key: Cell::new(f64::NEG_INFINITY),
                min,
                max,
                bitrate: Cell::new(bitrate),
                rated: Cell::new(now_ms()),
                key_gap: if track == TRACK_SCREEN { SCREEN_KEY_GAP_MS } else { KEY_GAP_MS },
                broken: Cell::new(false),
                sent: RefCell::new(VecDeque::new()),
                repeated: Cell::new((f64::NEG_INFINITY, 0)),
            },
        );
        Ok(())
    }

    /// The least and most our video tracks can be sent at, together, bps.
    /// Both 0 with none on.
    pub fn bitrate_range(&self) -> (u32, u32) {
        let senders = self.0.senders.borrow();
        (senders.values().map(|s| s.min).sum(), senders.values().map(|s| s.max).sum())
    }

    /// What our video tracks are being sent at now, together, bps.
    pub fn bitrate(&self) -> u32 {
        self.0.senders.borrow().values().map(|s| s.bitrate.get()).sum()
    }

    /// Send all our video at `total` bps together — each track the same share
    /// of the way from its floor to its ceiling. A track changes at most every
    /// [`RATE_GAP_MS`], and not for less than a tenth, since each change costs
    /// a keyframe.
    pub fn set_bitrate(&self, total: u32) {
        // Once a second: someone who has said nothing by now never will.
        self.choose_codec();
        let (min, max) = self.bitrate_range();
        if max == 0 {
            return;
        }
        let share = if max > min { (total.saturating_sub(min) as f64 / (max - min) as f64).clamp(0.0, 1.0) } else { 1.0 };
        let now = now_ms();
        for sender in self.0.senders.borrow().values() {
            let target = sender.min + ((sender.max - sender.min) as f64 * share) as u32;
            let current = sender.bitrate.get();
            let small = target.abs_diff(current) < current / 10 && target != sender.min && target != sender.max;
            if target == current || small || now - sender.rated.get() < RATE_GAP_MS {
                continue;
            }
            sender.bitrate.set(target);
            sender.rated.set(now);
            // SAFETY: a live handle.
            unsafe { js_enc_rate(sender.enc.raw(), target) };
        }
    }

    /// What one of our tracks shows, for the preview.
    pub fn local(&self, track: u8) -> Option<MediaStream> {
        self.0.senders.borrow().get(&track).map(|s| s.preview.clone())
    }

    /// Every (sender, track) whose video is arriving, in order. Tracks that
    /// have gone quiet for [`STALE_MS`] are dropped here.
    pub fn remotes(&self) -> Vec<(u32, u8)> {
        let now = now_ms();
        self.0.remotes.borrow_mut().retain(|_, r| now - r.last < STALE_MS);
        let mut ids: Vec<(u32, u8)> = self.0.remotes.borrow().keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    pub fn remote(&self, id: u32, track: u8) -> Option<MediaStream> {
        self.0.remotes.borrow().get(&(id, track)).map(|r| r.stream.clone())
    }

    pub fn stats(&self) -> VideoStats {
        let mut s = *self.0.stats.borrow();
        // SAFETY: live handles throughout.
        let remotes = self.0.remotes.borrow();
        s.frames_shown = remotes.values().map(|r| r.shown).sum();
        s.sync_hold_ms = if remotes.is_empty() {
            0.0
        } else {
            remotes.values().map(|r| r.hold).sum::<f64>() / remotes.len() as f64
        };
        drop(remotes);
        let size = |track: u8| {
            self.0.senders.borrow().get(&track).map(|t| unsafe { js_enc_size(t.enc.raw()) }).unwrap_or(0)
        };
        let (camera, screen) = (size(TRACK_MAIN), size(TRACK_SCREEN));
        (s.width, s.height) = (camera >> 16, camera & 0xffff);
        (s.screen_width, s.screen_height) = (screen >> 16, screen & 0xffff);
        // SAFETY: a live handle.
        let codec = self.0.senders.borrow().get(&TRACK_SCREEN).map(|t| unsafe { js_enc_codec(t.enc.raw()) }).unwrap_or(0);
        (s.screen_codec, s.screen_hardware) = ((codec & 7) as u8, codec & 8 != 0);
        s.share_delay_ms = self.0.remotes.borrow().iter().filter(|((_, t), _)| *t == TRACK_SCREEN).filter_map(|(_, r)| r.playout.delay()).fold(0.0, f64::max);
        s
    }

    /// Whether the encoder has given up — it reports that once, by erroring.
    pub fn camera_failed(&self) -> bool {
        // SAFETY: a live handle.
        self.0.senders.borrow().values().any(|t| unsafe { js_enc_failed(t.enc.raw()) } == 1)
    }

    /// One piece of a video frame from `from`.
    pub fn on_fragment(&self, from: u32, fragment: Fragment<'_>) {
        let key = (from, fragment.track);
        let mut remotes = self.0.remotes.borrow_mut();
        if !remotes.contains_key(&key) {
            match Remote::open() {
                Ok(r) => {
                    remotes.insert(key, r);
                }
                Err(e) => {
                    log(&format!("[call-video] cannot show #{from}/{}: {e}", fragment.track));
                    return;
                }
            }
        }
        let remote = remotes.get_mut(&key).expect("opened above");
        remote.last = now_ms();
        for frame in remote.assembler.push(fragment) {
            if key.1 == TRACK_SCREEN {
                remote.playout.arrived(frame.capture as f64, now_ms());
                remote.pending.push_back(frame);
            } else if !remote.decode(&frame) {
                break;
            }
        }
        let now = now_ms();
        // The frame loop does not run in a hidden tab.
        while remote.pending.len() > PENDING_MOST {
            let frame = remote.pending.pop_front().expect("more than none");
            if !remote.decode(&frame) {
                break;
            }
        }
        let again = remote.ask_again(now);
        if !again.is_empty() {
            (self.0.control)(Again { target: from, track: key.1, frames: again }.to_text());
        }
        if remote.assembler.needs_key() && !remote.key_on_its_way(now) {
            if now - remote.asked >= ASK_GAP_MS {
                remote.asked = now;
                self.0.stats.borrow_mut().keys_asked += 1;
                (self.0.control)(KeyRequest { target: from, track: key.1 }.to_text());
            }
        }
    }

    /// The audio clock for `id`'s `audio_track`: which capture time is coming
    /// out of our speakers. Their frames are held until the audio reaches
    /// them — see `av_sync::Clocks::for_video` for which clock a video track
    /// follows.
    pub fn set_audio_clock(&self, id: u32, audio_track: u8, clock: av_sync::AudioClock) {
        self.0.clocks.borrow_mut().set(id, audio_track, clock);
    }

    /// A control message. True when it was video's and nobody else needs it.
    pub fn on_control(&self, text: &str) -> bool {
        let said = match FromRelay::parse(text) {
            FromRelay::You(id) => {
                self.0.me.set(id);
                self.0.room.borrow_mut().remove(&id);
                return false;
            }
            FromRelay::Named { id, .. } | FromRelay::Joined(id) => {
                if id != self.0.me.get() {
                    self.0.room.borrow_mut().entry(id).or_insert((now_ms(), None));
                }
                // Someone new has not heard what we can show.
                if matches!(FromRelay::parse(text), FromRelay::Joined(_)) && self.0.decodes.get() != 0 {
                    (self.0.control)(Announce::Decodes(self.0.decodes.get()).to_text());
                }
                return false;
            }
            FromRelay::Said { from, text } => {
                if let Some(Announce::Decodes(mask)) = Announce::parse(&text) {
                    self.0.room.borrow_mut().entry(from).or_insert((now_ms(), None)).1 = Some(mask | 1);
                    self.choose_codec();
                    return true;
                }
                text
            }
            _ => return false,
        };
        if let Some(again) = Again::parse(&said) {
            if again.target == self.0.me.get() {
                self.send_again(&again);
            }
            return true;
        }
        // Someone lost part of `target`'s `track`.
        let Some(KeyRequest { target, track }) = KeyRequest::parse(&said) else { return false };
        if target == self.0.me.get() {
            if let Some(sender) = self.0.senders.borrow().get(&track) {
                sender.key();
            }
        }
        true
    }

    /// Pieces the relay never got, or does not keep.
    fn send_again(&self, asked: &Again) {
        let senders = self.0.senders.borrow();
        let Some(sender) = senders.get(&asked.track) else { return };
        let sent = sender.sent.borrow();
        let mut queue = self.0.queue.clone();
        // On a link that is full, sending again what it lost only fills it
        // further: no more than a share of what we send at all.
        let now = now_ms();
        let most = (sender.bitrate.get() as usize / 8 * 2 / 5).max(REPEAT_LEAST);
        let (since, mut spent) = match sender.repeated.get() {
            (since, spent) if now - since < 1_000.0 => (since, spent),
            _ => (now, 0),
        };
        for (frame, pieces) in &asked.frames {
            let Some((_, kept)) = sent.iter().find(|(n, _)| n == frame) else { continue };
            let wanted = kept.iter().enumerate().filter(|(i, _)| pieces.is_empty() || pieces.contains(&(*i as u16)));
            for (_, piece) in wanted.take(call_proto::relay::AGAIN_MAX) {
                if spent >= most || queue.try_send(piece.clone()).is_err() {
                    return;
                }
                spent += piece.len();
                sender.repeated.set((since, spent));
            }
        }
    }

    /// Someone hung up.
    pub fn left(&self, id: u32) {
        self.0.room.borrow_mut().remove(&id);
        self.0.remotes.borrow_mut().retain(|&(sender, _), _| sender != id);
        self.0.clocks.borrow_mut().forget(id);
    }
}

/// Move whatever the encoder has produced onto the send queue.
fn drain(shared: &Weak<Shared>, enc: u32, track: u8) {
    let Some(shared) = shared.upgrade() else { return };
    if enc == 0 {
        return;
    }
    loop {
        // SAFETY: a live handle; `buf` has room for the chunk it is told of.
        let len = unsafe { js_enc_len(enc) } as usize;
        if len == 0 {
            break;
        }
        let mut buf = vec![0u8; len];
        // On the wire as whole milliseconds, wrapping every ~49 days.
        let capture = unsafe { js_enc_capture(enc) }.max(0.0) as u64 as u32;
        let layer = (unsafe { js_enc_layer(enc) } as u8).min(frames::LAYERS - 1);
        let codec = unsafe { js_enc_id(enc) } as u8;
        let key = unsafe { js_enc_take(enc, buf.as_mut_ptr() as usize) } == 1;
        send_frame(&shared, track, key, layer, codec, capture, &buf);
    }
}

fn send_frame(shared: &Rc<Shared>, track: u8, key: bool, layer: u8, codec: u8, capture: u32, data: &[u8]) {
    // After a lost frame, deltas only fill the queue the keyframe has to fit
    // in: on a busy screen it never would.
    if let Some(sender) = shared.senders.borrow().get(&track) {
        if sender.broken.get() && !key {
            sender.key();
            return;
        }
        sender.broken.set(false);
    }
    let Some((frame, deps)) = shared.senders.borrow().get(&track).map(|s| {
        let n = s.frame.get();
        s.frame.set(n.wrapping_add(1));
        (n, s.deps(n, key, layer))
    }) else {
        return;
    };
    let mut stats = shared.stats.borrow_mut();
    let (_, wide) = Video(shared.clone()).everyone_shows();
    let pieces = frames::fragment_coded(track, frame, capture, deps, codec, wide, data, shared.payload);
    if let (Some(pieces), Some(sender)) = (&pieces, shared.senders.borrow().get(&track)) {
        let mut sent = sender.sent.borrow_mut();
        sent.push_back((frame, pieces.clone()));
        while sent.len() > KEEP_FRAMES {
            sent.pop_front();
        }
    }
    if pieces.is_none() && Video(shared.clone()).someone_new() {
        // Too big for the oldest client, and whether there is one here is not
        // known yet: wait for the answer rather than shrink for everyone.
        drop(stats);
        if let Some(sender) = shared.senders.borrow().get(&track) {
            sender.broken.set(true);
        }
        return;
    }
    if pieces.is_none() && !key && Video(shared.clone()).everyone_shows().1 {
        // Only a keyframe may be this big.
        drop(stats);
        if let Some(sender) = shared.senders.borrow().get(&track) {
            sender.broken.set(true);
            sender.key();
        }
        return;
    }
    if pieces.is_none() {
        // More pieces than a frame can have. Asking again gets another as
        // big, so ask for a smaller picture.
        if let Some(sender) = shared.senders.borrow().get(&track) {
            // SAFETY: a live handle.
            if unsafe { js_enc_shrink(sender.enc.raw()) } == 1 {
                sender.broken.set(true);
                log(&format!("[call-video] a {} kB frame is too big to send: encoding smaller{}", data.len() / 1000, if key { "" } else { " (not a keyframe)" }));
                return;
            }
        }
    }
    let whole = pieces.is_some_and(|pieces| {
        let mut queue = shared.queue.clone();
        let count = pieces.len() as u64;
        let all = pieces.into_iter().all(|p| queue.try_send(p).is_ok());
        if all {
            stats.datagrams_sent += count;
        }
        all
    });
    if whole {
        stats.frames_sent += 1;
        stats.keys_sent += key as u64;
    } else {
        // The far ends will lose this frame and everything after it, so make
        // the next one something they can start again from.
        stats.frames_dropped += 1;
        drop(stats);
        if let Some(sender) = shared.senders.borrow().get(&track) {
            sender.broken.set(true);
            sender.key();
        }
    }
}

/// One line of counters for the page.
pub fn summary(s: VideoStats) -> String {
    let camera = if s.width == 0 { "camera off".to_string() } else { format!("camera {}×{}", s.width, s.height) };
    let screen = if s.screen_width == 0 {
        String::new()
    } else {
        format!(" · screen {}×{}", s.screen_width, s.screen_height)
    };
    format!(
        "{camera}{screen} · frames sent {} (keys {}) · dropped {} · video datagrams {} · frames shown {} · keyframes asked for {} · lip-sync hold {:.0} ms",
        s.frames_sent, s.keys_sent, s.frames_dropped, s.datagrams_sent, s.frames_shown, s.keys_asked, s.sync_hold_ms,
    )
}

stylesheet! {
    /// A player fills whatever cell the layout gives it.
    pub Player<IdeaThemeRef> {
        base(t) {
            width: Length::pct(100.0),
            height: Length::pct(100.0),
            border_radius: t.radius.md(),
            background: t.color.text(),
        }
    }
}

/// A `<video>` playing `stream`, filling its cell. Cameras `cover` the cell;
/// a screen share is `contain`ed, because cropping someone's slides loses
/// what they are showing.
pub fn player(stream: MediaStream, screen: bool) -> Element {
    video_sdk::Video(video_sdk::VideoProps {
        source: video_sdk::stream(stream),
        autoplay: true,
        // Sound comes through the voice path; a captured canvas has none, and
        // the local preview must not play our own mic back.
        muted: true,
        controls: false,
        loop_playback: false,
        object_fit: if screen { video_sdk::ObjectFit::Contain } else { video_sdk::ObjectFit::Cover },
        on_first_frame: None,
    })
    .with_style(|| StyleApplication::new(Player::sheet()))
    .into()
}

/// The page's `performance.now()` — the clock capture times, the audio clock
/// and the decoder's queue are all on. Not `Date.now()`, which is a different
/// clock altogether.
fn now_ms() -> f64 {
    thread_local! {
        static CLOCK: Option<web_sys::Performance> = web_sys::window().and_then(|w| w.performance());
    }
    CLOCK.with(|c| c.as_ref().map(|p| p.now()).unwrap_or(0.0))
}

fn log(message: &str) {
    web_sys::console::log_1(&message.into());
}
