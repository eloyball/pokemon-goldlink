//! The bridge's per-frame work (the C# bridge's `UpdateValues` and the connection lifecycle),
//! ported step for step. It runs on the emulation thread after every frame; the window calls
//! [`Bridge::join`] / [`Bridge::leave`] and reads [`Bridge::view`].

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use goldlink_proto as wire;

use crate::avatars::{self, AvatarChoice};
use crate::config::{NetConfig, random_u64};
use crate::layout::*;
use crate::link::{self, LinkCarrier};
use crate::net::{self, RelayClient};
use crate::sanitize::{self, Limits};
use crate::slots::{self, SaveSlots};
use crate::text;
use crate::worlds::{WorldList, is_world_code};
use goldlink_runtime::backups::{self, Backups};

/// Receives every message the bridge shows: `(text, is_error)`.
pub type StatusListener = Box<dyn FnMut(&str, bool) + Send>;

/// What the bridge needs from the emulator, between frames.
pub trait Machine {
    fn main_ram(&mut self) -> &mut [u8];
    /// The cart's save memory.
    fn cart(&mut self) -> &mut [u8];
    fn savestate(&mut self) -> Option<Vec<u8>>;
    fn load_savestate(&mut self, state: &[u8]) -> Result<(), String>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkState {
    Offline,
    Resolving,
    Connecting,
    Connected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotState {
    None,
    Swapping,
    Ready,
    /// The world's adventure started and this computer has no save for it (UC8 §2.3): no blank
    /// swap, no New Game (the relay would turn the new trainer away at its first save anyway).
    /// Held until the player leaves, or imports the save and calls `recheck_save`.
    Missing,
}

/// Things the emulator side must do after a frame.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Actions {
    /// The bridge put another world's save into the cart: write the cart's save file now, or a
    /// restart before the next in-game save would bring the old one back.
    pub cart_replaced: bool,
    /// Power-cycle now, straight into the game on the cart as it is (UC9 §2:
    /// `Emulator::boot_into_game`). Only asked of hosts that said they can.
    pub boot_into_game: bool,
    pub backup_taken: Option<PathBuf>,
    pub backup_failed: Option<String>,
    /// The game just stopped responding ([`GAME_HANG_FRAMES`]): the host writes a report.
    pub game_hung: bool,
}

/// Emulated frames the ROM's heartbeat (its main loop's SysTask) may stand still in a session
/// before the game is taken for stopped: a black screen with the music playing on (the ARM7
/// keeps the sound), seen by the user and their friends in v0.7.1, a failed assert or a loop
/// the ARM9 never leaves. Ten seconds: loading and saving keep the main loop running.
pub const GAME_HANG_FRAMES: u32 = 600;

/// What the game is showing (UC9 §3.1: which screen matters).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scene {
    /// Walking, talking: all on the top screen.
    Overworld,
    /// The start menu (X): its icons are on the touch screen, the top screen points down to them.
    StartMenu,
    /// A battle: the battle on top, its menus on the touch screen.
    Battle,
    /// An application over the overworld (party, bag, Pokégear, PC, Pokédex…): mostly on the
    /// touch screen.
    App,
    /// Between two of these (a warp, one application handing over to the next).
    Changing,
    /// Not in a game yet (Oak's speech, the title), or no mailbox.
    Unknown,
}

/// What a game with this mailbox is showing (UC9 §3.1), from the ROM's own account of the local
/// player (what it tells teammates): no game address is read.
pub fn scene_of(mailbox: &[u8]) -> Scene {
    let Some(ps) = mailbox.get(LOCAL_PLAYER..LOCAL_PLAYER + PLAYER_STATE_SIZE) else {
        return Scene::Unknown;
    };
    if u32_at(ps, PS_TRAINER_ID) == 0 {
        // Never been in the overworld since this boot (Oak's speech, the title).
        return Scene::Unknown;
    }
    if ps[PS_IS_ACTIVE] == 1 {
        // In the overworld, "a menu" is the start menu (coop_ghosts.c Coop_FieldActivity).
        return if u32::from(ps[PS_ACTIVITY]) == goldlink_abi::CoopActivity::COOP_ACTIVITY_MENU {
            Scene::StartMenu
        } else {
            Scene::Overworld
        };
    }
    match u32::from(ps[PS_ACTIVITY]) {
        goldlink_abi::CoopActivity::COOP_ACTIVITY_BATTLE => Scene::Battle,
        goldlink_abi::CoopActivity::COOP_ACTIVITY_MENU => Scene::App,
        _ => Scene::Changing,
    }
}

/// Whether the game shows Elm's choice of the first Pokémon (the Poké Balls on the touch screen,
/// the Pokémon on the top screen): an application in Elm's lab while the player has no Pokémon
/// yet (no follower). The start menu's applications there are told apart by the window (what
/// opened it).
pub fn choosing_starter_of(mailbox: &[u8]) -> bool {
    let Some(ps) = mailbox.get(LOCAL_PLAYER..LOCAL_PLAYER + PLAYER_STATE_SIZE) else {
        return false;
    };
    scene_of(mailbox) == Scene::App
        && u32::from(u16_at(ps, PS_MAP_ID)) == goldlink_abi::COOP_MAP_ELMS_LAB
        && u16_at(ps, PS_FOLLOWER_SPECIES) == 0
}

/// A snapshot for the window's world panel.
#[derive(Debug, Clone)]
pub struct View {
    pub link: LinkState,
    pub slot: Option<u8>,
    pub message: String,
    pub message_is_error: bool,
    /// The mailbox, when the ROM has published it.
    pub mailbox: Option<Vec<u8>>,
    pub local_player: [u8; PLAYER_STATE_SIZE],
    pub room: String,
    pub room_rules: Option<(u16, u8)>,
    pub save_line: String,
    pub has_backups: bool,
    /// A world's relay presented another certificate than the pinned one (its fingerprint, hex):
    /// the world panel offers to trust it.
    pub identity_change: Option<String>,
    /// Connected and the world's save is in the cart: the game can be shown (UC8 §2.2).
    pub slot_ready: bool,
    /// Connected to a started world whose save isn't on this computer (UC8 §2.3).
    pub save_missing: bool,
    /// The game is in the overworld with its save, or in Oak's speech for a new one: with
    /// `slot_ready`, the window shows the game (UC9 §2: never the boot's black screens).
    pub game_started: bool,
    /// The ROM is in a session: its save is in play (`was_in_active_session`), or it's saving
    /// on its way back to the title after a disconnect (`disconnect_state` != 0). False once it's
    /// back at the title (UC8 §2.2: the game may stop then), and in Oak's speech, where a new
    /// game has nothing to save yet (UC9 §2).
    pub game_in_session: bool,
    /// The ROM's count of completed save writes (0 until its first): a change means the game
    /// just saved, and the bridge has already kept that save for its world.
    pub save_counter: u32,
    /// A backup waits to be loaded on the next frame.
    pub restore_pending: bool,
    /// The game has stopped responding (its heartbeat stood still [`GAME_HANG_FRAMES`]): it can't
    /// save; the last emergency backup is the way back.
    pub game_hung: bool,
}

/// A world's relay presented another QUIC certificate than the one pinned with it.
#[derive(Debug, Clone)]
struct IdentityChange {
    code: String,
    server: String,
    fingerprint: [u8; 32],
    quic_port: u16,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

const SERVER_TIMEOUT: Duration = Duration::from_secs(3);
/// In a link session (dev/docs/LINK_BATTLE_REWORK.md part 3): past the relay's 30 s deadline and
/// the 60 s it keeps a called-off player's slot, so the relay decides, and this game hears it,
/// whenever the network comes back in time.
const LINK_SERVER_TIMEOUT: Duration = Duration::from_secs(65);
/// In a link session, a server quiet this long shows "Waiting for the server…".
const LINK_SERVER_QUIET: Duration = Duration::from_secs(1);
const CALLED_OFF: &str = "The battle was called off";
/// Challenges prove the relay is reachable, but must lead to a real OK packet within this long
/// (a NAT that changes our port per packet would otherwise keep us "connecting" forever).
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const SWAP_RETRY: Duration = Duration::from_secs(10);

/// Vanilla's main work (pret main.c `_02111868`): the running app's manager at +4, which starts
/// with a copy of the app's template (init first). And Oak's speech's template
/// (`gApplication_OakSpeech`), where New Game begins (UC9 §2).
const MAIN_WORK: usize = 0x0211_1868;
const APP_OAK_SPEECH: usize = 0x0210_6068;

/// Whether the running app is Oak's speech, read from main RAM (4 MB at 0x02000000).
fn oak_speech_running(ram: &[u8]) -> bool {
    let word = |addr: usize| -> Option<usize> {
        let o = addr.checked_sub(0x0200_0000)?;
        Some(u32::from_le_bytes(ram.get(o..o + 4)?.try_into().ok()?) as usize)
    };
    let running = word(MAIN_WORK + 4).filter(|&m| m != 0).and_then(word);
    running.is_some() && running == word(APP_OAK_SPEECH)
}

pub struct Bridge {
    dir: PathBuf,
    pub config: NetConfig,
    avatars: Vec<AvatarChoice>,
    avatar_id: u8,
    net: RelayClient,
    resolving: Option<Receiver<Option<net::Target>>>,
    pending_join: Option<(String, String, bool)>,

