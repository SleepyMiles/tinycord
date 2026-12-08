//! Voice: the songbird driver (does the voice gateway, UDP, Opus and DAVE
//! encryption), wired to our mic/speaker buffers and the speaking indicator.

use crate::audio::{self, AudioHandle, MicSource, Shared};
use crate::state::{self, state, MicMode};
use async_trait::async_trait;
use parking_lot::Mutex;
use songbird::driver::{Bitrate, Channels, DecodeConfig, DecodeMode, MixMode, SampleRate};
use songbird::events::{CoreEvent, Event, EventContext, EventHandler, TrackEvent};
use songbird::input::{AudioStream, Input, LiveInput, RawAdapter};
use songbird::tracks::{Track, TrackHandle};
use songbird::{Config, ConnectionInfo, Driver};
use std::collections::{HashMap, HashSet};
use std::num::NonZeroU8;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

pub fn shared() -> &'static Arc<Shared> {
    static S: OnceLock<Arc<Shared>> = OnceLock::new();
    S.get_or_init(Shared::new)
}

fn deaf_flag() -> &'static Arc<AtomicBool> {
    static D: OnceLock<Arc<AtomicBool>> = OnceLock::new();
    D.get_or_init(|| Arc::new(AtomicBool::new(false)))
}

static TRACK: Mutex<Option<TrackHandle>> = Mutex::new(None);

pub struct Voice {
    driver: Driver,
    audio: Option<AudioHandle>,
}

fn driver_config() -> Config {
    Config::default()
        .decode_mode(DecodeMode::Decode(DecodeConfig::new(
            Channels::Mono,
            SampleRate::Hz48000,
        )))
        // 3 packets (60 ms) of jitter buffer instead of the default 5 (100 ms).
        .playout_buffer_length(NonZeroU8::new(3).unwrap())
        .playout_spike_length(2)
        .mix_mode(MixMode::Mono)
        .use_softclip(false)
}

/// Connect (or reconnect, e.g. after a channel move or server change).
pub async fn connect(cur: &mut Option<Voice>, info: ConnectionInfo, bitrate: u32) -> Result<(), String> {
    // Same rule as Discord's own client: encode at the channel's bitrate.
    let bitrate = Bitrate::Bits(bitrate.clamp(8_000, 384_000) as i32);
    tracing::info!("channel bitrate {bitrate:?}");
    if let Some(v) = cur.as_mut() {
        v.driver.set_bitrate(bitrate);
        return v.driver.connect(info).await.map_err(|e| e.to_string());
    }

    let mut driver = Driver::new(driver_config());
    driver.set_bitrate(bitrate);
    let rx = Rx::default();
    for ev in [
        CoreEvent::VoiceTick,
        CoreEvent::SpeakingStateUpdate,
        CoreEvent::DriverConnect,
        CoreEvent::DriverReconnect,
        CoreEvent::DriverDisconnect,
    ] {
        driver.add_global_event(Event::Core(ev), rx.clone());
    }

    tracing::info!("connecting voice");
    driver.connect(info).await.map_err(|e| {
        tracing::warn!("voice connect failed: {e}");
        e.to_string()
    })?;
    tracing::info!("voice connected");

    let audio = start_audio();
    let src = RawAdapter::new(MicSource::new(shared().clone()), audio::RATE as u32, 1);
    let input = Input::Live(
        LiveInput::Raw(AudioStream { input: Box::new(src) as Box<dyn songbird::input::core::io::MediaSource> }),
        None,
    );
    let handle = driver.play(Track::new(input).pause());
    for ev in [TrackEvent::Error, TrackEvent::Playable, TrackEvent::End] {
        let _ = handle.add_event(Event::Track(ev), MicTrackWatch);
    }
    *TRACK.lock() = Some(handle);

    *cur = Some(Voice { driver, audio: Some(audio) });
    Ok(())
}

fn start_audio() -> AudioHandle {
    let (mic, spk) = {
        let s = state();
        (s.mic_device.clone(), s.spk_device.clone())
    };
    audio::start(shared().clone(), deaf_flag().clone(), mic, spk)
}

/// Re-open the mic/speakers (after picking a different device).
pub fn restart_audio(cur: &mut Option<Voice>) {
    if let Some(v) = cur.as_mut() {
        v.audio = None; // closes the old devices
        std::thread::sleep(Duration::from_millis(100));
        v.audio = Some(start_audio());
    }
}

pub fn disconnect(cur: &mut Option<Voice>) {
    *TRACK.lock() = None;
    if let Some(mut v) = cur.take() {
        v.driver.leave();
    }
    let mut s = state();
    s.speaking.clear();
    s.self_talking = false;
    s.voice_ready = false;
    drop(s);
    state::changed();
}

/// Tell the DAVE layer who is in our channel (see the songbird patch).
pub fn set_known_users(ids: Vec<u64>) {
    if let Ok(mut w) = songbird::EXTRA_RECOGNIZED_USERS.write() {
        *w = ids;
    }
}

