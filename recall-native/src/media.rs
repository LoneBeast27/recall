//! Native video preview: an MFPlay player in a child window, audio from WinMM stems.
//! Window/COM glue and PROPVARIANT helpers live here; open/prime in `media_player.rs`,
//! transport and diagnostics in `media_transport.rs`.
use std::cell::Cell;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, InvalidateRect, PAINTSTRUCT, UpdateWindow,
};
use windows::Win32::Media::MediaFoundation::{
    IMFMediaSource, IMFPMediaItem, IMFPMediaPlayer, IMFPMediaPlayerCallback, IMFPMediaPlayerCallback_Impl,
    MF_MT_MAJOR_TYPE, MFMediaType_Video, MFP_EVENT_HEADER, MFP_EVENT_TYPE_ERROR,
    MFP_EVENT_TYPE_MEDIAITEM_CREATED, MFP_EVENT_TYPE_MEDIAITEM_SET, MFP_MEDIAITEM_CREATED_EVENT,
    MFP_MEDIAPLAYER_STATE,
    MFP_MEDIAPLAYER_STATE_EMPTY, MFP_MEDIAPLAYER_STATE_PAUSED, MFP_MEDIAPLAYER_STATE_PLAYING,
    MFP_MEDIAPLAYER_STATE_SHUTDOWN, MFP_MEDIAPLAYER_STATE_STOPPED, MFP_POSITIONTYPE_100NS,
};
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Com::CoUninitialize;
use windows::Win32::System::Variant::{VT_CLSID, VT_I8};
use windows::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, DefWindowProcW, DestroyWindow, GWLP_USERDATA, GWLP_WNDPROC,
    GetWindowLongPtrW, SetWindowLongPtrW, WM_PAINT, WM_SIZE, WNDPROC,
};
use windows_core::implement;

use crate::audio::AudioMixer;
use crate::audio::stream::LiveSound;
use crate::services::library::mp4_map::ClipMap;
use crate::services::storage::fill::ClipFill;

static MEDIA_FOUNDATION: OnceLock<Result<(), String>> = OnceLock::new();

/// Where a file's picture ends: (track end, start of the last frame).
pub type VideoLimits = (Option<f64>, Option<f64>);

#[derive(Clone, Debug)]
pub struct PreviewTrack {
    pub stream_index: usize,
    pub path: String,
    pub gain_db: f64,
    pub muted: bool,
}

#[derive(Default)]
struct MediaStatus {
    ready: std::sync::atomic::AtomicBool,
    error: Mutex<Option<String>>,
}

#[derive(Default)]
struct PreviewWindowState {
    player: Mutex<Option<IMFPMediaPlayer>>,
    presentable: AtomicBool,
    updating: AtomicBool,
    previous_proc: AtomicIsize,
    paint_count: AtomicU64,
    update_count: AtomicU64,
    update_error: Mutex<Option<String>>,
}

impl PreviewWindowState {
    fn update_video(&self) {
        if !self.presentable.load(Ordering::Acquire) {
            return;
        }
        // UpdateVideo is a cross-apartment COM call whose modal wait pumps messages and
        // can deliver WM_PAINT back into this window re-entrantly. Never hold the lock
        // across it (std Mutex is not re-entrant: that deadlocked the UI thread), and
        // drop nested repaints while one is in flight.
        if self.updating.swap(true, Ordering::AcqRel) {
            return;
        }
        let player = self.player.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let result = player.map(|player| unsafe { player.UpdateVideo() });
        self.updating.store(false, Ordering::Release);
        if let Some(result) = result {
            match result {
                Ok(()) => {
                    self.update_count.fetch_add(1, Ordering::Relaxed);
                    *self.update_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
                }
                Err(error) => {
                    *self.update_error.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some(format!("could not repaint native video: {error}"));
                }
            }
        }
    }
}

unsafe extern "system" fn preview_window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let state_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const PreviewWindowState;
    let state = unsafe { state_ptr.as_ref() };
    match message {
        WM_PAINT => {
            let mut paint = PAINTSTRUCT::default();
            unsafe { BeginPaint(hwnd, &mut paint) };
            if let Some(state) = state {
                state.paint_count.fetch_add(1, Ordering::Relaxed);
                state.update_video();
            }
            unsafe { EndPaint(hwnd, &paint) };
            LRESULT(0)
        }
        WM_SIZE => {
            if let Some(state) = state {
                state.update_video();
            }
            call_previous_window_proc(state, hwnd, message, wparam, lparam)
        }
        _ => call_previous_window_proc(state, hwnd, message, wparam, lparam),
    }
}

