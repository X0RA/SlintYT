//! All synchronous mpv commands and property reads run on this worker, never
//! on Slint's rendering thread. Each load gets its own event client and epoch.
use crate::{AppState, AppWindow};
use libmpv2::{
    Format, Mpv,
    events::{Event, PropertyData},
    mpv_end_file_reason,
};
use slint::{ComponentHandle, Model};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Sender},
    },
    time::{Duration, Instant},
};

pub enum Command {
    Stop(u64),
    Load {
        epoch: u64,
        source: String,
        user_agent: String,
        referer: String,
        position: f64,
        paused: bool,
        speed: f32,
        tracking: Option<Box<(Arc<super::progress::Client>, super::progress::Info)>>,
    },
    Tracking {
        epoch: u64,
        tracking: Option<Box<(Arc<super::progress::Client>, super::progress::Info)>>,
    },
    Toggle(u64, bool),
    Seek(u64, f32),
    SeekAndPlay(u64, f32),
    Volume(u64, f32),
    Speed(u64, f32),
    Mute(u64, bool),
    LoopFile(u64, bool),
    AudioNormalize(u64, bool),
    SetStatsEnabled(bool),
    /// Step one frame, backwards when true. The flag is cleared once the
    /// frame is shown, so a held key never queues a backlog of steps.
    FrameStep(u64, bool, Arc<AtomicBool>),
    Subtitle {
        epoch: u64,
        track: Option<super::subtitles::Track>,
        index: i32,
    },
    Shutdown(Option<tokio::sync::oneshot::Sender<()>>),
    /// A live engine setting from Settings → Video engine, such as `hwdec`.
    SetProperty(String, String),
    /// Which libmpv messages reach the app log: warn, error, info or debug.
    SetLogLevel(&'static str),
}

/// mpv's numeric level of the most verbose message written to the app log.
/// Lower is more severe: error 20, warn 30, info 40, debug 60.
static LOG_LEVEL: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(30);

fn log_level_number(level: &str) -> u32 {
    match level {
        "error" => 20,
        "info" => 40,
        "debug" => 60,
        _ => 30,
    }
}

/// The level requested from libmpv. HTTP errors arrive as warnings, so
/// never ask for less than that.
fn requested_log_level() -> &'static std::ffi::CStr {
    match LOG_LEVEL.load(Ordering::Relaxed) {
        60.. => c"debug",
        40.. => c"info",
        _ => c"warn",
    }
}

pub fn set_log_level(level: &str) {
    LOG_LEVEL.store(log_level_number(level), Ordering::Relaxed);
}

/// Stream URLs carry signed session parameters, so they never reach the log.
fn redact_urls(text: &str) -> String {
    text.split_inclusive(char::is_whitespace)
        .map(|word| {
            let trimmed = word.trim_end();
            if trimmed.contains("://") {
                format!("<url>{}", &word[trimmed.len()..])
            } else {
                word.to_owned()
            }
        })
        .collect()
}

#[derive(Debug, PartialEq)]
pub(super) enum Update {
    Loaded,
    Stats(String),
    Progress(bool),
    ProgressUnavailable(super::progress::Unavailable),
    Paused(bool),
    Position(f64),
    Seeked(f64),
    Speed(f64),
    Quality(StreamQuality),
    Duration(f64),
    Volume(f64),
    Muted(bool),
    Buffering(bool),
    Ended(bool),
    Subtitle { index: i32, note: String },
    Error(libmpv2::Error, Option<u16>),
}

fn playback_error(error: &libmpv2::Error, http_status: Option<u16>) -> String {
    // libmpv's fixed error descriptions contain no media URLs or session data.
    // Do not forward player logs, which can include signed stream URLs.
    let detail = match error {
        libmpv2::Error::Raw(code) => {
            let description = unsafe { libmpv2_sys::mpv_error_string(*code) };
            if description.is_null() {
                format!("mpv error {code}")
            } else {
                let description = unsafe { std::ffi::CStr::from_ptr(description) };
                format!("{} (mpv {code})", description.to_string_lossy())
            }
        }
        _ => format!("mpv {error}"),
    };
    match http_status {
        Some(status) => format!(
            "Playback failed: the video server returned HTTP {status} ({detail}). Retry to get fresh video streams."
        ),
        None => format!("Playback failed: {detail}. Retry to get fresh video streams."),
    }
}