    link: LinkState,
    host_mode: bool,
    room_code: [u8; 6],
    active_room: String,
    active_server: String,
    active_action: u8,
    host_token: u32,
    assigned_slot: u8,
    sequence: u32,
    bridge_heartbeat: u32,
    last_server_packet: Instant,
    clear_payload_pending: bool,
    /// Gym gate: teammates may challenge bosses while this player is behind on badges.
    pub allow_ahead: bool,

    local_player: [u8; PLAYER_STATE_SIZE],
    session_out: [u8; SESSION_OUT_SIZE],
    trade_out: Option<[u8; TRADE_OUT_SIZE]>,
    /// QUIC by default (protocol 9, the rework plan §7.3): a world's first connection says hello
    /// over UDP without any secret, to learn the relay's QUIC offer (`probe`); what it learned,
    /// pinned with the world on the first OK; a changed certificate, for the world panel.
    probe: bool,
    learned: Option<wire::QuicOffer>,
    identity_change: Option<IdentityChange>,
    /// Over QUIC (protocol 9): the trade travels on a trade stream while the ROM has an
    /// exchange open; the TradeOut last sent on it.
    trade_stream: bool,
    trade_sent: Option<[u8; TRADE_OUT_SIZE]>,
    challenge_up: Option<[u8; wire::CHALLENGE_UP_SIZE]>,
    badge_mask_local: u16,
    heartbeat_rom: u32,
    /// The ROM's heartbeat as last seen by the hang watch, and the frames it has stood still.
    watch_heartbeat: u32,
    rom_still: u32,
    game_hung: bool,
    limits: Limits,
    room_rules: Option<(u16, u8)>,
    link_carrier: LinkCarrier,
    /// The referee's line on the status bar while shown, and what it replaced.
    link_status: Option<String>,
    status_before_link: String,
    /// The last post_frame: a game frozen longer than SERVER_TIMEOUT gives the server a fresh
    /// window when it resumes (the silence was ours).
    last_frame: Option<Instant>,

    slots: SaveSlots,
    slot_state: SlotState,
    slot_key: Option<String>,
    last_save_counter: Option<u32>,
    /// The world whose adventure-start save is behind this player (see [`start_save`]).
    start_saved: Option<String>,
    last_rom_heartbeat: u32,
    swap_requested: Instant,
    /// The host power-cycles the emulator straight into the game when asked
    /// ([`Actions::boot_into_game`]): the window's emulation thread does ([`crate::hook::BridgeHook`]);
    /// bare hosts (the dev binary's Lua runs) don't, and get the ROM's restart to the title.
    boots_into_game: bool,
    /// Asked for on this frame (taken by `post_frame`).
    boot_into_game: bool,
    /// The game is in the overworld with its save, or in Oak's speech (a new game): the window
    /// can show it (UC9 §2).
    game_started: bool,
    /// Oak's speech is running: a new game with nothing to save yet, although the ROM counts the
    /// session as started (the startup gate passed at New Game).
    new_game_intro: bool,
    /// The battle's menu, when one runs (UC9 §3.2: the one-screen HUD).
    battle_ui: Option<crate::battle_ui::BattleUi>,
    naming: Option<crate::naming::Naming>,
    game_text: Option<crate::battle_ui::GameText>,
    /// The field's open choice menu's words, and the text boxes' font (`menu_text`).
    menu_words: Vec<Vec<u16>>,
    game_font: Option<std::sync::Arc<crate::menu_text::GameFont>>,
    font_read: bool,
    /// The wider picture's side when the window shows it: the game's HP boxes are moved out
    /// toward its edges by that much (0: left where the game puts them).
    pub box_shift: i32,
    /// The wider picture's side the window shows, in DS pixels (0: the DS's own picture): the
    /// ROM culls the top screen's sprites for it (gCoopCommBlock.wide_side).
    pub wide_side: u8,
    backups: Backups,
    next_backup: Option<Instant>,
    /// A backup being written (on a thread of its own), its result to come.
    backup_writing: Option<std::sync::mpsc::Receiver<Result<PathBuf, String>>>,
    pending_restore: Option<PathBuf>,
    worlds: WorldList,

