use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Result};
use crossbeam_channel::Sender;
use serde_json::{json, Value};

use yysls_capture::block_stream::BlockStream;
use yysls_capture::candidates::{build_candidates, CandidateSelector, ConnectionCandidate};
use yysls_capture::kcp_stream::{
    parse_segments, unwrap_datagram, KcpEndpoint, KcpEnvelope, KcpStream,
};
use yysls_capture::npcap::{
    extract_npcap_installer_url, npcap_dll_path, parse_tcp_tsv_row, verify_authenticode_trust,
    NpcapLibrary, ParsedTransportPacket, NPCAP_OFFICIAL_PAGE,
};
use yysls_capture::ordered_cipher::{
    CipherPacket, DecryptedChunkMeta, OrderedCipher, OrderedCipherOptions, OrderedEvent,
};
use yysls_capture::rc4::Rc4State;
use yysls_config::crypto::sha256_hex;
use yysls_config::AppConfigBundle;
use yysls_domain::attribution_stream::{
    AttributionEstimateSnapshot, CumulativeCounterActor, CumulativeCounterSnapshot,
    SimpleRdpsStream,
};
use yysls_domain::boss_hp::{BossHpFeed, BossHpSnapshot};
use yysls_domain::buff_monitor::{
    build_monitor_definitions, read_monitor_selection, BuffMonitorFeed, BuffMonitorSnapshot,
    MonitorSelectionItem,
};
use yysls_domain::combat_model::{
    CombatModel, EncounterClock, OverlayEncounterView, SchoolDisplayTracker,
};
use yysls_domain::personal_buffs::PersonalBuffEngine;
use yysls_domain::recorded::RecordedDamageTracker;
use yysls_memory::auto_adapt::{auto_adapt_from_reader, AutoAdaptOutcome};
use yysls_memory::game_data::read_game_data_profile;
use yysls_memory::local_cache::{
    resolve_client_profile_three_layer, ClientResolveResult, RemoteProfileResolver,
};
use yysls_memory::lua53::StateReader;
use yysls_memory::pe64::parse_pe_section_layout;
use yysls_memory::win_process::{discover_game, DiscoveryStatus, ReadOnlyProcessMemory};
use yysls_proto::attribute_stream::AttrProvenance;
use yysls_proto::decoder::LiveProtoDecoder;
use yysls_proto::msgpack_dec::{
    damage_events_from_area_sync, decode_statistic, hp_text_evidence_from_area_sync,
    names_from_match_wrapper, DecodedStatistic, BATCH_SYNC_METHOD, MATCH_ROSTER_METHOD,
    SINGLE_SYNC_METHOD,
};
use yysls_storage::http_win::WinHttpClient;
use yysls_storage::{now_iso, CaptureLocationConfig, IdentityCache, ServiceStatus, SessionLedger};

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
    BuffSnapshot(BuffMonitorSnapshot),
    BossHpSnapshot(BossHpSnapshot),
    SubjectsUpdated(Vec<(String, String)>),
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct RuntimeEnvCheck {
    pub npcap_present: bool,
    pub npcap_path: Option<PathBuf>,
    pub device_count: usize,
    pub needs_elevation: bool,
    pub detail: String,
}

pub fn check_capture_environment() -> RuntimeEnvCheck {
    let npcap_path = npcap_dll_path();
    let Some(_) = npcap_path else {
        return RuntimeEnvCheck {
            npcap_present: false,
            npcap_path: None,
            device_count: 0,
            needs_elevation: false,
            detail: "未检测到 Npcap 采集驱动（wpcap.dll / Packet.dll）。点击「检查采集环境 / 安装驱动」下载安装一次即可。".to_string(),
        };
    };
    match NpcapLibrary::load() {
        Ok(lib) => match lib.list_devices() {
            Ok(devs) if !devs.is_empty() => RuntimeEnvCheck {
                npcap_present: true,
                npcap_path,
                device_count: devs.len(),
                needs_elevation: false,
                detail: format!(
                    "采集环境已就绪（检测到 {} 个可用网卡，无需 Python/Wireshark/Node）。",
                    devs.len()
                ),
            },
            Ok(_) => RuntimeEnvCheck {
                npcap_present: true,
                npcap_path,
                device_count: 0,
                needs_elevation: true,
                detail: "已检测到 Npcap，但未列出可用网卡；请尝试以管理员权限重新启动。".to_string(),
            },
            Err(e) => RuntimeEnvCheck {
                npcap_present: true,
                npcap_path,
                device_count: 0,
                needs_elevation: true,
                detail: format!("枚举抓包网卡失败：{e}。请确认已以管理员权限运行。"),
            },
        },
        Err(e) => RuntimeEnvCheck {
            npcap_present: false,
            npcap_path,
            device_count: 0,
            needs_elevation: false,
            detail: format!("加载 Npcap 驱动失败：{e}"),
        },
    }
}