fn call_previous_window_proc(
    state: Option<&PreviewWindowState>,
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let previous = state.map_or(0, |state| state.previous_proc.load(Ordering::Acquire));
    if previous == 0 {
        unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
    } else {
        let previous: WNDPROC = Some(unsafe { std::mem::transmute(previous) });
        unsafe { CallWindowProcW(previous, hwnd, message, wparam, lparam) }
    }
}

#[implement(IMFPMediaPlayerCallback)]
struct MediaCallback {
    status: Arc<MediaStatus>,
}

#[allow(non_snake_case)]
impl IMFPMediaPlayerCallback_Impl for MediaCallback_Impl {
    fn OnMediaPlayerEvent(&self, event: *const MFP_EVENT_HEADER) {
        let Some(event) = (unsafe { event.as_ref() }) else {
            return;
        };
        // A pause that lands after the session stopped at end of stream is harmless.
        const MF_E_SESSION_PAUSEWHILESTOPPED: i32 = 0xC00D36FC_u32 as i32;
        if event.hrEvent.0 == MF_E_SESSION_PAUSEWHILESTOPPED {
            return;
        }
        if event.hrEvent.is_err() || event.eEventType == MFP_EVENT_TYPE_ERROR {
            self.status
                .ready
                .store(false, std::sync::atomic::Ordering::Release);
            *self.status.error.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!(
                "Media Foundation preview failed (HRESULT 0x{:08x})",
                event.hrEvent.0 as u32
            ));
        } else if event.eEventType == MFP_EVENT_TYPE_MEDIAITEM_CREATED {
            let created = unsafe { &*(event as *const MFP_EVENT_HEADER).cast::<MFP_MEDIAITEM_CREATED_EVENT>() };
            if let Err(error) = set_picture_only_item(event, created) {
                *self.status.error.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(format!("could not open native video preview: {error}"));
            }
        } else if event.eEventType == MFP_EVENT_TYPE_MEDIAITEM_SET {
            self.status
                .ready
                .store(true, std::sync::atomic::Ordering::Release);
        }
    }
}

/// Hands the player the new clip with only its picture selected: the sound comes from the
/// stems, and a selected sound stream that ends before the picture makes Media Foundation fail
/// every seek past the sound's end (0x80004005, or the picture falls back to 0).
fn set_picture_only_item(event: &MFP_EVENT_HEADER, created: &MFP_MEDIAITEM_CREATED_EVENT) -> windows_core::Result<()> {
    let empty = || windows_core::Error::from(windows::Win32::Foundation::E_POINTER);
    let item = created.pMediaItem.as_ref().ok_or_else(empty)?;
    let player = event.pMediaPlayer.as_ref().ok_or_else(empty)?;
    for stream in 0..unsafe { item.GetNumberOfStreams() }? {
        if !stream_is_video(item, stream)? {
            unsafe { item.SetStreamSelection(stream, false) }?;
        }
    }
    unsafe { player.SetMediaItem(item) }
}

fn stream_is_video(item: &IMFPMediaItem, stream: u32) -> windows_core::Result<bool> {
    let value = unsafe { item.GetStreamAttribute(stream, &MF_MT_MAJOR_TYPE) }?;
    let inner: &PROPVARIANT_0_0 = unsafe { &value.Anonymous.Anonymous };
    Ok(inner.vt == VT_CLSID && unsafe { inner.Anonymous.puuid.as_ref() } == Some(&MFMediaType_Video))
}

