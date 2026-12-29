use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Result};
use crossbeam_channel::Sender;
use serde_json::{json, Value};

use yysls_capture::block_stream::BlockStream;
use yysls_capture::candidates::{
    build_candidates, still_bound, CandidateSelector, ConnectionCandidate,
};
use yysls_capture::kcp_stream::{
    unwrap_datagram, KcpEndpoint, KcpStream,
};
use yysls_capture::late_attach::{
    align_kcp_midstream_opts, align_tcp_midstream_opts, AlignedKcpStream, AlignedTcpStream,
};
use yysls_capture::npcap::{
    extract_npcap_installer_url, npcap_dll_path, parse_tcp_tsv_row, verify_authenticode_trust,
    CapturedPacket, NpcapLibrary, ParsedRawUdpPacket, ParsedTcpPacket, ParsedTransportPacket,
    NPCAP_OFFICIAL_PAGE,
};
use yysls_capture::ordered_cipher::{
    CipherPacket, OrderedCipher, OrderedCipherOptions, OrderedEvent,
};
use yysls_capture::rc4::Rc4State;
use yysls_config::crypto::sha256_hex;
use yysls_config::{AppConfigBundle, PROTOCOL_DESCRIPTORS};
use yysls_domain::attribution_stream::{
    parse_rfc3339_ms, AttributionEstimateSnapshot, CumulativeCounterActor,
    CumulativeCounterSnapshot, SimpleRdpsStream,
};
use yysls_domain::boss_hp::{BossHpFeed, BossHpSnapshot};
use yysls_domain::buff_monitor::{
    build_grouped_monitor_definitions, read_monitor_selection, BuffMonitorFeed,
    BuffMonitorSnapshot, MonitorSelectionItem,
};
use yysls_domain::combat_model::{
    CombatModel, EncounterClock, OverlayEncounterView, SchoolDisplayTracker,
};
use yysls_domain::encounter_meta::resolve_encounter_display_identity;
use yysls_domain::personal_buffs::PersonalBuffEngine;
use yysls_domain::recorded::RecordedDamageTracker;
use yysls_memory::auto_adapt::{auto_adapt_from_reader, AutoAdaptOutcome};
use yysls_memory::game_data::read_game_data_profile;
use yysls_memory::local_cache::{
    resolve_client_profile_three_layer, ClientResolveResult, RemoteProfileResolver,
};
use yysls_memory::lua53::StateReader;
use yysls_memory::pe64::parse_pe_section_layout;
use yysls_memory::win_process::{
    collect_passive_os_diagnostics, discover_game, DiscoveryStatus, ReadOnlyProcessMemory,
};
use yysls_proto::attribute_stream::AttrProvenance;
use yysls_proto::decoder::{DecodedRpcOutput, LiveProtoDecoder};
use yysls_proto::msgpack_dec::{
    damage_events_from_area_sync, decode_statistic, hp_text_evidence_from_area_sync,
    names_from_match_wrapper, CumulativeStatistic, DecodedStatistic, BATCH_SYNC_METHOD, MATCH_ROSTER_METHOD,
    SINGLE_SYNC_METHOD,
};
use yysls_proto::wire::verify_rpc_bodies_offline;
use yysls_storage::http_win::WinHttpClient;
use yysls_storage::{
    atomic_write_json, now_iso, strip_extended_win_prefix, write_commander_session_files,
    CaptureLocationConfig, CommanderSessionSpec, IdentityCache, ServiceStatus, SessionLedger,
};

pub fn now_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

pub fn default_data_root() -> PathBuf {
    if let Ok(custom) = std::env::var("YYSLS_DATA_ROOT") {
        if !custom.trim().is_empty() {
            return PathBuf::from(custom);
        }
    }
    let appdata = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    appdata.join("YyslsLogs")
}

pub fn resolve_resources_root() -> PathBuf {
    if let Ok(env_dir) = std::env::var("YYSLS_RESOURCES_ROOT") {
        let p = PathBuf::from(env_dir);
        if p.join("config/rdps-simple-v1.json").is_file() {
            return p;
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for cand in [
                dir.join("resources"),
                dir.to_path_buf(),
                dir.join("..").join("resources"),
            ] {
                if cand.join("config/rdps-simple-v1.json").is_file() {
                    return cand;
                }
            }
        }
    }
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    for cand in [
        PathBuf::from("resources"),
        manifest_dir.join("../../resources"),
        manifest_dir.join("../../../release/YyslsLogs-0.5.12-public/resources"),
        PathBuf::from("."),
    ] {
        if cand.join("config/rdps-simple-v1.json").is_file() {
            return cand;
        }
    }
    PathBuf::from("resources")
}

pub fn resolve_capture_root(data_root: &Path) -> PathBuf {
    CaptureLocationConfig::load(data_root).unwrap_or_else(|| data_root.join("sessions"))
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum CollectorUiEvent {
    Status {
        status: String,
        message: String,
        detail: String,
        capture_active: bool,
    },
    MainView(Option<OverlayEncounterView>),
    Settled(String),
    BuffSnapshot(BuffMonitorSnapshot),
    BossHpSnapshot(BossHpSnapshot),
    SubjectsUpdated(Vec<(String, String)>),
}

const MAIN: u8 = 1;
const BOSS: u8 = 2;
const BUFF: u8 = 4;
const ALL: u8 = MAIN | BOSS | BUFF;

/// One notification per pending batch, including status and background work.
/// The channel retains the events; the callback only wakes the window thread.
pub struct CollectorDisplay {
    tx: Sender<CollectorUiEvent>,
    visible: AtomicU8,
    queued: AtomicBool,
    pub driver_gate: std::sync::Mutex<()>,
    post: Box<dyn Fn() -> bool + Send + Sync>,
}

impl CollectorDisplay {
    pub fn new(tx: Sender<CollectorUiEvent>, post: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self { tx, visible: AtomicU8::new(0), queued: AtomicBool::new(false), driver_gate: std::sync::Mutex::new(()), post: Box::new(post) }
    }

    pub fn set_visible(&self, main: bool, boss: bool, buff: bool) {
        let bits = u8::from(main) * MAIN | u8::from(boss) * BOSS | u8::from(buff) * BUFF;
        self.visible.store(bits, Ordering::Release);
    }

    pub fn notify(&self) {
        if !self.queued.swap(true, Ordering::AcqRel) && !(self.post)() {
            self.queued.store(false, Ordering::Release);
        }
    }

    pub fn begin_read(&self) {
        // Clear before draining, so a concurrent publication always has a wake.
        self.queued.store(false, Ordering::Release);
    }
}

#[derive(Default)]
struct OverlaySchedule {
    visible: u8,
    changed: u8,
    timed: u8,
    names_changed: bool,
    last_settled: Option<String>,
    last_prune: Option<std::time::Instant>,
}

impl OverlaySchedule {
    /// A newly visible window always receives the current state. A hidden
    /// boss window may still supply the target for a visible debuff window.
    fn take_due(&mut self, visible: u8) -> u8 {
        let changed = std::mem::take(&mut self.changed);
        let shown = visible & !self.visible;
        self.visible = visible;
        self.timed &= visible;
        let mut due = (changed | self.timed | shown) & visible;
        if visible & BUFF != 0 && (changed & BOSS != 0 || shown & BUFF != 0) {
            due |= BOSS | BUFF;
        }
        due
    }

    fn time_dependent(&mut self, window: u8, active: bool) {
        if active {
            self.timed |= window;
        } else {
            self.timed &= !window;
        }
    }
}

#[derive(Debug, Clone)]
pub struct RuntimeEnvCheck {
    pub npcap_present: bool,
    pub device_count: usize,
    pub needs_elevation: bool,
    pub detail: String,
}

impl RuntimeEnvCheck {
    pub fn ready(&self) -> bool {
        self.npcap_present && self.device_count > 0
    }

    fn failed(present: bool, error: &str) -> Self {
        let lower = error.to_ascii_lowercase();
        let needs_elevation = ["access is denied", "access denied", "permission denied",
            "拒绝访问", "访问被拒", "0x80070005"].iter().any(|s| lower.contains(*s));
        Self {
            npcap_present: present,
            device_count: 0,
            needs_elevation,
            detail: error.to_owned(),
        }
    }

    fn devices(devices: &[(String, String)]) -> Self {
        let count = devices.iter().filter(|(name, _)|
            !name.is_empty() && !name.eq_ignore_ascii_case(r"\Device\NPF_Loopback")
        ).count();
        Self {
            npcap_present: true,
            device_count: count,
            needs_elevation: false,
            detail: if count > 0 {
                format!("已加载 Npcap，检测到 {count} 个非回环接口。")
            } else {
                "Npcap 已加载，暂未列出可用的非回环网卡。请确认网络连接正常，若刚安装过驱动，请按向导提示重启后复查。".into()
            },
        }
    }

    fn summary(&self) -> &'static str {
        if self.needs_elevation {
            "采集驱动访问被拒绝"
        } else if !self.npcap_present {
            "需要安装或修复采集驱动"
        } else {
            "采集驱动未就绪"
        }
    }
}

// Retain a working handle on startup. A manual check drops it at once.
fn inspect_capture_environment() -> (RuntimeEnvCheck, Option<Arc<NpcapLibrary>>) {
    if npcap_dll_path().is_none() {
        return (RuntimeEnvCheck::failed(false,
            "未找到完整的 Npcap 驱动组件。可在「检查采集环境 / 安装驱动」中打开官方向导。"), None);
    }
    let lib = match NpcapLibrary::load() {
        Ok(lib) => lib,
        Err(e) => return (RuntimeEnvCheck::failed(false, &format!("加载 Npcap 驱动失败。{e}")), None),
    };
    match lib.list_devices() {
        Ok(devices) => {
            let env = RuntimeEnvCheck::devices(&devices);
            let usable = env.ready();
            (env, usable.then_some(lib))
        }
        Err(e) => (RuntimeEnvCheck::failed(true, &format!("无法列出采集网卡。{e}")), None),
    }
}

pub fn check_capture_environment() -> RuntimeEnvCheck {
    inspect_capture_environment().0
}

pub fn download_and_verify_npcap_installer(data_root: &Path, stop: &Arc<AtomicBool>) -> Result<PathBuf> {
    let http = WinHttpClient::new("YyslsLogs-Rust/0.6.0", 30_000);
    let home = NPCAP_OFFICIAL_PAGE.split('#').next().unwrap_or(NPCAP_OFFICIAL_PAGE);
    let page = http.request("GET", home, &[], None, 2 * 1024 * 1024, Some(stop))?;
    if page.status < 200 || page.status >= 300 {
        bail!("访问 Npcap 官网失败 (HTTP {})", page.status);
    }
    let html = String::from_utf8_lossy(&page.body);
    let url = extract_npcap_installer_url(&html)?;
    let exe_resp = http.request("GET", &url, &[], None, 16 * 1024 * 1024, Some(stop))?;
    if exe_resp.status < 200 || exe_resp.status >= 300 {
        bail!("下载 Npcap 安装器失败 (HTTP {})", exe_resp.status);
    }
    use std::io::Write;
    let base = data_root.join("installers");
    fs::create_dir_all(&base)?;
    let dir = base.join(format!("setup-{}-{}", std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()));
    fs::create_dir(&dir)?;
    let filename = url.rsplit('/').next().ok_or_else(|| anyhow::anyhow!("未找到安装文件名"))?;
    let dest = dir.join(filename);
    let mut output = File::create_new(&dest)?;
    output.write_all(&exe_resp.body)?;
    output.flush()?;
    drop(output);
    if let Err(e) = verify_authenticode_trust(&dest) {
        let _ = fs::remove_file(&dest);
        let _ = fs::remove_dir(&dir);
        bail!("安装文件未通过 Windows 签名验证，已取消启动。{e}");
    }
    Ok(dest)
}

fn json_to_i64(v: &Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
}

/// Core stateful session pipeline shared between live passive Npcap capture and saved replay verification.
pub struct LivePipelineState {
    pub bundle: Arc<AppConfigBundle>,
    pub session_id: String,
    pub mode: String,
    pub game_data_sha: Option<String>,
    pub is_current_v49: bool,
    pub decoder: LiveProtoDecoder,
    pub model: CombatModel,
    pub schools: SchoolDisplayTracker,
    pub rdps: SimpleRdpsStream,
    pub personal_engine: PersonalBuffEngine,
    pub recorded: RecordedDamageTracker,
    pub buff_feed: BuffMonitorFeed,
    pub boss_hp_feed: BossHpFeed,
    pub identities: HashMap<String, String>,
    pub identity_sources: HashMap<String, String>,
    pub ledger: Option<SessionLedger>,
    pub record_ordinal: u64,
    pub damage_seq: u64,
    pub stats_seq: u64,
    pub last_estimate: Option<AttributionEstimateSnapshot>,
    pub last_npc_no: Option<i64>,
    valid_presets: std::collections::HashSet<u32>,
    pub active_clock: Option<EncounterClock>,
    overlays: OverlaySchedule,
}

