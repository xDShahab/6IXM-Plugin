//! ViceNet GTA VI client plugin.
//!
//! Runs as a ViceHook `.asi` inside the game's script fiber. The same file works
//! on every layer that loads ViceHook (larp / LarpCity, VODKA, VIctory & forks,
//! Darner, ...), because ViceHook hides the layer differences and the plugin
//! only talks to the ViceHook ABI and to a plain UDP socket.
//!
//! Phase 0: read the local player's pose, send it at 20 Hz, spawn a ped for each
//! other player in range and move it to the interpolated remote pose.
//!
//! Configuration (environment variables, normally set by the launcher):
//!   VICERP_SERVER     server address, default 127.0.0.1:7777
//!   VICERP_NAME       player name shown to the server, default "player"
//!   VICERP_PED_MODEL  model used for remote players, default "mp_m_freemode_01"
//!   VICERP_RESOURCES  folder with resource folders to run client scripts (optional)

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::net::ToSocketAddrs;
use std::time::{Duration, Instant};

use vice_client_resources::{codec, ClientOutbound, ClientRuntime};
use vice_net::{ClientStatus, NetClient, Pose, RemotePlayer, Vec3};
use vice_proto::flags;
use vicehook::natives::{ENTITY, PED, PLAYER};
use vicehook::{Entity, Vector3};

const DEFAULT_SERVER: &str = "127.0.0.1:7777";
const DEFAULT_NAME: &str = "player";
const DEFAULT_PED_MODEL: &str = "mp_m_freemode_01";

const VK_F9: u32 = 0x78;
const DESPAWN_AFTER: Duration = Duration::from_millis(2500);
const RECONNECT_AFTER: Duration = Duration::from_secs(3);
const CHAT_TTL: Duration = Duration::from_secs(12);
const CHAT_SHOWN: usize = 6;
const MAX_PENDING_EVENTS: usize = 64;

/// `ENTITY::DELETE_ENTITY`'s native id. Called through `invoke` with the full
/// 16-byte entity handle so both cells reach the native.
const NATIVE_DELETE_ENTITY: u64 = 0x42E6_5B68_B32C_7387;

vicehook::plugin!(main);

struct Config {
    server: std::net::SocketAddr,
    name: String,
    ped_model: String,
    resources_dir: Option<PathBuf>,
}

impl Config {
    fn from_env() -> Option<Self> {
        let server_raw = env_or("VICERP_SERVER", DEFAULT_SERVER);
        if std::env::var("VICERP_MODE").as_deref() == Ok("story") {
            return None;
        }
        let server = match server_raw.to_socket_addrs().ok().and_then(|mut addresses| addresses.next()) {
            Some(addr) => addr,
            None => {
                vicehook::log(&format!("vice-net: could not resolve VICERP_SERVER '{server_raw}'"));
                return None;
            }
        };
        Some(Self {
            server,
            name: env_or("VICERP_NAME", DEFAULT_NAME),
            ped_model: env_or("VICERP_PED_MODEL", DEFAULT_PED_MODEL),
            resources_dir: std::env::var("VICERP_RESOURCES").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).map(PathBuf::from),
        })
    }
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).ok().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| default.to_string())
}

struct RemotePed {
    entity: Entity,
    last_seen: Instant,
}

struct LocalTracker {
    prev: Vec3,
    prev_time: Instant,
    have_prev: bool,
}

impl LocalTracker {
    fn new() -> Self {
        Self { prev: Vec3::default(), prev_time: Instant::now(), have_prev: false }
    }

