//! The native arm: no video yet. Voice works natively; a native VP8 encoder and decoder (and Android's screen capture) are still
//! to be wired, so here a call sends no video, drops the video it receives, and says so when asked to turn a camera or a share on.
//! The API is the web arm's, so the session above is the same code on both.

use std::rc::Rc;

use call_proto::video::Fragment;

/// Video datagrams the send queue holds (the web arm's figure, kept so the session sizes its queue the same).
pub const SEND_QUEUE: usize = call_proto::video::MAX_KEY_FRAGMENTS + 64;
/// The longest a decoded frame is held for lip sync, in ms.
pub const MAX_HOLD_MS: f64 = 600.0;

const NOT_YET: &str = "video is not available in this app yet (voice is)";

/// Counters for the page. Cumulative unless noted.
#[derive(Debug, Default, Clone, Copy)]
pub struct VideoStats {
    pub frames_sent: u64,
    pub keys_sent: u64,
    pub frames_dropped: u64,
    pub datagrams_sent: u64,
    pub screen_codec: u8,
    pub screen_hardware: bool,
    pub frames_shown: u64,
    pub keys_asked: u64,
    pub sync_hold_ms: f64,
    pub share_delay_ms: f64,
    pub screen_width: u32,
    pub screen_height: u32,
    pub width: u32,
    pub height: u32,
}

/// What a screen share is sent at (kept for the API; nothing is shared natively yet).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScreenQuality {
    pub height: u32,
    pub fps: u32,
}

impl ScreenQuality {
    pub fn new(height: u32, fps: u32) -> ScreenQuality {
        ScreenQuality { height: if height >= 1080 { 1080 } else { 720 }, fps: if fps >= 60 { 60 } else if fps >= 30 { 30 } else { 15 } }
    }
}

/// The call's video: nothing, natively, for now. Cheap to clone.
#[derive(Clone)]
pub struct Video;

impl Video {
    pub fn new(_datagrams: futures::channel::mpsc::Sender<Vec<u8>>, _control: Rc<dyn Fn(String)>, _payload: usize) -> Video {
        Video
    }
    pub fn camera_on(&self) -> bool {
        false
    }
    pub fn screen_on(&self) -> bool {
        false
    }
    pub async fn set_camera(&self, on: bool) -> Result<(), String> {
        if on { Err(NOT_YET.to_string()) } else { Ok(()) }
    }
    pub async fn set_screen(&self, on: bool) -> Result<(), String> {
        if on { Err(NOT_YET.to_string()) } else { Ok(()) }
    }
    pub fn screen_ended(&self) -> bool {
        false
    }
    pub fn set_screen_quality(&self, _quality: ScreenQuality) {}
    pub fn set_screen_options(&self, _height: u32, _fps: u32) {}
    pub fn set_screen_smooth(&self, _smooth: bool) {}
    pub fn bitrate_range(&self) -> (u32, u32) {
        (0, 0)
    }
    pub fn bitrate(&self) -> u32 {
        0
    }
    pub fn set_bitrate(&self, _total: u32) {}
    pub fn stats(&self) -> VideoStats {
        VideoStats::default()
    }
    pub fn on_fragment(&self, _from: u32, _fragment: Fragment<'_>) {}
    pub fn set_audio_clock(&self, _id: u32, _audio_track: u8, _clock: av_sync::AudioClock) {}
    pub fn on_control(&self, _text: &str) -> bool {
        false
    }
    pub fn left(&self, _id: u32) {}
}
