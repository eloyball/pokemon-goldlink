//! The emulation thread (RFC §4.4): the DS runs at its own 59.8261 Hz, independent of the
//! display's refresh. The window reads the latest finished frame and writes the input; audio
//! comes out through a ring the sound card drains, and the ring's fill nudges the pace so the
//! two clocks don't drift apart.

use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use goldlink_core::{LightBuffers, SCREEN_HEIGHT, SCREEN_WIDTH};

use crate::emulator::{Emulator, Event, Input};

/// The DS's frame rate (33,513,982 Hz / 560,190 cycles per frame).
pub const DS_FPS: f64 = 59.826_098_5;

/// Code the emulation thread runs around every frame: the co-op bridge (UC3) and dev tools.
pub trait FrameHook: Send {
    /// Before the frame runs, with the frame's input (a hook may change it: replays, scripts).
    fn pre_frame(&mut self, _emu: &mut Emulator, _input: &mut Input) {}
    /// After the frame ran and the save and backups were handled.
    fn post_frame(&mut self, _emu: &mut Emulator) {}
}

pub enum Command {
    /// Write the save and stop; the thread hands the Emulator back.
    Quit,
    Pause(bool),
    /// Speed in percent of the DS (100 = normal; 10..=1000), or None: as fast as it goes (tests).
    Speed(Option<f64>),
    /// The sound card's sample rate.
    AudioRate(f64),
    /// Restore a backup or savestate file.
    LoadState(std::path::PathBuf),
    /// Power cycle on the save file.
    Reboot,
    /// The wider picture (UC9 §4): pixels kept on each side of the top screen (0: off).
    Wide(usize),
    /// Hand the lighting its buffers with each frame (UC11).
    Lighting(bool),
    /// Cast shadows with the lighting (UC13): the game's own are left out outdoors.
    Shadows(bool),
    /// The steady overworld (UC11).
    Steady(bool),
    /// Runs on the emulation thread between frames (dev tools, tests).
    Call(Box<dyn FnOnce(&mut Emulator) + Send>),
}

/// The latest finished frame: both screens, top then bottom, 256 x 384, 0x00RRGGBB.
pub struct Frame {
    pub pixels: Vec<u32>,
    /// With the wider picture on: the top screen `256 + 2 * wide_side` wide (192 rows), the
    /// screen as shown in the middle. Empty when off.
    pub wide: Vec<u32>,
    pub wide_side: usize,
    /// With the wider picture on, per row: whether the 3D scene at the screen's left and right
    /// edges is a wall standing near the camera (`goldlink_light::near_wall_edges`): indoors the
    /// window blacks those rows' sides out (KNOWN_RISKS #140). Empty when off.
    pub wide_near: Vec<[bool; 2]>,
    /// The local player's map (the mailbox's), 0 before the game: the window's indoor rules.
    pub map: u16,
    /// Counts frames; changes when the pixels do.
    pub seq: u64,
    /// What the lighting needs (UC11), with it on and the top screen showing the 3D scene.
    pub light: Option<LightFrame>,
    /// The steady overworld (UC11): the shift (DS pixels, x then y) this top picture was drawn
    /// with; the window slides it back by that at the screen's resolution.
    pub steady_shift: Option<[f32; 2]>,
    /// With it: where the world's origin truly is (DS screen columns and rows), for the window to
    /// land it on a whole pixel of its own.
    pub steady_origin: [f64; 2],
    /// With a steady shift: the top picture's pixels (as wide as `wide`, or the screen's 256)
    /// where 2D shows over the scene (`Nds::fixed_2d`), which aren't slid. Empty when none.
    pub fixed: Vec<u8>,
    /// With a steady shift: what the camera follows (`Nds::attached`), slid back by its own
    /// shift alone.
    pub attached: Option<goldlink_core::Attached>,
    /// The running shoes: `None` until the player has them, then whether running is locked on.
    pub running_shoes: Option<bool>,
    /// An Egg is hatching (its scene, pret OVY_95, is loaded): the one-screen layout leaves the
    /// touch screen down, over the animation it would cover (the v0.7.3 play test).
    pub hatching: bool,
}