    fn read(&mut self) -> Option<Pose> {
        let me = PLAYER::PLAYER_PED_ID();
        if !me.valid() || !ENTITY::DOES_ENTITY_EXIST(me) || ENTITY::IS_ENTITY_DEAD(me) {
            return None;
        }
        let p = ENTITY::GET_ENTITY_COORDS(me, false);
        let heading = ENTITY::GET_ENTITY_HEADING(me);
        let now = Instant::now();
        let pos = Vec3::new(p.x, p.y, p.z);
        let mut vel = Vec3::default();
        if self.have_prev {
            let dt = now.duration_since(self.prev_time).as_secs_f32();
            if dt > 0.001 && dt < 0.5 {
                let v = Vec3::new((pos.x - self.prev.x) / dt, (pos.y - self.prev.y) / dt, (pos.z - self.prev.z) / dt);
                // Big jumps are teleports, not velocity.
                if v.len() < 60.0 {
                    vel = v;
                }
            }
        }
        self.prev = pos;
        self.prev_time = now;
        self.have_prev = true;
        let mut pose_flags = 0u8;
        if vel.len() > 4.5 {
            pose_flags |= flags::SPRINT;
        }
        Some(Pose { pos, vel, heading, flags: pose_flags })
    }
}

fn to_game(v: Vec3) -> Vector3 {
    Vector3::new(v.x, v.y, v.z)
}

fn delete_entity(entity: Entity) {
    let arg: &dyn vicehook::Arg = &entity;
    unsafe { vicehook::invoke::<()>(NATIVE_DELETE_ENTITY, &[arg]) }
}

fn render_remotes(remotes_now: Vec<RemotePlayer>, remotes: &mut BTreeMap<u16, RemotePed>, model: &str) {
    let now = Instant::now();
    let mut fresh: Vec<RemotePlayer> = Vec::new();
    for rp in remotes_now {
        let at = to_game(rp.pose.pos);
        match remotes.get_mut(&rp.id) {
            Some(r) if ENTITY::DOES_ENTITY_EXIST(r.entity) => {
                ENTITY::SET_ENTITY_COORDS(r.entity, at, false, false, false, false, 0.0);
                ENTITY::SET_ENTITY_HEADING(r.entity, rp.pose.heading);
                r.last_seen = now;
            }
            Some(_) => {
                remotes.remove(&rp.id);
                fresh.push(rp);
            }
            None => fresh.push(rp),
        }
    }
    if !fresh.is_empty() {
        let model_key = vicehook::model_key(model);
        for rp in fresh {
            let at = to_game(rp.pose.pos);
            let mut out = Entity::default();
            let ok = unsafe { vicehook::sys::spawnPed(model_key, at, rp.pose.heading, &mut out) };
            if ok != 0 && out.valid() {
                PED::SET_BLOCKING_OF_NON_TEMPORARY_EVENTS(out, true);
                PED::SET_PED_CAN_RAGDOLL(out, false);
                ENTITY::SET_ENTITY_INVINCIBLE(out, true);
                remotes.insert(rp.id, RemotePed { entity: out, last_seen: now });
                vicehook::log(&format!("vice-net: spawned ped '{}' for player #{}", model, rp.id));
            } else {
                vicehook::log(&format!("vice-net: could not spawn ped '{}' for player #{} (see ViceHook.log)", model, rp.id));
            }
        }
    }
    remotes.retain(|id, r| {
        if now.duration_since(r.last_seen) > DESPAWN_AFTER {
            if r.entity.valid() && ENTITY::DOES_ENTITY_EXIST(r.entity) {
                delete_entity(r.entity);
            }
            vicehook::log(&format!("vice-net: removed ped of player #{id}"));
            false
        } else {
            true
        }
    });
}

fn chat_parts(payload: &[u8]) -> Option<(String, String)> {
    let args = codec::decode_args_value(payload).ok()?;
    let codec::Value::Map(fields) = args.first()? else { return None };
    let get = |key: &str| fields.iter().find_map(|(k, v)| match (k, v) {
        (codec::Value::Str(k), codec::Value::Str(v)) if k == key => Some(v.clone()),
        _ => None,
    });
    Some((get("name")?, get("text")?))
}

fn draw_chat(chat: &[(String, Instant)]) {
    let now = Instant::now();
    let lines: Vec<&str> = chat.iter().rev().filter(|(_, t)| now.duration_since(*t) < CHAT_TTL).take(CHAT_SHOWN).map(|(l, _)| l.as_str()).collect();
    let mut y = 0.92 - 0.024 * (lines.len() as f32 - 1.0).max(0.0);
    for line in lines.iter().rev() {
        vicehook::draw_text(line, 0.012, y, 0.020, 0xFFFF_FFFF);
        y += 0.024;
    }
}