pub fn download_and_verify_npcap_installer(data_root: &Path) -> Result<PathBuf> {
    let http = WinHttpClient::new("YyslsLogs-Rust/0.6.0", 30_000);
    let page = http.request("GET", NPCAP_OFFICIAL_PAGE, &[], None, 2 * 1024 * 1024, None)?;
    if page.status < 200 || page.status >= 300 {
        bail!("访问 Npcap 官网失败 (HTTP {})", page.status);
    }
    let html = String::from_utf8_lossy(&page.body);
    let url = extract_npcap_installer_url(&html)?;
    let exe_resp = http.request("GET", &url, &[], None, 16 * 1024 * 1024, None)?;
    if exe_resp.status < 200 || exe_resp.status >= 300 {
        bail!("下载 Npcap 安装器失败 (HTTP {})", exe_resp.status);
    }
    let dir = data_root.join("installers");
    fs::create_dir_all(&dir)?;
    let filename = url.rsplit('/').next().unwrap_or("npcap-installer.exe");
    let dest = dir.join(filename);
    fs::write(&dest, &exe_resp.body)?;
    verify_authenticode_trust(&dest)?;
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
    pub ledger: Option<SessionLedger>,
    pub record_ordinal: u64,
    pub damage_seq: u64,
    pub stats_seq: u64,
    pub last_estimate: Option<AttributionEstimateSnapshot>,
    pub last_npc_no: Option<i64>,
    pub active_clock: Option<EncounterClock>,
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
            None,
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
        let defs = build_monitor_definitions(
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
            ledger,
            record_ordinal: 0,
            damage_seq: 0,
            stats_seq: 0,
            last_estimate: None,
            last_npc_no: None,
            active_clock: None,
        })
    }

    pub fn handle_transport_gap(&mut self) {
        let reset = self.decoder.transport_gap();
        self.rdps.mark_gap();
        for ev in &reset.monitor_events {
            self.buff_feed
                .consume(ev, Some(&self.session_id), now_ms());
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
        let mut changed = false;

        // 1. Identities
        for row in &out.identity_rows {
            if !row.id_hash.is_empty() && !row.name.trim().is_empty() {
                self.identities
                    .insert(row.id_hash.clone(), row.name.clone());
                changed = true;
            }
        }
        for w in &out.identity_wrappers {
            if w.method_index == MATCH_ROSTER_METHOD {
                if let Ok(rows) = names_from_match_wrapper(&w.data, w.method_index) {
                    for r in rows {
                        if !r.id_hash.is_empty() && !r.name.trim().is_empty() {
                            self.identities.insert(r.id_hash, r.name);
                            changed = true;
                        }
                    }
                }
            }
        }

        // 2. Encounter events
        for ev in &out.encounter_events {
            let mut ev_full = ev.clone();
            if let Some(o) = ev_full.as_object_mut() {
                o.insert("observedAt".into(), json!(observed_at));
                o.insert("transportRecordOrdinal".into(), json!(ord));
                o.insert(
                    "source".into(),
                    json!({ "mode": self.mode, "sessionId": self.session_id }),
                );
            }
            let kind = ev_full.get("kind").and_then(Value::as_str).unwrap_or("");
            if kind == "boss-battle-state" {
                let active = ev_full
                    .get("active")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let sh = ev_full
                    .get("spaceHash")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if active {
                    self.active_clock = Some(EncounterClock {
                        session_id: self.session_id.clone(),
                        space_hash: sh,
                        start_observed_at: observed_at.to_string(),
                        end_observed_at: None,
                        npc_no: self.last_npc_no,
                        identity_context: ev_full.get("identityContext").cloned(),
                    });
                } else if let Some(ref mut clk) = self.active_clock {
                    if clk.space_hash == sh && clk.end_observed_at.is_none() {
                        clk.end_observed_at = Some(observed_at.to_string());
                    }
                }
            }
            self.rdps.observe_encounter(&ev_full);
            self.boss_hp_feed
                .consume_encounter(&ev_full, Some(&self.session_id));
            if let Some(ref mut ledger) = self.ledger {
                let _ = ledger.encounter_writer.write_value(&ev_full);
                if kind == "dungeon-completed" {
                    let _ = ledger.outcome_writer.write_value(&ev_full);
                }
            }
            changed = true;
        }

        // 3. Attribute events
        for ev in &out.attribute_events {
            let mut ev_full = ev.clone();
            if let Some(o) = ev_full.as_object_mut() {
                o.entry("observedAt").or_insert_with(|| json!(observed_at));
                o.entry("transportRecordOrdinal")
                    .or_insert_with(|| json!(ord));
            }
            self.rdps.observe_attribute(&ev_full);
            self.boss_hp_feed
                .consume_attribute(&ev_full, Some(&self.session_id));
            if let Some(ref mut ledger) = self.ledger {
                let _ = ledger.attribute_writer.write_value(&ev_full);
            }
        }

        // 4. Buff & monitor events
        let obs_ms = yysls_domain::attribution_stream::parse_rfc3339_ms(observed_at)
            .unwrap_or_else(now_ms);
        let active_bundle = if self.is_current_v49 {
            self.bundle.rdps_v49.clone()
        } else {
            self.bundle.rdps_legacy.clone()
        };
        for ev in &out.buff_events {
            let mut ev_full = ev.clone();
            if let Some(o) = ev_full.as_object_mut() {
                o.entry("observedAt").or_insert_with(|| json!(observed_at));
                o.entry("transportRecordOrdinal")
                    .or_insert_with(|| json!(ord));
            }
            self.recorded.observe_buff(&ev_full);
            self.rdps
                .observe_buff(&ev_full, &active_bundle, &self.personal_engine);
            self.buff_feed
                .consume(&ev_full, Some(&self.session_id), obs_ms);
            if let Some(ref mut ledger) = self.ledger {
                let _ = ledger.buff_writer.write_value(&ev_full);
            }
        }
        for ev in &out.monitor_events {
            self.buff_feed
                .consume(ev, Some(&self.session_id), obs_ms);
            if let Some(ref mut ledger) = self.ledger {
                let _ = ledger.monitor_writer.write_value(ev);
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
                self.rdps.observe_damage(
                    &hit.source_actor_hash,
                    tgt,
                    hit.amount,
                    sk,
                    cp,
                    flags,
                    observed_at,
                    Some(ord),
                    &sw.path,
                    hit.sync_sub_index,
                    self.damage_seq,
                    &active_bundle,
                    &self.bundle.baseline,
                    &self.personal_engine,
                );
                if let Some(ref mut ledger) = self.ledger {
                    let _ = ledger.damage_writer.write_value(&json!({
                        "observedAt": observed_at,
                        "transportRecordOrdinal": ord,
                        "sequence": self.damage_seq,
                        "transportPath": sw.path,
                        "syncSubIndex": hit.sync_sub_index,
                        "sourceActorHash": hit.source_actor_hash,
                        "targetActorHash": tgt,
                        "rawSkillId": sk,
                        "rawCalcpointId": cp,
                        "amount": hit.amount,
                        "hurt": hit.hurt,
                        "damageFlags": flags,
                        "source": { "mode": self.mode, "sessionId": self.session_id },
                    }));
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
                    o.insert("observedAt".into(), json!(observed_at));
                    o.insert("transportRecordOrdinal".into(), json!(ord));
                }
                if let Some(ref mut ledger) = self.ledger {
                    let _ = ledger.tips_writer.write_value(&tip);
                }
            }
        }

        // 6. Statistics payloads (cumulative stat_type=1 & detailed settlement stat_type=2)
        let valid_presets = self.bundle.schema_profiles.valid_presets();
        for payload in &out.statistics_payloads {
            match decode_statistic(payload) {
                Ok(DecodedStatistic::Cumulative(stat)) => {
                    self.stats_seq += 1;
                    self.last_npc_no = Some(stat.npc_no);
                    if let Some(ref mut clk) = self.active_clock {
                        clk.npc_no = Some(stat.npc_no);
                    }
                    let actors: Vec<CumulativeCounterActor> = stat
                        .actors
                        .iter()
                        .map(|a| CumulativeCounterActor {
                            id_hash: a.id_hash.clone(),
                            damage: a.damage,
                            heal: a.heal,
                            absorb_dmg: a.absorb_dmg,
                        })
                        .collect();
                    let snap = CumulativeCounterSnapshot {
                        observed_at: observed_at.to_string(),
                        transport_record_ordinal: Some(ord),
                        npc_no: stat.npc_no,
                        time_cost_seconds: stat.time_cost_seconds,
                        actors: actors.clone(),
                    };
                    self.rdps
                        .observe_statistic(&snap, &self.bundle.scoped_catalog, &valid_presets);
                    let est = self.rdps.snapshot(
                        &active_bundle,
                        &self.bundle.baseline,
                        &self.personal_engine,
                    );
                    let applied = self.recorded.apply(
                        &self.rdps,
                        est,
                        &active_bundle,
                        &self.bundle.baseline,
                        &self.personal_engine,
                    );
                    self.last_estimate = Some(applied.clone());

                    self.model.ingest_statistic(
                        &self.session_id,
                        &self.mode,
                        observed_at,
                        stat.npc_no,
                        stat.time_cost_seconds,
                        &actors,
                        &self.identities,
                        self.active_clock.as_ref(),
                        self.game_data_sha.as_deref(),
                    );
                    if let Some(ref cur) = self.model.current {
                        self.schools.ensure_encounter(&cur.id);
                    }

                    if let Some(ref mut ledger) = self.ledger {
                        let snap_val = json!({
                            "schemaVersion": 1,
                            "observedAt": observed_at,
                            "publishedAt": now_iso(),
                            "transportRecordOrdinal": ord,
                            "sequence": self.stats_seq,
                            "npcNo": stat.npc_no,
                            "timeCostSeconds": stat.time_cost_seconds,
                            "source": {
                                "mode": self.mode,
                                "sessionId": self.session_id,
                                "gameData": { "manifestSha256": self.game_data_sha },
                            },
                            "health": { "status": "healthy", "session": "valid", "gap": false, "stale": false },
                            "encounterClock": self.active_clock,
                            "actors": stat.actors.iter().map(|a| json!({
                                "idHash": a.id_hash,
                                "damage": a.damage,
                                "heal": a.heal,
                                "absorbDmg": a.absorb_dmg,
                            })).collect::<Vec<_>>(),
                        });
                        let _ = ledger.write_latest(&snap_val);
                        let id_arr: Vec<Value> = self
                            .identities
                            .iter()
                            .map(|(k, v)| json!({ "idHash": k, "name": v }))
                            .collect();
                        let _ = ledger.write_identities(&json!({ "names": id_arr }));
                        let est_val = serde_json::to_value(&applied).ok();
                        let _ = ledger
                            .battle_archive
                            .update(&snap_val, est_val.as_ref(), &id_arr);
                    }
                    changed = true;
                }
                Ok(DecodedStatistic::DetailedSettlement(mut det)) => {
                    if let Some(o) = det.as_object_mut() {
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
                    self.recorded.observe_settlement(det.clone());
                    if let Some(ref mut ledger) = self.ledger {
                        let _ = ledger.settlement_writer.write_value(&det);
                    }
                    changed = true;
                }
                Err(_) => {}
            }
        }

        Ok(changed)
    }

    pub fn current_main_view(&mut self, is_live_healthy: bool) -> Option<OverlayEncounterView> {
        let active_bundle = if self.is_current_v49 {
            self.bundle.rdps_v49.clone()
        } else {
            self.bundle.rdps_legacy.clone()
        };
        self.model.build_overlay_view(
            now_ms(),
            is_live_healthy,
            &self.identities,
            &self.schools,
            self.last_estimate.as_ref(),
            &active_bundle,
            &self.bundle.scoped_catalog,
            &self.bundle.encounter_display_names,
            &self.bundle.schema_profiles,
        )
    }

    pub fn poll_buffs(&mut self, disconnected: bool) -> BuffMonitorSnapshot {
        self.buff_feed.poll(disconnected, now_ms())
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

/// Passive single-connection live capture service thread (runs directly in-process!).
pub fn run_live_capture_service(
    stop: Arc<AtomicBool>,
    tx: Sender<CollectorUiEvent>,
    bundle: Arc<AppConfigBundle>,
    resources_root: PathBuf,
    data_root: PathBuf,
    selection: Arc<std::sync::Mutex<Vec<MonitorSelectionItem>>>,
) {
    let send_status = |status: &str, message: &str, detail: &str, active: bool| {
        let _ = tx.send(CollectorUiEvent::Status {
            status: status.to_string(),
            message: message.to_string(),
            detail: detail.to_string(),
            capture_active: active,
        });
        let svc = ServiceStatus {
            pid: std::process::id(),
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
            updated_at: now_iso(),
            version: Some(yysls_config::APP_VERSION.to_string()),
            message: Some(message.to_string()),
        };
        let _ = svc.write(&data_root);
    };

    let env = check_capture_environment();
    if !env.npcap_present || env.device_count == 0 {
        send_status(
            "waiting-driver",
            if !env.npcap_present {
                "首次使用：需要安装采集驱动"
            } else {
                "采集需要管理员权限"
            },
            &env.detail,
            false,
        );
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(500));
        }
        return;
    }

    let Ok(npcap) = NpcapLibrary::load() else {
        send_status("error", "无法加载 Npcap 驱动", "请重新安装 Npcap。", false);
        return;
    };

    let mut id_cache = IdentityCache::load(&data_root.join("identity-cache.json"));
    let mut remote_resolver =
        RemoteProfileResolver::new(&data_root, bundle.decoder_channel.clone());

    while !stop.load(Ordering::Relaxed) {
        send_status(
            "waiting-game",
            "等待燕云十六声运行",
            "检测到游戏进程与服务器连接后将自动开始被动采集。",
            false,
        );

        let game = match discover_game(None, None, None) {
            DiscoveryStatus::Running(g) => g,
            DiscoveryStatus::AccessError(e) => {
                send_status("waiting-elevation", "采集需要管理员权限", &e, false);
                std::thread::sleep(Duration::from_secs(2));
                continue;
            }
            DiscoveryStatus::WaitingGame => {
                for _ in 0..10 {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
                continue;
            }
        };

        let gd_profile = read_game_data_profile(&game.module_path);
        let gd_sha = gd_profile.manifest_sha256.clone();
        let Ok(exe_bytes) = fs::read(&game.module_path) else {
            std::thread::sleep(Duration::from_secs(2));
            continue;
        };
        let image_sha256 = sha256_hex(&exe_bytes);
        let pe_layout = parse_pe_section_layout(&exe_bytes).ok();
        drop(exe_bytes);

        let Ok(mem) = ReadOnlyProcessMemory::open(game.pid) else {
            send_status(
                "waiting-elevation",
                "采集需要管理员权限",
                "无法以只读方式读取游戏进程内存，请以管理员权限启动。",
                false,
            );
            std::thread::sleep(Duration::from_secs(2));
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

        let profile = match resolved {
            ClientResolveResult::Resolved { profile, .. } => profile,
            ClientResolveResult::WaitingCharacter { .. } => {
                send_status(
                    "waiting-character",
                    "已找到新版客户端，等待进入角色",
                    "请先登录并进入游戏角色，采集器将自动完成本机内存适配。",
                    false,
                );
                std::thread::sleep(Duration::from_secs(2));
                continue;
            }
            ClientResolveResult::NotReady { reason } => {
                send_status("waiting-adapt", "等待客户端初始化就绪", &reason, false);
                std::thread::sleep(Duration::from_secs(2));
                continue;
            }
            ClientResolveResult::Failed { reason } => {
                send_status("waiting-adapt", "等待客户端版本适配", &reason, false);
                std::thread::sleep(Duration::from_secs(3));
                continue;
            }
        };

        let mut sr = StateReader::new(&mem, game.image_base, &profile);
        let recovery = match sr.recover(true) {
            Ok(r) => r,
            Err(_) => {
                send_status(
                    "waiting-session",
                    "已找到游戏，等待进入角色会话",
                    "进入角色或副本后将自动开始被动采集。",
                    false,
                );
                std::thread::sleep(Duration::from_secs(2));
                continue;
            }
        };
        let Some(rc4_obj) = recovery.rc4_object else {
            std::thread::sleep(Duration::from_secs(1));
            continue;
        };
        let Ok(rc4_state) = Rc4State::from_native_object(&rc4_obj, recovery.expected_vtable) else {
            std::thread::sleep(Duration::from_secs(1));
            continue;
        };

        let proto = recovery.transport_protocol.as_deref().unwrap_or("TCP");
        let kcp_ep = recovery.remote_endpoint.as_ref().map(|e| KcpEndpoint {
            address: e.address.clone(),
            port: e.port,
        });
        let Ok(candidates) = build_candidates(&game, proto, kcp_ep.as_ref()) else {
            std::thread::sleep(Duration::from_secs(2));
            continue;
        };
        let mut selector = CandidateSelector::new();
        let ctx_key = format!("{}:{}", game.pid, proto);
        let Some(selected) = selector.next(&candidates, &ctx_key, None) else {
            send_status(
                "waiting-connection",
                "已找到游戏，等待连接服务器",
                "进入游戏大厅或副本后将自动开始采集。",
                false,
            );
            std::thread::sleep(Duration::from_secs(2));
            continue;
        };
        let cand = selected.candidate;
        let Ok(bpf) = cand.capture_filter() else {
            std::thread::sleep(Duration::from_secs(2));
            continue;
        };

        let session_id = chrono::DateTime::<chrono::Utc>::from(SystemTime::now())
            .format("%Y-%m-%dT%H-%M-%S-000Z")
            .to_string();
        let capture_root = resolve_capture_root(&data_root);
        let session_dir = capture_root.join(&session_id);
        let source = json!({
            "mode": "live",
            "sessionId": session_id,
            "gameData": { "manifestSha256": gd_sha },
        });
        let ledger = SessionLedger::open(&session_dir, source).ok();
        let sel_snapshot = selection.lock().unwrap().clone();
        let Ok(mut pipe) = LivePipelineState::new(
            Arc::clone(&bundle),
            &resources_root,
            session_id.clone(),
            "live".to_string(),
            Some(&image_sha256),
            gd_sha.clone(),
            &sel_snapshot,
            ledger,
        ) else {
            std::thread::sleep(Duration::from_secs(2));
            continue;
        };
        for (k, v) in &id_cache.names {
            pipe.identities.insert(k.clone(), v.name.clone());
        }

        // Write YyslsCommander-compatible service.json
        let cap_dir = session_dir.join("capture");
        let svc = ServiceStatus {
            pid: std::process::id(),
            status: "capturing".to_string(),
            capture_active: true,
            session_id: Some(session_id.clone()),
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
            updated_at: now_iso(),
            version: Some(yysls_config::APP_VERSION.to_string()),
            message: Some("实时采集中".to_string()),
        };
        let _ = svc.write(&data_root);
        let _ = tx.send(CollectorUiEvent::Status {
            status: "capturing".to_string(),
            message: "实时采集中".to_string(),
            detail: format!("被动单连接采集 ({})", cand.key()),
            capture_active: true,
        });

        let Ok(mut cap_sess) = npcap.open_live_filtered(cand.interface(), &bpf) else {
            std::thread::sleep(Duration::from_secs(2));
            continue;
        };

        let mut cipher: Option<OrderedCipher> = None;
        let mut kcp_stream: Option<KcpStream> = None;
        let mut kcp_seq_cursor = 0u64;
        let mut blocks = BlockStream::new();
        let mut last_tick = std::time::Instant::now();

        while !stop.load(Ordering::Relaxed) {
            match cap_sess.next_packet() {
                Ok(Some(captured)) => match captured.payload {
                    ParsedTransportPacket::Tcp(tcp) => {
                        if tcp.data.is_empty() {
                            continue;
                        }
                        if cipher.is_none() {
                            cipher = OrderedCipher::new(
                                rc4_state.clone(),
                                tcp.seq as u64,
                                OrderedCipherOptions::default(),
                            )
                            .ok();
                        }
                        if let Some(ref mut oc) = cipher {
                            if let Ok(evts) = oc.push(
                                CipherPacket {
                                    seq: tcp.seq as u64,
                                    data: tcp.data,
                                    frame: tcp.frame,
                                    observed_at: tcp.observed_at,
                                },
                                now_ms() as u64,
                            ) {
                                for ev in evts {
                                    match ev {
                                        OrderedEvent::Bytes(bytes, meta) => {
                                            if let Ok((emitted, _)) = blocks.push(&bytes, meta) {
                                                for blk in emitted {
                                                    let _ = pipe.process_rpc_body(
                                                        &blk.body,
                                                        &blk.observed_at,
                                                    );
                                                }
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
                    }
                    ParsedTransportPacket::Udp(udp) => {
                        let (env, kcp_target) = match &cand {
                            ConnectionCandidate::Kcp {
                                envelope, remote, ..
                            } => (*envelope, Some(remote)),
                            _ => (KcpEnvelope::Direct, None),
                        };
                        if let Ok(unwrapped) = unwrap_datagram(&udp.data, kcp_target, Some(env)) {
                            if let Ok(segs) = parse_segments(unwrapped.body) {
                                for seg in segs {
                                    if kcp_stream.is_none() {
                                        kcp_stream = Some(KcpStream::new(
                                            seg.conversation,
                                            seg.sequence,
                                            3000,
                                        ));
                                    }
                                    if let Some(ref mut ks) = kcp_stream {
                                        if let Ok(chunks) = ks.push(
                                            &seg,
                                            udp.frame,
                                            udp.observed_at.clone(),
                                            now_ms() as u64,
                                        ) {
                                            for ch in chunks {
                                                let plain = rc4_state.clone().crypt(&ch.data);
                                                let meta = DecryptedChunkMeta {
                                                    seq: kcp_seq_cursor,
                                                    end_seq: kcp_seq_cursor + plain.len() as u64,
                                                    observed_at: ch.observed_at.clone(),
                                                    frame: ch.frame,
                                                };
                                                kcp_seq_cursor = meta.end_seq;
                                                if let Ok((emitted, _)) = blocks.push(&plain, meta)
                                                {
                                                    for blk in emitted {
                                                        let _ = pipe.process_rpc_body(
                                                            &blk.body,
                                                            &blk.observed_at,
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                },
                Ok(None) => {}
                Err(_) => break,
            }

            if last_tick.elapsed() >= Duration::from_millis(120) {
                last_tick = std::time::Instant::now();
                let view = pipe.current_main_view(true);
                let _ = tx.send(CollectorUiEvent::MainView(view));
                let _ = tx.send(CollectorUiEvent::BuffSnapshot(pipe.poll_buffs(false)));
                let _ = tx.send(CollectorUiEvent::BossHpSnapshot(pipe.poll_boss_hp(false)));
                if !pipe.identities.is_empty() {
                    let mut subs: Vec<(String, String)> = pipe
                        .identities
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect();
                    subs.sort_by(|a, b| a.1.cmp(&b.1));
                    let _ = tx.send(CollectorUiEvent::SubjectsUpdated(subs));
                }
            }
        }

        for (k, v) in &pipe.identities {
            id_cache.record(k, v, Some("live"));
        }
        let _ = id_cache.save(&data_root.join("identity-cache.json"));
        if let Some(ref mut ledger) = pipe.ledger {
            let _ = ledger.write_completion(&json!({
                "drainComplete": true,
                "failed": false,
                "completedAt": now_iso(),
            }));
        }
        if stop.load(Ordering::Relaxed) {
            break;
        }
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
            for ev in oc.push(
                CipherPacket {
                    seq: row.seq as u64,
                    data: row.data,
                    frame: frame_no,
                    observed_at: row.observed_at.clone(),
                },
                frame_no * 10,
            )? {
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
    Ok(pipe)
}