/// Reports what happens to our mic track (so a silent failure shows up).
struct MicTrackWatch;

#[async_trait]
impl EventHandler for MicTrackWatch {
    async fn act(&self, ctx: &EventContext<'_>) -> Option<Event> {
        if let EventContext::Track(list) = ctx {
            for (st, _) in list.iter() {
                tracing::info!("mic track: {:?}", st.playing);
                if let songbird::tracks::PlayMode::Errored(e) = &st.playing {
                    state::set_status(format!("Mic error: {e}"));
                }
            }
        }
        None
    }
}

#[derive(Clone, Default)]
struct Rx(Arc<RxInner>);

#[derive(Default)]
struct RxInner {
    ssrc_user: Mutex<HashMap<u32, u64>>,
    last_heard: Mutex<HashMap<u64, Instant>>,
    shown: Mutex<HashSet<u64>>,
    /// Ear protection per voice (by ssrc).
    guards: Mutex<HashMap<u32, audio::EarGuard>>,
    /// When we last logged a glitch per voice (so the log stays short).
    glitch_logged: Mutex<HashMap<u32, Instant>>,
    /// Volume last applied per voice (by ssrc), so a change glides over one
    /// 20 ms frame instead of stepping (a step is a click).
    gains: Mutex<HashMap<u32, f32>>,
}

/// Your volume for each person, in percent (missing = 100). 0 = muted for you.
static USER_VOL: Mutex<Option<HashMap<u64, u16>>> = Mutex::new(None);

/// Highest per-person volume.
pub const USER_VOL_MAX: u16 = 200;

pub fn user_volume(uid: u64) -> u16 {
    USER_VOL.lock().as_ref().and_then(|m| m.get(&uid).copied()).unwrap_or(100)
}

pub fn set_user_volume(uid: u64, pct: u16) {
    let pct = pct.min(USER_VOL_MAX);
    let mut g = USER_VOL.lock();
    let m = g.get_or_insert_with(HashMap::new);
    if pct == 100 {
        m.remove(&uid);
    } else {
        m.insert(uid, pct);
    }
}

/// All volumes that aren't 100%, for saving: "uid:pct,uid:pct".
pub fn user_volumes_text() -> String {
    let g = USER_VOL.lock();
    let mut v: Vec<(u64, u16)> = g.as_ref().map(|m| m.iter().map(|(a, b)| (*a, *b)).collect()).unwrap_or_default();
    v.sort();
    v.iter().map(|(u, p)| format!("{u}:{p}")).collect::<Vec<_>>().join(",")
}

pub fn load_user_volumes(text: &str) {
    for part in text.split(',') {
        if let Some((u, p)) = part.trim().split_once(':') {
            if let (Ok(u), Ok(p)) = (u.parse::<u64>(), p.parse::<u16>()) {
                set_user_volume(u, p);
            }
        }
    }
}

/// Loudest a single voice may play (RMS, full scale = 1). Loud talkers sit
/// around 0.1; this only catches shouting into a clipping mic and glitches.
const VOICE_CAP: f32 = 0.2;
/// RMS this high is basically full-scale noise: a garbled packet, not a voice.
const VOICE_GLITCH: f32 = 0.45;

#[async_trait]
impl EventHandler for Rx {
    async fn act(&self, ctx: &EventContext<'_>) -> Option<Event> {
        match ctx {
            EventContext::SpeakingStateUpdate(sp) => {
                if let Some(uid) = sp.user_id {
                    self.0.ssrc_user.lock().insert(sp.ssrc, uid.0);
                }
            }
            EventContext::VoiceTick(tick) => self.on_tick(tick),
            EventContext::DriverConnect(_) | EventContext::DriverReconnect(_) => {
                let mut s = state();
                s.voice_ready = true;
                s.status = "Voice connected".into();
                drop(s);
                state::changed();
            }
            EventContext::DriverDisconnect(d) => {
                let mut s = state();
                s.voice_ready = false;
                s.status = match &d.reason {
                    Some(r) => format!("Voice dropped: {r:?}"),
                    None => "Voice disconnected".into(),
                };
                s.speaking.clear();
                drop(s);
                state::changed();
            }
            _ => {}
        }
        None
    }
}