/// How far either side of the DS screen's edge a row's scene must be a near wall to be sealed
/// (`Frame::wide_near`; pixels).
pub const SEAL_REACH: usize = 6;

/// The Egg hatching scene's overlay (pret src/hatch_egg_task.c `sApplication_HatchEgg`, OVY_95).
pub const HATCH_EGG_OVERLAY: u32 = 95;

/// The top screen's 3D depth and what the game is doing, for the lighting (UC11).
#[derive(Debug, Clone)]
pub struct LightFrame {
    pub buffers: LightBuffers,
    /// The ROM's `CoopActivity` for the local player (the overworld, a battle, a menu...).
    pub activity: u8,
    pub map: u16,
    /// The DS clock's hour (the game's time of day).
    pub hour: u32,
    /// And its minute (the sun's place, UC13).
    pub minute: u32,
}

/// Interleaved stereo i16 samples waiting for the sound card.
pub struct AudioRing {
    samples: VecDeque<i16>,
    /// Upper bound (samples); older ones are dropped beyond it.
    cap: usize,
}

impl AudioRing {
    fn new() -> Self {
        Self {
            samples: VecDeque::new(),
            cap: 48_000, // half a second of stereo at 48 kHz
        }
    }

    pub fn len(&self) -> usize {
        self.samples.len()
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    fn push(&mut self, data: &[i16]) {
        self.samples.extend(data);
        let excess = self.samples.len().saturating_sub(self.cap);
        // Keep stereo pairs aligned.
        self.samples.drain(..excess & !1);
    }

    /// Fills `out` (interleaved stereo); silence where the ring runs dry.
    pub fn pop_into(&mut self, out: &mut [i16]) -> usize {
        let n = out.len().min(self.samples.len());
        for (o, s) in out.iter_mut().zip(self.samples.drain(..n)) {
            *o = s;
        }
        out[n..].fill(0);
        n
    }

    pub fn clear(&mut self) {
        self.samples.clear();
    }
}

/// State the window and the emulation thread share.
pub struct Shared {
    pub input: Mutex<Input>,
    pub frame: Mutex<Frame>,
    pub audio: Mutex<AudioRing>,
    pub events: Mutex<Vec<Event>>,
    /// Measured emulated frames per second, updated every second.
    pub fps: Mutex<f64>,
}

pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct Runner {
    pub shared: Arc<Shared>,
    commands: Sender<Command>,
    thread: Option<JoinHandle<Emulator>>,
}

impl Runner {
    /// Starts the emulation thread.
    pub fn start(emu: Emulator, hooks: Vec<Box<dyn FrameHook>>) -> Self {
        let shared = Arc::new(Shared {
            input: Mutex::new(Input::default()),
            frame: Mutex::new(Frame {
                pixels: vec![0; SCREEN_WIDTH * SCREEN_HEIGHT * 2],
                wide: Vec::new(),
                wide_side: 0,
                wide_near: Vec::new(),
                map: 0,
                seq: 0,
                light: None,
                steady_shift: None,
                steady_origin: [0.0; 2],
                fixed: Vec::new(),
                attached: None,
                running_shoes: None,
                hatching: false,
            }),
            audio: Mutex::new(AudioRing::new()),
            events: Mutex::new(Vec::new()),
            fps: Mutex::new(0.0),
        });
        let (tx, rx) = std::sync::mpsc::channel();
        let s = shared.clone();
        let thread = std::thread::Builder::new()
            .name("emulation".into())
            .spawn(move || run(emu, hooks, s, rx))
            .expect("can't start the emulation thread");
        Self {
            shared,
            commands: tx,
            thread: Some(thread),
        }
    }

    pub fn send(&self, cmd: Command) {
        self.commands.send(cmd).ok();
    }

    /// True once the thread ended (it panicked, or after Quit).
    pub fn finished(&self) -> bool {
        self.thread.as_ref().is_none_or(|t| t.is_finished())
    }