fn recoverable(error: &libmpv2::Error, status: Option<u16>) -> bool {
    status.is_some() || matches!(error, libmpv2::Error::Raw(-13 | -16 | -17))
}

fn http_error_status(message: &str) -> Option<u16> {
    // Only retain a status code from FFmpeg's HTTP errors, never the original
    // log message, which may include signed URLs or other session information.
    let suffix = message.split_once("HTTP error ")?.1;
    let code = suffix.split_ascii_whitespace().next()?;
    if code.len() != 3 || !code.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    code.parse().ok().filter(|code| (400..600).contains(code))
}

pub(super) fn accepts(current: u64, event_epoch: u64, open: bool) -> bool {
    open && current == event_epoch
}

pub(super) fn publish(
    weak: &slint::Weak<AppWindow>,
    current: Arc<AtomicU64>,
    epoch: u64,
    update: Update,
) {
    let _ = weak.upgrade_in_event_loop(move |app| {
        let state = app.global::<AppState>();
        if !accepts(
            current.load(Ordering::Acquire),
            epoch,
            state.get_player_open(),
        ) {
            return;
        }
        let media = matches!(
            update,
            Update::Loaded
                | Update::Paused(_)
                | Update::Ended(_)
                | Update::Duration(_)
                | Update::Speed(_)
        );
        let prefetch = matches!(
            update,
            Update::Loaded
                | Update::Position(_)
                | Update::Duration(_)
                | Update::Seeked(_)
                | Update::Speed(_)
                | Update::Paused(_)
                | Update::Buffering(_)
        );
        if let Update::Position(seconds) = update {
            super::media_keys::position(seconds);
        }
        match update {
            Update::ProgressUnavailable(reason) => {
                state.set_player_progress_note(reason.message().into())
            }
            Update::Progress(ok) => state.set_player_progress_note(
                if ok {
                    ""
                } else {
                    "Could not sync watch progress to YouTube. Retrying…"
                }
                .into(),
            ),
            Update::Loaded => {
                state.set_player_loading(false);
                state.set_player_buffering(false);
            }
            Update::Stats(text) if state.get_player_stats_enabled() => {
                state.set_player_stats_text(text.into())
            }
            Update::Paused(v) => state.set_player_paused(v),
            Update::Position(v) if v.is_finite() => {
                state.set_player_position(v.max(0.) as f32);
                if state.get_sponsorblock_enabled() {
                    state.invoke_player_segment_tick();
                }
            }
            Update::Seeked(v) if v.is_finite() => {
                state.set_player_position(v.max(0.) as f32);
                super::media_keys::seeked(v);
            }
            Update::Speed(v) if v.is_finite() && v > 0. => state.set_player_speed(v as f32),
            Update::Quality(quality) => {
                state.set_player_current_quality(quality.label(state.get_player_twitch()).into())
            }
            Update::Duration(v) if v.is_finite() => {
                if super::resolve::twitch_live_login(&state.get_player_video_id()).is_some() {
                    state.set_player_duration(0.);
                } else {
                    state.set_player_duration(v.max(0.) as f32);
                }
            }
            Update::Muted(v) => state.set_player_muted(v),
            Update::Volume(v) if v.is_finite() => state.set_player_volume(v as f32),
            Update::Buffering(v) => state.set_player_buffering(v),
            Update::Ended(v) => {
                let was_ended = state.get_player_ended();
                state.set_player_ended(v);
                let queue_idx = state.get_queue_index();
                let queue_has_next = queue_idx >= 0
                    && (queue_idx as usize + 1) < state.get_queue_items().row_count();
                let is_custom_queue = state.get_player_playlist_index() < 0 && queue_has_next;
                if v && !was_ended
                    && !state.get_player_loop()
                    && (is_custom_queue
                        || (state.get_playback_autoplay()
                            && (state.get_player_playlist_index() >= 0 || queue_has_next)))
                {
                    state.invoke_player_next();
                }
            }
            Update::Subtitle { index, note } => {
                state.set_player_subtitle_index(index);
                state.set_player_subtitle_note(note.into());
                state.set_player_subtitles_loading(false);
            }
            Update::Error(error, status)
                if !recoverable(&error, status) || !state.invoke_player_recover_stream() =>
            {
                super::fail(&app, &playback_error(&error, status));
            }
            _ => {}
        }
        if prefetch {
            state.invoke_player_prefetch_check();
        }
        if media {
            super::media_keys::refresh(&app);
            super::sleep_inhibitor::refresh(&app);
        }
    });
}