    message: String,
    message_is_error: bool,
    mailbox_copy: Option<Vec<u8>>,
    /// Called with every message the bridge shows (dev tools log them).
    pub status_listener: Option<StatusListener>,
}

impl Bridge {
    /// `dir` holds `coop_config.json`, `coop_worlds.json`, `coop_saves/` and `coop_backups/`
    /// (the BizHawk bridge's config folder). `avatar_files` are where `coop_avatars.json` may be.
    pub fn new(dir: &Path, avatar_files: &[PathBuf]) -> std::io::Result<Self> {
        let config = NetConfig::load_or_create(dir);
        let avatars = avatars::load(avatar_files);
        let avatar_id = avatars
            .iter()
            .find(|a| a.key == config.avatar)
            .map_or(0, |a| a.id);
        let saves = dir.join("coop_saves");
        Ok(Self {
            dir: dir.to_owned(),
            avatars,
            avatar_id,
            net: RelayClient::new()?,
            resolving: None,
            pending_join: None,
            link: LinkState::Offline,
            host_mode: false,
            room_code: [0; 6],
            active_room: String::new(),
            active_server: String::new(),
            active_action: 0,
            host_token: 0,
            assigned_slot: PLAYER_ID_NONE,
            sequence: 0,
            bridge_heartbeat: 0,
            last_server_packet: Instant::now(),
            clear_payload_pending: true,
            allow_ahead: false,
            local_player: [0; PLAYER_STATE_SIZE],
            session_out: [0; SESSION_OUT_SIZE],
            trade_out: None,
            trade_stream: false,
            trade_sent: None,
            probe: false,
            learned: None,
            identity_change: None,
            challenge_up: None,
            badge_mask_local: 0,
            heartbeat_rom: 0,
            watch_heartbeat: 0,
            rom_still: 0,
            game_hung: false,
            limits: Limits {
                map_id: 0,
                species: 0,
            },
            room_rules: None,
            link_carrier: LinkCarrier::new(),
            link_status: None,
            status_before_link: String::new(),
            last_frame: None,
            slots: SaveSlots::new(&saves),
            slot_state: SlotState::None,
            slot_key: None,
            last_save_counter: None,
            start_saved: None,
            last_rom_heartbeat: 0,
            swap_requested: Instant::now(),
            boots_into_game: false,
            boot_into_game: false,
            game_started: false,
            new_game_intro: false,
            battle_ui: None,
            naming: None,
            game_text: None,
            menu_words: Vec::new(),
            game_font: None,
            font_read: false,
            box_shift: 0,
            wide_side: 0,
            backups: Backups::new(dir.join("coop_backups")),
            next_backup: None,
            backup_writing: None,
            pending_restore: None,
            worlds: WorldList::new(dir, &saves),
            message: text::DEFAULT_MESSAGE.into(),
            message_is_error: false,
            mailbox_copy: None,
            status_listener: None,
            config,
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn link(&self) -> LinkState {
        self.link
    }

    pub fn worlds(&self) -> &WorldList {
        &self.worlds
    }

    pub fn forget_world(&mut self, code: &str) {
        self.worlds.forget(code);
    }

    pub fn avatars(&self) -> &[AvatarChoice] {
        &self.avatars
    }

    pub fn avatar_id(&self) -> u8 {
        self.avatar_id
    }

    /// Picks the avatar (offline only); remembered by key.
    pub fn set_avatar(&mut self, id: u8) {
        if self.link != LinkState::Offline {
            return;
        }
        if let Some(a) = self.avatars.iter().find(|a| a.id == id) {
            self.avatar_id = a.id;
            self.config.avatar = a.key.clone();
            self.config.save(&self.dir).ok();
        }
    }

    /// The host's world settings (offline only).
    pub fn set_host_options(&mut self, party_size: u8, rules: u16) {
        if self.link != LinkState::Offline {
            return;
        }
        self.config.party_size = party_size.clamp(2, MAX_PLAYERS as u8);
        self.config.challenge_rules = wire::sanitize_challenge_rules(rules);
    }

    /// The local player's current activity (CoopActivity), from the last snapshot.
    pub fn local_activity(&self) -> u8 {
        self.local_player[PS_ACTIVITY]
    }

    /// The battle's menu as the game shows it on the touch screen, when a battle runs.
    pub fn battle_ui(&self) -> Option<crate::battle_ui::BattleUi> {
        self.battle_ui.clone()
    }

    /// The naming screen, while it's open (a nickname, a box's name, the player's name).
    pub fn naming(&self) -> Option<crate::naming::Naming> {
        self.naming
    }

    /// The battle's menu with its words, for the one-screen HUD (once the ROM's text is read).
    pub fn battle_hud(&self) -> Option<crate::battle_ui::BattleHud> {
        Some(self.game_text.as_ref()?.hud(self.battle_ui.as_ref()?))
    }

    /// The game's HP boxes and how far melonDS moves them: the opponents' to the left, the
    /// player's to the right (empty unless the window shows the wider picture: `box_shift`).
    pub fn moved_boxes(&self) -> Vec<[i32; 7]> {
        match &self.battle_ui {
            Some(ui) if self.box_shift > 0 => crate::battle_ui::box_moves(ui, self.box_shift),
            _ => Vec::new(),
        }
    }

    /// The ROM's words for the HUD; read once, from the emulation thread (`BridgeHook`).
    pub fn has_game_text(&self) -> bool {
        self.game_text.is_some()
    }

    /// The field's open choice menu, in the game's character codes (`menu_text::read_menu`).
    pub fn menu_words(&self) -> &[Vec<u16>] {
        &self.menu_words
    }

    /// The text boxes' font, once read from the ROM (`BridgeHook`).
    pub fn game_font(&self) -> Option<std::sync::Arc<crate::menu_text::GameFont>> {
        self.game_font.clone()
    }

    pub fn set_game_font(&mut self, font: Option<crate::menu_text::GameFont>) {
        self.game_font = font.map(std::sync::Arc::new);
        self.font_read = true;
    }

    pub fn has_game_font(&self) -> bool {
        self.font_read
    }

    pub fn set_game_text(&mut self, text: crate::battle_ui::GameText) {
        self.game_text = Some(text);
    }

    /// What the game is showing, for the one-screen layout (UC9 §3.1).
    pub fn scene(&self) -> Scene {
        self.mailbox_copy
            .as_deref()
            .map_or(Scene::Unknown, scene_of)
    }

    /// Whether the game shows the choice of the first Pokémon ([`choosing_starter_of`]).
    pub fn choosing_starter(&self) -> bool {
        self.mailbox_copy
            .as_deref()
            .is_some_and(choosing_starter_of)
    }

    fn set_status(&mut self, message: impl Into<String>, is_error: bool) {
        self.message = message.into();
        self.message_is_error = is_error;
        if let Some(l) = self.status_listener.as_mut() {
            l(&self.message, is_error);
        }
    }

    /// Join (`create` false) or create a world on `server`. Looked up off the emulation thread.
    pub fn join(&mut self, server: &str, code: &str, create: bool) {
        if self.link != LinkState::Offline || !is_world_code(code) {
            return;
        }
        let server = server.trim().to_owned();
        if server.is_empty() {
            // No address is built in (Milestone 6 §4.3): the world's host shares theirs.
            self.set_status(
                "Enter the server address (host:port) your world's host gave you.",
                true,
            );
            return;
        }
        self.link = LinkState::Resolving;
        self.identity_change = None;
        self.host_mode = create;
        self.set_status(format!("Looking up {server}…"), false);
        let (tx, rx) = std::sync::mpsc::channel();
        let s = server.clone();
        std::thread::spawn(move || {
            tx.send(net::resolve(&s)).ok();
        });
        self.resolving = Some(rx);
        self.pending_join = Some((server, code.to_owned(), create));
    }

    fn poll_resolve(&mut self) {
        let Some(rx) = &self.resolving else { return };
        let result = match rx.try_recv() {
            Ok(r) => r,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => None,
        };
        self.resolving = None;
        let Some((server, code, create)) = self.pending_join.take() else {
            return;
        };
        if self.link != LinkState::Resolving {
            return; // left meanwhile
        }
        let Some(addr) = result else {
            self.link = LinkState::Offline;
            self.set_status(
                format!(
                    "Couldn't find the server \"{server}\". Use host:port, e.g. 127.0.0.1:7777."
                ),
                true,
            );
            return;
        };
        // QUIC by default (protocol 9, the rework plan §7.3). An address typed with its
        // fingerprint goes over QUIC as typed; a world played on this server before, over QUIC to
        // the port and certificate pinned then (never over UDP: no silent fallback); a new one
        // starts with a hello that carries no secret, which learns the relay's QUIC offer.
        let mut target = addr;
        self.probe = false;
        self.learned = None;
        if target.pin.is_none() {
            match self
                .worlds
                .pin_for(&code, &server)
                .and_then(|(p, port)| Some((net::parse_pin(&p)?, port)))
            {
                Some((pin, port)) => {
                    target = net::Target {
                        addr: std::net::SocketAddr::new(target.addr.ip(), port),
                        pin: Some(pin),
                    };
                }
                None => self.probe = true,
            }
        }
        self.net.connect_fresh(target);
        self.room_code.copy_from_slice(code.as_bytes());
        self.active_room = code.clone();
        self.active_server = server.clone();
        self.active_action = if create {
            wire::ROOM_ACTION_CREATE
        } else {
            wire::ROOM_ACTION_JOIN
        };
        self.assigned_slot = PLAYER_ID_NONE;
        self.last_server_packet = Instant::now();
        self.begin_new_session();
        // A fresh host token on every create attempt.
        self.host_token = if create {
            (random_u64() as u32).max(1)
        } else {
            0
        };
        self.link = LinkState::Connecting;
        self.set_status(
            if create {
                format!("Creating world {code}…")
            } else {
                format!("Joining world {code}…")
            },
            false,
        );
        self.config.server = server;
        self.config.save(&self.dir).ok();
    }

    /// The QUIC connection's counters, for dev tools (None over UDP).
    pub fn quic_stats(&self) -> Option<String> {
        self.net.quic_stats()
    }

    /// QUIC only: moves the connection to a new local port (tests a NAT rebinding).
    pub fn rebind(&self) -> bool {
        self.net.rebind()
    }

    /// Leaves the world (the Leave button).
    pub fn leave(&mut self) {
        self.disconnect("Left the world.", false);
    }

    /// Leaves with another message (dev tools say why).
    pub fn leave_with(&mut self, message: &str) {
        self.disconnect(message, false);
    }

    fn disconnect(&mut self, reason: &str, is_error: bool) {
        if matches!(self.link, LinkState::Connecting | LinkState::Connected) {
            // One-shot LEAVE so the relay frees the slot at once.
            let pkt = self.build_client_packet(wire::ROOM_ACTION_LEAVE);
            self.net.send(&pkt);
        }
        self.link = LinkState::Offline;
        self.resolving = None;
        self.pending_join = None;
        self.probe = false;
        self.learned = None;
        self.next_backup = None;
        self.assigned_slot = PLAYER_ID_NONE;
        self.active_room.clear();
        self.clear_payload_pending = true;
        self.begin_new_session();
        self.set_status(reason.to_owned(), is_error);
    }

    fn begin_new_session(&mut self) {
        self.net.begin_session();
        self.slot_key = None;
        self.slot_state = SlotState::None;
    }

    /// The emulator powered on again: the mailbox comes back empty.
    pub fn on_reboot(&mut self) {
        self.clear_payload_pending = true;
    }

    /// Takes the next backup at the next safe moment instead of after the interval.
    pub fn backup_soon(&mut self) {
        self.next_backup = Some(Instant::now());
    }

    /// A backup asked for ([`Self::backup_soon`]) isn't written yet (it waits for a safe
    /// moment, then its file).
    pub fn backup_pending(&self) -> bool {
        self.backup_writing.is_some()
            || (self.slot_key.is_some()
                && self.slot_state == SlotState::Ready
                && self.next_backup.is_some_and(|t| t <= Instant::now()))
    }

    /// This host power-cycles the emulator when [`Actions::boot_into_game`] asks (UC9 §2).
    pub fn set_boots_into_game(&mut self, yes: bool) {
        self.boots_into_game = yes;
    }

    /// A new emulator is starting (the launcher starts one per session, UC8): what the bridge
    /// knew of the last one's game is dropped, so nothing reads a game that's gone.
    pub fn forget_game(&mut self) {
        self.mailbox_copy = None;
        self.last_save_counter = None;
        self.last_rom_heartbeat = 0;
        self.rom_still = 0;
        self.game_hung = false;
        self.game_started = false;
        self.new_game_intro = false;
        self.battle_ui = None;
        self.clear_payload_pending = true;
    }

    /// The world's backups (offline: the last world's), newest first.
    pub fn backups(&self) -> Vec<backups::Backup> {
        let key = self
            .slot_key
            .clone()
            .unwrap_or_else(|| self.slots.owner().to_owned());
        if key.is_empty() {
            Vec::new()
        } else {
            self.backups.list(&key)
        }
    }

    /// Restores a backup on the next frame (offline only: the restored game still thinks it's in
    /// the world, so the ROM's disconnect flow saves it and returns to the title).
    pub fn restore_backup(&mut self, path: PathBuf) {
        if self.link == LinkState::Offline {
            self.pending_restore = Some(path);
        }
    }

    // ------------------------------------------------------------------
    // Around every frame (the emulation thread)
    // ------------------------------------------------------------------

    /// Before a frame: only the link's incoming messages (they reach the game a frame sooner).
    pub fn pre_frame(&mut self, ram: &mut [u8], _mailbox: usize) {
        if self.link == LinkState::Connected {
            for p in self.net.take_ok_packets() {
                self.link_carrier.on_server_packet(&p);
            }
            self.link_carrier.on_stream_msgs(self.net.take_link_in());
            self.link_carrier.pump_in(ram, self.assigned_slot);
        }
    }

    pub fn post_frame(&mut self, m: &mut dyn Machine, mailbox: usize) -> Actions {
        let mut actions = Actions::default();
        self.poll_resolve();
        // This game was frozen (a sleeping machine, a stalled process): the server's silence
        // meanwhile was ours, so it gets a fresh window to answer (link rework part 3).
        let frame_at = Instant::now();
        if self.link == LinkState::Connected
            && self
                .last_frame
                .is_some_and(|t| frame_at.duration_since(t) > SERVER_TIMEOUT)
        {
            self.last_server_packet = frame_at;
        }
        self.last_frame = Some(frame_at);

        if let Some(path) = self.pending_restore.take() {
            let loaded = std::fs::read(&path)
                .map_err(|e| e.to_string())
                .and_then(|s| m.load_savestate(&s));
            match loaded {
                Ok(()) => self.set_status(
                    "Backup restored. The game saves it and returns to the title screen; then join your world again.",
                    false,
                ),
                Err(e) => self.set_status(format!("Could not load that backup: {e}"), true),
            }
            return actions;
        }

        let ram_len = m.main_ram().len();
        if mailbox + MAILBOX_SIZE > ram_len {
            self.mailbox_copy = None;
            return actions;
        }
        {
            let ram = m.main_ram();
            let mb = &ram[mailbox..mailbox + MAILBOX_SIZE];
            if u32_at(mb, MAGIC) != goldlink_abi::COOP_MAGIC
                || u32::from(u16_at(mb, VERSION)) != goldlink_abi::COOP_MAILBOX_VERSION
            {
                self.mailbox_copy = None;
                return actions;
            }
            self.limits = Limits {
                map_id: u16_at(mb, LIMIT_MAP_ID),
                species: u16_at(mb, LIMIT_SPECIES),
            };
        }

        // Tell the ROM we're alive (its disconnect watchdog), and our own look.
        self.bridge_heartbeat = self.bridge_heartbeat.wrapping_add(1);
        {
            let ram = m.main_ram();
            put_u32(ram, mailbox + HEARTBEAT_BRIDGE, self.bridge_heartbeat);
            ram[mailbox + LOCAL_AVATAR] = self.avatar_id;
            ram[mailbox + WIDE_SIDE] = self.wide_side;
        }
        self.read_local_player(m.main_ram(), mailbox);
        {
            let ram = m.main_ram();
            self.new_game_intro = oak_speech_running(ram);
            self.game_started = ram[mailbox + WAS_IN_ACTIVE_SESSION] == 1 || self.new_game_intro;
            let battle = crate::battle_ui::read(ram);
            // A Pokémon caught: a backup once the battle is over, besides the timed ones (the
            // v0.7.3 play test; a Nuzlocke's catches are worth keeping). The outcome is set while
            // the battle closes; the backup waits for a safe moment in the field.
            if self
                .battle_ui
                .as_ref()
                .is_some_and(|b| b.outcome == crate::battle_ui::OUTCOME_CAUGHT)
                && battle.is_none()
            {
                log::info!("a Pokémon was caught: a backup soon");
                self.backup_soon();
            }
            self.battle_ui = battle;
            self.naming = crate::naming::read(ram);
        }
        if self.update_save_slot(m, mailbox) {
            actions.cart_replaced = true;
        }
        actions.game_hung = self.watch_game(m, mailbox);
        actions.boot_into_game = std::mem::take(&mut self.boot_into_game);

        if !matches!(self.link, LinkState::Connecting | LinkState::Connected) {
            self.net.take_ok_packets();
            self.link_carrier.pump(m.main_ram(), None, PLAYER_ID_NONE);
            self.send_link_stream_cmds();
            self.clear_rom_connection_state(m.main_ram(), mailbox, self.clear_payload_pending);
            self.copy_mailbox(m.main_ram(), mailbox);
            return actions;
        }

        self.process_latest_server_packet(m.main_ram(), mailbox);
        if self.check_quic(m.main_ram(), mailbox) {
            self.copy_mailbox(m.main_ram(), mailbox);
            return actions;
        }
        if self.link == LinkState::Offline {
            self.copy_mailbox(m.main_ram(), mailbox);
            return actions; // the server turned us down
        }
        for p in self.net.take_ok_packets() {
            self.link_carrier.on_server_packet(&p);
        }
        let in_link = {
            let ram = m.main_ram();
            let block = link::find(ram, u32_at(ram, mailbox + EXCHANGE_PTR));
            self.link_carrier.on_stream_msgs(self.net.take_link_in());
            self.link_carrier.set_stream(self.net.is_quic());
            self.link_carrier.pump(ram, block, self.assigned_slot);
            block.is_some()
        };
        self.send_link_stream_cmds();
        self.show_link_referee(m.main_ram(), mailbox, in_link);
        self.try_take_backup(m, mailbox, &mut actions);

        let now = Instant::now();
        let handshaking = self
            .net
            .last_challenge()
            .is_some_and(|t| now.duration_since(t) <= SERVER_TIMEOUT)
            && now.duration_since(self.last_server_packet) <= HANDSHAKE_TIMEOUT;
        // In a link session the relay is the referee: a quiet server is waited for past its
        // deadline, then this game ends its battle on its own (the ROM sees the room gone).
        let server_timeout = if in_link {
            LINK_SERVER_TIMEOUT
        } else {
            SERVER_TIMEOUT
        };
        if !handshaking && now.duration_since(self.last_server_packet) > server_timeout {
            // Never connected: no answer at all. Besides a wrong address or a closed port, an old
            // relay drops another version's packets without a word.
            let reason = if self.link == LinkState::Connecting {
                match self.net.quic_port() {
                    // No silent fallback to UDP (protocol 9).
                    Some(port) => format!(
                        "Couldn't reach the server over its encrypted connection (UDP {port}). \
                         Check that it's running and that its UDP port is open."
                    ),
                    None => text::no_answer(),
                }
            } else {
                "Lost the connection to the server.".into()
            };
            self.disconnect(&reason, true);
            self.clear_rom_connection_state(m.main_ram(), mailbox, true);
            self.copy_mailbox(m.main_ram(), mailbox);
            return actions;
        }

        self.update_trade_stream();
        let pkt = self.build_client_packet(self.active_action);
        self.net.send(&pkt);
        self.copy_mailbox(m.main_ram(), mailbox);
        actions
    }

    /// QUIC by default (protocol 9): the relay's offer after the secret-free hello, and a
    /// certificate that isn't the pinned one. True when it ended the connection.
    fn check_quic(&mut self, ram: &mut [u8], mailbox: usize) -> bool {
        if self.probe
            && let Some(offer) = self.net.take_offer()
        {
            self.probe = false;
            if let (Some(o), Some(server)) = (offer, self.net.server()) {
                // The relay offers QUIC: on to it, pinned to the certificate it named.
                self.learned = Some(o);
                self.net.set_server(net::Target {
                    addr: std::net::SocketAddr::new(server.ip(), o.port),
                    pin: Some(o.fingerprint),
                });
                self.net.begin_session();
                self.last_server_packet = Instant::now();
            }
            // No offer (a relay run with --no-quic): plain UDP, as before protocol 9.
        }
        if let Some(net::QuicError::IdentityChanged(seen)) = self.net.take_quic_error() {
            self.identity_change = Some(IdentityChange {
                code: self.active_room.clone(),
                server: self.active_server.clone(),
                fingerprint: seen,
                quic_port: self.net.quic_port().unwrap_or(0),
            });
            self.disconnect(
                "This server's identity changed since you last played. If its host replaced its \
                 certificate, trust the new one below; otherwise don't play there.",
                true,
            );
            self.clear_rom_connection_state(ram, mailbox, true);
            return true;
        }
        false
    }

    /// The world panel's "trust the new identity": pins the certificate the relay presented
    /// (the world's last join failed on it). True if a world was re-pinned.
    pub fn trust_new_identity(&mut self) -> bool {
        let Some(ic) = self.identity_change.take() else {
            return false;
        };
        let port = self
            .worlds
            .pin_for(&ic.code, &ic.server)
            .map_or(ic.quic_port, |(_, p)| p);
        if self.worlds.find(&ic.code).is_none() {
            return false;
        }
        self.worlds
            .set_pin(&ic.code, &ic.server, &hex(&ic.fingerprint), port);
        self.set_status("Trusted the server's new identity. Join again.", false);
        true
    }

    /// Over QUIC (protocol 9, the rework plan §7.1): a trade stream per trade exchange, the
    /// ROM's TradeOut on it when it changes.
    fn update_trade_stream(&mut self) {
        use crate::quic::TradeCmd;
        if self.trade_stream && (self.trade_out.is_none() || !self.net.is_quic()) {
            self.net.trade_cmd(TradeCmd::Close);
            self.trade_stream = false;
            self.trade_sent = None;
        }
        if !self.trade_stream && self.trade_out.is_some() && self.net.is_quic() {
            self.net.trade_cmd(TradeCmd::Open);
            self.trade_stream = true;
        }
        if self.trade_stream && self.trade_out != self.trade_sent {
            if let Some(t) = self.trade_out {
                self.net.trade_cmd(TradeCmd::Send(t.to_vec()));
            }
            self.trade_sent = self.trade_out;
        }
    }

    /// What the link carrier asked of the QUIC link stream (protocol 9; nothing over UDP).
    fn send_link_stream_cmds(&mut self) {
        for cmd in self.link_carrier.take_stream_cmds() {
            self.net.link_cmd(cmd);
        }
    }

    /// The relay's referee on the status line (dev/docs/LINK_BATTLE_REWORK.md part 3): who a
    /// link battle waits for, a quiet server, and who its being called off is down to. The
    /// "called off" line stays after the link session ends; a "waiting" line gives way to what
    /// it replaced.
    fn show_link_referee(&mut self, ram: &[u8], mailbox: usize, in_link: bool) {
        let mut status = None;
        let mut error = false;
        if in_link {
            let (waiting, called_off_by) = self.link_carrier.referee();
            if let Some(p) = called_off_by {
                status = Some(if p == self.assigned_slot {
                    format!("{CALLED_OFF}: you lost the connection.")
                } else {
                    format!(
                        "{CALLED_OFF}: {} lost the connection.",
                        self.player_name(ram, mailbox, p)
                    )
                });
                error = true;
            } else if self.last_server_packet.elapsed() > LINK_SERVER_QUIET {
                status = Some("Waiting for the server…".to_owned());
            } else if waiting != 0 {
                let names: Vec<String> = (0..wire::MAX_PLAYERS as u8)
                    .filter(|p| waiting & (1 << p) != 0)
                    .map(|p| self.player_name(ram, mailbox, p))
                    .collect();
                status = Some(format!("Waiting for {}…", names.join(", ")));
            }
        }
        if status == self.link_status {
            return;
        }
        let was_called_off = self
            .link_status
            .as_deref()
            .is_some_and(|s| s.starts_with(CALLED_OFF));
        if self.link_status.is_none() {
            self.status_before_link = self.message.clone();
        }
        match &status {
            Some(s) => self.set_status(s.clone(), error),
            None if !was_called_off => {
                let before = self.status_before_link.clone();
                self.set_status(before, false);
            }
            None => {}
        }
        self.link_status = status;
    }

    /// A player's trainer name from the relay payload (mine from my own state).
    fn player_name(&self, ram: &[u8], mailbox: usize, player: u8) -> String {
        let me = self.assigned_slot;
        let state: Option<&[u8]> = if player == me {
            Some(&self.local_player[..])
        } else if (player as usize) < wire::MAX_PLAYERS && (me as usize) < wire::MAX_PLAYERS {
            let remote = if player < me { player } else { player - 1 } as usize;
            let at = mailbox + SERVER_PAYLOAD + remote * PLAYER_STATE_SIZE;
            ram.get(at..at + PLAYER_STATE_SIZE)
                .filter(|st| u32_at(st, PS_TRAINER_ID) != 0)
        } else {
            None
        };
        match state {
            Some(st) => text::decode_name(st),
            None => format!("player {}", player + 1),
        }
    }

    fn copy_mailbox(&mut self, ram: &[u8], mailbox: usize) {
        let mb = &ram[mailbox..mailbox + MAILBOX_SIZE];
        match &mut self.mailbox_copy {
            Some(v) => v.copy_from_slice(mb),
            None => self.mailbox_copy = Some(mb.to_vec()),
        }
    }

    fn read_local_player(&mut self, ram: &[u8], mb: usize) {
        // Sequence lock: keep the previous snapshot if the ROM was mid-write when the frame
        // ended (seq odd). RunFrame returns at a frame boundary, not where the ROM's writer is
        // quiescent (RFC §4.2).
        let seq = u32_at(ram, mb + LOCAL_PLAYER_SEQ);
        if seq & 1 == 0 {
            self.local_player
                .copy_from_slice(&ram[mb + LOCAL_PLAYER..mb + LOCAL_PLAYER + PLAYER_STATE_SIZE]);
            self.badge_mask_local = u16_at(ram, mb + BADGE_MASK_LOCAL);
        }
        self.heartbeat_rom = u32_at(ram, mb + HEARTBEAT_ROM);
        // The ROM fills the session block before bumping its seq byte, between frames.
        self.session_out
            .copy_from_slice(&ram[mb + SESSION_OUT..mb + SESSION_OUT + SESSION_OUT_SIZE]);
        self.read_challenge_out(ram);
        self.menu_words = crate::menu_text::read_menu(ram, &self.local_player);
        self.trade_out = find_exchange(ram, mb).map(|ex| {
            let mut t = [0u8; TRADE_OUT_SIZE];
            t.copy_from_slice(&ram[ex + EXCHANGE_OUT..ex + EXCHANGE_OUT + TRADE_OUT_SIZE]);
            t
        });
    }

    /// The ROM's challenge report, re-framed (magic, version, checksum) so a stale or half-written
    /// block never reaches the relay looking valid. The previous one stays in use outside the
    /// field.
    fn read_challenge_out(&mut self, ram: &[u8]) {
        let Some(sync) = find_challenge_sync(ram, &self.local_player) else {
            return;
        };
        let mut up = [0u8; wire::CHALLENGE_UP_SIZE];
        up.copy_from_slice(
            &ram[sync + CHALLENGE_SYNC_OUT..sync + CHALLENGE_SYNC_OUT + wire::CHALLENGE_UP_SIZE],
        );
        up[0..4].copy_from_slice(&wire::CHALLENGE_MAGIC.to_le_bytes());
        up[4] = wire::CHALLENGE_VERSION;
        let sum = sanitize::checksum(&up[..44]);
        up[44..46].copy_from_slice(&sum.to_le_bytes());
        up[46] = 0;
        up[47] = 0;
        self.challenge_up = Some(up);
    }

    /// The client packet, byte for byte the C# bridge's `BuildClientPacket`: the 120-byte
    /// header, then the trade (while the ROM has one open), the link trailer and the
    /// challenge trailer, always last (the relay finds it from the end).
    pub fn build_client_packet(&mut self, action: u8) -> Vec<u8> {
        let mut tx = vec![0u8; wire::CLIENT_PACKET_SIZE];
        tx[0..4].copy_from_slice(&wire::COOP_MAGIC.to_le_bytes());
        tx[4..6].copy_from_slice(&wire::PROTOCOL_VERSION.to_le_bytes());
        tx[6..12].copy_from_slice(&self.room_code);
        tx[12] = action;
        tx[13] = self.assigned_slot;
        tx[14] = u8::from(self.allow_ahead);
        tx[15] = self.config.party_size; // the relay honours it only from the host
        // The secret-free hello (protocol 9, the rework plan §7.3): until the relay said
        // whether it offers QUIC, only the header (the challenge's cookie comes back for it).
        if self.probe {
            return tx;
        }
        tx[16..20].copy_from_slice(&self.host_token.to_le_bytes());
        tx[20..22].copy_from_slice(&self.badge_mask_local.to_le_bytes());
        self.sequence = self.sequence.wrapping_add(1);
        tx[22..26].copy_from_slice(&self.sequence.to_le_bytes());
        tx[26..30].copy_from_slice(&self.heartbeat_rom.to_le_bytes());
        tx[30..32].copy_from_slice(&self.config.challenge_rules.to_le_bytes()); // host only
        tx[32..32 + PLAYER_STATE_SIZE].copy_from_slice(&self.local_player);
        tx[32 + PS_AVATAR_ID] = self.avatar_id; // the ROM leaves it 0
        tx[96..104].copy_from_slice(&self.net.cookie().to_le_bytes());
        tx[104..112].copy_from_slice(&self.config.player_secret.to_le_bytes());
        tx[112..112 + SESSION_OUT_SIZE].copy_from_slice(&self.session_out);
        if let Some(t) = self.trade_out.as_ref().filter(|_| !self.trade_stream) {
            tx.extend_from_slice(t);
        }
        if let Some(l) = self.link_carrier.build_trailer(Instant::now()) {
            tx.extend_from_slice(&l);
        }
        if let Some(c) = &self.challenge_up {
            tx.extend_from_slice(c);
        }
        tx
    }

    fn process_latest_server_packet(&mut self, ram: &mut [u8], mb: usize) {
        let Some(pkt) = self.net.take_latest() else {
            return;
        };
        let status = pkt[12];
        if status != wire::ROOM_STATUS_OK {
            // A rejected save also tells the ROM why: it shows the reason and returns to the
            // title without saving (written in the same frame as the disconnect, so it wins).
            if matches!(
                status,
                wire::ROOM_STATUS_ERR_MIDGAME_SAVE
                    | wire::ROOM_STATUS_ERR_SAVE_OTHER_ROOM
                    | wire::ROOM_STATUS_ERR_RUN_LOST
            ) {
                ram[mb + ROOM_REJECTION] = status;
            }
            let reason = text::server_status(status, &self.active_room, u16_at(&pkt, 4));
            self.disconnect(&reason, true);
            self.clear_rom_connection_state(ram, mb, true);
            return;
        }
        let assigned = pkt[6];
        if assigned as usize >= MAX_PLAYERS {
            return; // malformed: ignore the packet
        }

        let (pkt, down) = sanitize::take_challenge_down(&pkt);
        if let Some(down) = down {
            self.room_rules = Some((u16_at(&down, 8), down[5]));
            if let Some(sync) = find_challenge_sync(ram, &self.local_player) {
                ram[sync + CHALLENGE_SYNC_IN..sync + CHALLENGE_SYNC_IN + down.len()]
                    .copy_from_slice(&down);
            }
        }

        let payload_at = 16;
        let room_uid = u32_at(pkt, payload_at + PAYLOAD_GATES + GATE_ROOM_UID);
        if room_uid != 0 && self.slot_key.is_none() {
            self.slot_key = Some(slots::room_key(&self.active_room, room_uid));
        }

        let first_ok = self.link != LinkState::Connected || self.assigned_slot != assigned;
        let created = self.active_action == wire::ROOM_ACTION_CREATE;
        self.assigned_slot = assigned;
        self.active_action = wire::ROOM_ACTION_SYNC; // handshake done: steady-state SYNC
        self.last_server_packet = Instant::now();
        if first_ok {
            self.link = LinkState::Connected;
            let (room, server) = (self.active_room.clone(), self.active_server.clone());
            self.worlds.record(&room, &server, created); // Milestone 6 §4.2
            if let Some(o) = self.learned.take() {
                // Trust on first use: from now on this world needs this certificate.
                self.worlds
                    .set_pin(&room, &server, &hex(&o.fingerprint), o.port);
            }
            self.set_status(
                format!("In world {room}. Start or continue your game."),
                false,
            );
        }

        let payload = sanitize::server_payload(&pkt[payload_at..], self.limits);
        ram[mb + SERVER_PAYLOAD..mb + SERVER_PAYLOAD + SERVER_PAYLOAD_SIZE]
            .copy_from_slice(&payload);
        let (remember, state) = start_save(
            ram[mb + GATES + GATE_CAMPAIGN_STARTED] == 1,
            first_ok,
            self.start_saved.as_deref() == Some(self.active_room.as_str()),
            ram[mb + START_SAVE_STATE],
        );
        if remember {
            self.start_saved = Some(self.active_room.clone());
        }
        ram[mb + START_SAVE_STATE] = state;
        ram[mb + ASSIGNED_PLAYER_ID] = self.assigned_slot;
        ram[mb + ACTIVE_PLAYERS_MASK] = pkt[7] & 0x3F;
        put_u32(ram, mb + SERVER_TICK, u32_at(pkt, 8));
        ram[mb + IS_CONNECTED_TO_ROOM] = 1;
        self.write_trade_in(ram, mb, pkt);
        self.clear_payload_pending = true; // clear the remote state once we disconnect
    }

    /// Copies the relay's trade trailer (or "nothing": zeros) into the ROM's open exchange.
    fn write_trade_in(&self, ram: &mut [u8], mb: usize, pkt: &[u8]) {
        let Some(ex) = find_exchange(ram, mb) else {
            return;
        };
        let server = wire::SERVER_PACKET_SIZE;
        let mut trade = [0u8; TRADE_IN_SIZE];
        if self.trade_stream {
            // The relay's latest on the trade stream (protocol 9).
            if let Some(f) = self.net.trade_down().filter(|f| f[0] == 1) {
                trade = sanitize::trade_in(&f[1..]);
            }
        } else if pkt.len() >= server + TRADE_IN_SIZE && !has_link_magic(pkt, server) {
            trade = sanitize::trade_in(&pkt[server..]);
        }
        ram[ex + EXCHANGE_IN..ex + EXCHANGE_IN + TRADE_IN_SIZE].copy_from_slice(&trade);
    }

    /// Writes the "not connected" state. Every disconnected frame, so a savestate can never
    /// resurrect a stale connection.
    fn clear_rom_connection_state(&mut self, ram: &mut [u8], mb: usize, clear_payload: bool) {
        ram[mb + IS_CONNECTED_TO_ROOM] = 0;
        ram[mb + ASSIGNED_PLAYER_ID] = PLAYER_ID_NONE;
        ram[mb + ACTIVE_PLAYERS_MASK] = 0;
        if clear_payload {
            ram[mb + SERVER_PAYLOAD..mb + SERVER_PAYLOAD + SERVER_PAYLOAD_SIZE].fill(0);
            self.clear_payload_pending = false;
        }
    }

    /// The hang watch: true on the frame the ROM's heartbeat has stood still GAME_HANG_FRAMES in a
    /// session (once per stop; it clears when the heartbeat moves again or the session ends).
    fn watch_game(&mut self, m: &mut dyn Machine, mb: usize) -> bool {
        let ram = m.main_ram();
        let heartbeat = u32_at(ram, mb + HEARTBEAT_ROM);
        let in_session = ram[mb + WAS_IN_ACTIVE_SESSION] == 1;
        if heartbeat != self.watch_heartbeat || !in_session {
            self.watch_heartbeat = heartbeat;
            self.rom_still = 0;
            self.game_hung = false;
            return false;
        }
        self.rom_still = self.rom_still.saturating_add(1);
        if self.rom_still == GAME_HANG_FRAMES {
            self.game_hung = true;
            return true;
        }
        false
    }

    /// One save per world (the C# `UpdateSaveSlot`). Copies the cart to the owning world's file
    /// after every completed in-game save (also while disconnected: the disconnect flow saves
    /// after the link drops). Once connected before the game started, swaps the world's save (or
    /// a blank one) into the cart, then has the host boot straight into the game (UC9 §2) or,
    /// on a host that can't, asks the ROM to restart so the game loads it. `save_slot_ready`
    /// lets the startup gate pass only with the right save loaded. True: the cart was replaced.
    fn update_save_slot(&mut self, m: &mut dyn Machine, mb: usize) -> bool {
        let (rom_heartbeat, counter, in_session) = {
            let ram = m.main_ram();
            (
                u32_at(ram, mb + HEARTBEAT_ROM),
                u32_at(ram, mb + SAVE_COUNTER),
                ram[mb + WAS_IN_ACTIVE_SESSION] == 1,
            )
        };
        let rom_restarted = rom_heartbeat < self.last_rom_heartbeat;
        self.last_rom_heartbeat = rom_heartbeat;

        // save_counter restarts at 0 with the game; only a change to non-zero is a new save.
        if self.last_save_counter.is_some_and(|c| c != counter)
            && counter != 0
            && self.slot_state != SlotState::Swapping
        {
            let cart = m.cart().to_vec();
            self.slots.capture(&cart);
        }
        self.last_save_counter = Some(counter);

        let mut replaced = false;
        if self.link == LinkState::Connected
            && let Some(key) = self.slot_key.clone()
        {
            match self.slot_state {
                SlotState::None => {
                    if in_session {
                        // A save is already in play: never swap under it.
                        self.slot_state = SlotState::Ready;
                    } else if m.main_ram()[mb + GATES + GATE_CAMPAIGN_STARTED] == 1
                        && !self.slots.has_save_for(&key, m.cart())
                    {
                        self.slot_state = SlotState::Missing;
                    } else {
                        let cart = m.cart().to_vec();
                        if let Some(image) = self.slots.prepare_join(&key, &cart) {
                            let c = m.cart();
                            let n = c.len().min(image.len());
                            c[..n].copy_from_slice(&image[..n]);
                            replaced = true;
                        }
                        if self.boots_into_game {
                            // The host power-cycles straight into the game after this frame
                            // (Continue, or New Game on a blank cart), even when the cart
                            // already held this world's save: the player never sees the intro
                            // or the title (dev/docs/unified-client/UC9_PROPOSAL.md §2).
                            self.forget_game();
                            self.boot_into_game = true;
                            self.slot_state = SlotState::Ready;
                        } else if replaced {
                            // The ROM restarts on its own, back to the title.
                            m.main_ram()[mb + RESET_REQUEST] = 1;
                            self.swap_requested = Instant::now();
                            self.slot_state = SlotState::Swapping;
                        } else {
                            self.slot_state = SlotState::Ready;
                        }
                    }
                }
                SlotState::Swapping => {
                    // The restart re-initializes the mailbox (heartbeat_rom back near 0).
                    if rom_restarted {
                        self.slot_state = SlotState::Ready;
                    } else if self.swap_requested.elapsed() > SWAP_RETRY {
                        m.main_ram()[mb + RESET_REQUEST] = 1;
                        self.swap_requested = Instant::now();
                    }
                }
                SlotState::Ready | SlotState::Missing => {}
            }
        }
        let ready = self.link == LinkState::Connected && self.slot_state == SlotState::Ready;
        m.main_ram()[mb + SAVE_SLOT_READY] = u8::from(ready);
        replaced
    }

    /// Every few minutes in a world, only while the player stands in the overworld with nothing
    /// running (the C# `TryTakeBackup`).
    fn try_take_backup(&mut self, m: &mut dyn Machine, mb: usize, actions: &mut Actions) {
        // The last backup's write, once it's done.
        if let Some(rx) = &self.backup_writing {
            match rx.try_recv() {
                Ok(Ok(p)) => actions.backup_taken = Some(p),
                Ok(Err(e)) => actions.backup_failed = Some(e),
                Err(std::sync::mpsc::TryRecvError::Empty) => return,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    actions.backup_failed = Some("the backup's writer stopped".into())
                }
            }
            self.backup_writing = None;
        }
        let Some(key) = self.slot_key.clone() else {
            return;
        };
        if self.slot_state != SlotState::Ready {
            return;
        }
        let now = Instant::now();
        let due = *self.next_backup.get_or_insert(now + backups::INTERVAL);
        if now < due {
            return;
        }
        let safe = {
            let ram = m.main_ram();
            backups::safe_moment(&ram[mb..mb + MAILBOX_SIZE])
        };
        if !safe {
            return; // try again next frame
        }
        self.next_backup = Some(now + backups::INTERVAL);
        // The savestate between frames (the machine must hold still for it); the file written
        // on a thread of its own.
        match m.savestate() {
            Some(state) => {
                self.backup_writing = Some(self.backups.write_in_background(&key, state))
            }
            None => actions.backup_failed = Some("the emulator couldn't make a savestate".into()),
        }
    }

    /// What the window shows.
    pub fn view(&self) -> View {
        let save_line = if !self.slots.last_error.is_empty() {
            format!("Error: {}", self.slots.last_error)
        } else if self.link != LinkState::Connected || self.slot_key.is_none() {
            match self.slots.owner().split('-').next() {
                Some(w) if !w.is_empty() => format!("Last world: {w}"),
                _ => "—".into(),
            }
        } else {
            match self.slot_state {
                SlotState::Swapping => "Loading this world's save (the game restarts)…".into(),
                SlotState::Ready => {
                    if self
                        .slots
                        .has_room_save(self.slot_key.as_deref().unwrap_or(""))
                    {
                        "This world's save is loaded".into()
                    } else {
                        "New world: start a New Game".into()
                    }
                }
                SlotState::Missing => "Your save for this world isn't on this computer".into(),
                SlotState::None => "Preparing…".into(),
            }
        };
        View {
            link: self.link,
            slot: (self.link == LinkState::Connected
                && (self.assigned_slot as usize) < MAX_PLAYERS)
                .then_some(self.assigned_slot),
            message: self.message.clone(),
            message_is_error: self.message_is_error,
            mailbox: self.mailbox_copy.clone(),
            local_player: self.local_player,
            room: self.active_room.clone(),
            room_rules: self.room_rules,
            save_line,
            identity_change: self.identity_change.as_ref().map(|ic| hex(&ic.fingerprint)),
            has_backups: !self.backups().is_empty(),
            slot_ready: self.link == LinkState::Connected && self.slot_state == SlotState::Ready,
            save_missing: self.link == LinkState::Connected
                && self.slot_state == SlotState::Missing,
            game_started: self.game_started,
            // Not in Oak's speech: the ROM's disconnect flow would wait there for an overworld
            // save, but a new game has nothing to save yet (Leave can stop it at once).
            game_in_session: !self.new_game_intro
                && self
                    .mailbox_copy
                    .as_ref()
                    .is_some_and(|mb| mb[WAS_IN_ACTIVE_SESSION] == 1 || mb[DISCONNECT_STATE] != 0),
            save_counter: self
                .mailbox_copy
                .as_ref()
                .map_or(0, |mb| u32_at(mb, SAVE_COUNTER)),
            restore_pending: self.pending_restore.is_some(),
            game_hung: self.game_hung,
        }
    }

    /// After an import (UC8 §2.3): the settings, the world list and the saves are read from
    /// disk again (offline only: a session keeps what it started with). A world whose save was
    /// missing is looked at again on the next frame.
    pub fn reload_from_disk(&mut self) {
        if self.slot_state == SlotState::Missing {
            self.slot_state = SlotState::None;
        }
        if self.link != LinkState::Offline {
            return;
        }
        self.config = NetConfig::load_or_create(&self.dir);
        if let Some(a) = self.avatars.iter().find(|a| a.key == self.config.avatar) {
            self.avatar_id = a.id;
        }
        let saves = self.dir.join("coop_saves");
        self.slots = SaveSlots::new(&saves);
        self.worlds = WorldList::new(&self.dir, &saves);
    }
}

/// Main-RAM offset of the ROM's open trade exchange, or None. The pointer comes from the game, so
/// it's range-checked and the block's header verified before anything is read or written.
fn find_exchange(ram: &[u8], mb: usize) -> Option<usize> {
    let ptr = u32_at(ram, mb + EXCHANGE_PTR);
    if ptr < MAIN_RAM_BASE
        || ptr >= MAIN_RAM_BASE + MAIN_RAM_SIZE - EXCHANGE_SIZE as u32
        || ptr & 3 != 0
    {
        return None;
    }
    let at = (ptr - MAIN_RAM_BASE) as usize;
    (u32_at(ram, at) == EXCHANGE_MAGIC
        && u16_at(ram, at + 4) == EXCHANGE_VERSION
        && u16_at(ram, at + 6) as usize == EXCHANGE_SIZE)
        .then_some(at)
}

/// Main-RAM offset of the ROM's challenge sync block, or None outside the field. Overlay 131's
/// pinned header holds the pointer; header magic, range and the block's own header are all
/// checked, since that memory belongs to other overlays in battles and menus.
fn find_challenge_sync(ram: &[u8], local_player: &[u8]) -> Option<usize> {
    if local_player[PS_IS_ACTIVE] != 1 || u32_at(ram, FIELD_ENTRY_HEADER) != FIELD_ENTRY_MAGIC {
        return None;
    }
    let ptr = u32_at(ram, FIELD_ENTRY_HEADER + FIELD_ENTRY_CHALLENGE);
    if ptr < OVERLAY131_START || ptr > OVERLAY131_END - CHALLENGE_SYNC_SIZE as u32 || ptr & 3 != 0 {
        return None;
    }
    let at = (ptr - MAIN_RAM_BASE) as usize;
    (u32_at(ram, at) == CHALLENGE_SYNC_MAGIC
        && u16_at(ram, at + 4) == CHALLENGE_SYNC_VERSION
        && u16_at(ram, at + 6) as usize == CHALLENGE_SYNC_SIZE)
        .then_some(at)
}

/// A link trailer ("LNK1") at `at`: then there's no trade trailer.
fn has_link_magic(pkt: &[u8], at: usize) -> bool {
    link::has_magic(pkt, at)
}

/// The adventure-start save (dev/docs/MILESTONE2_PLAN.md 7.2) happens once a world: the ROM
/// saves and says "Everyone is here! Your adventure begins now!" when the relay has locked the
/// roster and this player is in the bedroom with an empty party, unless its `start_save_state`
/// says it's done, which it forgets when the game restarts. So after loading the save back, or
/// walking back into the bedroom before their first Pokémon, it said so and saved again (the
/// user). The bridge remembers instead: the world was locked before this player connected (its
/// first packet), or the ROM finished the save; from then on "none" reads "done". `started`: the
/// relay's lock; `first`: this connection's first packet; `saved`: remembered for this world;
/// `state`: the ROM's. Gives whether to remember it now, and the state to write back.
fn start_save(started: bool, first: bool, saved: bool, state: u8) -> (bool, u8) {
    let remember = !saved && ((started && first) || state == START_SAVE_DONE);
    let done = saved || remember;
    let state = if started && done && state == START_SAVE_NONE {
        START_SAVE_DONE
    } else {
        state
    };
    (remember, state)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Ram(Vec<u8>);

    impl Machine for Ram {
        fn main_ram(&mut self) -> &mut [u8] {
            &mut self.0
        }
        fn cart(&mut self) -> &mut [u8] {
            &mut []
        }
        fn savestate(&mut self) -> Option<Vec<u8>> {
            None
        }
        fn load_savestate(&mut self, _: &[u8]) -> Result<(), String> {
            Ok(())
        }
    }

    /// A heartbeat standing still in a session is a stopped game once, after GAME_HANG_FRAMES;
    /// out of a session (the title, a load) it isn't, and a beat again clears it.
    #[test]
    fn a_still_heartbeat_is_a_stopped_game() {
        let dir = std::env::temp_dir().join(format!("goldlink-hang-{}", std::process::id()));
        let mut b = Bridge::new(&dir, &[]).unwrap();
        let mut m = Ram(vec![0; MAILBOX_SIZE]);
        let hung = |b: &mut Bridge, m: &mut Ram, frames: u32| {
            (0..frames).filter(|_| b.watch_game(m, 0)).count()
        };
        assert_eq!(
            hung(&mut b, &mut m, 2 * GAME_HANG_FRAMES),
            0,
            "not in a session"
        );
        m.0[WAS_IN_ACTIVE_SESSION] = 1;
        assert_eq!(hung(&mut b, &mut m, GAME_HANG_FRAMES - 1), 0);
        assert_eq!(hung(&mut b, &mut m, 3 * GAME_HANG_FRAMES), 1);
        assert!(b.view().game_hung);
        put_u32(&mut m.0, HEARTBEAT_ROM, 7);
        assert_eq!(hung(&mut b, &mut m, 1), 0);
        assert!(!b.view().game_hung);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_adventure_start_save_happens_once_a_world() {
        // Locked live with this player there: the ROM saves (nothing written over it).
        assert_eq!(
            start_save(true, false, false, START_SAVE_NONE),
            (false, START_SAVE_NONE)
        );
        // The ROM finished it: remembered.
        assert_eq!(
            start_save(true, false, false, START_SAVE_DONE),
            (true, START_SAVE_DONE)
        );
        // The game restarted (its state reset): done again, no second save.
        assert_eq!(
            start_save(true, false, true, START_SAVE_NONE),
            (false, START_SAVE_DONE)
        );
        // Connecting to a world locked before (the save loaded back): done from the first packet.
        assert_eq!(
            start_save(true, true, false, START_SAVE_NONE),
            (true, START_SAVE_DONE)
        );
        // A world not started yet: nothing.
        assert_eq!(
            start_save(false, true, false, START_SAVE_NONE),
            (false, START_SAVE_NONE)
        );
        // While the ROM's save runs, left alone.
        assert_eq!(start_save(true, false, true, 1), (false, 1));
    }
    use goldlink_abi::CoopActivity as A;

    fn mailbox(trainer: u32, active: u8, activity: u32) -> Vec<u8> {
        let mut mb = vec![0; MAILBOX_SIZE];
        let ps = LOCAL_PLAYER;
        mb[ps + PS_TRAINER_ID..ps + PS_TRAINER_ID + 4].copy_from_slice(&trainer.to_le_bytes());
        mb[ps + PS_IS_ACTIVE] = active;
        mb[ps + PS_ACTIVITY] = activity as u8;
        mb
    }

    #[test]
    fn the_starter_choice_is_an_application_in_elms_lab_without_a_pokemon() {
        let at = |map: u32, follower: u16, activity: u32, active: u8| {
            let mut mb = mailbox(7, active, activity);
            let ps = LOCAL_PLAYER;
            mb[ps + PS_MAP_ID..ps + PS_MAP_ID + 2].copy_from_slice(&(map as u16).to_le_bytes());
            mb[ps + PS_FOLLOWER_SPECIES..ps + PS_FOLLOWER_SPECIES + 2]
                .copy_from_slice(&follower.to_le_bytes());
            mb
        };
        let lab = goldlink_abi::COOP_MAP_ELMS_LAB;
        assert!(choosing_starter_of(&at(lab, 0, A::COOP_ACTIVITY_MENU, 0)));
        // With a Pokémon (its follower), elsewhere, or in the field: not the choice.
        assert!(!choosing_starter_of(&at(
            lab,
            152,
            A::COOP_ACTIVITY_MENU,
            0
        )));
        assert!(!choosing_starter_of(&at(
            lab + 1,
            0,
            A::COOP_ACTIVITY_MENU,
            0
        )));
        assert!(!choosing_starter_of(&at(lab, 0, A::COOP_ACTIVITY_MENU, 1)));
        assert!(!choosing_starter_of(&at(
            lab,
            0,
            A::COOP_ACTIVITY_BATTLE,
            0
        )));
        assert!(!choosing_starter_of(&[]));
    }

    #[test]
    fn scenes_from_the_local_player() {
        assert_eq!(scene_of(&mailbox(0, 0, 0)), Scene::Unknown);
        assert_eq!(scene_of(&[]), Scene::Unknown);
        assert_eq!(
            scene_of(&mailbox(7, 1, A::COOP_ACTIVITY_FIELD)),
            Scene::Overworld
        );
        assert_eq!(
            scene_of(&mailbox(7, 1, A::COOP_ACTIVITY_EVENT)),
            Scene::Overworld
        );
        assert_eq!(
            scene_of(&mailbox(7, 1, A::COOP_ACTIVITY_MENU)),
            Scene::StartMenu
        );
        assert_eq!(
            scene_of(&mailbox(7, 0, A::COOP_ACTIVITY_BATTLE)),
            Scene::Battle
        );
        assert_eq!(scene_of(&mailbox(7, 0, A::COOP_ACTIVITY_MENU)), Scene::App);
        assert_eq!(
            scene_of(&mailbox(7, 0, A::COOP_ACTIVITY_TRANSITION)),
            Scene::Changing
        );
    }
}