    /// Writes the save, stops the thread and returns the Emulator (None if it panicked).
    pub fn stop(mut self) -> Option<Emulator> {
        self.send(Command::Quit);
        self.thread.take()?.join().ok()
    }
}

impl Drop for Runner {
    fn drop(&mut self) {
        if let Some(t) = self.thread.take() {
            self.commands.send(Command::Quit).ok();
            t.join().ok();
        }
    }
}

/// Keeps the frame rate: sleeps until the next frame is due.
pub struct Pacer {
    next: Option<Instant>,
}

impl Pacer {
    pub fn new() -> Self {
        Self { next: None }
    }

    /// `fps`: frames per second wanted now.
    pub fn wait(&mut self, fps: f64) {
        let period = Duration::from_secs_f64(1.0 / fps.max(1.0));
        let now = Instant::now();
        let due = self.next.map_or(now + period, |t| t + period);
        if due > now {
            std::thread::sleep(due - now);
            self.next = Some(due);
        } else if now - due > period / 2 {
            // More than half a frame behind (a slow frame, a backup's savestate, a stall): don't
            // race to catch up. Two frames run back to back reach the window within one of its
            // refreshes and one of them is never shown, a skip in the picture; dropping the
            // time lost only shows the late frame a little later.
            self.next = Some(now);
        } else {
            self.next = Some(due);
        }
    }

