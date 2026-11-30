//! One running game: the DS, its ROM and the cart's save file, frame by frame. No threads, no
//! window: the window app drives it through [`crate::runner`], and tests and the dev binary call
//! [`Emulator::frame`] directly.
//!
//! The cart's save file is what the cartridge holds across restarts (BizHawk's `.SaveRAM`). The
//! co-op bridge keeps one save per world on top of it (`goldlink-bridge`'s save slots), swapping
//! the world's save into the cart the way the BizHawk bridge does.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use goldlink_abi::{COOP_MAGIC, COOP_MAILBOX_VERSION, CoopCommBlock};
use goldlink_core::{FirmwareUser, Keys, Nds};

use crate::saves::{self, SaveWatcher};

/// The mailbox's size (`gCoopCommBlock`).
pub const MAILBOX_SIZE: usize = std::mem::size_of::<CoopCommBlock>();

/// Where NitroSDK keeps the reset parameter across a reset (`HW_RESET_PARAMETER_BUF`).
const RESET_PARAMETER: usize = 0x027F_FC20;
const MAIN_RAM_SIZE: usize = 0x40_0000;

/// What a game needs to start.
pub struct GameSetup {
    /// The patched ROM, in memory.
    pub rom: Arc<Vec<u8>>,
    /// The cart's save file: loaded at boot, written after every in-game save (the previous one
    /// kept as `.bak`). None: a blank cart that is never written (tests).
    pub cart_save: Option<PathBuf>,
    /// Main-RAM offset of the mailbox (coop_offsets.json `main_ram_offset`; `release.json` later).
    pub mailbox_offset: usize,
    /// The DS clock at boot; None = the host's time (BizHawk's `UseRealTime`).
    pub rtc: Option<chrono::NaiveDateTime>,
}

/// One frame's input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Input {
    pub keys: Keys,
    /// Stylus on the bottom screen at (x, y), 0..256 x 0..192.
    pub touch: Option<(u16, u16)>,
}

/// Something worth telling the player.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Saved,
    SaveFailed(String),
    BackupTaken(PathBuf),
    BackupFailed(String),
    /// The game stopped responding (the bridge's hang watch); a report was written.
    GameHung,
}

pub struct Emulator {
    pub nds: Nds,
    rom: Arc<Vec<u8>>,
    cart_save: Option<PathBuf>,
    mailbox_offset: usize,
    rtc: Option<chrono::NaiveDateTime>,
    watcher: SaveWatcher,
    flash_writes: Arc<AtomicU32>,
    frame: u64,
    events: Vec<Event>,
    /// The wider picture's side (UC9 §4), kept across power cycles.
    wide: usize,
    /// The steady overworld (UC11): the setting, and whether the game is in the overworld now
    /// (the bridge says, each frame). melonDS draws field scenes steady when both are true.
    steady: bool,
    in_field: bool,
    /// The DS clock at the last power cycle, and the frame count then (the game's clock).
    clock_at_boot: (chrono::NaiveDateTime, u64),
}

impl Emulator {
    /// Creates the DS and boots the game on the cart's save.
    pub fn new(setup: GameSetup) -> Result<Self, String> {
        let flash_writes = Arc::new(AtomicU32::new(0));
        let counter = flash_writes.clone();
        let hook: goldlink_core::SaveHook = Box::new(move |_, _, _| {
            counter.fetch_add(1, Ordering::Relaxed);
        });
        let nds = Nds::new(&FirmwareUser::default(), Some(hook)).map_err(|e| e.to_string())?;
        let mut emu = Self {
            nds,
            rom: setup.rom,
            cart_save: setup.cart_save,
            mailbox_offset: setup.mailbox_offset,
            rtc: setup.rtc,
            watcher: SaveWatcher::default(),
            flash_writes,
            frame: 0,
            events: Vec::new(),
            wide: 0,
            steady: false,
            in_field: false,
            clock_at_boot: (chrono::NaiveDateTime::default(), 0),
        };
        emu.boot()?;
        Ok(emu)
    }

    /// The wider picture: `side` more pixels of the top screen on each side (0: the DS's own).
    pub fn set_wide(&mut self, side: usize) {
        self.wide = side.min(goldlink_core::Nds::MAX_WIDE_SIDE);
        self.nds.set_wide(self.wide);
    }

    pub fn wide(&self) -> usize {
        self.wide
    }

    /// The steady overworld setting (UC11).
    pub fn set_steady(&mut self, on: bool) {
        self.steady = on;
    }

    /// HeartGold's running shoes: `None` until the player has them, then whether running is
    /// locked on (the field touch screen's shoes button: every step a run, as if B were held).
    pub fn running_shoes(&self) -> Option<bool> {
        let at = running_shoes_at(self.nds.main_ram())?;
        let ram = self.nds.main_ram();
        (u16::from_le_bytes([ram[at], ram[at + 1]]) == 1)
            .then(|| ram[at + 2] != 0 || ram[at + 3] != 0)
    }

    /// Whether the game has this overlay loaded (`overlay_loaded`).
    pub fn overlay_loaded(&self, id: u32) -> bool {
        overlay_loaded(self.nds.main_ram(), id)
    }