#[cfg(test)]
pub(super) static IDLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
#[cfg(test)]
pub(super) static AUDIO_CHANNELS: std::sync::atomic::AtomicI64 =
    std::sync::atomic::AtomicI64::new(0);

fn stats(engine: &Mpv) -> String {
    let text = |key| {
        engine
            .get_property::<String>(key)
            .unwrap_or_else(|_| "—".into())
    };
    let number = |key, scale: f64| {
        engine
            .get_property::<f64>(key)
            .ok()
            .filter(|v| v.is_finite())
            .map(|v| format!("{:.1}", v / scale))
            .unwrap_or_else(|| "—".into())
    };
    format!(
        "{} × {}   {} fps\nVideo   {}   {} Mb/s\nHW dec  {}\nDrops   {}\nAudio   {}   {} kb/s\nCache   {} s",
        text("video-params/w"),
        text("video-params/h"),
        number("estimated-vf-fps", 1.),
        text("video-codec"),
        number("video-bitrate", 1e6),
        text("hwdec-current"),
        text("frame-drop-count"),
        text("audio-codec-name"),
        number("audio-bitrate", 1000.),
        number("demuxer-cache-duration", 1.)
    )
}

fn stop(engine: &Mpv) -> libmpv2::Result<()> {
    engine.command("stop", &[])?;
    // stop can be acknowledged before unloading finishes. Do not subscribe a
    // new client until the old file has actually left the core.
    let deadline = Instant::now() + Duration::from_secs(3);
    while !engine.get_property::<bool>("idle-active")? {
        if Instant::now() >= deadline {
            return Err(libmpv2::Error::Raw(-1));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    #[cfg(test)]
    IDLE.store(true, Ordering::Release);
    Ok(())
}

fn observer(engine: &Mpv) -> libmpv2::Result<Mpv> {
    // A fresh client has no queued events from the previous file.
    let client = engine.create_client(None)?;
    unsafe {
        libmpv2_sys::mpv_request_log_messages(client.ctx.as_ptr(), requested_log_level().as_ptr());
    }
    for (index, name, format) in [
        (1, "pause", Format::Flag),
        (2, "time-pos", Format::Double),
        (3, "duration", Format::Double),
        (4, "volume", Format::Double),
        (5, "paused-for-cache", Format::Flag),
        (6, "eof-reached", Format::Flag),
        (7, "speed", Format::Double),
        (8, "video-params/w", Format::Int64),
        (9, "video-params/h", Format::Int64),
        (10, "video-format", Format::String),
        (11, "container-fps", Format::Double),
        (12, "mute", Format::Flag),
    ] {
        client.observe_property(name, format, index)?;
    }
    Ok(client)
}

/// What mpv is decoding, for the chip next to the quality menu.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StreamQuality {
    pub resolution: i64,
    pub fps: f64,
    pub codec: String,
}

impl StreamQuality {
    /// YouTube reads "720p · AV1". Every Twitch stream is H.264, so Twitch
    /// reads like its own quality names instead, such as "720p60".
    pub fn label(&self, twitch: bool) -> String {
        if self.resolution <= 0 {
            return String::new();
        }
        let resolution = self.resolution;
        if twitch {
            return match self.fps.round() {
                fps if fps >= 50. => format!("{resolution}p{fps}"),
                _ => format!("{resolution}p"),
            };
        }
        match crate::playback_settings::codec_name(&self.codec) {
            Some(codec) => format!("{resolution}p · {codec}"),
            None => format!("{resolution}p"),
        }
    }
}

fn stream_quality(width: i64, height: i64, fps: f64, codec: &str) -> StreamQuality {
    if width <= 0 || height <= 0 {
        return StreamQuality::default();
    }
    StreamQuality {
        // Match the settings' resolution convention for portrait videos.
        resolution: width.min(height),
        fps: if fps.is_finite() { fps } else { 0. },
        codec: codec.into(),
    }
}

fn current_quality(engine: &Mpv) -> Option<Update> {
    let quality = stream_quality(
        engine.get_property::<i64>("video-params/w").unwrap_or(0),
        engine.get_property::<i64>("video-params/h").unwrap_or(0),
        engine.get_property::<f64>("container-fps").unwrap_or(0.),
        &engine
            .get_property::<String>("video-format")
            .unwrap_or_default(),
    );
    // Preserve the last known quality at EOF, when video properties disappear.
    // A new load explicitly clears it before its property observer is created.
    (quality.resolution > 0).then_some(Update::Quality(quality))
}

/// YouTube throttles open-ended requests for its direct streams, so mpv has to
/// ask for them in the same 10 MiB pieces yt-dlp uses.
const YOUTUBE_REQUEST_BYTES: &str = "10485760";

/// Direct YouTube files only. HLS playlists and Twitch serve small segments.
fn needs_chunked_requests(source: &str) -> bool {
    source.contains(".googlevideo.com/videoplayback")
}

fn set_request_size(engine: &Mpv, source: &str) {
    let chunked = needs_chunked_requests(source);
    // Editing one key keeps any stream-lavf-o the user set in Settings.
    // Older mpv or FFmpeg builds lack these options and just play unchunked.
    let _ = if chunked {
        let option = format!("request_size={YOUTUBE_REQUEST_BYTES}");
        engine.command("change-list", &["stream-lavf-o", "append", &option])
    } else {
        engine.command("change-list", &["stream-lavf-o", "remove", "request_size"])
    };
    let _ = engine.set_property(
        "curl-max-request-size",
        if chunked { YOUTUBE_REQUEST_BYTES } else { "0" },
    );
}

fn seek(
    engine: &Mpv,
    tracker: &mut Option<super::progress::Tracker>,
    seconds: f32,
    play: bool,
) -> libmpv2::Result<()> {
    if let Some(tracker) = tracker {
        tracker.seek(true);
    }
    engine.command("seek", &[&seconds.to_string(), "absolute"])?;
    if play {
        engine.set_property("pause", false)?;
    }
    Ok(())
}

fn sample_progress(engine: &Mpv, tracker: &mut Option<super::progress::Tracker>) {
    if let Some(tracker) = tracker
        && let (Ok(position), Ok(duration)) = (
            engine.get_property::<f64>("time-pos"),
            engine.get_property::<f64>("duration"),
        )
    {
        tracker.observe(
            super::progress::Sample {
                position,
                duration,
                paused: engine.get_property::<bool>("pause").unwrap_or(true),
                buffering: engine
                    .get_property::<bool>("paused-for-cache")
                    .unwrap_or(true),
                speed: engine.get_property::<f64>("speed").unwrap_or(1.),
            },
            Instant::now(),
        );
    }
}

fn make_tracker(
    tracking: Option<Box<(Arc<super::progress::Client>, super::progress::Info)>>,
    weak: &slint::Weak<AppWindow>,
    current: &Arc<AtomicU64>,
    epoch: u64,
    runtime: &tokio::runtime::Handle,
    tasks: &super::progress::Tasks,
) -> Option<super::progress::Tracker> {
    let (client, info) = *tracking?;
    let status_weak = weak.clone();
    let status_current = current.clone();
    super::progress::Tracker::new(client, info, runtime.clone(), tasks, move |ok| {
        publish(
            &status_weak,
            status_current.clone(),
            epoch,
            match ok {
                Ok(()) => Update::Progress(true),
                Err(super::progress::Unavailable::Transient) => Update::Progress(false),
                Err(reason) => Update::ProgressUnavailable(reason),
            },
        );
    })
}

pub fn start(
    app: &AppWindow,
    engine: Arc<Mpv>,
    current: Arc<AtomicU64>,
    runtime: tokio::runtime::Handle,
    tasks: super::progress::Tasks,
) -> Sender<Command> {
    let (sender, receiver) = mpsc::channel();
    let weak = app.as_weak();
    std::thread::spawn(move || {
        let mut events: Option<(u64, Mpv, Option<u16>)> = None;
        let mut loaded = false;
        let mut seeking = false;
        let mut pending_seek = None;
        let mut subtitle = None;
        let mut tracker: Option<super::progress::Tracker> = None;
        let mut stats_enabled = false;
        let mut stats_sampled = None;
        let mut sampled = Instant::now();
        let mut shutdown = None;
        loop {
            let command = if events.is_some() {
                receiver.recv_timeout(Duration::from_millis(10))
            } else {
                receiver
                    .recv()
                    .map_err(|_| mpsc::RecvTimeoutError::Disconnected)
            };
            match command {
                Ok(Command::SetStatsEnabled(enabled)) => {
                    stats_enabled = enabled;
                    stats_sampled = None;
                }
                Ok(Command::Shutdown(done)) => {
                    shutdown = done;
                    break;
                }
                Ok(Command::SetProperty(name, value)) => {
                    // Rejected values keep mpv's previous setting.
                    let _ = engine.set_property(name.as_str(), value.as_str());
                }
                Ok(Command::SetLogLevel(level)) => {
                    set_log_level(level);
                    if let Some((_, client, _)) = &events {
                        unsafe {
                            libmpv2_sys::mpv_request_log_messages(
                                client.ctx.as_ptr(),
                                requested_log_level().as_ptr(),
                            );
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Ok(command) => {
                    let step = match &command {
                        Command::FrameStep(_, _, pending) => Some(pending.clone()),
                        _ => None,
                    };
                    let epoch = match &command {
                        Command::Stop(e)
                        | Command::Load { epoch: e, .. }
                        | Command::Toggle(e, _)
                        | Command::Seek(e, _)
                        | Command::SeekAndPlay(e, _)
                        | Command::Volume(e, _)
                        | Command::Speed(e, _)
                        | Command::LoopFile(e, _)
                        | Command::AudioNormalize(e, _)
                        | Command::Mute(e, _)
                        | Command::FrameStep(e, _, _) => *e,
                        Command::Subtitle { epoch, .. } | Command::Tracking { epoch, .. } => *epoch,
                        Command::SetStatsEnabled(_)
                        | Command::Shutdown(_)
                        | Command::SetProperty(..)
                        | Command::SetLogLevel(_) => unreachable!(),
                    };
                    if current.load(Ordering::Acquire) != epoch {
                        if let Some(pending) = step {
                            pending.store(false, Ordering::Release);
                        }
                        continue;
                    }
                    if loaded {
                        sample_progress(&engine, &mut tracker);
                    }
                    let result = match command {
                        Command::Stop(_) => {
                            pending_seek = None;
                            tracker = None;
                            events = None;
                            loaded = false;
                            seeking = false;
                            subtitle = None;
                            stop(&engine)
                        }
                        Command::Load {
                            source,
                            user_agent,
                            referer,
                            position,
                            paused,
                            speed,
                            tracking,
                            ..
                        } => {
                            tracker = None;
                            events = None;
                            loaded = false;
                            seeking = false;
                            subtitle = None;
                            (|| {
                                stop(&engine)?;
                                if current.load(Ordering::Acquire) != epoch {
                                    return Ok(());
                                }
                                engine.set_property("user-agent", user_agent.as_str())?;
                                engine.set_property("referrer", referer.as_str())?;
                                engine
                                    .set_property("start", position.max(0.).to_string().as_str())?;
                                engine.set_property("pause", paused)?;
                                engine.set_property("speed", f64::from(speed))?;
                                engine.set_property("sid", "no")?;
                                set_request_size(&engine, &source);
                                let client = observer(&engine)?;
                                #[cfg(test)]
                                AUDIO_CHANNELS.store(0, Ordering::Release);
                                engine.command("loadfile", &[&source, "replace"])?;
                                events = Some((epoch, client, None));
                                tracker = make_tracker(
                                    tracking, &weak, &current, epoch, &runtime, &tasks,
                                );
                                if tracker.is_none() {
                                    tracker =
                                        Some(super::progress::Tracker::pending(runtime.clone()));
                                }
                                #[cfg(test)]
                                IDLE.store(false, Ordering::Release);
                                Ok(())
                            })()
                        }
                        Command::Volume(_, volume) => {
                            engine.set_property("volume", f64::from(volume))
                        }
                        Command::LoopFile(_, enabled) => {
                            engine.set_property("loop-file", if enabled { "inf" } else { "no" })
                        }
                        Command::AudioNormalize(_, enabled) => {
                            engine.set_property("af", if enabled { "lavfi=[loudnorm]" } else { "" })
                        }
                        Command::Speed(_, speed) => engine.set_property("speed", f64::from(speed)),
                        Command::Mute(_, muted) => engine.set_property("mute", muted),
                        Command::Seek(_, seconds) | Command::SeekAndPlay(_, seconds) if !loaded => {
                            pending_seek =
                                Some((epoch, seconds, matches!(command, Command::SeekAndPlay(..))));
                            Ok(())
                        }
                        _ if events.as_ref().is_none_or(|(e, _, _)| *e != epoch) => Ok(()),
                        Command::Tracking { tracking, .. } => {
                            let replacement =
                                make_tracker(tracking, &weak, &current, epoch, &runtime, &tasks);
                            if super::progress::Tracker::attach(&mut tracker, replacement) {
                                publish(&weak, current.clone(), epoch, Update::Progress(true));
                            }
                            if loaded {
                                sample_progress(&engine, &mut tracker);
                            }
                            Ok(())
                        }
                        Command::Toggle(_, replay) => {
                            if replay {
                                if let Some(tracker) = &mut tracker {
                                    tracker.seek(true);
                                }
                                engine
                                    .command("seek", &["0", "absolute"])
                                    .and_then(|()| engine.set_property("pause", false))
                            } else {
                                engine.command("cycle", &["pause"])
                            }
                        }
                        Command::Seek(_, seconds) | Command::SeekAndPlay(_, seconds) => seek(
                            &engine,
                            &mut tracker,
                            seconds,
                            matches!(command, Command::SeekAndPlay(..)),
                        ),
                        Command::FrameStep(_, back, _) => {
                            if back && let Some(tracker) = &mut tracker {
                                tracker.seek(true);
                            }
                            let before = engine.get_property::<f64>("time-pos").ok();
                            let result = engine.command(
                                if back {
                                    "frame-back-step"
                                } else {
                                    "frame-step"
                                },
                                &[],
                            );
                            // mpv returns before the frame is shown. Wait for it,
                            // so a held key never queues steps that run on after
                            // release, and a back step's seek is not cancelled.
                            let deadline = Instant::now()
                                + Duration::from_millis(if back { 1000 } else { 250 });
                            while result.is_ok()
                                && Instant::now() < deadline
                                && engine.get_property::<f64>("time-pos").ok() == before
                            {
                                std::thread::sleep(Duration::from_millis(1));
                            }
                            result
                        }
                        Command::Subtitle { track, index, .. } => {
                            subtitle = Some((track, index));
                            Ok(())
                        }
                        Command::SetStatsEnabled(_)
                        | Command::Shutdown(_)
                        | Command::SetProperty(..)
                        | Command::SetLogLevel(_) => unreachable!(),
                    };
                    if let Err(error) = result {
                        publish(&weak, current.clone(), epoch, Update::Error(error, None));
                    }
                    if let Some(pending) = step {
                        pending.store(false, Ordering::Release);
                    }
                }
            }
            if loaded && sampled.elapsed() >= Duration::from_millis(200) {
                sample_progress(&engine, &mut tracker);
                sampled = Instant::now();
            }
            let mut idle = false;
            if let Some((epoch, client, http_status)) = events.as_mut() {
                if stats_enabled
                    && loaded
                    && stats_sampled.is_none_or(|t: Instant| t.elapsed() >= Duration::from_secs(1))
                {
                    publish(
                        &weak,
                        current.clone(),
                        *epoch,
                        Update::Stats(stats(&engine)),
                    );
                    stats_sampled = Some(Instant::now());
                }
                for _ in 0..64 {
                    let Some(event) = client.wait_event(0.) else {
                        break;
                    };
                    if matches!(&event, Ok(Event::EndFile(_)) | Err(_)) {
                        idle = engine.get_property::<bool>("idle-active").unwrap_or(false);
                    }
                    let update = match event {
                        #[cfg(test)]
                        Ok(Event::AudioReconfig) => {
                            AUDIO_CHANNELS.store(
                                engine
                                    .get_property::<i64>("audio-params/channel-count")
                                    .unwrap_or(0),
                                Ordering::Release,
                            );
                            None
                        }
                        Ok(Event::LogMessage {
                            prefix,
                            level,
                            text,
                            log_level,
                        }) => {
                            if log_level <= LOG_LEVEL.load(Ordering::Relaxed) {
                                eprint!("mpv [{prefix}] {level}: {}", redact_urls(text));
                            }
                            if let Some(status) = http_error_status(text) {
                                *http_status = Some(status);
                            }
                            None
                        }
                        Ok(Event::Seek) => {
                            seeking = true;
                            // Also fires for our own seeks; the tracker ignores the repeat.
                            if let Some(tracker) = &mut tracker {
                                tracker.seek(false);
                            }
                            None
                        }
                        Ok(Event::PlaybackRestart) => {
                            if let Some(tracker) = &mut tracker {
                                tracker.restarted();
                            }
                            if std::mem::take(&mut seeking) {
                                engine
                                    .get_property::<f64>("time-pos")
                                    .ok()
                                    .map(Update::Seeked)
                            } else {
                                None
                            }
                        }
                        Ok(Event::FileLoaded) => {
                            loaded = true;
                            *http_status = None;
                            #[cfg(test)]
                            AUDIO_CHANNELS.store(
                                engine
                                    .get_property::<i64>("audio-params/channel-count")
                                    .unwrap_or(0),
                                Ordering::Release,
                            );
                            if let Some((requested_epoch, seconds, play)) = pending_seek.take()
                                && requested_epoch == *epoch
                            {
                                match seek(&engine, &mut tracker, seconds, play) {
                                    Ok(()) => Some(Update::Loaded),
                                    Err(error) => Some(Update::Error(error, None)),
                                }
                            } else {
                                Some(Update::Loaded)
                            }
                        }
                        Ok(Event::PropertyChange { name, change, .. }) => match (name, change) {
                            ("pause", PropertyData::Flag(v)) => Some(Update::Paused(v)),
                            ("time-pos", PropertyData::Double(v)) => Some(Update::Position(v)),
                            ("speed", PropertyData::Double(v)) => Some(Update::Speed(v)),
                            ("duration", PropertyData::Double(v)) => Some(Update::Duration(v)),
                            ("mute", PropertyData::Flag(v)) => Some(Update::Muted(v)),
                            ("volume", PropertyData::Double(v)) => Some(Update::Volume(v)),
                            ("paused-for-cache", PropertyData::Flag(v)) => {
                                Some(Update::Buffering(v))
                            }
                            ("eof-reached", PropertyData::Flag(v)) => Some(Update::Ended(v)),
                            (
                                "video-params/w" | "video-params/h" | "video-format"
                                | "container-fps",
                                _,
                            ) => current_quality(&engine),
                            _ => None,
                        },
                        Ok(Event::EndFile(reason)) if reason == mpv_end_file_reason::Eof => {
                            Some(Update::Ended(true))
                        }
                        Err(error) => Some(Update::Error(error, *http_status)),
                        _ => None,
                    };
                    if let Some(update) = update {
                        if matches!(update, Update::Ended(true) | Update::Error(_, _)) {
                            sample_progress(&engine, &mut tracker);
                            if let Some(tracker) = &mut tracker {
                                tracker.flush(true);
                            }
                        }
                        publish(&weak, current.clone(), *epoch, update);
                    }
                }
                if loaded
                    && current.load(Ordering::Acquire) == *epoch
                    && let Some((track, index)) = subtitle.take()
                {
                    let update = match super::subtitles::select(&engine, track.as_ref()) {
                        Ok(()) => Update::Subtitle {
                            index,
                            note: String::new(),
                        },
                        Err(_) => {
                            let _ = engine.set_property("sid", "no");
                            Update::Subtitle { index: 0, note: "Could not load subtitles. Try another track or refresh streams.".into() }
                        }
                    };
                    publish(&weak, current.clone(), *epoch, update);
                }
            }
            if idle {
                loaded = false;
                events = None;
                tracker = None;
            }
        }
        sample_progress(&engine, &mut tracker);
        drop(tracker);
        drop(events);
        let _ = stop(&engine);
        if let Some(done) = shutdown {
            let _ = done.send(());
        }
    });
    sender
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logged_mpv_messages_never_contain_links_and_levels_map() {
        assert_eq!(
            redact_urls("Opening https://rr1.googlevideo.com/videoplayback?sig=x failed\n"),
            "Opening <url> failed\n"
        );
        assert_eq!(redact_urls("no links here"), "no links here");
        assert_eq!(log_level_number("error"), 20);
        assert_eq!(log_level_number("warn"), 30);
        assert_eq!(log_level_number("debug"), 60);
        assert_eq!(log_level_number("unknown"), 30);
    }

    #[test]
    fn only_direct_youtube_streams_use_chunked_requests() {
        assert!(needs_chunked_requests(
            "edl://!new_stream;!no_clip;%9%https://rr1---sn-a.googlevideo.com/videoplayback?itag=398"
        ));
        for source in [
            "https://manifest.googlevideo.com/api/manifest/hls_playlist/index.m3u8",
            "https://usher.ttvnw.net/vod/123.m3u8",
        ] {
            assert!(!needs_chunked_requests(source));
        }
    }

    #[test]
    fn request_size_keeps_other_stream_options() {
        let engine = Mpv::with_initializer(|init| {
            init.set_option("vo", "null")?;
            init.set_option("stream-lavf-o", "reconnect=1")
        })
        .unwrap();
        let options = || engine.get_property::<String>("stream-lavf-o").unwrap();
        set_request_size(&engine, "https://a.googlevideo.com/videoplayback?x=1");
        assert_eq!(options(), "reconnect=1,request_size=10485760");
        set_request_size(&engine, "https://usher.ttvnw.net/vod/123.m3u8");
        assert_eq!(options(), "reconnect=1");
    }

    #[test]
    fn only_stream_failures_trigger_resolution_recovery() {
        for code in [-13, -16, -17] {
            assert!(recoverable(&libmpv2::Error::Raw(code), None));
        }
        for code in [-3, -4, -14, -15] {
            assert!(!recoverable(&libmpv2::Error::Raw(code), None));
        }
        assert!(recoverable(&libmpv2::Error::Raw(-1), Some(403)));
    }

    #[test]
    fn quality_labels_describe_the_decoded_stream_in_either_orientation() {
        let label = |w, h, codec| stream_quality(w, h, 30., codec).label(false);
        assert_eq!(label(1280, 720, "av1"), "720p · AV1");
        assert_eq!(label(720, 1280, "av1"), "720p · AV1");
        assert_eq!(label(1280, 720, "vp9"), "720p · VP9");
        assert_eq!(label(854, 480, "h264"), "480p · H.264");
        assert_eq!(label(1920, 1080, ""), "1080p");
        assert_eq!(label(0, 0, "av1"), "");
    }

    #[test]
    fn twitch_quality_labels_match_twitch_names() {
        let label = |h, fps| stream_quality(h * 16 / 9, h, fps, "h264").label(true);
        assert_eq!(label(720, 60.), "720p60");
        assert_eq!(label(1080, 59.94), "1080p60");
        assert_eq!(label(480, 30.004), "480p");
        assert_eq!(label(720, f64::NAN), "720p");
        assert_eq!(label(0, 60.), "");
    }
    #[test]
    fn playback_failure_preserves_the_mpv_error_category() {
        let loading = playback_error(&libmpv2::Error::Raw(-13), None);
        let format = playback_error(&libmpv2::Error::Raw(-17), None);
        assert!(loading.contains("mpv -13"));
        assert!(format.contains("mpv -17"));
        assert_ne!(loading, format);
        assert!(!format.contains("Check your connection"));
    }

    #[test]
    fn network_errors_only_retain_the_http_status() {
        let log = "HTTP error 403 Forbidden https://cdn.example/?secret=synthetic-secret";
        let status = http_error_status(log);
        assert_eq!(status, Some(403));
        let message = playback_error(&libmpv2::Error::Raw(-13), status);
        assert!(message.contains("HTTP 403"));
        assert!(!message.contains("synthetic-secret"));
        assert!(!message.contains("https://"));
        for log in [
            "HTTP error 200 OK",
            "HTTP error 403secret",
            "HTTP error invalid",
            "unknown error",
        ] {
            assert_eq!(http_error_status(log), None);
        }
    }

    #[test]
    fn queued_events_from_an_old_video_or_retry_are_rejected() {
        assert!(accepts(1, 1, true));
        assert!(!accepts(2, 1, false)); // Back
        assert!(!accepts(3, 1, true)); // Open another video
        assert!(!accepts(4, 3, true)); // Retry
        assert!(accepts(4, 4, true));
    }
}