    pub fn reset(&mut self) {
        self.next = None;
    }
}

impl Default for Pacer {
    fn default() -> Self {
        Self::new()
    }
}

/// The pace nudge from the audio ring: 1.0 at the target fill, up to ±0.5% either way. Fuller
/// than the target → slower, so the sound card catches up; emptier → faster.
pub fn audio_nudge(fill: usize, target: usize) -> f64 {
    if target == 0 {
        return 1.0;
    }
    let err = (target as f64 - fill as f64) / target as f64;
    1.0 + 0.005 * err.clamp(-1.0, 1.0)
}

impl LightFrame {
    /// The overworld shows: walking, an event, a warp (not a battle, a menu or the title).
    pub fn overworld(&self) -> bool {
        use goldlink_abi::CoopActivity::*;
        matches!(
            self.activity as u32,
            COOP_ACTIVITY_FIELD | COOP_ACTIVITY_EVENT | COOP_ACTIVITY_TRANSITION
        )
    }
}

/// The lighting's view of this frame (in `spare`'s buffers when there is one), when the top
/// screen can show the 3D scene.
fn light_frame(emu: &Emulator, spare: Option<LightFrame>) -> Option<LightFrame> {
    use goldlink_abi::{CoopCommBlock, CoopPlayerState};
    use std::mem::offset_of;
    let mut f = spare.unwrap_or(LightFrame {
        buffers: LightBuffers::default(),
        activity: 0,
        map: 0,
        hour: 12,
        minute: 0,
    });
    if !emu.nds.light_buffers(&mut f.buffers) {
        return None;
    }
    let player = offset_of!(CoopCommBlock, local_player);
    let (activity, map) = emu.mailbox().map_or((0, 0), |mb| {
        let a = mb[player + offset_of!(CoopPlayerState, activity)];
        let m = player + offset_of!(CoopPlayerState, map_id);
        (a, u16::from_le_bytes([mb[m], mb[m + 1]]))
    });
    f.activity = activity;
    f.map = map;
    let clock = emu.clock();
    f.hour = chrono::Timelike::hour(&clock);
    f.minute = chrono::Timelike::minute(&clock);
    Some(f)
}

fn run(
    mut emu: Emulator,
    mut hooks: Vec<Box<dyn FrameHook>>,
    shared: Arc<Shared>,
    commands: Receiver<Command>,
) -> Emulator {
    let mut pacer = Pacer::new();
    let mut paused = false;
    let mut speed: Option<f64> = Some(100.0);
    let mut audio_rate: Option<f64> = None;
    let mut audio_buf = vec![0i16; 4096];
    let mut pixels = Vec::with_capacity(SCREEN_WIDTH * SCREEN_HEIGHT * 2);
    let mut fps_window = (Instant::now(), 0u32);
    let mut lighting = false;
    // The depth for the walls at the screen's edges with the lighting off (`wide_near`).
    let mut edge_buffers = LightBuffers::default();
    let mut shadows = true;
    // The next frame's lighting buffers (swapped with the shared frame's, as the pixels are).
    let mut light: Option<LightFrame> = None;
    loop {
        // Commands (blocking while paused).
        loop {
            let cmd = if paused {
                match commands.recv() {
                    Ok(c) => c,
                    Err(_) => return finish(emu),
                }
            } else {
                match commands.try_recv() {
                    Ok(c) => c,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return finish(emu),
                }
            };
            match cmd {
                Command::Quit => return finish(emu),
                Command::Pause(p) => {
                    paused = p;
                    pacer.reset();
                    lock(&shared.audio).clear();
                }
                Command::Speed(s) => {
                    speed = s.map(|s| s.clamp(10.0, 1000.0));
                    pacer.reset();
                }
                Command::AudioRate(r) => {
                    audio_rate = Some(r);
                    emu.nds.set_audio_rate(r);
                }
                Command::LoadState(path) => {
                    if let Err(e) = emu.load_state_file(&path) {
                        lock(&shared.events).push(Event::BackupFailed(e));
                    }
                }
                Command::Reboot => {
                    emu.flush();
                    if let Err(e) = emu.boot() {
                        lock(&shared.events).push(Event::SaveFailed(e));
                    }
                }
                Command::Wide(side) => emu.set_wide(side),
                Command::Lighting(on) => lighting = on,
                Command::Shadows(on) => shadows = on,
                Command::Steady(on) => emu.set_steady(on),
                Command::Call(f) => f(&mut emu),
            }
        }

        let mut input = *lock(&shared.input);
        for h in hooks.iter_mut() {
            h.pre_frame(&mut emu, &mut input);
        }
        emu.frame(input);
        for h in hooks.iter_mut() {
            h.post_frame(&mut emu);
        }

        emu.screens(&mut pixels);
        let side = emu.wide();
        let mut wide = if side > 0 {
            emu.nds.wide_frame(0, side)
        } else {
            Vec::new()
        };
        let light_now = lighting.then(|| light_frame(&emu, light.take())).flatten();
        // The walls near the camera at the screen's edges, from this frame's depth (the
        // lighting's buffers when it's on, else a copy of their own).
        let mut wide_near = Vec::new();
        if side >= SEAL_REACH {
            let buffers = match &light_now {
                Some(l) => Some(&l.buffers),
                None => emu
                    .nds
                    .light_buffers(&mut edge_buffers)
                    .then_some(&edge_buffers),
            };
            if let Some(b) = buffers {
                let width = SCREEN_WIDTH + 2 * side;
                let black = |p: u32| (p >> 16) & 0xFF <= 4 && (p >> 8) & 0xFF <= 4 && p & 0xFF <= 4;
                let dark = |row: usize, k: usize| {
                    let edge = row * width + side + 256 * k;
                    wide.len() >= width * SCREEN_HEIGHT
                        && wide[edge - SEAL_REACH..edge + SEAL_REACH]
                            .iter()
                            .all(|&p| black(p))
                };
                wide_near = goldlink_light::near_wall_edges(
                    &b.depth,
                    &b.layer,
                    &b.proj,
                    LightBuffers::WIDTH,
                    goldlink_core::Nds::MAX_WIDE_SIDE,
                    SEAL_REACH,
                    dark,
                );
            }
        }
        // Outdoors with dynamic shadows the game's painted ones (a building's, a sign's) are left
        // out from the next frame, by day (the sun's) and by night (the lit windows' and lamps'):
        // the user, after the GPU's shadows (UC14), had them gone by night too. The blobs under
        // people, the follower and NPCs stay by night (patch 0031: the user, the characters look
        // odd without them) and go while the sun casts (patch 0032: the user, 2026-11-18, the
        // blobs only by night, as moonlight). Indoors, in caves and with dynamic shadows off
        // they're all the game's (the user: vanilla there).
        let outdoors = light_now.as_ref().is_some_and(|l| {
            l.overworld() && goldlink_light::Place::of_map(l.map) == goldlink_light::Place::Outdoor
        });
        emu.nds.set_hide_game_shadows(outdoors && shadows);
        let sunlit = light_now
            .as_ref()
            .is_some_and(|l| goldlink_light::sun_casts(l.hour as f32 + l.minute as f32 / 60.0));
        emu.nds.set_hide_blob_shadows(outdoors && shadows && sunlit);
        // By night outdoors the blobs are the moon's faint shadows: 8% at most where the game's
        // darken about 24% (patch 0033; the user, 2026-11-18: "too dark").
        emu.nds
            .set_blob_shadow_dark(if outdoors && shadows && !sunlit {
                0.08
            } else {
                0.0
            });
        {
            let mut f = lock(&shared.frame);
            std::mem::swap(&mut f.pixels, &mut pixels);
            std::mem::swap(&mut f.wide, &mut wide);
            f.wide_side = side;
            f.wide_near = wide_near;
            f.map = emu.mailbox().map_or(0, |mb| {
                let m = std::mem::offset_of!(goldlink_abi::CoopCommBlock, local_player)
                    + std::mem::offset_of!(goldlink_abi::CoopPlayerState, map_id);
                u16::from_le_bytes([mb[m], mb[m + 1]])
            });
            f.steady_shift = emu.nds.steady_shift();
            f.steady_origin = emu.nds.steady_origin();
            f.fixed = if f.steady_shift.is_some() {
                emu.nds.fixed_2d(side)
            } else {
                Vec::new()
            };
            f.attached = f.steady_shift.and_then(|_| emu.nds.attached(side));
            f.running_shoes = emu.running_shoes();
            f.hatching = emu.overlay_loaded(HATCH_EGG_OVERLAY);
            f.seq = emu.frame_count();
            light = std::mem::replace(&mut f.light, light_now);
        }
        let events = emu.take_events();
        if !events.is_empty() {
            lock(&shared.events).extend(events);
        }

        // Audio: everything this frame produced. Faster than the DS, the sound would pile up:
        // drop it (fast-forward is silent, as in BizHawk).
        let normal = speed.is_some_and(|s| s <= 100.0);
        let fill = {
            let mut ring = lock(&shared.audio);
            loop {
                let n = emu.nds.audio(&mut audio_buf);
                if n == 0 {
                    break;
                }
                if audio_rate.is_some() && normal {
                    ring.push(&audio_buf[..n * 2]);
                }
            }
            if !normal {
                ring.clear();
            }
            ring.len()
        };

        if let Some(pct) = speed {
            let nudge = match audio_rate {
                // Aim for ~3 frames of sound queued (about 50 ms).
                Some(rate) if normal => audio_nudge(fill / 2, (rate / DS_FPS * 3.0) as usize),
                _ => 1.0,
            };
            pacer.wait(DS_FPS * pct / 100.0 * nudge);
        }

        fps_window.1 += 1;
        let elapsed = fps_window.0.elapsed();
        if elapsed >= Duration::from_secs(1) {
            *lock(&shared.fps) = f64::from(fps_window.1) / elapsed.as_secs_f64();
            fps_window = (Instant::now(), 0);
        }
    }
}

fn finish(mut emu: Emulator) -> Emulator {
    emu.flush();
    emu
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_caps_and_pads() {
        let mut r = AudioRing::new();
        r.cap = 8;
        r.push(&[1, 2, 3, 4, 5, 6]);
        r.push(&[7, 8, 9, 10]);
        assert_eq!(r.len(), 8);
        let mut out = [9i16; 10];
        assert_eq!(r.pop_into(&mut out), 8);
        assert_eq!(out, [3, 4, 5, 6, 7, 8, 9, 10, 0, 0]);
    }

    #[test]
    fn nudge_is_small_and_signed() {
        assert_eq!(audio_nudge(100, 100), 1.0);
        assert!(audio_nudge(0, 100) > 1.0);
        assert!(audio_nudge(1000, 100) < 1.0);
        assert!((audio_nudge(1000, 100) - 0.995).abs() < 1e-9);
    }
}