    /// Locks running on or off, as the shoes button does (the game reads it every frame).
    pub fn set_running_shoes(&mut self, on: bool) {
        if let Some(at) = running_shoes_at(self.nds.main_ram()) {
            self.nds.main_ram_mut()[at + 2..at + 4].copy_from_slice(&u16::from(on).to_le_bytes());
        }
    }

    /// Whether the game is in the overworld (walking or its start menu), from the bridge.
    pub fn set_in_field(&mut self, field: bool) {
        self.in_field = field;
    }

    /// The game's ROM, as the DS runs it.
    pub fn rom(&self) -> &Arc<Vec<u8>> {
        &self.rom
    }

    /// Power cycle: the cart gets its save file as it is on disk.
    pub fn boot(&mut self) -> Result<(), String> {
        let save = match &self.cart_save {
            Some(p) => saves::load(p)?,
            None => None,
        };
        self.nds
            .load_rom(&self.rom, save.as_deref())
            .map_err(|e| e.to_string())?;
        self.set_clock();
        // A power cycle resets the GPU: the wider picture again.
        self.nds.set_wide(self.wide);
        self.watcher
            .reset(self.flash_writes.load(Ordering::Relaxed));
        Ok(())
    }

    /// Power cycle straight into the game (dev/docs/unified-client/UC9_PROPOSAL.md §2): the cart
    /// keeps what it holds now (the bridge may just have put a world's save in), and the game boots
    /// with reset parameter 1, its own boot into Continue (pret main.c): no intro, title or main
    /// menu. The co-op ROM turns it into New Game on a blank cart (`Coop_RegisterMainOverlay`).
    pub fn boot_into_game(&mut self) -> Result<(), String> {
        let cart = self.nds.save().to_vec();
        self.nds
            .load_rom(&self.rom, (!cart.is_empty()).then_some(cart.as_slice()))
            .map_err(|e| e.to_string())?;
        self.set_clock();
        self.nds.set_wide(self.wide);
        self.watcher
            .reset(self.flash_writes.load(Ordering::Relaxed));
        // NitroSDK's HW_RESET_PARAMETER_BUF (0x027FFC20), which OS_GetResetParameter reads; main
        // RAM is 4 MB, mirrored up to 0x02800000.
        let at = RESET_PARAMETER & (MAIN_RAM_SIZE - 1);
        self.nds.main_ram_mut()[at..at + 4].copy_from_slice(&1u32.to_le_bytes());
        Ok(())
    }

    fn set_clock(&mut self) {
        let at = self
            .rtc
            .unwrap_or_else(|| chrono::Local::now().naive_local());
        self.nds.set_rtc(at);
        self.clock_at_boot = (at, self.frame);
    }

    /// The DS clock now, as the game reads it: the clock at boot plus the frames run since (the
    /// DS draws 59.8261 frames a second).
    pub fn clock(&self) -> chrono::NaiveDateTime {
        let (at, frame) = self.clock_at_boot;
        let ms = (self.frame - frame) as f64 * 1000.0 / 59.8261;
        at + chrono::Duration::milliseconds(ms as i64)
    }

    /// The cart's save file.
    pub fn cart_save(&self) -> Option<&Path> {
        self.cart_save.as_deref()
    }

    pub fn frame_count(&self) -> u64 {
        self.frame
    }

    /// Runs one frame with this input, then writes the cart's save file if the game just saved.
    pub fn frame(&mut self, input: Input) {
        self.nds.set_input(input.keys, input.touch);
        // Every frame, so a power cycle (which resets melonDS) can't leave it off or on.
        let map = self.mailbox().map_or(0, |mb| {
            let at = std::mem::offset_of!(CoopCommBlock, local_player)
                + std::mem::offset_of!(goldlink_abi::CoopPlayerState, map_id);
            u16::from_le_bytes([mb[at], mb[at + 1]])
        });
        let steady = self.steady && self.in_field && !STEADY_OFF_MAPS.contains(&map);
        self.nds.set_steady(steady);
        self.nds.run_frame();
        self.frame += 1;
        self.after_frame();
    }

    fn after_frame(&mut self) {
        let counter = self.mailbox().map(|mb| {
            let at = std::mem::offset_of!(CoopCommBlock, save_counter);
            u32::from_le_bytes(mb[at..at + 4].try_into().unwrap())
        });
        let writes = self.flash_writes.load(Ordering::Relaxed);
        if self.watcher.update(writes, counter, self.frame) {
            self.write_save();
        }
    }

    fn write_save(&mut self) {
        let Some(path) = &self.cart_save else { return };
        let event = match saves::store(path, self.nds.save()) {
            Ok(()) => Event::Saved,
            Err(e) => Event::SaveFailed(e),
        };
        self.events.push(event);
    }

    /// Writes the cart's save file now (after a hook replaced the save memory, or on request).
    pub fn write_cart_save(&mut self) {
        self.watcher
            .reset(self.flash_writes.load(Ordering::Relaxed));
        self.write_save();
    }