fn draw_hud(connected: Option<u16>, ping: Option<u32>, remotes: usize, note: &str) {
    let status = match connected {
        Some(id) => format!("ViceNet v0.1 | player #{id} | ping {} ms | remotes {remotes}{note}", ping.map(|p| p.to_string()).unwrap_or_else(|| "?".into())),
        None => format!("ViceNet v0.1 | {note}"),
    };
    vicehook::draw_text(&status, 0.012, 0.012, 0.022, 0xFFFF_FFFF);
    vicehook::draw_text("F9: toggle overlay", 0.012, 0.040, 0.016, 0xC8FF_FFFF);
}

fn main() {
    let Some(cfg) = Config::from_env() else { return };
    vicehook::log(&format!(
        "vice-net: plugin started -> {} as '{}' (remote ped model '{}')",
        cfg.server, cfg.name, cfg.ped_model
    ));

    let mut pending_states: Vec<(String, Option<Vec<u8>>)> = Vec::new();
    let runtime = cfg.resources_dir.clone().map(|dir| {
        let rt = ClientRuntime::new(dir.clone());
        let list = rt.load_all();
        let started = list.iter().filter(|r| r.status == vice_client_resources::ResourceStatus::Started).count();
        vicehook::log(&format!("vice-net: resources '{}': {started}/{} started", dir.display(), list.len()));
        for line in rt.drain_outbox() {
            match line {
                ClientOutbound::Log(l) => vicehook::log(&format!("vice-net[resource]: {l}")),
                ClientOutbound::TriggerServerEvent { name, .. } => vicehook::log(&format!("vice-net: dropped '{name}' (not connected)")),
                ClientOutbound::StateChange { key, value, delete } => {
                    if pending_states.len() < MAX_PENDING_EVENTS {
                        pending_states.push((key, if delete { None } else { Some(value) }));
                    }
                }
            }
        }
        rt
    });
    let mut nui_host = if let Some(rt) = runtime.as_ref() {
        match vice_client_resources::nui::NuiHost::bind() {
            Ok(mut host) => {
                host.pump(rt);
                for url in host.urls() { vicehook::log(&format!("6IXM resource UI: {url}")); }
                Some(host)
            }
            Err(error) => { vicehook::log(&format!("6IXM NUI: {error}")); None }
        }
    } else { None };
    let runtime_started = Instant::now();
    let mut pending_events: Vec<(String, Vec<u8>)> = Vec::new();
    let mut chat: Vec<(String, Instant)> = Vec::new();
    let mut local = LocalTracker::new();
    let mut conn: Option<NetClient> = None;
    let mut next_connect: Option<Instant> = None;
    let mut remotes: BTreeMap<u16, RemotePed> = BTreeMap::new();
    let mut show_overlay = true;
    let mut last_status_log: Option<String> = None;
    let mut note = String::from("connecting");

    loop {
        let now = Instant::now();
        if vicehook::key_pressed(VK_F9) {
            show_overlay = !show_overlay;
        }

        if conn.is_none() && next_connect.map_or(true, |t| now >= t) {
            match NetClient::connect(cfg.server, &cfg.name) {
                Ok(mut c) => {
                    if let Some(p) = local.read() {
                        c.set_local_pose(p);
                    }
                    conn = Some(c);
                }
                Err(e) => {
                    vicehook::log(&format!("vice-net: socket error: {e}"));
                    note = format!("socket error: {e}");
                    next_connect = Some(now + RECONNECT_AFTER);
                }
            }
        }

        if let Some(net) = conn.as_mut() {
            if let Some(p) = local.read() {
                net.set_local_pose(p);
            }
            net.tick();

            match net.status() {
                ClientStatus::Connected { player_id } => {
                    let key = format!("connected:{player_id}");
                    if last_status_log.as_deref() != Some(key.as_str()) {
                        vicehook::log(&format!("vice-net: connected as player #{player_id}"));
                        vicehook::notify(&format!("ViceNet: connected as player #{player_id}"));
                        last_status_log = Some(key);
                    }
                    note.clear();
                    render_remotes(net.remote_players(), &mut remotes, &cfg.ped_model);
                    if let Some(rt) = runtime.as_ref() {
                        rt.set_local_player(net.player_id());
                        rt.sync_state(net.global_state_map(), net.player_state_map());
                        for key in net.take_state_rejections() {
                            vicehook::log(&format!("vice-net: server rejected protected state '{key}'"));
                            rt.state_rejected(&key);
                        }
                        for ev in net.take_events() {
                            rt.server_event(&ev.name, &ev.payload);
                            if ev.name == "chat:message" {
                                if let Some((name, text)) = chat_parts(&ev.payload) {
                                    chat.push((format!("{}: {}", name, text), Instant::now()));
                                }
                            }
                        }
                    }
                }
                ClientStatus::Refused { code, reason } => {
                    let key = format!("refused:{code:?}");
                    if last_status_log.as_deref() != Some(key.as_str()) {
                        vicehook::log(&format!("vice-net: refused ({code:?}): {reason}"));
                        vicehook::notify(&format!("ViceNet: refused: {reason}"));
                        last_status_log = Some(key);
                    }
                    note = format!("refused: {reason}");
                }
                ClientStatus::Disconnected => {
                    // Server stopped answering (or sent BYE): start a new session.
                    for (_, r) in remotes.split_off(&0) {
                        if r.entity.valid() && ENTITY::DOES_ENTITY_EXIST(r.entity) {
                            delete_entity(r.entity);
                        }
                    }
                    if last_status_log.as_deref() != Some("disconnected") {
                        vicehook::log("vice-net: disconnected, retrying");
                        last_status_log = Some("disconnected".into());
                    }
                    note = "reconnecting".into();
                    conn = None;
                    next_connect = Some(now + RECONNECT_AFTER);
                    if let Some(rt) = runtime.as_ref() {
                        rt.set_local_player(None);
                        let empty_global = BTreeMap::new();
                        let empty_players = BTreeMap::new();
                        rt.sync_state(&empty_global, &empty_players);
                    }
                }
                ClientStatus::Connecting => {
                    note = "connecting".into();
                }
            }
        }

        if let Some(rt) = runtime.as_ref() {
            rt.tick(now.duration_since(runtime_started).as_millis() as u64);
            if let Some(host) = nui_host.as_mut() { host.pump(rt); }
            for line in rt.drain_outbox() {
                match line {
                    ClientOutbound::Log(l) => vicehook::log(&format!("vice-net[resource]: {l}")),
                    ClientOutbound::TriggerServerEvent { name, payload } => {
                        if pending_events.len() < MAX_PENDING_EVENTS {
                            pending_events.push((name, payload));
                        } else {
                            vicehook::log(&format!("vice-net: dropped event '{name}' (queue full)"));
                        }
                    }
                    ClientOutbound::StateChange { key, value, delete } => {
                        let v = if delete { None } else { Some(value) };
                        if let Some(slot) = pending_states.iter_mut().find(|(k, _)| *k == key) {
                            slot.1 = v;
                        } else if pending_states.len() < MAX_PENDING_EVENTS {
                            pending_states.push((key, v));
                        } else {
                            vicehook::log(&format!("vice-net: dropped state '{key}' (queue full)"));
                        }
                    }
                }
            }
        }
        if let Some(net) = conn.as_mut() {
            if net.is_connected() {
                if !pending_events.is_empty() {
                    pending_events.retain(|(name, payload)| net.send_event(name, payload).is_err());
                }
                if !pending_states.is_empty() {
                    pending_states.retain(|(key, value)| net.send_state(key, value.as_deref()).is_err());
                }
            }
        }
        chat.retain(|(_, t)| now.duration_since(*t) < CHAT_TTL);

        if show_overlay {
            let (id, ping, count) = match conn.as_ref() {
                Some(net) => (net.player_id(), net.ping_ms(), remotes.len()),
                None => (None, None, 0),
            };
            draw_hud(id, ping, count, &note);
            draw_chat(&chat);
        }
        vicehook::wait(0);
    }
}