pub struct NativePreview {
    /// The app window the video sits in: a fresh player is made in it ([`NativePreview::fresh`]).
    parent: isize,
    window: HWND,
    window_state: Box<PreviewWindowState>,
    player: Option<IMFPMediaPlayer>,
    callback: Option<IMFPMediaPlayerCallback>,
    media_status: Arc<MediaStatus>,
    audio: AudioMixer,
    has_audio: bool,
    /// The sound failed for this clip and the picture plays on (`media_sound.rs`).
    sound: sound::SoundFallback,
    com_initialized: bool,
    /// When the picture is re-seeked to follow the sound, and to where (`drift_guard.rs`).
    drift_guard: crate::drift_guard::DriftGuard,
    /// Times the video was re-seeked to follow the audio clock (test trace).
    pub(crate) drift_seeks: Cell<u32>,
    /// Times drift corrections ran [`crate::drift_guard::STREAK_WORTH_LOGGING`] in a row without
    /// the picture keeping step (player log).
    pub(crate) drift_streaks: Cell<u32>,
    /// Last audio-clock reading and when it last changed (stall detection while playing).
    pub(crate) audio_seen: Cell<(f64, Instant)>,
    pub(crate) audio_restarted: Cell<Instant>,
    /// Times the audio clock stalled and was restarted at the video time (test trace).
    pub(crate) audio_stalls: Cell<u32>,
    /// Sends Play again when the picture sits paused under a playing sound clock.
    picture_guard: crate::picture_guard::PictureGuard,
    /// Times the picture was found paused under playing sound and played again (test trace).
    pub(crate) picture_replays: Cell<u32>,
    observed_media_ready: bool,
    observed_ready: bool,
    observed_error: Option<String>,
    prime_started: Option<Instant>,
    /// Where the open file's video track ends: its last frame can stay up long after it starts.
    video_end: Option<f64>,
    /// Where the last frame starts, when the file says.
    last_frame: Option<f64>,
    /// Without sound the clock is the video player's: where the playhead rests past the picture.
    rest: Cell<Option<f64>>,
    /// The picture time last sent to the player while it is not playing. Sending the same time
    /// again makes Media Foundation start that seek over, so a pause or play that follows a seek
    /// to the same spot sends nothing (`place_video`). Cleared when playback starts.
    placed: transport::Placed,
    /// The picture time a pause rested on (`media_pause.rs`): the next play starts the sound
    /// from the frame still on screen. Cleared by a seek, a play and a new clip.
    held: Cell<Option<f64>>,
    /// The clip is playing from its SSD fill (`media_player.rs`).
    stream: Option<StreamMedia>,
    /// A picture opened ahead of its clip's details ([`NativePreview::open_picture`]): the path,
    /// and whether that player failed before the clip claimed it.
    primed: Option<String>,
    prime_failed: bool,
    /// The start-up warm-up player is open: since when, and its marker file (`media_picture.rs`).
    warming: Option<(Instant, std::path::PathBuf)>,
}

/// What a clip that is still loading plays from. Built off the UI thread (`clip_open.rs`).
pub struct StreamMedia {
    pub fill: ClipFill,
    pub map: Arc<ClipMap>,
    pub video: SourceHandle,
    pub sound: Option<Arc<LiveSound>>,
    /// The picture comes from the clip's light copy on the SSD (`storage::light_copy`), not the
    /// fill: it never waits for the drive, and full resolution takes over once the fill is done.
    pub light: bool,
}

impl StreamMedia {
    /// Ends a clip nobody will play: its copy, its decoder and its source.
    pub fn shut(self) {
        self.fill.cancel();
        if let Some(sound) = &self.sound {
            sound.stop();
        }
        let _ = unsafe { self.video.0.Shutdown() };
    }
}

/// A media source crossing threads (Media Foundation sources are free-threaded).
pub struct SourceHandle(pub IMFMediaSource);
unsafe impl Send for SourceHandle {}

#[path = "media_player.rs"]
mod player;
#[path = "media_picture.rs"]
mod picture;
#[path = "media_stream.rs"]
mod stream;
pub(crate) use stream::{open_file_source, open_source};
#[path = "media_pause.rs"]
mod pause;
#[path = "media_transport.rs"]
mod transport;
#[path = "media_sound.rs"]
mod sound;
pub use sound::SoundNotice;

impl Drop for NativePreview {
    fn drop(&mut self) {
        self.closing();
        self.end_stream();
        *self
            .window_state
            .player
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        if let Some(player) = self.player.take() {
            let _ = unsafe { player.Shutdown() };
        }
        self.shut_stream_source();
        self.callback = None;
        let previous_proc = self.window_state.previous_proc.load(Ordering::Acquire);
        unsafe {
            if previous_proc != 0 {
                SetWindowLongPtrW(self.window, GWLP_WNDPROC, previous_proc);
            }
            SetWindowLongPtrW(self.window, GWLP_USERDATA, 0);
        }
        let _ = unsafe { DestroyWindow(self.window) };
        if self.com_initialized {
            unsafe { CoUninitialize() };
        }
    }
}