    /// Writes save memory the game changed and that isn't on disk yet (before quitting).
    pub fn flush(&mut self) {
        if self.watcher.dirty() {
            self.watcher
                .reset(self.flash_writes.load(Ordering::Relaxed));
            self.write_save();
        }
    }

    /// Restores a backup file (or any savestate of this ROM).
    pub fn load_state_file(&mut self, path: &Path) -> Result<(), String> {
        let state = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        self.nds.load_savestate(&state).map_err(|e| e.to_string())?;
        self.watcher
            .reset(self.flash_writes.load(Ordering::Relaxed));
        Ok(())
    }

    /// The validated mailbox (magic and version), as its 512 bytes of main RAM.
    pub fn mailbox(&self) -> Option<&[u8]> {
        let mb = self
            .nds
            .main_ram()
            .get(self.mailbox_offset..self.mailbox_offset + MAILBOX_SIZE)?;
        let magic = u32::from_le_bytes(mb[0..4].try_into().unwrap());
        let version = u16::from_le_bytes([mb[4], mb[5]]);
        (magic == COOP_MAGIC && u32::from(version) == COOP_MAILBOX_VERSION).then_some(mb)
    }

    pub fn mailbox_offset(&self) -> usize {
        self.mailbox_offset
    }

    /// Reports something to the window (hooks: the bridge's backups, its save slots).
    pub fn push_event(&mut self, event: Event) {
        self.events.push(event);
    }

    /// Takes what happened since the last call.
    pub fn take_events(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.events)
    }

    /// Both screens, top then bottom: 256 x 384 pixels, 0x00RRGGBB.
    pub fn screens(&self, out: &mut Vec<u32>) {
        out.clear();
        out.extend_from_slice(self.nds.framebuffer(0));
        out.extend_from_slice(self.nds.framebuffer(1));
    }
}

/// FNV-1a over both screens: a framebuffer hash for replay tests.
pub fn screen_hash(emu: &Emulator) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for screen in 0..2 {
        for px in emu.nds.framebuffer(screen) {
            for b in px.to_le_bytes() {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
        }
    }
    h
}

/// Where the player's `PlayerSaveData` (pret include/player_avatar.h: `hasRunningShoes`, then
/// `runningShoesLock`, u16 each) is in main RAM (an offset from 0x02000000): the save (the pointer
/// `sSaveDataPtr`, hg-engine rom.ld), its local field data (save array 5, pret
/// constants/save_arrays.h: its header in hg-engine's `SaveData.arrayHeaders`, 0x2F014, checked by
/// its id and size), the player 0x6C into it (pret src/save_local_field_data.c: five 20-byte
/// `Location`s, three u16 and a u8, 4-aligned). None when anything doesn't check out.
/// Maps the smooth camera stays off in: Violet Gym (pret MAP_VIOLET_GYM, hg-engine MAP_T22GYM0101),
/// whose own camera the steady one squeezed (the people flattened; the v0.7.3 play test).
const STEADY_OFF_MAPS: [u16; 1] = [135];

/// Whether the game has overlay `id` loaded: pret src/poke_overlay.c `sOverlayRegions`, three
/// regions of eight `{ u32 id, BOOL active }` (at 0x021D0DF0: pret c436b8610^ asm/poke_overlay.s,
/// `_021D0DF0`; the field shows 1, 2, 3, 27, 129 and 131 there).
pub fn overlay_loaded(ram: &[u8], id: u32) -> bool {
    const LOADED: usize = 0x021D_0DF0 - 0x0200_0000;
    (0..24).any(|i| {
        let at = LOADED + i * 8;
        let word = |o: usize| {
            ram.get(o..o + 4)
                .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
        };
        word(at) == Some(id) && word(at + 4) == Some(1)
    })
}

fn running_shoes_at(ram: &[u8]) -> Option<usize> {
    const BASE: u32 = 0x0200_0000;
    const SAVE_DATA_PTR: u32 = 0x021D_2228;
    const DYNAMIC_REGION: u32 = 0x10;
    const ARRAY_HEADERS: u32 = 0x2_F014;
    const LOCAL_FIELD_DATA: u32 = 5;
    // 0x80 bytes, as the save keeps it: 0x84 (with its footer).
    const LOCAL_FIELD_DATA_SIZE: u32 = 0x84;
    const PLAYER: u32 = 0x6C;
    let word = |a: u32| -> Option<u32> {
        let o = a.checked_sub(BASE)? as usize;
        Some(u32::from_le_bytes(ram.get(o..o + 4)?.try_into().ok()?))
    };
    let save = word(SAVE_DATA_PTR)?;
    let header = save.checked_add(ARRAY_HEADERS + LOCAL_FIELD_DATA * 16)?;
    if word(header)? != LOCAL_FIELD_DATA || word(header + 4)? != LOCAL_FIELD_DATA_SIZE {
        return None;
    }
    let at = save
        .checked_add(DYNAMIC_REGION)?
        .checked_add(word(header + 8)?)?
        .checked_add(PLAYER)?;
    let o = at.checked_sub(BASE)? as usize;
    (o + 4 <= ram.len()).then_some(o)
}