impl LivePipelineState {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        bundle: Arc<AppConfigBundle>,
        resources_root: &Path,
        session_id: String,
        mode: String,
        client_build_sha: Option<&str>,
        game_data_sha: Option<String>,
        remote_schema: Option<&yysls_config::schema_profiles::RemoteVerifiedSchema>,
        monitor_selection: &[MonitorSelectionItem],
        ledger: Option<SessionLedger>,
    ) -> Result<Self> {
        let is_current_v49 = game_data_sha
            .as_deref()
            .is_some_and(|h| bundle.rdps_route.manifest_sha256 == h);
        let active_bundle = if is_current_v49 {
            &bundle.rdps_v49
        } else {
            &bundle.rdps_legacy
        };
        let schema_dict = bundle.schema_profiles.load_dictionary(
            resources_root,
            client_build_sha,
            game_data_sha.as_deref(),
            remote_schema,
        )?;
        let decoder = LiveProtoDecoder::new(
            resources_root,
            schema_dict,
            &active_bundle.policy,
            true,
        )?;
        let personal_engine =
            PersonalBuffEngine::from_raw(active_bundle.personal_buffs_raw.clone());
        let rdps = SimpleRdpsStream::new(
            mode.clone(),
            session_id.clone(),
            Some(game_data_sha.clone()),
            active_bundle,
        );
        let recorded = RecordedDamageTracker::new(active_bundle.policy.recorded_damage.clone());
        let defs = build_grouped_monitor_definitions(
            monitor_selection,
            &bundle.overlay_buffs,
            &bundle.monitor_buff_names,
            Some(&bundle.rdps_v49_display),
            is_current_v49,
        )?;
        let mut buff_feed =
            BuffMonitorFeed::new(defs, bundle.overlay_buffs.cooldown_estimates.clone());
        buff_feed.versioned = is_current_v49;
        let boss_hp_feed = BossHpFeed::new(bundle.encounter_display_names.boss_qi.clone());

        Ok(Self {
            valid_presets: bundle.schema_profiles.valid_presets(),
            bundle,
            session_id,
            mode,
            game_data_sha,
            is_current_v49,
            decoder,
            model: CombatModel::default(),
            schools: SchoolDisplayTracker::default(),
            rdps,
            personal_engine,
            recorded,
            buff_feed,
            boss_hp_feed,
            identities: HashMap::new(),
            identity_sources: HashMap::new(),
            ledger,
            record_ordinal: 0,
            damage_seq: 0,
            stats_seq: 0,
            last_estimate: None,
            last_npc_no: None,
            active_clock: None,
            overlays: OverlaySchedule { names_changed: true, ..Default::default() },
        })
    }

    pub fn handle_transport_gap(&mut self) {
        self.overlays.changed |= ALL;
        let reset = self.decoder.transport_gap();
        self.rdps.mark_gap();
        self.recorded.reset();
        let at = now_iso();
        for ev in reset.monitor_events {
            let mut ev_full = ev;
            if let Some(o) = ev_full.as_object_mut() {
                o.entry("schemaVersion").or_insert_with(|| json!(1));
                o.entry("source")
                    .or_insert_with(|| self.event_source());
                o.entry("observedAt").or_insert_with(|| json!(at));
                o.entry("transportRecordOrdinal")
                    .or_insert_with(|| json!(self.record_ordinal));
            }
            self.buff_feed
                .consume(&ev_full, Some(&self.session_id), now_ms());
            self.boss_hp_feed.consume_monitor(&ev_full, Some(&self.session_id));
            if let Some(ref mut ledger) = self.ledger {
                ledger.record(|l| l.monitor_writer.write_value(&ev_full));
            }
        }
        let gap_attr = json!({ "status": "invalidated", "reason": "transport_gap" });
        self.boss_hp_feed
            .consume_attribute(&gap_attr, Some(&self.session_id));
    }

    pub fn process_rpc_body(&mut self, body: &[u8], observed_at: &str) -> Result<bool> {
        self.record_ordinal += 1;
        let ord = self.record_ordinal;
        let prov = AttrProvenance {
            observed_at: Some(observed_at.to_string()),
            record_ordinal: Some(ord),
            session_id: Some(self.session_id.clone()),
        };
        let out = self.decoder.decode_rpc_body(body, &prov)?;
        self.consume_decoded(out, observed_at, ord)
    }

    fn event_source(&self) -> Value {
        json!({
            "mode": self.mode, "sessionId": self.session_id,
            "gameData": { "manifestSha256": self.game_data_sha },
        })
    }

    fn clock_record(clk: &EncounterClock, source: &Value) -> Value {
        json!({
            "sessionId": clk.session_id, "source": source, "spaceHash": clk.space_hash,
            "startObservedAt": clk.start_observed_at, "endObservedAt": clk.end_observed_at,
            "npcNo": clk.npc_no, "identityContext": clk.identity_context,
        })
    }

    fn observe_clock(&mut self, event: &Value, observed_at: &str) {
        let kind = event.get("kind").and_then(Value::as_str);
        let Some(sh) = event.get("spaceHash").and_then(Value::as_str).filter(|s| !s.is_empty())
            else { return };
        if kind == Some("boss-battle-state") {
            if event.get("initial").and_then(Value::as_bool) == Some(true) {
                // An initial snapshot is not evidence of when a fight began.
                if self.active_clock.as_ref().is_some_and(|c| c.space_hash != sh) {
                    self.recorded.clear_live_settlements();
                    self.active_clock = None;
                    self.last_npc_no = None;
                    self.model.archive();
                    self.schools.reset();
                }
                return;
            }
            if event.get("active").and_then(Value::as_bool) == Some(true) {
                if event.get("previousActive").and_then(Value::as_bool) != Some(false)
                    || event.get("stateChanged").and_then(Value::as_bool) == Some(false)
                    || self.active_clock.as_ref().is_some_and(|c| c.space_hash == sh
                        && c.start_observed_at == observed_at)
                {
                    return;
                }
                let early = self.model.current.as_ref().is_some_and(|c| {
                    c.encounter_clock.is_none() && !c.ended()
                        && parse_rfc3339_ms(observed_at).zip(parse_rfc3339_ms(&c.first_observed_at))
                            .is_some_and(|(now, first)| (0.0..=1000.0).contains(&(now - first)))
                });
                if !early {
                    if self.model.current.is_some() || self.active_clock.is_some() {
                        self.schools.reset();
                    }
                    self.model.archive();
                    self.last_npc_no = None;
                }
                self.recorded.clear_live_settlements();
                self.active_clock = Some(EncounterClock {
                    session_id: self.session_id.clone(), space_hash: sh.into(),
                    start_observed_at: observed_at.into(), end_observed_at: None,
                    npc_no: self.last_npc_no, identity_context: event.get("identityContext").cloned(),
                });
                if early {
                    if let Some(cur) = &mut self.model.current {
                        cur.encounter_clock = self.active_clock.clone();
                    }
                }
                return;
            }
        }
        let Some(clk) = self.active_clock.as_mut()
            .filter(|c| c.space_hash == sh && c.end_observed_at.is_none()) else { return };
        if kind == Some("encounter-identity") {
            clk.identity_context = Some(event.clone());
        } else if kind == Some("boss-battle-state")
            && event.get("active").and_then(Value::as_bool) == Some(false)
            && parse_rfc3339_ms(observed_at).zip(parse_rfc3339_ms(&clk.start_observed_at))
                .is_some_and(|(now, start)| now >= start)
        {
            clk.end_observed_at = Some(observed_at.to_string());
            if event.get("identityContext").is_some_and(Value::is_object) {
                clk.identity_context = event.get("identityContext").cloned();
            }
        } else {
            return;
        }
        self.model.refresh_clock(clk);
        if clk.npc_no.is_some() && clk.end_observed_at.is_some() {
            if let Some(ledger) = &mut self.ledger {
                let row = Self::clock_record(clk, &event["source"]);
                ledger.record(|l| l.battle_archive.refresh_clock(&row));
            }
        }
    }

    fn update_identity(&mut self, row: yysls_proto::msgpack_dec::IdentityRow) -> bool {
        if row.id_hash.is_empty() || row.name.trim().is_empty() {
            return false;
        }
        let renamed = self.identities.get(&row.id_hash) != Some(&row.name);
        if renamed {
            self.overlays.names_changed = true;
            self.overlays.changed |= MAIN;
            self.identities.insert(row.id_hash.clone(), row.name);
        }
        let new_source = !row.name_source.is_empty()
            && self.identity_sources.get(&row.id_hash) != Some(&row.name_source);
        if new_source {
            self.identity_sources.insert(row.id_hash, row.name_source);
        }
        renamed || new_source
    }

    fn consume_decoded(&mut self, out: DecodedRpcOutput, observed_at: &str, ord: u64) -> Result<bool> {
        let mut changed = false;

        // 1. Identities
        for row in out.identity_rows {
            changed |= self.update_identity(row);
        }
        for w in &out.identity_wrappers {
            if w.method_index == MATCH_ROSTER_METHOD {
                if let Ok(rows) = names_from_match_wrapper(&w.data, w.method_index) {
                    for row in rows {
                        changed |= self.update_identity(row);
                    }
                }
            }
        }

        if !out.attribute_events.is_empty() {
            self.overlays.changed |= BOSS;
        }
        if !out.monitor_events.is_empty() {
            self.overlays.changed |= BOSS | BUFF;
        }

        // 2. Encounter events
        for ev in out.encounter_events {
            let mut ev_full = ev;
            if let Some(o) = ev_full.as_object_mut() {
                o.insert("observedAt".into(), json!(observed_at));
                o.insert("transportRecordOrdinal".into(), json!(ord));
                o.insert(
                    "source".into(),
                    self.event_source(),
                );
            }
            let kind = ev_full.get("kind").and_then(Value::as_str).unwrap_or("");
            self.overlays.changed |= BOSS;
            if matches!(kind, "boss-battle-state" | "encounter-identity") {
                self.overlays.changed |= MAIN;
            }
            self.observe_clock(&ev_full, observed_at);
            self.rdps.observe_encounter(&ev_full);
            self.boss_hp_feed
                .consume_encounter(&ev_full, Some(&self.session_id));
            if let Some(ref mut ledger) = self.ledger {
                ledger.record(|l| l.encounter_writer.write_value(&ev_full));
                if kind == "dungeon-completed" {
                    ledger.record(|l| l.outcome_writer.write_value(&ev_full));
                }
            }
            changed = true;
        }

        // 3. Attribute events
        for ev in out.attribute_events {
            let mut ev_full = ev;
            if let Some(o) = ev_full.as_object_mut() {
                o.entry("schemaVersion").or_insert_with(|| json!(1));
                o.entry("source")
                    .or_insert_with(|| self.event_source());
                o.entry("observedAt").or_insert_with(|| json!(observed_at));
                o.entry("transportRecordOrdinal")
                    .or_insert_with(|| json!(ord));
            }
            self.rdps.observe_attribute(&ev_full);
            self.boss_hp_feed
                .consume_attribute(&ev_full, Some(&self.session_id));
            if let Some(ref mut ledger) = self.ledger {
                ledger.record(|l| l.attribute_writer.write_value(&ev_full));
            }
        }

        // 4. Buff & monitor events
        let obs_ms = if out.monitor_events.is_empty() { 0.0 } else {
            parse_rfc3339_ms(observed_at).unwrap_or_else(now_ms)
        };
        let active_bundle = self.bundle.bundle_for_game_data(self.game_data_sha.as_deref());
        for ev in out.buff_events {
            let mut ev_full = ev;
            if let Some(o) = ev_full.as_object_mut() {
                o.entry("schemaVersion").or_insert_with(|| json!(1));
                o.entry("source")
                    .or_insert_with(|| self.event_source());
                o.entry("observedAt").or_insert_with(|| json!(observed_at));
                o.entry("transportRecordOrdinal")
                    .or_insert_with(|| json!(ord));
            }
            self.recorded.observe_buff(&ev_full);
            self.rdps
                .observe_buff(&ev_full, &active_bundle, &self.personal_engine);
            // Monitor events already include each buff change alongside identity and invalidation events.
            if let Some(ref mut ledger) = self.ledger {
                ledger.record(|l| l.buff_writer.write_value(&ev_full));
            }
        }
        for ev in out.monitor_events {
            let mut ev_full = ev;
            if let Some(o) = ev_full.as_object_mut() {
                o.entry("schemaVersion").or_insert_with(|| json!(1));
                o.entry("source")
                    .or_insert_with(|| self.event_source());
                o.entry("observedAt").or_insert_with(|| json!(observed_at));
                o.entry("transportRecordOrdinal")
                    .or_insert_with(|| json!(ord));
            }
            self.buff_feed
                .consume(&ev_full, Some(&self.session_id), obs_ms);
            self.boss_hp_feed.consume_monitor(&ev_full, Some(&self.session_id));
            if let Some(ref mut ledger) = self.ledger {
                ledger.record(|l| l.monitor_writer.write_value(&ev_full));
            }
        }

        // 5. Sync wrappers (per-hit damage & auxiliary number tips)
        for sw in &out.sync_wrappers {
            if sw.method_index != SINGLE_SYNC_METHOD && sw.method_index != BATCH_SYNC_METHOD {
                continue;
            }
            let dmg_res = damage_events_from_area_sync(
                &sw.data,
                sw.target_actor_hash.as_deref(),
                sw.method_index,
            );
            for hit in dmg_res.events {
                self.damage_seq += 1;
                let tgt = hit
                    .target_actor_hash
                    .as_deref()
                    .or(sw.target_actor_hash.as_deref())
                    .unwrap_or("");
                let sk = json_to_i64(&hit.raw_skill_id);
                let cp = json_to_i64(&hit.raw_calcpoint_id);
                let flags = hit.damage_flags.parse::<i64>().ok();
                let before = self.schools.primary_for(&hit.source_actor_hash).map(|s| s.id);
                self.schools.observe_hit(
                    &hit.source_actor_hash,
                    tgt,
                    hit.amount,
                    sk,
                    cp,
                    None,
                    self.is_current_v49,
                    Some(&self.bundle.rdps_v49_display),
                    &self.bundle.overlay_schools,
                );
                // Per-hit numbers are not yet authoritative counters. Only a
                // changed primary school affects the meter between snapshots.
                if before != self.schools.primary_for(&hit.source_actor_hash).map(|s| s.id) {
                    self.overlays.changed |= MAIN;
                }
                let previous_hits = self.rdps.current.as_ref().map_or(0, |c| c.hits.len());
                let admitted = self.rdps.observe_damage(
                    &hit.source_actor_hash,
                    tgt,
                    hit.amount,
                    sk,
                    cp,
                    flags,
                    None,
                    observed_at,
                    Some(ord),
                    &sw.path,
                    hit.sync_sub_index,
                    Some(self.damage_seq),
                    active_bundle,
                    &self.bundle.baseline,
                    &self.personal_engine,
                );
                self.recorded.observe_damage(
                    &self.rdps, previous_hits, &hit.source_actor_hash, tgt, hit.amount, cp,
                    observed_at, Some(ord), Some(self.damage_seq), &self.personal_engine,
                );
                if let Some(ref mut ledger) = self.ledger {
                    // Preserve the decoded event, including string flags, exact IDs and
                    // evidence fields. An absent target is not a synthetic actor.
                    ledger.record(|l| {
                        let mut row = serde_json::to_value(&hit)?;
                        row["schemaVersion"] = json!(1);
                        row["source"] = json!({"mode": self.mode, "sessionId": self.session_id,
                            "gameData": {"manifestSha256": self.game_data_sha}});
                        row["observedAt"] = json!(observed_at);
                        row["transportRecordOrdinal"] = json!(ord);
                        row["sequence"] = json!(self.damage_seq);
                        row["transportPath"] = json!(sw.path);
                        row["targetActorHash"] = json!(hit.target_actor_hash.as_deref().or(sw.target_actor_hash.as_deref()));
                        l.damage_writer.write_value(&row)
                    });
                    if let Some(h) = admitted {
                        ledger.record(|l| l.hit_estimate_writer.write_value(&json!({
                            "id": h.id, "transportRecordOrdinal": h.transport_record_ordinal,
                            "timestampMs": h.timestamp_ms, "sourceActorHash": h.source_actor_hash,
                            "targetActorHash": h.target_actor_hash, "amount": h.amount,
                            "rawSkillId": h.raw_skill_id, "rawCalcpointId": h.raw_calcpoint_id,
                            "status": h.result.status, "gain": h.result.gain, "credit": h.result.credit,
                            "issues": h.result.issues, "contextIssues": h.context_issues,
                            "model": active_bundle.policy.id, "policySha256": active_bundle.policy.policy_sha256,
                            "allocation": {
                                "policy": active_bundle.policy.allocation_policy,
                                "personalBaselineKnown": h.result.personal_baseline_known,
                                "damageWithoutExternal": h.result.damage_without_external,
                                "conservationError": h.result.conservation_error, "pools": h.result.pools,
                            },
                        })));
                    }
                }
                changed = true;
            }

            let tip_res = hp_text_evidence_from_area_sync(
                &sw.data,
                sw.target_actor_hash.as_deref(),
                sw.method_index,
            );
            for mut tip in tip_res.events {
                if let Some(o) = tip.as_object_mut() {
                    o.insert("source".into(), self.event_source());
                    o.insert("schemaVersion".into(), json!(1));
                    o.insert("observedAt".into(), json!(observed_at));
                    o.insert("transportRecordOrdinal".into(), json!(ord));
                }
                if let Some(ref mut ledger) = self.ledger {
                    ledger.record(|l| l.tips_writer.write_value(&tip));
                }
            }
        }

        // 6. Statistics payloads (cumulative stat_type=1 & detailed settlement stat_type=2)
        if out.statistics_payloads.is_empty() {
            return Ok(changed);
        }
        for payload in &out.statistics_payloads {
            match decode_statistic(payload) {
                Ok(DecodedStatistic::Cumulative(stat)) => {
                    changed |= self.consume_statistic(&stat, observed_at, ord)?;
                }
                Ok(DecodedStatistic::DetailedSettlement(mut det)) => {
                    if let Some(o) = det.as_object_mut() {
                        o.insert("source".into(), self.event_source());
                        o.insert("schemaVersion".into(), json!(1));
                        o.insert("kind".into(), json!("server-detailed-settlement"));
                        o.insert("observedAt".into(), json!(observed_at));
                        o.insert("transportRecordOrdinal".into(), json!(ord));
                        if let Some(ref clk) = self.active_clock {
                            o.insert(
                                "encounterContext".into(),
                                json!({
                                    "startObservedAt": clk.start_observed_at,
                                    "npcNo": clk.npc_no,
                                }),
                            );
                        }
                    }
                    if let Some(ref mut ledger) = self.ledger {
                        ledger.record(|l| l.settlement_writer.write_value(&det));
                    }
                    self.recorded.observe_live_settlement(det);
                    changed = true;
                }
                Err(_) => {}
            }
        }

        Ok(changed)
    }

    fn consume_statistic(&mut self, stat: &CumulativeStatistic, observed_at: &str, ord: u64) -> Result<bool> {
        self.stats_seq += 1;
        let actors: Vec<_> = stat.actors.iter().map(|a| CumulativeCounterActor {
            id_hash: a.id_hash.clone(), damage: a.damage, heal: a.heal, absorb_dmg: a.absorb_dmg,
        }).collect();
        let positive = stat.npc_no > 0 && actors.iter().any(|a| a.damage > 0.0);
        let clock = self.active_clock.as_ref().filter(|clk| {
            let expired = clk.end_observed_at.as_deref().and_then(parse_rfc3339_ms)
                .zip(parse_rfc3339_ms(observed_at)).is_some_and(|(end, now)| now > end + 2500.0);
            !expired && positive && clk.npc_no.is_none_or(|npc| npc == stat.npc_no)
        }).map(|clk| {
            let mut c = clk.clone();
            c.npc_no = Some(stat.npc_no);
            c
        });
        let regresses = self.model.current.as_ref().is_some_and(|cur| {
            cur.encounter_clock.as_ref().zip(clock.as_ref()).is_some_and(|(a,b)| a.matches(b))
                && actors.iter().any(|a| cur.actors.get(&a.id_hash).is_some_and(|old| a.damage < old.damage))
        });
        let had_current = self.model.current.is_some();
        let accepted = !regresses && self.model.ingest_statistic(
            &self.session_id, &self.mode, observed_at, stat.npc_no, stat.time_cost_seconds,
            &actors, &self.identities, clock.as_ref(), self.game_data_sha.as_deref(),
        );
        // A zero row may archive a pull once. Further idle heartbeats do not
        // change the retained view and still follow the normal recording path.
        if accepted || (had_current && self.model.current.is_none()) {
            self.overlays.changed |= MAIN | BOSS;
        }
        let source_obj = self.event_source();
        let clock_val = clock.as_ref().filter(|_| accepted).map(|c| Self::clock_record(c, &source_obj));
        let mut snap_val = json!({
            "schemaVersion": 1,
            "observedAt": observed_at,
            "publishedAt": now_iso(),
            "transportRecordOrdinal": ord,
            "sequence": self.stats_seq,
            "statType": stat.stat_type,
            "npcNo": stat.npc_no,
            "timeCostSeconds": stat.time_cost_seconds,
            "source": source_obj,
            "health": { "status": "healthy", "session": "valid", "gap": false, "stale": false },
            "encounterClock": clock_val,
            "actors": stat.actors.iter().map(|a| {
                let mut ao = json!({
                    "idHash": a.id_hash,
                    "damage": a.damage,
                    "heal": a.heal,
                    "absorbDmg": a.absorb_dmg,
                });
                if let Some(name) = self.identities.get(&a.id_hash) {
                    if let Some(m) = ao.as_object_mut() {
                        m.insert("name".into(), json!(name));
                        if let Some(ns) = self.identity_sources.get(&a.id_hash) {
                            m.insert("nameSource".into(), json!(ns));
                        }
                    }
                }
                ao
            }).collect::<Vec<_>>(),
        });
        if !accepted {
            // Keep heartbeats and counter resets as evidence without making them
            // the terminal state of the most recent real battle.
            if let Some(ledger) = &mut self.ledger {
                ledger.record(|l| l.statistics_writer.write_value(&snap_val));
            }
            if !positive && self.active_clock.as_ref().is_some_and(|clk| clk.npc_no.is_some()) {
                self.overlays.changed |= BOSS;
                self.recorded.clear_live_settlements();
                self.active_clock = None;
                self.last_npc_no = None;
                self.rdps.clear_current();
            }
            return Ok(false);
        }

        if let Some(cur) = &self.model.current {
            self.schools.ensure_encounter(&cur.id);
        }
        self.last_npc_no = Some(stat.npc_no);
        self.active_clock = clock;
        if self.active_clock.is_none() {
            self.recorded.clear_live_settlements();
            self.rdps.clear_current();
        }
        let snap = CumulativeCounterSnapshot {
            observed_at: observed_at.to_string(), transport_record_ordinal: Some(ord),
            npc_no: stat.npc_no, time_cost_seconds: stat.time_cost_seconds, actors,
        };
        self.rdps.observe_statistic(&snap, &self.bundle.scoped_catalog, &self.valid_presets);
        let active_bundle = self.bundle.bundle_for_game_data(self.game_data_sha.as_deref());
        let estimate = self.rdps.snapshot(active_bundle, &self.bundle.baseline, &self.personal_engine);
        let applied = self.recorded.apply(
            &mut self.rdps, estimate, active_bundle, &self.bundle.baseline, &self.personal_engine,
        );
        if let Some(ledger) = &mut self.ledger {
            let gaps = self.rdps.current.as_ref().map(|pull| pull.transport_gaps);
            let estimate = applied.to_record(active_bundle, &self.bundle.baseline, &now_iso(), gaps)?;
            if gaps.is_some_and(|n| n > 0) {
                snap_val["health"]["recoveredGaps"] = json!(gaps);
            }
            let estimate_ref = if estimate.get("throughObservedAt") == snap_val.get("observedAt")
                && estimate.get("npcNo") == snap_val.get("npcNo")
                && estimate.get("encounterAnchor") == snap_val.pointer("/encounterClock/startObservedAt")
            {
                snap_val["attributionEstimate"] = estimate;
                &snap_val["attributionEstimate"]
            } else {
                &estimate
            };
            let id_arr: Vec<Value> = self
                .identities
                .iter()
                .map(|(k, v)| {
                    let mut row = json!({ "idHash": k, "name": v, "observedAt": observed_at });
                    if let Some(ns) = self.identity_sources.get(k) {
                        if let Some(m) = row.as_object_mut() {
                            m.insert("nameSource".into(), json!(ns));
                        }
                    }
                    row
                })
                .collect();
            ledger.record_snapshot(&snap_val, estimate_ref, &id_arr);
            if self.active_clock.is_some() {
                let school_map = self.schools.export_primary_map();
                if !school_map.is_empty() {
                    let schools = serde_json::to_value(&school_map)?;
                    ledger.record(|l| l.battle_archive.write_schools(&schools));
                }
            }
        }
        self.last_estimate = Some(applied);
        Ok(true)
    }

    pub fn current_main_view(&mut self, is_live_healthy: bool) -> Option<OverlayEncounterView> {
        let active_bundle = self.bundle.bundle_for_game_data(self.game_data_sha.as_deref());
        self.model.build_overlay_view(
            now_ms(),
            is_live_healthy,
            &self.identities,
            &self.schools,
            self.last_estimate.as_ref().map(Into::into),
            active_bundle,
            &self.bundle.scoped_catalog,
            &self.bundle.encounter_display_names,
            &self.bundle.schema_profiles,
        )
    }

    pub fn sync_boss_to_buff_feed(&mut self, boss_hp: &BossHpSnapshot) {
        let mut next_boss: Option<(String, String, f64, String)> = None;

        if let Some(ref clk) = self.active_clock {
            if clk.end_observed_at.is_none() && clk.session_id == self.session_id {
                let start_ms = parse_rfc3339_ms(&clk.start_observed_at).unwrap_or(0.0);
                if let (Some(ref ctx), Some(npc_no)) = (&clk.identity_context, clk.npc_no.or(self.last_npc_no)) {
                    if let Some(disp) = resolve_encounter_display_identity(
                        &self.bundle.scoped_catalog,
                        &self.bundle.encounter_display_names,
                        &self.bundle.schema_profiles,
                        ctx,
                        npc_no,
                        self.game_data_sha.as_deref(),
                    ) {
                        if let Some(actor) = disp.boss_actor_hash.or(disp.display_actor_hash) {
                            let key = format!(
                                "{}:{}:{}:{}",
                                self.session_id, clk.space_hash, clk.start_observed_at, actor
                            );
                            next_boss = Some((actor, disp.boss_name, start_ms, key));
                        }
                    }
                }
            }
        }

        if next_boss.is_none() && boss_hp.active && boss_hp.status == "in-battle" {
            if let Some(ref actor) = boss_hp.boss_actor_hash {
                let (space_hash, start_str, start_ms) = self
                    .active_clock
                    .as_ref()
                    .filter(|c| c.end_observed_at.is_none())
                    .map(|c| {
                        (
                            c.space_hash.clone(),
                            c.start_observed_at.clone(),
                            parse_rfc3339_ms(&c.start_observed_at).unwrap_or(0.0),
                        )
                    })
                    .unwrap_or_else(|| ("active".to_string(), "live".to_string(), 0.0));
                let name = boss_hp
                    .boss_name
                    .clone()
                    .unwrap_or_else(|| "首领".to_string());
                let key = format!("{}:{}:{}:{}", self.session_id, space_hash, start_str, actor);
                next_boss = Some((actor.clone(), name, start_ms, key));
            }
        }

        self.buff_feed.set_boss(next_boss);
    }

    pub fn poll_buffs(&mut self, disconnected: bool) -> BuffMonitorSnapshot {
        self.buff_feed.poll(disconnected, now_ms())
    }

    fn publish_overlays(&mut self, display: &CollectorDisplay) {
        let tx = &display.tx;
        let visible = display.visible.load(Ordering::Acquire);
        let changed = self.overlays.changed;
        let due = self.overlays.take_due(visible);
        if due & MAIN != 0 {
            // Match the live clock extrapolation in CombatModel::build_overlay_view.
            // A settled or authoritative clock needs no intervening frames.
            let ticking = self.model.current.as_ref().is_some_and(|fight| {
                fight.mode == "live" && !fight.ended() && fight.authoritative_seconds.is_none()
                    && (fight.encounter_clock.is_some() || fight.estimated_start_at.is_some())
                    && parse_rfc3339_ms(&fight.last_observed_at)
                        .is_some_and(|at| now_ms() <= at + 3500.0)
            });
            self.overlays.time_dependent(MAIN, ticking);
            let _ = tx.send(CollectorUiEvent::MainView(self.current_main_view(true)));
        } else if changed & MAIN != 0 && visible & MAIN == 0 {
            // Tray history must refresh even if the player hid the meter.
            if let Some(done) = self.model.current.as_ref().filter(|fight| fight.ended()) {
                if self.overlays.last_settled.as_ref() != Some(&done.id) {
                    self.overlays.last_settled = Some(done.id.clone());
                    let _ = tx.send(CollectorUiEvent::Settled(done.id.clone()));
                }
            }
        }
        if due & BOSS != 0 {
            let boss = self.poll_boss_hp(false);
            if due & BUFF != 0 {
                self.sync_boss_to_buff_feed(&boss);
            }
            if visible & BOSS != 0 {
                self.overlays.time_dependent(BOSS,
                    boss.qi.as_ref().is_some_and(|qi| qi.remaining_tenths.is_some()));
                let _ = tx.send(CollectorUiEvent::BossHpSnapshot(boss));
            }
        }
        if due & BUFF != 0 {
            let buffs = self.poll_buffs(false);
            self.overlays.time_dependent(BUFF,
                buffs.buffs.iter().any(|item| item.remaining_seconds.is_some()));
            let _ = tx.send(CollectorUiEvent::BuffSnapshot(buffs));
        } else if changed & BUFF != 0 && self.overlays.last_prune
            .is_none_or(|at| at.elapsed() >= Duration::from_secs(5))
        {
            // poll() owns expiry cleanup. Only prune when new events arrive.
            self.overlays.last_prune = Some(std::time::Instant::now());
            self.poll_buffs(false);
        }
        if visible & BUFF != 0 && std::mem::take(&mut self.overlays.names_changed) {
            let mut subs: Vec<_> = self.identities.iter()
                .map(|(k, v)| (k.clone(), v.clone())).collect();
            subs.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
            let _ = tx.send(CollectorUiEvent::SubjectsUpdated(subs));
        }
        if !tx.is_empty() {
            display.notify();
        }
    }

    pub fn poll_boss_hp(&mut self, disconnected: bool) -> BossHpSnapshot {
        self.boss_hp_feed.poll(
            disconnected,
            self.last_npc_no,
            self.game_data_sha.as_deref(),
            &self.bundle.scoped_catalog,
            &self.bundle.encounter_display_names,
            &self.bundle.schema_profiles,
            now_ms(),
        )
    }
}

fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConnectionRoutingHint {
    client_build_sha256: String,
    candidate_key: String,
}

impl ConnectionRoutingHint {
    fn load(path: &Path) -> Option<Self> {
        fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
    }

    fn save(&self, path: &Path) {
        let _ = atomic_write_json(path, self, false);
    }
}

enum AlignedInit {
    Tcp(AlignedTcpStream),
    Kcp(AlignedKcpStream),
}

fn to_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn format_tcp_tsv_line(p: &ParsedTcpPacket) -> String {
    format!(
        "{}\t{:.6}\t0\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
        p.frame,
        p.time_secs,
        p.src,
        p.sport,
        p.dst,
        p.dport,
        p.seq,
        p.data.len(),
        u8::from(p.syn),
        u8::from(p.fin),
        u8::from(p.rst),
        to_hex_lower(&p.data),
    )
}

fn format_udp_tsv_line(p: &ParsedRawUdpPacket) -> String {
    format!(
        "{}\t{:.6}\t0\t{}\t{}\t{}\t{}\t{}",
        p.frame,
        p.time_secs,
        p.src,
        p.sport,
        p.dst,
        p.dport,
        to_hex_lower(&p.data),
    )
}

fn sleep_interruptible(stop: &AtomicBool, total: Duration) {
    let deadline = std::time::Instant::now() + total;
    while !stop.load(Ordering::Relaxed) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Passive single-connection live capture service thread (runs directly in-process!).
/// Supports both pre-game launch AND mid-game late-attach (TCP direct / UU TCP / KCP direct / UU KCP)
/// via continuous Npcap buffering + live RC4 memory snapshot + unique midstream Protobuf2 alignment.
pub fn run_live_capture_service(
    stop: Arc<AtomicBool>,
    display: Arc<CollectorDisplay>,
    bundle: Arc<AppConfigBundle>,
    resources_root: PathBuf,
    data_root: PathBuf,
    selection: Arc<std::sync::Mutex<Vec<MonitorSelectionItem>>>,
    manual_subject: Arc<std::sync::Mutex<Option<String>>>,
) {
    let tx = &display.tx;
    let launch_id = format!("rust-{}-{}", std::process::id(), now_ms() as u64);
    let send_status = |status: &str, message: &str, detail: &str, active: bool| {
        let _ = tx.send(CollectorUiEvent::Status {
            status: status.to_string(),
            message: message.to_string(),
            detail: detail.to_string(),
            capture_active: active,
        });
        display.notify();
        let now_str = now_iso();
        let svc = ServiceStatus {
            at: now_str.clone(),
            pid: std::process::id(),
            launch_id: launch_id.clone(),
            status: status.to_string(),
            capture_active: active,
            session_id: None,
            session_dir: None,
            capture_dir: None,
            latest_path: None,
            encounter_events_path: None,
            buff_events_path: None,
            attribute_events_path: None,
            monitor_events_path: None,
            updated_at: now_str,
            version: Some(yysls_config::APP_VERSION.to_string()),
            message: Some(message.to_string()),
            detail: Some(detail.to_string()),
        };
        let _ = svc.write(&data_root);
    };

    // Wait dynamically for Npcap driver & permissions so installing Npcap mid-run recovers automatically.
    let npcap = loop {
        if stop.load(Ordering::Relaxed) {
            send_status("stopped", "采集服务已停止", "", false);
            return;
        }
        // Never race our own installer for handles to Packet.dll or wpcap.dll.
        // A long-running wizard must not prevent normal shutdown.
        let checked = match display.driver_gate.try_lock() {
            Ok(_guard) => Some(inspect_capture_environment()),
            Err(std::sync::TryLockError::WouldBlock) => None,
            Err(std::sync::TryLockError::Poisoned(_)) => {
                display.driver_gate.clear_poison();
                None
            }
        };
        let Some((env, library)) = checked else {
            sleep_interruptible(&stop, Duration::from_millis(500));
            continue;
        };
        if let Some(lib) = library {
            break lib;
        }
        send_status("waiting-driver", env.summary(), &env.detail, false);
        sleep_interruptible(&stop, Duration::from_secs(3));
    };

    let mut id_cache = IdentityCache::load(&data_root.join("identity-cache.json"));
    let mut remote_resolver =
        RemoteProfileResolver::new(&data_root, bundle.decoder_channel.clone());
    let mut selector = CandidateSelector::new();
    let hint_path = data_root.join("validated-connection.json");
    let mut routing_hint = ConnectionRoutingHint::load(&hint_path);
    let mut cached_exe_hash: Option<(PathBuf, u64, String, Option<yysls_memory::pe64::PeSectionLayout>)> =
        None;

    while !stop.load(Ordering::Relaxed) {
        let mut game = match discover_game(None, None, None) {
            DiscoveryStatus::Running(g) => g,
            DiscoveryStatus::AccessError(e) => {
                send_status("waiting-elevation", "采集需要管理员权限", &e, false);
                sleep_interruptible(&stop, Duration::from_secs(2));
                continue;
            }
            DiscoveryStatus::WaitingGame => {
                send_status(
                    "waiting-game",
                    "等待燕云十六声运行",
                    "检测到游戏进程与服务器连接后将自动开始被动采集（游戏中随时打开均可自动对齐）。",
                    false,
                );
                sleep_interruptible(&stop, Duration::from_secs(2));
                continue;
            }
        };

        if game.flows.is_empty() && game.udp_endpoints.is_empty() {
            let detail = if game.connection_counts.ipv6 > 0 {
                "当前仅发现 IPv6 连接，尚不支持该传输路径。"
            } else {
                "尚无角色连接，进入角色或副本后将自动开始采集。"
            };
            send_status("waiting-connection", "等待进入角色", detail, false);
            sleep_interruptible(&stop, Duration::from_secs(2));
            continue;
        }

        let gd_profile = read_game_data_profile(&game.module_path);
        let gd_sha = gd_profile.manifest_sha256.clone();

        // Cache SHA-256 + PE64 layout per (module_path, file_size) to avoid re-reading 80MB EXE on every candidate attempt!
        let file_len = fs::metadata(&game.module_path).map(|m| m.len()).unwrap_or(0);
        let (image_sha256, pe_layout) = match cached_exe_hash.as_ref() {
            Some((p, len, sha, layout)) if *p == game.module_path && *len == file_len => {
                (sha.clone(), layout.clone())
            }
            _ => {
                let Ok(exe_bytes) = fs::read(&game.module_path) else {
                    sleep_interruptible(&stop, Duration::from_secs(2));
                    continue;
                };
                let sha = sha256_hex(&exe_bytes);
                let layout = parse_pe_section_layout(&exe_bytes).ok();
                cached_exe_hash = Some((game.module_path.clone(), file_len, sha.clone(), layout.clone()));
                (sha, layout)
            }
        };

        let Ok(mem) = ReadOnlyProcessMemory::open(game.pid) else {
            send_status(
                "waiting-elevation",
                "采集需要管理员权限",
                "无法以只读方式读取游戏进程内存，请以管理员权限启动。",
                false,
            );
            sleep_interruptible(&stop, Duration::from_secs(2));
            continue;
        };

        let http_remote = WinHttpClient::new("YyslsLogs-Decoder/0.6.0", 15_000);
        let resolved = resolve_client_profile_three_layer(
            &bundle.client_build,
            &mut remote_resolver,
            &bundle.descriptor_hashes,
            &bundle.schema_profiles,
            &resources_root,
            &data_root,
            &image_sha256,
            |url| match http_remote.request("GET", url, &[], None, 2 * 1024 * 1024, None) {
                Ok(r) if (200..300).contains(&r.status) => Ok(Some(r.body)),
                _ => Ok(None),
            },
            || match pe_layout.clone() {
                Some(layout) => auto_adapt_from_reader(&mem, game.image_base, &image_sha256, layout),
                None => AutoAdaptOutcome::Failed {
                    reason: "无法解析客户端 PE64 节表".into(),
                },
            },
        );

        let (profile, approved_remote) = match resolved {
            ClientResolveResult::Resolved { profile, approved, .. } => (profile, approved),
            ClientResolveResult::WaitingCharacter { .. } => {
                send_status(
                    "waiting-character",
                    "已找到新版客户端，等待进入角色",
                    "请先登录并进入游戏角色，采集器将自动完成本机内存适配。",
                    false,
                );
                sleep_interruptible(&stop, Duration::from_secs(2));
                continue;
            }
            ClientResolveResult::NotReady { reason } => {
                send_status("waiting-adapt", "等待客户端初始化就绪", &reason, false);
                sleep_interruptible(&stop, Duration::from_secs(2));
                continue;
            }
            ClientResolveResult::Failed { reason } => {
                send_status("waiting-adapt", "等待客户端版本适配", &reason, false);
                sleep_interruptible(&stop, Duration::from_secs(4));
                continue;
            }
        };

        // 1. Readiness probe (`check_connection = true`): confirm player session & detect TCP vs KCP
        let mut sr = StateReader::new(&mem, game.image_base, &profile);
        let readiness = match sr.recover(true) {
            Ok(r) => r,
            Err(e) => {
                send_status(
                    "waiting-session",
                    "已找到游戏，等待进入角色会话",
                    &format!("进入角色或副本后将自动开始采集（{e}）。"),
                    false,
                );
                sleep_interruptible(&stop, Duration::from_secs(2));
                continue;
            }
        };

        let proto = readiness.transport_protocol.as_deref().unwrap_or("TCP").to_string();
        let kcp_ep = readiness.remote_endpoint.as_ref().map(|e| KcpEndpoint {
            address: e.address.clone(),
            port: e.port,
        });

        // For KCP, re-discover with exact remote IP/port so direct UDP NIC routes are populated (0.5.12 parity!)
        if proto.eq_ignore_ascii_case("KCP") {
            if let Some(ref ep) = kcp_ep {
                match discover_game(
                    Some(game.pid),
                    Some(game.process_start_filetime),
                    Some((ep.address.as_str(), ep.port)),
                ) {
                    DiscoveryStatus::Running(next) => game = next,
                    _ => {
                        sleep_interruptible(&stop, Duration::from_secs(2));
                        continue;
                    }
                }
            }
        }

        let Ok(candidates) = build_candidates(&game, &proto, kcp_ep.as_ref()) else {
            sleep_interruptible(&stop, Duration::from_secs(2));
            continue;
        };
        if candidates.is_empty() {
            send_status(
                "waiting-connection",
                "已找到游戏，等待选定可用连接",
                "已检测到游戏进程，但尚未匹配到唯一网卡连接，正在重试。",
                false,
            );
            sleep_interruptible(&stop, Duration::from_secs(2));
            continue;
        }

        let ctx_key = format!(
            "{}:{}:{}:{}:{:?}",
            game.pid, game.process_start_utc, image_sha256, proto, kcp_ep
        );
        let preferred_key = routing_hint
            .as_ref()
            .filter(|h| h.client_build_sha256 == image_sha256)
            .map(|h| h.candidate_key.as_str());
        let selected_root = match CaptureLocationConfig::primary(&data_root) {
            Ok(root) => root,
            Err(error) => {
                send_status("storage-error", "记录目录设置无效，请重新选择", &error.to_string(), false);
                sleep_interruptible(&stop, Duration::from_secs(3));
                continue;
            }
        };
        let Some(selected) = selector.next(&candidates, &ctx_key, preferred_key) else {
            sleep_interruptible(&stop, Duration::from_secs(2));
            continue;
        };
        let cand = selected.candidate;
        let Ok(bpf) = cand.capture_filter() else {
            sleep_interruptible(&stop, Duration::from_millis(400));
            continue;
        };

        send_status(
            "aligning",
            "正在同步游戏会话",
            &format!(
                "发现 {} 条候选连接（{}，第 {} 次校验），正在自动对齐当前加密流…",
                candidates.len(),
                if proto.eq_ignore_ascii_case("KCP") { "KCP" } else { "TCP" },
                selected.attempts
            ),
            false,
        );

        // 2. Open single passive Npcap session FIRST and keep it open continuously through
        //    pre-snapshot buffering -> live RC4 memory snapshot -> midstream alignment -> live handoff!
        let cap_sess = match npcap.open_live_filtered(cand.interface(), &bpf) {
            Ok(s) => s,
            Err(e) => {
                let is_loopback = cand
                    .interface()
                    .to_ascii_lowercase()
                    .contains("loopback");
                let detail = if is_loopback {
                    format!(
                        "无法打开 Npcap Loopback 网卡（UU 等加速模式需要）。请确认安装 Npcap 时勾选了 Loopback 支持，并以管理员权限运行。详情：{e}"
                    )
                } else {
                    format!("打开抓包网卡失败（{}）：{e}。如权限不足请以管理员运行。", cand.interface())
                };
                send_status("waiting-capture-open", "打开抓包网卡失败", &detail, false);
                sleep_interruptible(&stop, Duration::from_secs(2));
                continue;
            }
        };

        let cap_stop = Arc::new(AtomicBool::new(false));
        let (pkt_tx, pkt_rx) = crossbeam_channel::bounded::<CapturedPacket>(32768);
        let cap_stop_bg = Arc::clone(&cap_stop);
        let cap_thread = std::thread::spawn(move || {
            let mut sess = cap_sess;
            while !cap_stop_bg.load(Ordering::Relaxed) {
                match sess.next_packet() {
                    Ok(Some(pkt)) => {
                        if pkt_tx.send(pkt).is_err() {
                            return false;
                        }
                    }
                    Ok(None) => {}
                    Err(_) => return false,
                }
            }
            true
        });

        let stop_capture_thread = |cap_stop: &Arc<AtomicBool>,
                                   rx: crossbeam_channel::Receiver<CapturedPacket>,
                                   handle: std::thread::JoinHandle<bool>| {
            cap_stop.store(true, Ordering::SeqCst);
            let empty = rx.is_empty();
            drop(rx);
            handle.join().unwrap_or(false) && empty
        };

        // 3. Continuous Mid-Game Initialization Window (TCP or KCP):
        //    Phase A: Buffer pre-snapshot packets (fast idle timeout on unvalidated candidate)
        let is_kcp = matches!(cand, ConnectionCandidate::Kcp { .. });
        let idle_timeout = if selected.preferred || selected.attempts > 1 {
            Duration::from_secs(12)
        } else {
            Duration::from_secs(5)
        };
        let pre_snapshot_max = Duration::from_secs(4);
        let pre_snapshot_min = Duration::from_millis(1200);
        let init_started = std::time::Instant::now();

        let mut init_tcp: Vec<ParsedTcpPacket> = Vec::new();
        let mut init_udp: Vec<ParsedRawUdpPacket> = Vec::new();
        let mut init_payload_bytes = 0usize;
        let mut boundary_hit = false;

        let drain_into_init = |pkt_rx: &crossbeam_channel::Receiver<CapturedPacket>,
                               init_tcp: &mut Vec<ParsedTcpPacket>,
                               init_udp: &mut Vec<ParsedRawUdpPacket>,
                               payload_bytes: &mut usize,
                               boundary_hit: &mut bool| {
            while let Ok(pkt) = pkt_rx.try_recv() {
                match pkt.payload {
                    ParsedTransportPacket::Tcp(t) => {
                        if t.is_connection_boundary() {
                            *boundary_hit = true;
                        }
                        if !t.data.is_empty() {
                            *payload_bytes += t.data.len();
                            init_tcp.push(t);
                        }
                    }
                    ParsedTransportPacket::Udp(u) => {
                        if !u.data.is_empty() {
                            *payload_bytes += u.data.len();
                            init_udp.push(u);
                        }
                    }
                }
            }
        };

        while !stop.load(Ordering::Relaxed) {
            drain_into_init(
                &pkt_rx,
                &mut init_tcp,
                &mut init_udp,
                &mut init_payload_bytes,
                &mut boundary_hit,
            );
            let elapsed = init_started.elapsed();
            if boundary_hit {
                break;
            }
            if init_payload_bytes == 0 && elapsed >= idle_timeout {
                break;
            }
            if init_payload_bytes >= 512 && elapsed >= pre_snapshot_min {
                break;
            }
            if init_payload_bytes > 0 && elapsed >= pre_snapshot_max {
                break;
            }
            if init_payload_bytes > 16 * 1024 * 1024 {
                break;
            }
            std::thread::sleep(Duration::from_millis(40));
        }

        if stop.load(Ordering::Relaxed) || boundary_hit || init_payload_bytes == 0 {
            stop_capture_thread(&cap_stop, pkt_rx, cap_thread);
            if !stop.load(Ordering::Relaxed) {
                sleep_interruptible(&stop, Duration::from_millis(250));
            }
            continue;
        }

        // Phase B: Take live RC4 0x410 snapshot (`check_connection = false`!) WHILE Npcap keeps capturing!
        let snapshot_time_secs = now_unix_secs();
        let recovery = match sr.recover(false) {
            Ok(r) => r,
            Err(_) => {
                stop_capture_thread(&cap_stop, pkt_rx, cap_thread);
                sleep_interruptible(&stop, Duration::from_secs(1));
                continue;
            }
        };
        let Some(rc4_obj) = recovery.rc4_object else {
            stop_capture_thread(&cap_stop, pkt_rx, cap_thread);
            sleep_interruptible(&stop, Duration::from_secs(1));
            continue;
        };
        if recovery.transport_protocol.as_deref().unwrap_or("TCP") != proto
            || recovery.remote_endpoint != readiness.remote_endpoint
        {
            stop_capture_thread(&cap_stop, pkt_rx, cap_thread);
            sleep_interruptible(&stop, Duration::from_millis(300));
            continue;
        }
        let Ok(rc4_snapshot) = Rc4State::from_native_object(&rc4_obj, recovery.expected_vtable) else {
            stop_capture_thread(&cap_stop, pkt_rx, cap_thread);
            sleep_interruptible(&stop, Duration::from_secs(1));
            continue;
        };

        // Phase C: Collect post-snapshot packets and run incremental unique Protobuf2 midstream alignment!
        let post_started = std::time::Instant::now();
        let post_max = Duration::from_secs(12);
        let mut last_align_try = std::time::Instant::now()
            .checked_sub(Duration::from_secs(10))
            .unwrap_or_else(std::time::Instant::now);
        let mut last_tried_bytes = 0usize;
        let mut aligned_init: Option<AlignedInit> = None;

        while !stop.load(Ordering::Relaxed) && post_started.elapsed() < post_max {
            drain_into_init(
                &pkt_rx,
                &mut init_tcp,
                &mut init_udp,
                &mut init_payload_bytes,
                &mut boundary_hit,
            );
            if boundary_hit || init_payload_bytes > 24 * 1024 * 1024 {
                break;
            }
            let elapsed_post = post_started.elapsed();
            let enough_data = init_payload_bytes >= 160 && init_payload_bytes > last_tried_bytes;
            if elapsed_post >= Duration::from_millis(1200)
                && last_align_try.elapsed() >= Duration::from_millis(1500)
                && enough_data
            {
                last_align_try = std::time::Instant::now();
                last_tried_bytes = init_payload_bytes;
                let allow_low_fallback = elapsed_post >= Duration::from_secs(7);
                let res = if is_kcp {
                    align_kcp_midstream_opts(
                        &init_udp,
                        &cand,
                        &rc4_snapshot,
                        snapshot_time_secs,
                        allow_low_fallback,
                        |bodies, min_rec| verify_rpc_bodies_offline(bodies, min_rec).valid,
                    )
                    .ok()
                    .flatten()
                    .map(AlignedInit::Kcp)
                } else {
                    align_tcp_midstream_opts(
                        &init_tcp,
                        &rc4_snapshot,
                        snapshot_time_secs,
                        allow_low_fallback,
                        |bodies, min_rec| verify_rpc_bodies_offline(bodies, min_rec).valid,
                    )
                    .ok()
                    .flatten()
                    .map(AlignedInit::Tcp)
                };
                if res.is_some() {
                    aligned_init = res;
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(40));
        }

        let Some(aligned) = aligned_init else {
            stop_capture_thread(&cap_stop, pkt_rx, cap_thread);
            if !stop.load(Ordering::Relaxed) {
                sleep_interruptible(&stop, Duration::from_millis(300));
            }
            continue;
        };

        // Alignment succeeded! Remember this validated candidate for instant priority next time!
        let next_hint = ConnectionRoutingHint {
            client_build_sha256: image_sha256.clone(),
            candidate_key: cand.key(),
        };
        next_hint.save(&hint_path);
        routing_hint = Some(next_hint);

        // Session folder follows exact 0.5.12 + YyslsCommander 0.2.3 convention: YYYY-MM-DDTHH-MM-SS-MMMZ-<pid>
        let session_dir_name = format!(
            "{}-{}",
            chrono::DateTime::<chrono::Utc>::from(SystemTime::now())
                .format("%Y-%m-%dT%H-%M-%S-%3fZ"),
            game.pid
        );
        let capture_root = strip_extended_win_prefix(
            &fs::canonicalize(&selected_root).unwrap_or(selected_root),
        );
        let session_dir = capture_root.join(&session_dir_name);

        // Never reuse a directory if a clock adjustment maps us to a previous session.
        if let Err(error) = fs::create_dir_all(&capture_root)
            .and_then(|_| fs::create_dir(&session_dir))
        {
            stop_capture_thread(&cap_stop, pkt_rx, cap_thread);
            send_status("storage-error", "无法创建新的采集目录", &error.to_string(), false);
            sleep_interruptible(&stop, Duration::from_secs(3));
            continue;
        }

        // Pre-resolve schema dictionary metadata so manifest.json & session.private.json match Commander 0.2.3
        let remote_schema_ref = approved_remote.as_ref().map(|a| &a.schema);
        let schema_meta_json = bundle
            .schema_profiles
            .load_dictionary(
                &resources_root,
                Some(&image_sha256),
                gd_sha.as_deref(),
                remote_schema_ref,
            )
            .ok()
            .map(|sd| {
                let mut obj = json!({
                    "id": sd.id,
                    "count": sd.count,
                    "file": sd.file,
                    "sha256": sd.sha256,
                    "clientBuildSha256": image_sha256,
                    "legacyReplayFallback": sd.legacy_replay_fallback,
                });
                if let (Some(o), Some(ref gd)) = (obj.as_object_mut(), &gd_sha) {
                    o.insert("gameDataSha256".into(), json!(gd));
                }
                obj
            })
            .unwrap_or_else(|| json!({}));

        let buff_schema_evidence: Vec<Value> = PROTOCOL_DESCRIPTORS
            .iter()
            .enumerate()
            .filter_map(|(i, rel)| {
                bundle
                    .descriptor_hashes
                    .get(i)
                    .map(|h| json!({ "file": rel, "sha256": h }))
            })
            .collect();

        let (transport_str, flow_val, origin_u64, kcp_meta_val, anchor_ref) = match &aligned {
            AlignedInit::Tcp(a) => (
                "tcp",
                json!({
                    "clientAddress": a.flow.dst,
                    "clientPort": a.flow.dport,
                    "serverAddress": a.flow.src,
                    "serverPort": a.flow.sport,
                }),
                a.origin,
                None,
                &a.anchor,
            ),
            AlignedInit::Kcp(a) => (
                "kcp",
                json!({
                    "clientAddress": a.dst,
                    "clientPort": a.dport,
                    "serverAddress": a.src,
                    "serverPort": a.sport,
                }),
                0u64,
                Some(json!({
                    "conversation": a.conversation,
                    "firstSequence": a.first_sequence,
                    "envelope": a.envelope.as_str(),
                    "remoteEndpoint": kcp_ep.as_ref().map(|e| json!({
                        "address": e.address,
                        "port": e.port,
                    })),
                })),
                &a.anchor,
            ),
        };

        let commander_written = write_commander_session_files(&CommanderSessionSpec {
            session_dir: &session_dir,
            data_root: &data_root,
            resources_root: &resources_root,
            pid: game.pid,
            process_start_utc: &game.process_start_utc,
            process_path: &game.module_path,
            client_build_sha256: &image_sha256,
            game_data_manifest_sha256: gd_sha.as_deref(),
            transport: transport_str,
            flow: flow_val,
            capture_interface: cand.interface(),
            server_encrypted_origin: origin_u64,
            kcp_meta: kcp_meta_val,
            rc4_i: anchor_ref.state_at_start.i as u32,
            rc4_j: anchor_ref.state_at_start.j as u32,
            rc4_s: &anchor_ref.state_at_start.s,
            anchor_records: anchor_ref.records,
            buff_schema_evidence,
            property_schema_profile: schema_meta_json,
            decoder_envelope: approved_remote
                .as_ref()
                .and_then(|a| serde_json::to_value(&a.envelope).ok()),
            remote_verified_schema_bytes: approved_remote
                .as_ref()
                .map(|a| a.schema.dictionary_bytes.as_slice()),
        });

        let session_id = match commander_written {
            Ok(w) => w.session_id,
            Err(error) => {
                stop_capture_thread(&cap_stop, pkt_rx, cap_thread);
                send_status("storage-error", "无法初始化会话记录", &error.to_string(), false);
                sleep_interruptible(&stop, Duration::from_secs(3));
                continue;
            }
        };
        let source = json!({
            "mode": "live",
            "sessionId": session_id,
            "gameData": { "manifestSha256": gd_sha },
        });
        let ledger = match SessionLedger::open(&session_dir, source.clone()) {
            Ok(ledger) => Some(ledger),
            Err(error) => {
                stop_capture_thread(&cap_stop, pkt_rx, cap_thread);
                send_status("storage-error", "无法打开战斗记录", &error.to_string(), false);
                sleep_interruptible(&stop, Duration::from_secs(3));
                continue;
            }
        };
        let mut last_sel_snapshot = selection.lock().unwrap().clone();
        // Manual subject selection is per-session only; clear stale value from prior session.
        if let Ok(mut g) = manual_subject.lock() {
            *g = None;
        }
        let mut last_subject_snapshot: Option<String> = None;
        let Ok(mut pipe) = LivePipelineState::new(
            Arc::clone(&bundle),
            &resources_root,
            session_id.clone(),
            "live".to_string(),
            Some(&image_sha256),
            gd_sha.clone(),
            remote_schema_ref,
            &last_sel_snapshot,
            ledger,
        ) else {
            stop_capture_thread(&cap_stop, pkt_rx, cap_thread);
            send_status("initialization-error", "会话初始化失败", "请检查数据字典和资源文件。", false);
            sleep_interruptible(&stop, Duration::from_secs(2));
            continue;
        };
        for (k, v) in &id_cache.names {
            pipe.identities.insert(k.clone(), v.name.clone());
            if let Some(ref ns) = v.source {
                if ns.starts_with("wire.") {
                    pipe.identity_sources.insert(k.clone(), ns.clone());
                }
            }
        }

        // Write initial latest.json + identities.json immediately so Commander 0.2.3 never hits ENOENT
        if let Some(ref mut ledger) = pipe.ledger {
            let now_str = now_iso();
            ledger.record(|l| l.write_latest(&json!({
                "schemaVersion": 1,
                "observedAt": now_str,
                "publishedAt": now_str,
                "npcNo": null,
                "timeCostSeconds": 0,
                "sequence": 0,
                "source": source,
                "health": { "status": "healthy", "session": "valid", "gap": false, "stale": false },
                "actors": [],
            })));
            let id_arr: Vec<Value> = pipe
                .identities
                .iter()
                .map(|(k, v)| json!({ "idHash": k, "name": v }))
                .collect();
            ledger.record(|l| l.write_identities(&json!({
                "source": source,
                "names": id_arr,
            })));
            if ledger.write_failed() {
                stop_capture_thread(&cap_stop, pkt_rx, cap_thread);
                let _ = ledger.write_completion(&json!({
                    "drainComplete": false, "failed": true, "completedAt": now_iso()
                }));
                send_status("storage-error", "无法写入战斗记录", "请检查存储空间和目录权限。", false);
                sleep_interruptible(&stop, Duration::from_secs(3));
                continue;
            }
        }

        // Write YyslsCommander 0.2.3-compatible service.json heartbeat (refreshed every 2s!)
        let cap_dir = session_dir.join("capture");
        let write_capturing_heartbeat = |cap_dir: &Path, session_dir: &Path, session_id: &str| {
            let now_str = now_iso();
            let svc = ServiceStatus {
                at: now_str.clone(),
                pid: std::process::id(),
                launch_id: launch_id.clone(),
                status: "capturing".to_string(),
                capture_active: true,
                session_id: Some(session_id.to_string()),
                session_dir: Some(session_dir.to_string_lossy().into_owned()),
                capture_dir: Some(cap_dir.to_string_lossy().into_owned()),
                latest_path: Some(cap_dir.join("latest.json").to_string_lossy().into_owned()),
                encounter_events_path: Some(
                    cap_dir
                        .join("encounter-events.jsonl")
                        .to_string_lossy()
                        .into_owned(),
                ),
                buff_events_path: Some(
                    cap_dir
                        .join("buff-events.jsonl")
                        .to_string_lossy()
                        .into_owned(),
                ),
                attribute_events_path: Some(
                    cap_dir
                        .join("attribute-events.jsonl")
                        .to_string_lossy()
                        .into_owned(),
                ),
                monitor_events_path: Some(
                    cap_dir
                        .join("monitor-events.jsonl")
                        .to_string_lossy()
                        .into_owned(),
                ),
                updated_at: now_str,
                version: Some(yysls_config::APP_VERSION.to_string()),
                message: Some("实时采集中".to_string()),
                detail: Some(format!("已对齐会话 · 被动单连接采集 ({})", proto)),
            };
            let _ = svc.write(&data_root);
        };
        write_capturing_heartbeat(&cap_dir, &session_dir, &session_id);
        let _ = tx.send(CollectorUiEvent::Status {
            status: "capturing".to_string(),
            message: "实时采集中".to_string(),
            detail: format!("已对齐会话 · 被动单连接采集 ({})", proto),
            capture_active: true,
        });
        display.notify();

        // 4. Seamless Zero-Loss Handoff: replay buffered init packets then drain SAME live Npcap channel!
        let mut blocks = BlockStream::new();
        let feed_ordered_events =
            |evts: Vec<OrderedEvent>, blocks: &mut BlockStream, pipe: &mut LivePipelineState| {
                for ev in evts {
                    match ev {
                        OrderedEvent::Bytes(bytes, meta) => {
                            if let Ok((emitted, _)) = blocks.push(&bytes, meta) {
                                for blk in emitted {
                                    let _ = pipe.process_rpc_body(&blk.body, &blk.observed_at);
                                }
                            }
                        }
                        OrderedEvent::Gap(g) => {
                            blocks.resync(g.index, g.from_seq, g.to_seq);
                            pipe.handle_transport_gap();
                        }
                    }
                }
            };

        let mut tcp_state: Option<(AlignedTcpStream, OrderedCipher)> = None;
        let mut framing_failed = false;
        let mut kcp_state: Option<(AlignedKcpStream, KcpStream, OrderedCipher)> = None;

        match aligned {
            AlignedInit::Tcp(a) => {
                if let Ok(mut oc) = OrderedCipher::new(
                    a.anchor.state_at_start.clone(),
                    a.origin,
                    OrderedCipherOptions::default(),
                ) {
                    let now_u64 = now_ms() as u64;
                    for t in init_tcp {
                        if t.src == a.flow.src
                            && t.sport == a.flow.sport
                            && t.dst == a.flow.dst
                            && t.dport == a.flow.dport
                        {
                            if !t.is_connection_boundary() && !t.data.is_empty() {
                                if let Some(ref mut ledger) = pipe.ledger {
                                    ledger.record(|l| l.transport_writer.write_raw_line(&format_tcp_tsv_line(&t)));
                                }
                            }
                            let _ = oc.push(
                                CipherPacket {
                                    seq: t.seq as u64,
                                    data: t.data,
                                    frame: t.frame,
                                    observed_at: t.observed_at,
                                },
                                now_u64,
                            );
                        }
                    }
                    if let Ok(evts) = oc.start(now_u64) {
                        feed_ordered_events(evts, &mut blocks, &mut pipe);
                    }
                    tcp_state = Some((a, oc));
                }
            }
            AlignedInit::Kcp(a) => {
                let mut ks = KcpStream::new(a.conversation, a.first_sequence, 3000);
                if let Ok(mut oc) = OrderedCipher::new(
                    a.anchor.state_at_start.clone(),
                    0,
                    OrderedCipherOptions {
                        gap_recovery: false,
                        ..Default::default()
                    },
                ) {
                    let now_u64 = now_ms() as u64;
                    for u in init_udp {
                        if u.src != a.src
                            || u.sport != a.sport
                            || u.dst != a.dst
                            || u.dport != a.dport
                        {
                            continue;
                        }
                        if let Ok(un) = unwrap_datagram(&u.data, kcp_ep.as_ref(), Some(a.envelope))
                        {
                            let parsed = ks.bound_segments(&un, u.iface, u.time_secs, now_u64);
                            if parsed.is_err() {
                                framing_failed = true;
                                break;
                            }
                            if let Ok(Some(segs)) = parsed {
                                if segs.iter().all(|s| s.conversation == a.conversation) {
                                    if let Some(ref mut ledger) = pipe.ledger {
                                        ledger.record(|l| l.transport_writer.write_raw_line(&format_udp_tsv_line(&u)));
                                    }
                                }
                                for seg in segs {
                                    if seg.conversation != a.conversation {
                                        continue;
                                    }
                                    if let Ok(chunks) =
                                        ks.push(&seg, u.frame, u.observed_at.clone(), now_u64)
                                    {
                                        for ch in chunks {
                                            let _ = oc.push(
                                                CipherPacket {
                                                    seq: ch.seq,
                                                    data: ch.data,
                                                    frame: ch.frame,
                                                    observed_at: ch.observed_at,
                                                },
                                                now_u64,
                                            );
                                            let evts = if oc.next.is_none() {
                                                oc.start(now_u64)
                                            } else {
                                                oc.drain(now_u64)
                                            };
                                            if let Ok(evts) = evts {
                                                feed_ordered_events(evts, &mut blocks, &mut pipe);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    kcp_state = Some((a, ks, oc));
                }
            }
        }

        // 5. Continuous live decode + UI publish + gap tick + process/connection liveness watch
        let mut last_ui_tick = std::time::Instant::now();
        let mut last_gap_tick = std::time::Instant::now();
        let mut last_bind_check = std::time::Instant::now();
        let mut last_diag_tick = std::time::Instant::now();

        let mut drained = false;
        let mut draining = false;
        loop {
            if framing_failed || pipe.ledger.as_ref().is_some_and(SessionLedger::write_failed) {
                break;
            }
            if !draining && stop.load(Ordering::Relaxed) {
                // Stop the producer first. Keep processing queued records until its sender closes.
                cap_stop.store(true, Ordering::SeqCst);
                draining = true;
            }
            match pkt_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(captured) => {
                    let now_u64 = now_ms() as u64;
                    match captured.payload {
                        ParsedTransportPacket::Tcp(tcp) => {
                            let Some((ref a, ref mut oc)) = tcp_state else {
                                continue;
                            };
                            if tcp.src != a.flow.src
                                || tcp.sport != a.flow.sport
                                || tcp.dst != a.flow.dst
                                || tcp.dport != a.flow.dport
                            {
                                continue;
                            }
                            if tcp.is_connection_boundary() {
                                drained = true;
                                break;
                            }
                            if tcp.data.is_empty() {
                                continue;
                            }
                            if let Some(ref mut ledger) = pipe.ledger {
                                ledger.record(|l| l.transport_writer.write_raw_line(&format_tcp_tsv_line(&tcp)));
                            }
                            if oc
                                .push(
                                    CipherPacket {
                                        seq: tcp.seq as u64,
                                        data: tcp.data,
                                        frame: tcp.frame,
                                        observed_at: tcp.observed_at,
                                    },
                                    now_u64,
                                )
                                .is_err()
                            {
                                break;
                            }
                            let evts = if oc.next.is_none() {
                                oc.start(now_u64)
                            } else {
                                oc.drain(now_u64)
                            };
                            match evts {
                                Ok(evts) => feed_ordered_events(evts, &mut blocks, &mut pipe),
                                Err(_) => break,
                            }
                        }
                        ParsedTransportPacket::Udp(udp) => {
                            let Some((ref a, ref mut ks, ref mut oc)) = kcp_state else {
                                continue;
                            };
                            if udp.src != a.src
                                || udp.sport != a.sport
                                || udp.dst != a.dst
                                || udp.dport != a.dport
                            {
                                continue;
                            }
                            let Ok(unwrapped) =
                                unwrap_datagram(&udp.data, kcp_ep.as_ref(), Some(a.envelope))
                            else {
                                continue;
                            };
                            let segs = match ks.bound_segments(
                                &unwrapped, udp.iface, udp.time_secs, now_u64,
                            ) {
                                Ok(Some(rows)) => rows,
                                Ok(None) => continue,
                                Err(_) => break,
                            };
                            if segs.iter().all(|s| s.conversation == a.conversation) {
                                if let Some(ref mut ledger) = pipe.ledger {
                                    ledger.record(|l| l.transport_writer.write_raw_line(&format_udp_tsv_line(&udp)));
                                }
                            }
                            let mut kcp_err = false;
                            for seg in segs {
                                if seg.conversation != a.conversation {
                                    kcp_err = true;
                                    break;
                                }
                                match ks.push(&seg, udp.frame, udp.observed_at.clone(), now_u64) {
                                    Ok(chunks) => {
                                        for ch in chunks {
                                            if oc
                                                .push(
                                                    CipherPacket {
                                                        seq: ch.seq,
                                                        data: ch.data,
                                                        frame: ch.frame,
                                                        observed_at: ch.observed_at,
                                                    },
                                                    now_u64,
                                                )
                                                .is_err()
                                            {
                                                kcp_err = true;
                                                break;
                                            }
                                            let evts = if oc.next.is_none() {
                                                oc.start(now_u64)
                                            } else {
                                                oc.drain(now_u64)
                                            };
                                            match evts {
                                                Ok(evts) => {
                                                    feed_ordered_events(evts, &mut blocks, &mut pipe)
                                                }
                                                Err(_) => {
                                                    kcp_err = true;
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                    Err(_) => {
                                        kcp_err = true;
                                        break;
                                    }
                                }
                            }
                            if kcp_err {
                                break;
                            }
                        }
                    }
                }
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                    drained = draining;
                    break;
                }
            }

            if draining {
                continue;
            }
            if last_gap_tick.elapsed() >= Duration::from_millis(250) {
                last_gap_tick = std::time::Instant::now();
                let now_u64 = now_ms() as u64;
                if let Some((_, ref mut oc)) = tcp_state {
                    match oc.tick(now_u64) {
                        Ok(evts) if !evts.is_empty() => {
                            feed_ordered_events(evts, &mut blocks, &mut pipe);
                        }
                        Err(_) => break,
                        _ => {}
                    }
                }
                if let Some((_, ref ks, _)) = kcp_state {
                    if ks.tick(now_u64).is_err() {
                        break;
                    }
                }
            }

            // Dynamically apply Buff monitor selection & manual subject updates without restarting capture!
            // Do not accumulate full frame copies while a modal window stalls the consumer.
            if last_ui_tick.elapsed() >= Duration::from_millis(120) && tx.len() >= 8 {
                last_ui_tick = std::time::Instant::now();
                // Keep bounded backpressure even if PostMessage previously failed.
                display.notify();
            } else if last_ui_tick.elapsed() >= Duration::from_millis(120) {
                last_ui_tick = std::time::Instant::now();
                if let Ok(guard) = selection.try_lock() {
                    if *guard != last_sel_snapshot {
                        last_sel_snapshot = guard.clone();
                        if let Ok(defs) = build_grouped_monitor_definitions(
                            &last_sel_snapshot,
                            &bundle.overlay_buffs,
                            &bundle.monitor_buff_names,
                            Some(&bundle.rdps_v49_display),
                            pipe.is_current_v49,
                        ) {
                            pipe.buff_feed.set_definitions(defs, pipe.is_current_v49);
                            pipe.overlays.changed |= BUFF;
                        }
                    }
                }
                if let Ok(guard) = manual_subject.try_lock() {
                    if *guard != last_subject_snapshot {
                        last_subject_snapshot = guard.clone();
                        pipe.buff_feed
                            .set_manual_subject(last_subject_snapshot.clone());
                        pipe.overlays.changed |= BUFF;
                    }
                }
                pipe.publish_overlays(&display);
            }

            // Passive OS diagnostic snapshot every 5s (zero network probing, purely local counters)
            if last_diag_tick.elapsed() >= Duration::from_secs(5) {
                last_diag_tick = std::time::Instant::now();
                if let Some(ref mut ledger) = pipe.ledger {
                    let diag = collect_passive_os_diagnostics(cand.interface(), game.pid);
                    if let Ok(val) = serde_json::to_value(&diag) {
                        let _ = ledger.diagnostics_writer.write_value(&val);
                    }
                }
            }

            // Periodically verify game process & bound connection are still alive + refresh Commander 0.2.3 heartbeat (<8s)
            if last_bind_check.elapsed() >= Duration::from_secs(2) {
                last_bind_check = std::time::Instant::now();
                let kcp_pair = kcp_ep.as_ref().map(|e| (e.address.as_str(), e.port));
                match discover_game(Some(game.pid), Some(game.process_start_filetime), kcp_pair) {
                    DiscoveryStatus::Running(cur) if still_bound(&cur, &cand) => {
                        write_capturing_heartbeat(&cap_dir, &session_dir, &session_id);
                    }
                    _ => {
                        send_status(
                            "reconnecting",
                            "游戏连接已切换，正在重新同步",
                            "已保留历史记录，等待新连接对齐。",
                            false,
                        );
                        cap_stop.store(true, Ordering::SeqCst);
                        draining = true;
                    }
                }
            }
        }

        let producer_ok = stop_capture_thread(&cap_stop, pkt_rx, cap_thread);
        let complete = producer_ok && drained
            && kcp_state.as_ref().is_none_or(|(_, stream, _)| stream.pending_len() == 0);
        let _ = tx.send(CollectorUiEvent::BossHpSnapshot(pipe.poll_boss_hp(true)));
        let _ = tx.send(CollectorUiEvent::BuffSnapshot(pipe.poll_buffs(true)));
        let _ = tx.send(CollectorUiEvent::SubjectsUpdated(Vec::new()));
        let _ = tx.send(CollectorUiEvent::MainView(pipe.current_main_view(false)));
        display.notify();

        for (k, v) in &pipe.identities {
            let src = pipe
                .identity_sources
                .get(k)
                .map(|s| s.as_str())
                .or(Some("live"));
            id_cache.record(k, v, src);
        }
        let _ = id_cache.save(&data_root.join("identity-cache.json"));
        if let Some(ref mut ledger) = pipe.ledger {
            if let Err(error) = ledger.write_completion(&json!({
                "drainComplete": complete,
                "failed": !complete,
                "completedAt": now_iso(),
            })) {
                send_status("storage-error", "战斗记录未完整写入", &error.to_string(), false);
                sleep_interruptible(&stop, Duration::from_secs(3));
            } else if !complete {
                send_status("interrupted", "记录中断", "已保留可用数据，正在重新同步。", false);
            }
        }
        if stop.load(Ordering::Relaxed) {
            break;
        }
        sleep_interruptible(&stop, Duration::from_secs(1));
    }

    send_status("stopped", "采集服务已停止", "", false);
}

/// Replay a saved TSV transport file (`transport.private.tsv`) with an explicit RC4 state offline.
#[allow(dead_code, clippy::too_many_arguments)]
pub fn replay_saved_tsv_with_rc4(
    tsv_path: &Path,
    rc4_init: Rc4State,
    server_ip: &str,
    server_port: u16,
    bundle: Arc<AppConfigBundle>,
    resources_root: &Path,
    client_build_sha: Option<&str>,
    game_data_sha: Option<String>,
) -> Result<LivePipelineState> {
    let selection = read_monitor_selection(resources_root, &bundle.overlay_buffs);
    let mut pipe = LivePipelineState::new(
        bundle,
        resources_root,
        "offline-replay".to_string(),
        "replay".to_string(),
        client_build_sha,
        game_data_sha,
        None,
        &selection,
        None,
    )?;
    let f = File::open(tsv_path)?;
    let rdr = BufReader::new(f);
    let mut cipher: Option<OrderedCipher> = None;
    let mut blocks = BlockStream::new();
    let mut frame_no = 0u64;

    for line in rdr.lines() {
        let line = line?;
        let Ok(Some(row)) = parse_tcp_tsv_row(&line, None) else {
            continue;
        };
        if row.src != server_ip || row.sport != server_port || row.data.is_empty() {
            continue;
        }
        frame_no += 1;
        if cipher.is_none() {
            cipher = Some(OrderedCipher::new(
                rc4_init.clone(),
                row.seq as u64,
                OrderedCipherOptions::default(),
            )?);
        }
        if let Some(ref mut oc) = cipher {
            let now_u64 = frame_no * 10;
            let _ = oc.push(
                CipherPacket {
                    seq: row.seq as u64,
                    data: row.data,
                    frame: frame_no,
                    observed_at: row.observed_at.clone(),
                },
                now_u64,
            )?;
            let evts = if oc.next.is_none() {
                oc.start(now_u64)?
            } else {
                oc.drain(now_u64)?
            };
            for ev in evts {
                match ev {
                    OrderedEvent::Bytes(bytes, meta) => {
                        let (emitted, _) = blocks.push(&bytes, meta)?;
                        for blk in emitted {
                            let _ = pipe.process_rpc_body(&blk.body, &blk.observed_at);
                        }
                    }
                    OrderedEvent::Gap(g) => {
                        blocks.resync(g.index, g.from_seq, g.to_seq);
                        pipe.handle_transport_gap();
                    }
                }
            }
        }
    }
    if let Some(ref mut oc) = cipher {
        for ev in oc.finish((frame_no + 1) * 10)? {
            match ev {
                OrderedEvent::Bytes(bytes, meta) => {
                    let (emitted, _) = blocks.push(&bytes, meta)?;
                    for blk in emitted {
                        let _ = pipe.process_rpc_body(&blk.body, &blk.observed_at);
                    }
                }
                OrderedEvent::Gap(g) => {
                    blocks.resync(g.index, g.from_seq, g.to_seq);
                    pipe.handle_transport_gap();
                }
            }
        }
    }
    Ok(pipe)
}

/// Offline producer work only. Never starts capture or creates a visible window.
pub fn verify_overlay_load() -> Result<()> {
    use std::time::Instant;
    let root = resolve_resources_root();
    let cfg = Arc::new(AppConfigBundle::load(&root)?);
    let mut pipe = LivePipelineState::new(
        cfg, &root, "synthetic".into(), "replay".into(), None, None, None, &[], None,
    )?;
    let mut frame = DecodedRpcOutput::default();
    frame.encounter_events.push(json!({
        "kind":"boss-battle-state", "spaceHash":"test", "initial":false,
        "previousActive":false, "stateChanged":true, "active":true
    }));
    pipe.consume_decoded(frame, "2026-01-01T00:00:01Z", 1)?;
    let stat = CumulativeStatistic {
        npc_no: 42, stat_type: 1, time_cost_seconds: 0.0,
        actors: (0..10).map(|i| {
            let id_hash = format!("member-{i}");
            pipe.identities.insert(id_hash.clone(), format!("角色 {i}"));
            yysls_proto::msgpack_dec::StatisticActor {
                id_hash, damage: 100.0 + f64::from(i), heal: 0.0, absorb_dmg: 0.0,
            }
        }).collect(),
    };
    anyhow::ensure!(pipe.consume_statistic(&stat, "2026-01-01T00:00:03Z", 2)?, "fixture counters");
    let mut frame = DecodedRpcOutput::default();
    frame.encounter_events.push(json!({
        "kind":"boss-battle-state", "spaceHash":"test", "initial":false,
        "previousActive":true, "stateChanged":true, "active":false
    }));
    pipe.consume_decoded(frame, "2026-01-01T00:00:06Z", 3)?;
    let expected = pipe.current_main_view(true);
    anyhow::ensure!(expected.as_ref().is_some_and(|v| !v.active && v.total_damage == 1045.0));
    let (send, receive) = crossbeam_channel::unbounded();
    let display = CollectorDisplay::new(send, || true);
    display.set_visible(true, true, true);
    pipe.publish_overlays(&display);
    display.begin_read();
    receive.try_iter().for_each(drop);

    const TICKS: usize = 2500;
    let names = pipe.identities.clone();
    let start = Instant::now();
    let mut prior = 0;
    for _ in 0..TICKS {
        // Reproduce the previous unconditional three-snapshot producer
        // on the same state. No UI, disk or network time is included.
        let view = pipe.current_main_view(true);
        let boss = pipe.poll_boss_hp(false);
        pipe.sync_boss_to_buff_feed(&boss);
        let buffs = pipe.poll_buffs(false);
        display.tx.send(CollectorUiEvent::MainView(view))?;
        display.tx.send(CollectorUiEvent::BossHpSnapshot(boss))?;
        display.tx.send(CollectorUiEvent::BuffSnapshot(buffs))?;
        std::hint::black_box(&names != &pipe.identities);
        prior += receive.try_iter().count();
    }
    let old_us = start.elapsed().as_micros();
    let start = Instant::now();
    let mut published = 0;
    for _ in 0..TICKS {
        pipe.publish_overlays(&display);
        published += receive.try_iter().count();
    }
    let new_us = start.elapsed().as_micros();
    display.set_visible(false, false, false);
    pipe.publish_overlays(&display);
    let mut hidden_frames = 0;
    for _ in 0..TICKS {
        pipe.overlays.changed |= ALL;
        pipe.publish_overlays(&display);
        hidden_frames += receive.try_iter().filter(|e| !matches!(e, CollectorUiEvent::Settled(_))).count();
    }
    display.set_visible(true, true, true);
    pipe.publish_overlays(&display);
    let restored = receive.try_iter().any(|e| matches!(e, CollectorUiEvent::MainView(v) if v == expected));
    anyhow::ensure!(prior == 3 * TICKS && published == 0 && hidden_frames == 0 && restored,
        "idle overlay delivery or restore changed");
    println!("{}", json!({
        "passed":true, "fixture":"synthetic-settled-10", "ticks":TICKS, "priorEvents":prior,
        "staticEvents":published, "hiddenFrames":hidden_frames, "restored":restored,
        "priorProducerUs":old_us, "currentProducerUs":new_us
    }));
    Ok(())
}

#[cfg(test)]
mod pipeline_tests {
    use super::*;

    fn pipeline() -> LivePipelineState {
        let root = resolve_resources_root();
        let cfg = Arc::new(AppConfigBundle::load(&root).unwrap());
        LivePipelineState::new(
            cfg, &root, "offline".into(), "replay".into(), None, None, None, &[], None,
        ).unwrap()
    }

    fn state(pipe: &mut LivePipelineState, initial: bool, active: bool, second: u64) {
        let mut frame = DecodedRpcOutput::default();
        frame.encounter_events.push(json!({
            "kind":"boss-battle-state", "spaceHash":"space", "initial":initial,
            "previousActive":!active, "stateChanged":!initial, "active":active
        }));
        let when = format!("2026-01-01T00:00:{second:02}Z");
        pipe.consume_decoded(frame, &when, second).unwrap();
    }

    fn counters(npc_no: i64, damage: f64) -> CumulativeStatistic {
        CumulativeStatistic {
            npc_no, stat_type: 1, time_cost_seconds: 0.0,
            actors: vec![yysls_proto::msgpack_dec::StatisticActor {
                id_hash:"a".into(), damage, heal: 0.0, absorb_dmg: 0.0,
            }],
        }
    }

    #[test]
    fn no_interfaces_and_driver_load_errors_are_not_automatic_elevation_requests() {
        let local = (r"\Device\NPF_Loopback".to_string(), String::new());
        let adapter = (r"\Device\NPF_{test}".to_string(), String::new());
        let loopback = RuntimeEnvCheck::devices(std::slice::from_ref(&local));
        assert!(!loopback.ready() && !loopback.needs_elevation);
        assert_eq!(RuntimeEnvCheck::devices(&[local, adapter]).device_count, 1);
        assert!(!RuntimeEnvCheck::failed(true, "device unavailable").needs_elevation);
        for detail in ["Access is denied.", "拒绝访问", "0x80070005"] {
            assert!(RuntimeEnvCheck::failed(true, detail).needs_elevation);
        }
    }

    #[test]
    fn static_overlays_sleep_and_visible_countdowns_keep_the_live_cadence() {
        let mut frames = OverlaySchedule::default();
        assert_eq!(frames.take_due(ALL), ALL);
        for _ in 0..500 {
            assert_eq!(frames.take_due(ALL), 0);
        }
        frames.time_dependent(MAIN, true);
        frames.time_dependent(BUFF, true);
        for _ in 0..30 {
            assert_eq!(frames.take_due(ALL), MAIN | BUFF);
        }
        frames.time_dependent(BUFF, false);
        assert_eq!(frames.take_due(ALL), MAIN);
        assert_eq!(frames.take_due(BUFF), 0);
        frames.changed |= BOSS;
        assert_eq!(frames.take_due(BUFF), BOSS | BUFF);
        frames.changed |= ALL;
        assert_eq!(frames.take_due(0), 0);
        assert_eq!(frames.take_due(MAIN), MAIN);
        assert_eq!(frames.take_due(MAIN), 0);
        assert_eq!(frames.take_due(MAIN | BUFF), BOSS | BUFF);
    }

    #[test]
    fn display_coalesces_pending_notifications_and_retries_a_failed_post() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&calls);
        let display = CollectorDisplay::new(tx, move || count.fetch_add(1, Ordering::SeqCst) != 0);
        for _ in 0..100 {
            display.notify();
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        display.begin_read();
        display.notify();
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn identity_rows_refresh_visible_subjects_only_when_labels_change() {
        let mut pipe = pipeline();
        let (tx, rx) = crossbeam_channel::unbounded();
        let display = CollectorDisplay::new(tx, || true);
        display.set_visible(false, false, true);
        pipe.publish_overlays(&display);
        rx.try_iter().for_each(drop);
        display.begin_read();
        for (i, (label, source, notify)) in [
            ("甲", "a", true), ("甲", "b", false), ("甲", "b", false), ("乙", "", true),
        ].into_iter().enumerate() {
            let mut frame = DecodedRpcOutput::default();
            frame.identity_rows.push(yysls_proto::msgpack_dec::IdentityRow {
                id_hash: "x".into(), name: label.into(), name_source: source.into(),
                identity_evidence: Value::Null,
            });
            pipe.consume_decoded(frame, "2026-01-01T00:00:00Z", i as u64 + 1).unwrap();
            pipe.publish_overlays(&display);
            assert_eq!(display.queued.load(Ordering::Acquire), notify);
            display.begin_read();
            if notify {
                let CollectorUiEvent::SubjectsUpdated(names) = rx.try_recv().unwrap() else { panic!() };
                assert_eq!(names, vec![("x".to_owned(), label.to_owned())]);
            }
            assert!(rx.is_empty());
        }
        assert_eq!(pipe.identity_sources["x"], "b");
    }

    #[test]
    fn hidden_fight_keeps_counters_and_settlement_without_publishing_frames() {
        let mut pipe = pipeline();
        let (tx, rx) = crossbeam_channel::unbounded();
        let display = CollectorDisplay::new(tx, || true);
        display.set_visible(false, false, false);
        state(&mut pipe, false, true, 1);
        assert!(pipe.consume_statistic(&counters(42, 200.0), "2026-01-01T00:00:03Z", 3).unwrap());
        pipe.publish_overlays(&display);
        assert!(rx.is_empty());
        assert!(!display.queued.load(Ordering::Acquire));
        state(&mut pipe, false, false, 5);
        pipe.publish_overlays(&display);
        display.begin_read();
        assert!(matches!(rx.try_recv(), Ok(CollectorUiEvent::Settled(_))));
        assert!(rx.is_empty());
        display.set_visible(true, false, false);
        pipe.publish_overlays(&display);
        display.begin_read();
        let CollectorUiEvent::MainView(Some(view)) = rx.try_recv().unwrap() else { panic!() };
        assert_eq!(view.total_damage, 200.0);
        assert_eq!(view.duration_seconds, Some(4.0));
        // A reset can change the retained flag, a following idle row cannot.
        assert!(!pipe.consume_statistic(&counters(0, 0.0), "2026-01-01T00:00:06Z", 6).unwrap());
        pipe.publish_overlays(&display);
        display.begin_read();
        assert!(matches!(rx.try_recv(), Ok(CollectorUiEvent::MainView(Some(v))) if v.retained));
        assert!(!pipe.consume_statistic(&counters(0, 0.0), "2026-01-01T00:00:07Z", 7).unwrap());
        for _ in 0..500 {
            pipe.publish_overlays(&display);
        }
        assert!(rx.is_empty());
        assert!(!display.queued.load(Ordering::Acquire));
        display.set_visible(false, false, true);
        pipe.publish_overlays(&display);
        assert!(matches!(rx.try_recv(), Ok(CollectorUiEvent::BuffSnapshot(_))));
        assert!(matches!(rx.try_recv(), Ok(CollectorUiEvent::SubjectsUpdated(_))));
        assert!(rx.is_empty());
    }

    #[test]
    fn confirmed_clock_and_counters_survive_a_reset_and_end_without_another_statistic() {
        let mut pipe = pipeline();
        let temp = std::env::temp_dir().join(format!("yysls-clock-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        let ledger = SessionLedger::open(&temp, pipe.event_source()).unwrap();
        let dir = ledger.capture_dir.clone();
        pipe.ledger = Some(ledger);
        state(&mut pipe, true, true, 0);
        assert!(pipe.active_clock.is_none() && pipe.rdps.current.is_none());
        state(&mut pipe, false, true, 1);
        assert!(!pipe.consume_statistic(&counters(0, 0.0), "2026-01-01T00:00:02Z", 2).unwrap());
        assert!(pipe.active_clock.as_ref().unwrap().npc_no.is_none());
        assert!(pipe.consume_statistic(&counters(42, 200.0), "2026-01-01T00:00:03Z", 3).unwrap());
        assert_eq!(pipe.rdps.current.as_ref().unwrap().npc_no, Some(42));
        assert!(!pipe.consume_statistic(&counters(42, 100.0), "2026-01-01T00:00:04Z", 4).unwrap());
        state(&mut pipe, false, false, 5);
        let view = pipe.current_main_view(false).unwrap();
        assert_eq!(view.duration_seconds, Some(4.0));
        assert_eq!(view.total_damage, 200.0);
        assert!(!view.active);
        assert!(!pipe.consume_statistic(&counters(0, 0.0), "2026-01-01T00:00:06Z", 6).unwrap());
        assert_eq!(pipe.current_main_view(false).unwrap().total_damage, 200.0);
        let ledger = pipe.ledger.as_mut().unwrap();
        ledger.write_completion(&json!({"drainComplete": true,"failed":false})).unwrap();
        let index = fs::read_to_string(dir.join("battles/index.jsonl")).unwrap();
        assert_eq!(index.lines().count(), 1);
        let entry: Value = serde_json::from_str(&index).unwrap();
        let fight = dir.join("battles").join(entry["id"].as_str().unwrap());
        let read = |path: PathBuf| serde_json::from_slice::<Value>(&fs::read(path).unwrap()).unwrap();
        let battle = read(fight.join("battle.json"));
        assert_eq!(battle["status"], "ended");
        assert_eq!(battle["clock"]["endObservedAt"], "2026-01-01T00:00:05Z");
        assert_eq!(battle["statistics"]["observedAt"], "2026-01-01T00:00:03Z");
        assert_eq!(fs::read_to_string(fight.join("statistics.jsonl")).unwrap().lines().count(), 1);
        assert_eq!(fs::read_to_string(dir.join("statistics.jsonl")).unwrap().lines().count(), 4);
        assert_eq!(read(dir.join("latest.json"))["npcNo"], 42);
        let history = crate::replay::load_saved_view(&pipe.bundle, &fight.join("latest.json")).unwrap().unwrap();
        assert_eq!(history.duration_seconds, Some(4.0));
        assert_eq!(history.total_dps, Some(50.0));
        drop(pipe);
        fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn decoded_monitor_extends_boss_weakness_and_gap_invalidates_both_bars() {
        let mut pipe = pipeline();
        let mut first = DecodedRpcOutput::default();
        first.encounter_events.push(json!({
            "kind":"boss-battle-state", "spaceHash":"space", "initial":false,
            "previousActive":false, "stateChanged":true, "active":true,
            "identityContext": {
                "spaceHash":"space", "dungeonSid":1, "dungeonGameId":1, "preset":10012,
                "npcs":[{"actorHash":"npc","entityClass":"Npc","dungeonSerialId":1}]
            }
        }));
        for (attr, value) in [("HP_MAX", 1000), ("HP", 750)] {
            first.attribute_events.push(json!({
                "status":"decoded-observation","targetClass":"Npc",
                "targetActorHash":"npc","attribute":attr,"value":value
            }));
        }
        first.encounter_events.push(json!({
            "kind":"target-qi-state","targetActorHash":"npc","currentQi":100,"weak":false
        }));
        pipe.consume_decoded(first, "2026-01-01T00:00:00Z", 1).unwrap();
        let mut weak = DecodedRpcOutput::default();
        weak.encounter_events.push(json!({
            "kind":"target-qi-state","targetActorHash":"npc","currentQi":0,
            "weak":true,"initial":false
        }));
        pipe.consume_decoded(weak, "2026-01-01T00:00:01Z", 2).unwrap();
        let mut patch = DecodedRpcOutput::default();
        patch.monitor_events.push(json!({
            "kind":"field_patch","targetClass":"Npc","targetActorHash":"npc","bag":"ac_buffs",
            "buffNo":200173,"buffInstanceHash":"mark","charge_level":5,"changes":{"charge_level":5}
        }));
        pipe.consume_decoded(patch, "2026-01-01T00:00:02Z", 3).unwrap();
        let cfg = &pipe.bundle;
        let snap = pipe.boss_hp_feed.poll(
            false, None, None, &cfg.scoped_catalog, &cfg.encounter_display_names,
            &cfg.schema_profiles, parse_rfc3339_ms("2026-01-01T00:00:03Z").unwrap(),
        );
        assert_eq!(snap.hp, Some(750.0));
        let qi = snap.qi.unwrap();
        assert!(qi.weak);
        assert_eq!(qi.extra_ms, Some(1000));
        assert_eq!(qi.remaining_tenths, Some(90));
        pipe.handle_transport_gap();
        let cleared = pipe.poll_boss_hp(false);
        assert!(!cleared.active && cleared.hp.is_none() && cleared.qi.is_none());
    }
}