fn redraw_video_window(window: HWND, state: &PreviewWindowState) {
    state.update_video();
    unsafe {
        InvalidateRect(Some(window), None, false);
        UpdateWindow(window);
    }
}

fn rect_json(rect: RECT) -> serde_json::Value {
    serde_json::json!({
        "left": rect.left,
        "top": rect.top,
        "right": rect.right,
        "bottom": rect.bottom,
        "width": rect.right - rect.left,
        "height": rect.bottom - rect.top,
    })
}

fn player_state_name(state: MFP_MEDIAPLAYER_STATE) -> &'static str {
    if state == MFP_MEDIAPLAYER_STATE_EMPTY {
        "empty"
    } else if state == MFP_MEDIAPLAYER_STATE_STOPPED {
        "stopped"
    } else if state == MFP_MEDIAPLAYER_STATE_PLAYING {
        "playing"
    } else if state == MFP_MEDIAPLAYER_STATE_PAUSED {
        "paused"
    } else if state == MFP_MEDIAPLAYER_STATE_SHUTDOWN {
        "shutdown"
    } else {
        "unknown"
    }
}

/// The latest time the video may be asked to show. A seek at or past the start of the video
/// track's last frame ends the MFPlay session: the position falls to 0 and later seeks can be
/// ignored, which froze the picture. So the picture stops just before it, one frame short at
/// worst, however long the file holds that frame (a stream-copied cut can hold it for 0.5 s).
fn video_time(seconds: f64, last_frame: Option<f64>) -> f64 {
    const BEFORE_LAST: f64 = 0.002;
    match last_frame {
        Some(last) if last > BEFORE_LAST => seconds.min(last - BEFORE_LAST),
        _ => seconds,
    }
}

fn set_player_position(player: &IMFPMediaPlayer, seconds: f64) -> Result<(), String> {
    let ticks = (seconds.max(0.0) * 10_000_000.0)
        .round()
        .min(i64::MAX as f64) as i64;
    let value = propvariant_i64(ticks);
    unsafe { player.SetPosition(&MFP_POSITIONTYPE_100NS, &value) }
        .map_err(|error| format!("could not seek native video: {error}"))
}

fn player_position(player: &IMFPMediaPlayer) -> Result<f64, String> {
    let value = unsafe { player.GetPosition(&MFP_POSITIONTYPE_100NS) }
        .map_err(|error| format!("could not read native video position: {error}"))?;
    let inner: &PROPVARIANT_0_0 = unsafe { &value.Anonymous.Anonymous };
    if inner.vt != VT_I8 {
        return Err(format!(
            "native video returned unexpected position type {}",
            inner.vt.0
        ));
    }
    let ticks = unsafe { inner.Anonymous.hVal };
    Ok(ticks as f64 / 10_000_000.0)
}

pub(crate) fn propvariant_i64(value: i64) -> PROPVARIANT {
    PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_I8,
                Anonymous: PROPVARIANT_0_0_0 { hVal: value },
                ..Default::default()
            }),
        },
    }
}

fn normalize_windows_path(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        path.to_owned()
    }
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_extended_drive_prefix_for_mfplay() {
        assert_eq!(normalize_windows_path(r"\\?\C:\video.mp4"), r"C:\video.mp4");
    }

    #[test]
    fn converts_extended_unc_prefix_for_mfplay() {
        assert_eq!(
            normalize_windows_path(r"\\?\UNC\server\share\video.mp4"),
            r"\\server\share\video.mp4"
        );
    }

    #[test]
    fn video_seeks_stop_before_the_last_frame() {
        // Stream-copied cut: the last frame starts at 10.444009 s, the track ends at 10.977354 s.
        let last = Some(10.444009);
        assert!((video_time(10.977354, last) - 10.442009).abs() < 1e-9);
        assert!(video_time(10.444009, last) < 10.444009);
        assert_eq!(video_time(5.0, last), 5.0);
        assert_eq!(video_time(10.453, None), 10.453);
        assert_eq!(video_time(0.0, Some(0.001)), 0.0);
    }

    #[test]
    fn builds_signed_100ns_position_variant() {
        let value = propvariant_i64(12_345);
        let inner: &PROPVARIANT_0_0 = unsafe { &value.Anonymous.Anonymous };
        assert_eq!(inner.vt, VT_I8);
        assert_eq!(unsafe { inner.Anonymous.hVal }, 12_345);
    }
}