impl Rx {
    fn on_tick(&self, tick: &songbird::events::context_data::VoiceTick) {
        let mut mix = [0f32; 960];
        let mut one = [0f32; 960];
        let mut any = false;
        let now = Instant::now();
        {
            let map = self.0.ssrc_user.lock();
            let mut heard = self.0.last_heard.lock();
            let mut guards = self.0.guards.lock();
            let mut gains = self.0.gains.lock();
            if guards.len() > 64 {
                guards.clear();
                gains.clear();
            }
            let vols = USER_VOL.lock().clone().unwrap_or_default();
            for (ssrc, data) in &tick.speaking {
                let Some(pcm) = &data.decoded_voice else { continue };
                if pcm.is_empty() {
                    continue;
                }
                let uid = map.get(ssrc).copied();
                let mut energy = 0f64;
                for s in pcm.iter() {
                    energy += (*s as f64) * (*s as f64);
                }
                let rms = (energy / pcm.len() as f64).sqrt();
                if rms > 150.0 {
                    if let Some(uid) = uid {
                        heard.insert(uid, now);
                    }
                }
                let vol = uid.and_then(|u| vols.get(&u).copied()).unwrap_or(100);
                let target = vol as f32 / 100.0;
                let from = *gains.get(ssrc).unwrap_or(&target);
                gains.insert(*ssrc, target);
                if target == 0.0 && from == 0.0 {
                    continue;
                }
                let n = pcm.len().min(960);
                for (i, (o, s)) in one[..n].iter_mut().zip(pcm.iter()).enumerate() {
                    let g = from + (target - from) * (i + 1) as f32 / n as f32;
                    *o = *s as f32 * g / 32768.0;
                }
                let guard = guards.entry(*ssrc).or_insert_with(|| audio::EarGuard::new(VOICE_CAP, VOICE_GLITCH));
                if guard.process(&mut one[..n], n as f32 / 48_000.0) {
                    let mut logged = self.0.glitch_logged.lock();
                    let due = logged.get(ssrc).is_none_or(|t| now.duration_since(*t) > Duration::from_secs(10));
                    if due {
                        logged.insert(*ssrc, now);
                        tracing::warn!("ear guard: very loud noise from user {:?} turned down", uid);
                    }
                }
                for (m, s) in mix.iter_mut().zip(one[..n].iter()) {
                    *m += *s;
                }
                any = true;
            }
            heard.retain(|_, t| now.duration_since(*t) < Duration::from_secs(5));

            let talking: HashSet<u64> = heard
                .iter()
                .filter(|(_, t)| now.duration_since(**t) < Duration::from_millis(250))
                .map(|(u, _)| *u)
                .collect();
            let mut shown = self.0.shown.lock();
            if *shown != talking {
                *shown = talking.clone();
                state().speaking = talking;
                state::changed();
            }
        }
        if any {
            let out: Vec<i16> = mix.iter().map(|s| (s * 32767.0).clamp(-32768.0, 32767.0) as i16).collect();
            shared().push_out(&out);
        }
    }
}

/// Runs forever on its own thread: decides every 10 ms whether we should be
/// sending audio (mute, deafen, push-to-talk, voice activation).
pub fn transmit_loop(key_down: fn(u32) -> bool) {
    let sh = shared().clone();
    let mut sending = false;
    let mut track_playing = false;
    let mut pause_after: Option<Instant> = None;
    let mut shown_talking = false;
    loop {
        std::thread::sleep(Duration::from_millis(10));
        let (live, muted, deaf, mode, key) = {
            let s = state();
            (
                s.joined.is_some() && s.voice_ready,
                s.muted,
                s.deafened,
                s.mode,
                s.ptt_key,
            )
        };
        deaf_flag().store(deaf, Ordering::Relaxed);
        let voice_now = sh.now_ms().saturating_sub(sh.last_voice_ms.load(Ordering::Relaxed)) < 400;
        let want = live
            && !muted
            && !deaf
            && match mode {
                MicMode::Open => true,
                MicMode::Voice => voice_now,
                MicMode::Ptt => key != 0 && key_down(key),
            };
        if want && !sending {
            // Start: open the gate (fades in) and make sure the track plays.
            sh.gate_open.store(true, Ordering::Relaxed);
            if !track_playing {
                sh.trim_mic_preroll();
                if let Some(h) = TRACK.lock().as_ref() {
                    if let Err(e) = h.play() {
                        tracing::warn!("mic track control failed: {e:?}");
                        state::set_status("Mic stopped working - rejoin the channel");
                    }
                }
                track_playing = true;
            }
            pause_after = None;
            sending = true;
        } else if !want && sending {
            // Stop: fade out first; pause the track once the fade is done
            // and a little silence has gone out.
            sh.gate_open.store(false, Ordering::Relaxed);
            pause_after = Some(Instant::now() + Duration::from_millis(80));
            sending = false;
        }
        if let Some(t) = pause_after {
            if Instant::now() >= t && sh.faded_out.load(Ordering::Relaxed) {
                if let Some(h) = TRACK.lock().as_ref() {
                    let _ = h.pause();
                }
                track_playing = false;
                pause_after = None;
            }
        }
        if !live {
            track_playing = false;
            pause_after = None;
        }
        let talking = sending && (mode != MicMode::Open || voice_now);
        if talking != shown_talking {
            shown_talking = talking;
            state().self_talking = talking;
            state::changed();
        }
    }
}
