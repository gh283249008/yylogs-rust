//! Dual-version (`legacy` & `rdps-20261225` v49) streaming rDPS attribution engine,
//! encounter difficulty labeler, and settlement conservation auditor matching:
//! - `modules/domain/combat-attribution.cjs` & `modules/rdps-20261225/combat-attribution.cjs`
//! - `modules/domain/encounter-difficulty.cjs`
//! - `tools/p1-settlement-details.cjs::SettlementAuditBuffer`

use serde::{Deserialize, Serialize};
use serde_json::{json, Value as JsonValue};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ops::Bound::{Included, Unbounded};
use std::sync::Arc;
use yysls_config::encounters::ScopedCatalog;
use yysls_config::rdps_policy::{ActiveBaselineProfile, RdpsRuleBundle};

use crate::effects::link_stacks_v49;
use crate::encounter_meta::resolve_scoped_identity;
use crate::gap_reconstruct::{
    at_or_before, gap_windows, reconstruct_gap_jump, SimpleHitRef, StatHistoryTick,
    SharedActorTable, StatJumpSnapshot,
};
use crate::hit_credit::{
    hit_credit_in_school, simple_hit_credit, CreditEntry, HitCreditInput, HitCreditResult,
};
use crate::kungfu::{resolve_encounter_school, EncounterSchool};
use crate::personal_buffs::{ActiveBuffEffect, ActorAttributes, PersonalBuffEngine};

pub fn parse_rfc3339_ms(s: &str) -> Option<f64> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| dt.timestamp_millis() as f64)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DifficultyBadge {
    pub mode: String, // "normal" | "challenge"
    pub basis: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub buff_no: Option<i64>,
}

pub fn normal_difficulty() -> DifficultyBadge {
    DifficultyBadge {
        mode: "normal".into(),
        basis: "user-default-without-blood-sacrifice".into(),
        buff_no: None,
    }
}

pub fn strip_difficulty_suffix(name: &str) -> &str {
    for suf in ["（普通模式）", "（挑战模式）", "（普通竞速）"] {
        if let Some(prefix) = name.strip_suffix(suf) {
            return prefix;
        }
    }
    name
}

pub fn difficulty_name(name: Option<&str>, diff: &DifficultyBadge) -> String {
    let base = strip_difficulty_suffix(name.unwrap_or("未命名首领"));
    if diff.mode == "challenge" {
        format!("{base}（挑战模式）")
    } else {
        format!("{base}（普通模式）")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuffIntervalRecord {
    pub key: String,
    pub buff_no: i64,
    pub level: Option<i64>,
    pub buff_instance_hash: Option<String>,
    pub source_actor_hash: Option<String>,
    pub target_actor_hash: String,
    #[serde(rename = "charge_level", alias = "chargeLevel")]
    pub charge_level: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    // Absent in old schemas, explicitly null for an observed but unknown
    // resource change, or a measured true/false value.
    pub resource_change_success: Option<Option<bool>>,
    pub ambiguous_stack_owner: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chain_providers: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack_parts: Option<Vec<(String, f64)>>,
    pub start_ms: f64,
    pub end_ms: f64,
}

#[derive(Debug, Clone)]
pub struct AdmittedHit {
    pub id: String,
    pub transport_record_ordinal: Option<u64>,
    pub timestamp_ms: f64,
    pub source_actor_hash: String,
    pub target_actor_hash: String,
    pub amount: f64,
    pub raw_skill_id: Option<i64>,
    pub raw_calcpoint_id: Option<i64>,
    pub hit_input: HitCreditInput,
    pub context_issues: Vec<String>,
    pub result: HitCreditResult,
    pub school_key: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct CumulativeCounterActor {
    pub id_hash: String,
    pub damage: f64,
    pub heal: f64,
    pub absorb_dmg: f64,
}

#[derive(Debug, Clone)]
pub struct CumulativeCounterSnapshot {
    pub observed_at: String,
    pub transport_record_ordinal: Option<u64>,
    pub npc_no: i64,
    pub time_cost_seconds: f64,
    pub actors: Vec<CumulativeCounterActor>,
}

#[derive(Debug, Clone)]
pub struct ActivePull {
    pub(crate) token: Arc<()>,
    pub start_observed_at: String,
    pub start_ms: f64,
    pub end_ms: Option<f64>,
    pub space_hash: String,
    pub schema_preset: Option<u32>,
    pub hits: Vec<Arc<AdmittedHit>>,
    pub npc_no: Option<i64>,
    pub counters: Option<CumulativeCounterSnapshot>,
    pub stat_history: Vec<StatHistoryTick>,
    pub transport_gaps: usize,
    pub history_incomplete: bool,
    pub overflow: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActorAttributionRow {
    pub id: String,
    pub damage: f64,
    pub observed_damage: f64,
    pub external_gain: f64,
    pub external_given: f64,
    pub reconstructed_damage: f64,
    pub reconstructed_gain: f64,
    pub reconstructed_given: f64,
    pub unreconstructed_damage: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MechanicAttributionRow {
    pub id: String,
    pub name: String,
    pub damage: f64,
    pub external_given: f64,
    pub reconstructed_given: f64,
    pub partial: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferRow {
    pub provider_id: String,
    pub beneficiary_id: String,
    pub rule_id: String,
    pub name: String,
    pub credited_damage: f64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reconstructed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimate_basis: Option<String>,
}

// Preserve the exact legacy key ordering and accumulation order. The scratch
// buffer is reused even when thousands of credits hit the same transfer.
fn add_transfer(
    transfers: &mut BTreeMap<String, TransferRow>,
    key: &mut String,
    x: &CreditEntry,
    reconstructed: bool,
) {
    key.clear();
    if reconstructed {
        key.push_str("reconstructed:");
    }
    key.push_str(&x.provider_id);
    key.push(':');
    key.push_str(&x.beneficiary_id);
    key.push(':');
    key.push_str(&x.rule_id);
    if let Some(row) = transfers.get_mut(key.as_str()) {
        row.credited_damage += x.credited_damage;
        return;
    }
    transfers.insert(key.clone(), TransferRow {
        provider_id: x.provider_id.clone(),
        beneficiary_id: x.beneficiary_id.clone(),
        rule_id: x.rule_id.clone(),
        name: x.name.clone(),
        credited_damage: x.credited_damage,
        estimate_basis: None,
        reconstructed,
    });
}

type SchoolInput = (Option<i64>, Option<i64>, Option<i64>);

// Most saved fights are ordered on both clocks. When that is not true,
// preserve the per-hit ordinal/time fallback instead of sorting the input.
struct ActorHits<'a> {
    hits: Vec<SimpleHitRef>,
    targets: Vec<&'a str>,
    ordered_time: bool,
    ordered_records: bool,
}

impl<'a> ActorHits<'a> {
    fn with_capacity(count: usize) -> Self {
        Self {
            hits: Vec::with_capacity(count), targets: Vec::with_capacity(count),
            ordered_time: true, ordered_records: true,
        }
    }

    fn push(&mut self, hit: SimpleHitRef, target: &'a str) {
        self.ordered_records &= hit.transport_record_ordinal.is_some();
        if let Some(last) = self.hits.last() {
            self.ordered_time &= last.timestamp_ms <= hit.timestamp_ms;
            self.ordered_records &= last.transport_record_ordinal <= hit.transport_record_ordinal;
        }
        self.hits.push(hit);
        self.targets.push(target);
    }

    fn unique_target(&self, from: f64, to: f64, record: Option<u64>) -> Option<&'a str> {
        let start = if self.ordered_time {
            self.hits.partition_point(|h| h.timestamp_ms <= from)
        } else {
            0
        };
        let before = |h: &SimpleHitRef| {
            at_or_before(h.timestamp_ms, h.transport_record_ordinal, to, record)
        };
        let mut target: Option<&'a str> = None;
        for i in start..self.hits.len() {
            let hit = &self.hits[i];
            if !before(hit) {
                if record.map_or(self.ordered_time, |_| self.ordered_records) { break; }
                continue;
            }
            if hit.timestamp_ms > from {
                if target.is_some_and(|other| other != self.targets[i]) { return None; }
                target = Some(self.targets[i]);
            }
        }
        target
    }
}

// Keep the most recent concrete evidence and any conflicts per actor.
// Unknown resolutions are only memoized during the current scan.
#[derive(Default)]
struct SchoolChoices {
    resolved: HashMap<SchoolInput, Option<EncounterSchool>>,
    by_actor: HashMap<usize, (i64, SchoolInput)>,
    conflicts: HashSet<usize>,
}

impl SchoolChoices {
    fn observe(
        &mut self, actor: usize, key: SchoolInput, resolve: impl FnOnce() -> Option<EncounterSchool>,
    ) {
        if self.conflicts.contains(&actor) { return; }
        let Some(school) = self.resolved.entry(key).or_insert_with(resolve) else { return };
        // Keep the last concrete skill evidence for an unambiguous school.
        // A later matching hit must not erase an earlier conflict.
        let old = self.by_actor.insert(actor, (school.liupai_id, key));
        if old.is_some_and(|(id, _)| id != school.liupai_id) {
            self.conflicts.insert(actor);
        }
    }

    fn finish(
        self, actors: &[ActorAttributionRow], issues: &mut BTreeMap<String, usize>,
    ) -> HashMap<String, EncounterSchool> {
        let mut schools = HashMap::new();
        for (actor, (_, key)) in self.by_actor {
            let id = &actors[actor].id;
            if self.conflicts.contains(&actor) {
                issues.insert(format!("conflicting_encounter_school:{id}"), 1);
            } else if let Some(school) = &self.resolved[&key] {
                schools.insert(id.clone(), school.clone());
            }
        }
        schools
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GapSecondRow {
    pub source_actor_hash: String,
    pub target_actor_hash: Option<String>,
    pub target_basis: String,
    pub from_ms: Option<f64>,
    pub to_ms: f64,
    pub missing: f64,
    pub gain: f64,
    pub buff_changed_in_interval: bool,
    #[serde(skip)]
    pub source_allocation: Option<JsonValue>,
    pub recorded_damage: bool,
    pub issues: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttributionEstimateSnapshot {
    pub schema_version: u32,
    pub status: String,
    pub mode: String,
    pub session_id: String,
    pub game_data_manifest_sha: Option<Option<String>>,
    pub model: String,
    pub policy_sha256: String,
    pub baseline_config_sha256: String,
    pub difficulty: DifficultyBadge,
    pub npc_no: Option<i64>,
    pub encounter_anchor: Option<String>,
    pub space_hash: Option<String>,
    pub through_observed_at: Option<String>,
    pub actors: Vec<ActorAttributionRow>,
    pub mechanics: Vec<MechanicAttributionRow>,
    pub transfers: Vec<TransferRow>,
    pub encounter_schools: HashMap<String, EncounterSchool>,
    #[serde(skip)]
    pub settlement_membership: Option<JsonValue>,
    #[serde(skip)]
    pub recorded_damage: Option<JsonValue>,
    pub gap_seconds: Vec<GapSecondRow>,
    pub hits: usize,
    #[serde(default)]
    pub hits_with_skipped_rules: usize,
    #[serde(default)]
    pub personal_baseline_known_hits: usize,
    #[serde(default)]
    pub observed_personal_baseline_hits: usize,
    pub deferred_hits: usize,
    pub reconstructed_gap_seconds: usize,
    pub reconstructed_gain: f64,
    pub total_given: f64,
    pub total_taken: f64,
    pub reasons: Vec<String>,
}

impl AttributionEstimateSnapshot {
    /// Preserve native 0.6 readers while exposing the 0.5.12 report contract.
    /// The version marker must distinguish missing legacy metadata from an unknown HD.
    pub fn to_record(
        &self,
        bundle: &RdpsRuleBundle,
        baseline: &ActiveBaselineProfile,
        published_at: &str,
        transport_gaps: Option<usize>,
    ) -> serde_json::Result<JsonValue> {
        let mut record = serde_json::to_value(self)?;
        let mut source = json!({ "mode": self.mode, "sessionId": self.session_id });
        if let Some(version) = &self.game_data_manifest_sha {
            source["gameData"] = json!({ "manifestSha256": version });
        }
        record["source"] = source;
        record["publishedAt"] = json!(published_at);
        record["resource"] = json!(bundle.policy.resource);
        record["exactAttribution"] = json!(false);
        let mut profile = serde_json::to_value(&baseline.profile)?;
        profile["id"] = json!(baseline.id);
        profile["configSha256"] = json!(baseline.config_sha256);
        record["attributionBasis"] = json!({
            "mode": "simplified-estimate", "label": format!("{}·已采命中+缺口估算", bundle.policy.label),
            "profile": profile, "allocationPolicy": bundle.policy.allocation_policy,
        });
        let raw = self.actors.iter().map(|a| a.damage).sum::<f64>();
        let allocated = self.actors.iter().map(|a| a.damage + a.external_given - a.external_gain).sum::<f64>()
            + self.mechanics.iter().map(|m| m.external_given).sum::<f64>();
        record["conservation"] = json!({
            "unit": "damage", "totalGiven": self.total_given, "totalTaken": self.total_taken,
            "givenTakenError": self.total_given - self.total_taken,
            "rdpsDamageError": if self.recorded_damage.is_some() {
                self.total_given - self.total_taken
            } else {
                allocated - raw
            },
        });
        let timing = "statistic-jump-buff-snapshot-estimate";
        let mut gaps = serde_json::to_value(&self.gap_seconds)?;
        for (row, gap) in gaps.as_array_mut().into_iter().flatten().zip(&self.gap_seconds) {
            if let Some(source) = gap.source_allocation.as_ref().and_then(JsonValue::as_object) {
                row["previousGain"] = json!(gap.gain);
                row["gain"] = JsonValue::Null;
                if let Some(fields) = row.as_object_mut() {
                    fields.extend(source.clone());
                }
            }
            row["timingBasis"] = json!(timing);
            row["intervalStartMs"] = json!(gap.from_ms);
            row["buffSnapshotAtMs"] = json!(gap.to_ms);
            row["estimated"] = json!(true);
        }
        record["limitations"] = json!([
            "rDPS 是根据已观测命中与服务器累计值估算的结果。",
            "缺口按统计跳变时的状态估算，不增加真实命中次数或原始伤害。",
            "缺少目标、来源或适用条件时，相关增益可能无法归因。"
        ]);
        record["coverage"] = json!({
            "encounterSchools": self.encounter_schools, "hits": self.hits,
            "transportGaps": transport_gaps, "deferredHits": self.deferred_hits,
            "reconstructedGapSeconds": self.reconstructed_gap_seconds,
            "kind": "observed-hits-plus-gap-reconstruction",
            "hitsWithSkippedRules": self.hits_with_skipped_rules,
            "personalBaselineKnownHits": self.personal_baseline_known_hits,
            "personalBaselineUnknownHits": self.hits.saturating_sub(self.personal_baseline_known_hits),
            "observedPersonalBaselineHits": self.observed_personal_baseline_hits,
            "personalBuffBaseline": bundle.policy.personal_buff_baseline,
            "timingBasis": timing,
            "reconciliation": "cumulative-residual; late notifications retract most recent unmatched intervals",
            "reconstructedGain": self.reconstructed_gain, "gapSeconds": gaps,
            "fullAttribution": false,
        });
        if let Some(proof) = &self.settlement_membership {
            record["coverage"]["settlementMembership"] = proof.clone();
        }
        if let Some(proof) = &self.recorded_damage {
            if let Some(notes) = record["limitations"].as_array_mut() {
                notes.push(json!("步乱等延迟伤害按保存的原击、结算与统计缺口估算。缺少独立技能明细的分摊单独标记。"));
            }
            record["coverage"]["recordedDamage"] = proof.clone();
        }
        Ok(record)
    }
}

// A cumulative update may arrive well after the end notification. Only a
// saved replay can bind it to both the selected battle and its event stream.
fn same_saved_encounter(
    session: &str,
    pull: &ActivePull,
    snap: &CumulativeCounterSnapshot,
    clock: &JsonValue,
) -> bool {
    let Some(end) = pull.end_ms else { return false };
    !session.is_empty()
        && !pull.space_hash.is_empty()
        && pull.transport_gaps == 0
        && !pull.history_incomplete
        && !pull.overflow
        && pull.npc_no == Some(snap.npc_no)
        && snap.transport_record_ordinal.is_some()
        && clock.pointer("/source/sessionId").and_then(JsonValue::as_str) == Some(session)
        && clock["npcNo"].as_i64() == Some(snap.npc_no)
        && clock["spaceHash"].as_str() == Some(pull.space_hash.as_str())
        && clock["startObservedAt"].as_str() == Some(pull.start_observed_at.as_str())
        && clock["endObservedAt"].as_str().and_then(parse_rfc3339_ms) == Some(end)
}

// A first write after a tick may separate the table. Further writes before
// the next tick have exclusive ownership. Existing IDs reuse their backing
// strings both here and when the table itself needs to be copied.
fn actor_entry<'a, T: Clone + Default>(
    table: &'a mut SharedActorTable<T>,
    actor: &str,
) -> &'a mut T {
    let rows = Arc::make_mut(table);
    if !rows.contains_key(actor) {
        rows.insert(Arc::from(actor), T::default());
    }
    rows.get_mut(actor).unwrap()
}

#[path = "live_prefix.rs"]
mod live_prefix;
use live_prefix::{Boundary, Direct, Prefix};

pub struct SimpleRdpsStream {
    pub mode: String,
    pub session_id: String,
    pub game_data_manifest_sha: Option<Option<String>>,
    pub is_current_v49: bool,
    huanming_regular: i64,
    challenge_buff_ids: HashSet<i64>,
    buff_revisions: SharedActorTable<u64>,
    // Buff order affects both floating-point accumulation and the order of
    // unresolved rules in the report. Reopening a file must reproduce both.
    // Each update publishes a new immutable effect. Hits and statistic jumps
    // retain the previous values even when the same instance is refreshed.
    buffs: BTreeMap<String, Arc<ActiveBuffEffect>>,
    buff_prefixes: [String; 2],
    next_buff_expiry_ms: f64,
    pub buff_history: Vec<BuffIntervalRecord>,
    open_buff_history: HashMap<String, usize>,
    attrs: SharedActorTable<Arc<ActorAttributes>>,
    empty_attrs: Arc<ActorAttributes>,
    weak: SharedActorTable<Option<bool>>,
    npcs: HashSet<String>,
    pub current: Option<ActivePull>,
    prefix: Option<Box<Prefix>>,
    pending: Vec<Arc<AdmittedHit>>,
    last_time: f64,
    seen: HashSet<String>,
    seen_order: VecDeque<String>,
    resynced: Option<HashSet<String>>,
    uncertain_targets: HashSet<String>,
    just_removed: Option<(f64, Option<u64>, Arc<ActiveBuffEffect>)>,
    space_hash: Option<String>,
    identity_context: Option<JsonValue>,
    pub schema_preset: Option<u32>,
    pub error: Option<String>,
}

impl SimpleRdpsStream {
    pub fn new(
        mode: String,
        session_id: String,
        game_data_manifest_sha: Option<Option<String>>,
        bundle: &RdpsRuleBundle,
    ) -> Self {
        let huanming_regular = bundle
            .policy
            .attribution_decisions
            .as_ref()
            .map(|d| d.external.huanming.regular)
            .unwrap_or(10202203);
        let challenge_buff_ids: HashSet<i64> = bundle
            .policy
            .rules
            .iter()
            .filter(|(_, r)| r.family == "xueji")
            .filter_map(|(id, _)| id.parse::<i64>().ok())
            .collect();
        Self {
            mode,
            session_id,
            game_data_manifest_sha,
            is_current_v49: bundle.is_current_v49,
            huanming_regular,
            challenge_buff_ids,
            buff_revisions: Arc::default(),
            buffs: BTreeMap::new(),
            buff_prefixes: Default::default(),
            next_buff_expiry_ms: f64::INFINITY,
            buff_history: Vec::new(),
            open_buff_history: HashMap::new(),
            attrs: Arc::default(),
            empty_attrs: Arc::default(),
            weak: Arc::default(),
            npcs: HashSet::new(),
            current: None,
            prefix: None,
            pending: Vec::new(),
            last_time: 0.0,
            seen: HashSet::new(),
            seen_order: VecDeque::new(),
            resynced: None,
            uncertain_targets: HashSet::new(),
            just_removed: None,
            space_hash: None,
            identity_context: None,
            schema_preset: None,
            error: None,
        }
    }

    pub fn clear_current(&mut self) {
        self.current = None;
        self.prefix = None;
    }

    pub fn mark_gap(&mut self) {
        self.prefix = None;
        self.just_removed = None;
        let open_keys: Vec<String> = self.open_buff_history.keys().cloned().collect();
        for k in open_keys {
            self.close_history_interval(&k, self.last_time);
        }
        self.clear_active_buffs();
        self.weak = Arc::default();
        self.pending.clear();
        for a in Arc::make_mut(&mut self.attrs).values_mut() {
            Arc::make_mut(a).attribute_resistance_with_effects.clear();
        }
        self.clear_npc_identity();
        self.resynced = Some(HashSet::new());
        if let Some(ref mut cur) = self.current {
            if cur.end_ms.is_none() {
                cur.transport_gaps += 1;
            }
        }
    }

    fn clear_npc_identity(&mut self) {
        self.identity_context = None;
        for a in Arc::make_mut(&mut self.attrs).values_mut() {
            let a = Arc::make_mut(a);
            a.npc_template_no = None;
            a.is_boss = None;
            a.boss_identity_basis = None;
            a.absent_personal_buffs.clear();
            a.absent_own_personal_buffs.clear();
            a.hp_percent = None;
            a.final_effective_bash_probability = None;
            a.final_effective_crit_probability = None;
            a.self_shield_value = None;
            a.total_shield_value = None;
            a.combat_resources.clear();
            a.flying = None;
            a.controlled = None;
            a.be_hit = None;
            a.current_hp = None;
            a.max_hp = None;
        }
    }

    fn invalidate_boss_identity(&mut self, actor: Option<&str>) {
        if let Some(ref mut ctx) = self.identity_context {
            if let Some(npcs) = ctx.get_mut("npcs").and_then(|v| v.as_array_mut()) {
                match actor {
                    Some(act) => npcs.retain(|n| n.get("actorHash").and_then(|v| v.as_str()) != Some(act)),
                    None => npcs.clear(),
                }
            }
        }
        for (id, a) in Arc::make_mut(&mut self.attrs).iter_mut() {
            if actor.is_none() || actor == Some(id.as_ref()) {
                let a = Arc::make_mut(a);
                a.is_boss = None;
                a.boss_identity_basis = None;
            }
        }
    }

    fn open_history_interval(
        &mut self, key: &str, buff: &ActiveBuffEffect, start_ms: f64,
        resource_change_success: Option<Option<bool>>,
    ) {
        *actor_entry(&mut self.buff_revisions, &buff.target_actor_hash) += 1;
        let idx = self.buff_history.len();
        self.buff_history.push(BuffIntervalRecord {
            key: key.to_string(),
            buff_no: buff.buff_no,
            level: buff.level,
            buff_instance_hash: buff.buff_instance_hash.clone(),
            source_actor_hash: buff.source_actor_hash.clone(),
            target_actor_hash: buff.target_actor_hash.clone(),
            charge_level: buff.charge_level,
            resource_change_success,
            ambiguous_stack_owner: buff.ambiguous_stack_owner,
            chain_providers: buff.chain_providers.clone(),
            stack_parts: buff.stack_parts.clone(),
            start_ms,
            end_ms: buff.expires_ms,
        });
        self.open_buff_history.insert(key.to_string(), idx);
        if self.buff_history.len() > 200_000 {
            let trim = self.buff_history.len() - 100_000;
            self.buff_history.drain(0..trim);
            self.open_buff_history.retain(|_, v| {
                if *v >= trim {
                    *v -= trim;
                    true
                } else {
                    false
                }
            });
            if let Some(ref mut cur) = self.current {
                cur.history_incomplete = true;
            }
        }
    }

    fn close_history_interval(&mut self, key: &str, end_ms: f64) {
        if let Some(idx) = self.open_buff_history.remove(key) {
            if let Some(iv) = self.buff_history.get_mut(idx) {
                *actor_entry(&mut self.buff_revisions, &iv.target_actor_hash) += 1;
                iv.end_ms = iv.end_ms.min(end_ms);
            }
        }
    }

    fn clear_active_buffs(&mut self) {
        self.buffs.clear();
        self.next_buff_expiry_ms = f64::INFINITY;
    }

    fn store_active_buff(&mut self, key: String, effect: ActiveBuffEffect) {
        // Replacing or removing the previous minimum can leave an earlier
        // deadline. It only causes one early sweep, never a missed expiry.
        self.next_buff_expiry_ms = self.next_buff_expiry_ms.min(effect.expires_ms);
        self.buffs.insert(key, Arc::new(effect));
    }

    fn expire_buffs(&mut self, t: f64, personal_engine: &PersonalBuffEngine) {
        if t < self.next_buff_expiry_ms {
            return;
        }
        let mut expired = Vec::new();
        let mut next = f64::INFINITY;
        for (key, effect) in &self.buffs {
            if effect.expires_ms <= t {
                expired.push(key.clone());
            } else {
                next = next.min(effect.expires_ms);
            }
        }
        self.next_buff_expiry_ms = next;
        // Keep the same global key order and absence bookkeeping, including
        // effects on actors that are not involved in the triggering hit.
        for key in expired {
            if let Some(b) = self.buffs.remove(&key) {
                self.note_personal_absence(
                    personal_engine, b.buff_no, &b.target_actor_hash, b.source_actor_hash.as_deref(), t,
                );
            }
        }
    }

    fn pair_effects<'a>(
        &'a mut self,
        source: &'a str,
        target: &'a str,
    ) -> impl Iterator<Item = &'a Arc<ActiveBuffEffect>> + 'a {
        // Keys are "{actor}:{instance}". Sort the complete prefixes, not
        // the actor labels. For example, "a0:" sorts before "a:".
        for (prefix, actor) in self.buff_prefixes.iter_mut().zip([source, target]) {
            prefix.clear();
            prefix.push_str(actor);
            prefix.push(':');
        }
        if self.buff_prefixes[0] > self.buff_prefixes[1] {
            self.buff_prefixes.swap(0, 1);
        }
        let [first, second] = &self.buff_prefixes;
        // Equal or nested prefixes describe a single range. Exact target
        // checks below also exclude unrelated actors inside that range.
        let count = if second.starts_with(first.as_str()) { 1 } else { 2 };
        let buffs = &self.buffs;
        self.buff_prefixes[..count].iter().flat_map(move |prefix| {
            buffs.range::<str, _>((Included(prefix.as_str()), Unbounded))
                .take_while(move |(key, _)| key.starts_with(prefix.as_str()))
                .filter_map(move |(_, b)| {
                    (b.target_actor_hash == source || b.target_actor_hash == target).then_some(b)
                })
        })
    }

    fn note_personal_absence(
        &mut self,
        personal_engine: &PersonalBuffEngine,
        buff_no: i64,
        target: &str,
        source: Option<&str>,
        t: f64,
    ) {
        if personal_engine.has_own_absence_rule(buff_no) && source == Some(target) {
            let active = self.pair_effects(target, target).any(|b| {
                b.buff_no == buff_no
                    && b.source_actor_hash.as_deref() == Some(target)
                    && b.expires_ms > t
            });
            if !active && !self.attrs.get(target)
                .is_some_and(|a| a.absent_own_personal_buffs.contains(&buff_no))
            {
                let a = actor_entry(&mut self.attrs, target);
                Arc::make_mut(a).absent_own_personal_buffs.push(buff_no);
            }
        }
        if !personal_engine.has_absence_rule(buff_no) {
            return;
        }
        let still_active = self
            .pair_effects(target, target)
            .any(|b| b.buff_no == buff_no && b.expires_ms > t);
        if !still_active && !self.attrs.get(target)
            .is_some_and(|a| a.absent_personal_buffs.contains(&buff_no))
        {
            let a = actor_entry(&mut self.attrs, target);
            Arc::make_mut(a).absent_personal_buffs.push(buff_no);
        }
    }

    pub fn observe_attribute(&mut self, e: &JsonValue) {
        let status = e.get("status").and_then(|v| v.as_str()).unwrap_or("");
        let target = e.get("targetActorHash").and_then(|v| v.as_str());
        if status == "invalidated" {
            self.invalidate_boss_identity(target);
            for (actor, a) in Arc::make_mut(&mut self.attrs).iter_mut() {
                if target.is_none() || target == Some(actor.as_ref()) {
                    let a = Arc::make_mut(a);
                    a.is_boss = None;
                    a.boss_identity_basis = None;
                    a.attribute_resistance_with_effects.clear();
                    a.current_hp = None;
                    a.max_hp = None;
                    a.hp_percent = None;
                    a.final_effective_bash_probability = None;
                    a.final_effective_crit_probability = None;
                    a.self_shield_value = None;
                    a.total_shield_value = None;
                    a.combat_resources.clear();
                    a.flying = None;
                    a.controlled = None;
                    a.be_hit = None;
                    a.absent_own_personal_buffs.clear();
                    a.absent_personal_buffs.clear();
                }
            }
            return;
        }
        let Some(target_hash) = target else {
            return;
        };
        let a = Arc::make_mut(actor_entry(&mut self.attrs, target_hash));
        if let Some(sg) = e.get("saltGeneration").and_then(|v| v.as_u64()) {
            if a.attribute_salt_generation != Some(sg) {
                a.attribute_resistance_with_effects.clear();
                a.current_hp = None;
                a.max_hp = None;
                a.hp_percent = None;
                a.final_effective_bash_probability = None;
                a.final_effective_crit_probability = None;
                a.self_shield_value = None;
                a.total_shield_value = None;
                a.combat_resources.clear();
                a.flying = None;
                a.controlled = None;
                a.be_hit = None;
                a.absent_own_personal_buffs.clear();
                a.attribute_salt_generation = Some(sg);
            }
        }
        let attr = e.get("attribute").and_then(|v| v.as_str()).unwrap_or("");
        let decoded_val = if status == "decoded-observation" {
            e.get("value").and_then(|v| v.as_f64()).filter(|v| v.is_finite())
        } else {
            None
        };
        let initial = e.get("initial").and_then(|v| v.as_bool()).unwrap_or(false);

        match attr {
            "TOTAL_HP_SHIELD" => a.total_shield_value = decoded_val.filter(|&v| v >= 0.0),
            "CONTROLLED" => {
                a.controlled = decoded_val.and_then(|v| {
                    if v == 1.0 {
                        Some(true)
                    } else if v == 0.0 {
                        Some(false)
                    } else {
                        None
                    }
                });
            }
            "COMBAT_RESOURCE_53" => {
                if let Some(v) = decoded_val.filter(|&v| v >= 0.0) {
                    a.combat_resources.insert(53, v);
                } else {
                    a.combat_resources.remove(&53);
                }
            }
            "SELF_HP_SHIELD" => a.self_shield_value = decoded_val.filter(|&v| v >= 0.0),
            "FINAL_EFFECTIVE_CRI_PROB" => {
                a.final_effective_crit_probability =
                    decoded_val.filter(|&v| (0.0..=1.0).contains(&v));
            }
            "FINAL_EFFECTIVE_BASH_PROB" => {
                a.final_effective_bash_probability =
                    decoded_val.filter(|&v| (0.0..=1.0).contains(&v));
            }
            "HP" | "HP_MAX" => {
                if attr == "HP" {
                    a.current_hp = decoded_val.filter(|&v| v >= 0.0);
                } else {
                    a.max_hp = decoded_val.filter(|&v| v >= 0.0);
                }
                match (a.current_hp, a.max_hp) {
                    (Some(hp), Some(hp_max)) if hp_max > 0.0 && hp <= hp_max => {
                        a.hp_percent = Some(hp / hp_max * 100.0);
                    }
                    _ => a.hp_percent = None,
                }
            }
            "PRO_DEF_A" | "PRO_DEF_B" | "PRO_DEF_C" | "PRO_DEF_D" | "PRO_DEF_E" => {
                let ch = &attr[8..9];
                if let Some(v) = decoded_val {
                    a.attribute_resistance_with_effects
                        .insert(ch.to_string(), v);
                } else {
                    a.attribute_resistance_with_effects.remove(ch);
                }
            }
            "W_ATK_PEN_RDC" if initial => {
                if let Some(v) = decoded_val {
                    a.base_resistance = Some(v);
                }
            }
            "W_DEF" if initial => {
                if let Some(v) = decoded_val {
                    a.base_defense = Some(v);
                }
            }
            _ => {}
        }
    }

    pub fn observe_buff(
        &mut self,
        e: &JsonValue,
        bundle: &RdpsRuleBundle,
        personal_engine: &PersonalBuffEngine,
    ) {
        let Some(t) = e
            .get("observedAt")
            .and_then(|v| v.as_str())
            .and_then(parse_rfc3339_ms)
        else {
            return;
        };
        if t > self.last_time {
            self.last_time = t;
        }
        let kind = e.get("kind").and_then(|v| v.as_str()).unwrap_or("");
        let target = e.get("targetActorHash").and_then(|v| v.as_str());
        let initial = e.get("initial").and_then(|v| v.as_bool()).unwrap_or(false);
        let is_clear = kind.contains("clear") || kind.contains("aoi") || kind.contains("leave");

        if is_clear {
            self.invalidate_boss_identity(target);
            for (actor, a) in Arc::make_mut(&mut self.attrs).iter_mut() {
                if target.is_none() || target == Some(actor.as_ref()) {
                    let a = Arc::make_mut(a);
                    a.self_shield_value = None;
                    a.total_shield_value = None;
                    a.combat_resources.clear();
                    a.flying = None;
                    a.controlled = None;
                    a.be_hit = None;
                    a.absent_own_personal_buffs.clear();
                    a.final_effective_crit_probability = None;
                    a.final_effective_bash_probability = None;
                }
            }
        }

        if self.is_current_v49 && (is_clear || kind == "unknown_operation") {
            self.just_removed = None;
            if let Some(tgt) = target {
                self.uncertain_targets.insert(tgt.to_string());
                if let Some(ref mut rs) = self.resynced {
                    rs.remove(tgt);
                }
            } else {
                self.resynced = Some(HashSet::new());
                self.uncertain_targets.clear();
            }
        }

        if self.is_current_v49 && kind == "unknown_operation" {
            if let (Some(tgt), Some(inst)) = (
                target,
                e.get("buffInstanceHash").and_then(|v| v.as_str()),
            ) {
                let key = format!("{tgt}:{inst}");
                self.close_history_interval(&key, t);
                self.buffs.remove(&key);
            }
            return;
        }

        if let Some(tgt) = target {
            if initial || kind == "snapshot" {
                self.uncertain_targets.remove(tgt);
                if let Some(ref mut rs) = self.resynced {
                    rs.insert(tgt.to_string());
                }
            }
        }

        let Some(inst_hash) = e.get("buffInstanceHash").and_then(|v| v.as_str()) else {
            if is_clear {
                let remove_keys: Vec<String> = self
                    .buffs
                    .iter()
                    .filter(|(_, b)| target.is_none() || Some(b.target_actor_hash.as_str()) == target)
                    .map(|(k, _)| k.clone())
                    .collect();
                for k in remove_keys {
                    self.close_history_interval(&k, t);
                    self.buffs.remove(&k);
                }
                if let Some(tgt) = target {
                    if self.attrs.get(tgt).is_some_and(|a| !a.absent_personal_buffs.is_empty()) {
                        Arc::make_mut(actor_entry(&mut self.attrs, tgt)).absent_personal_buffs.clear();
                    }
                }
            }
            return;
        };

        let Some(tgt) = target else {
            return;
        };
        let key = format!("{tgt}:{inst_hash}");
        if kind == "remove_candidate" || is_clear {
            let prev = self.buffs.remove(&key);
            if self.is_current_v49 && kind == "remove_candidate" {
                if let Some(ref pb) = prev {
                    if pb.buff_no == self.huanming_regular {
                        self.just_removed = Some((
                            t,
                            e.get("transportRecordOrdinal").and_then(|v| v.as_u64()),
                            pb.clone(),
                        ));
                    }
                }
            }
            self.close_history_interval(&key, t);
            if kind == "remove_candidate" {
                let bno = prev
                    .as_ref()
                    .map(|p| p.buff_no)
                    .or_else(|| e.get("buffNo").and_then(|v| v.as_i64()))
                    .unwrap_or(-1);
                let src = prev
                    .as_ref()
                    .and_then(|p| p.source_actor_hash.clone())
                    .or_else(|| {
                        e.get("sourceActorHash")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string())
                    });
                self.note_personal_absence(personal_engine, bno, tgt, src.as_deref(), t);
            } else if self.attrs.get(tgt).is_some_and(|a| !a.absent_personal_buffs.is_empty()) {
                Arc::make_mut(actor_entry(&mut self.attrs, tgt)).absent_personal_buffs.clear();
            }
            return;
        }

        let Some(buff_no) = e.get("buffNo").and_then(|v| v.as_i64()) else {
            return;
        };
        let bno_str = buff_no.to_string();
        let tracked = bundle.policy.rules.contains_key(&bno_str)
            || personal_engine.has_personal_rule(buff_no)
            || personal_engine.has_context_rule(buff_no)
            || bundle
                .registry
                .rules
                .get(&bno_str)
                .and_then(|r| r.selected_for_attribution)
                == Some(true);
        if !tracked {
            return;
        }

        let found = self.buffs.get(&key).cloned();
        let prior = if self.is_current_v49 {
            found.filter(|b| b.expires_ms > t)
        } else {
            found
        };

        if self.is_current_v49
            && prior.is_none()
            && (kind == "field_patch"
                || (kind == "update"
                    && e.get("changes").is_some_and(|c| c.get("start_ts").is_none())))
        {
            return;
        }

        let duration_secs = e.get("durationSeconds").and_then(|v| v.as_f64());
        let permanent = duration_secs == Some(-1.0)
            && (personal_engine.has_personal_rule(buff_no)
                || personal_engine.has_context_rule(buff_no));
        if !permanent && !duration_secs.is_some_and(|d| d.is_finite() && d > 0.0) {
            return;
        }

        let raw_start = e.get("rawStartTimestamp").and_then(|v| v.as_f64());
        let duration = e.get("duration").and_then(|v| v.as_f64());
        let same_clock = self.is_current_v49
            && prior.as_ref().is_some_and(|p| {
                p.buff_no == buff_no && raw_start.is_some() && raw_start == p.raw_start_timestamp
            });
        let refresh = prior.as_ref().is_none_or(|p| {
            p.buff_no != buff_no
                || p.raw_start_timestamp != raw_start
                || p.duration != duration
                || (self.is_current_v49 && p.duration_seconds != duration_secs)
        });
        let expires_ms = if permanent {
            f64::MAX
        } else if !refresh {
            prior.as_ref().unwrap().expires_ms
        } else if same_clock && prior.as_ref().and_then(|p| p.duration_seconds).is_some_and(|d| d > 0.0) {
            let prev = prior.as_ref().unwrap();
            prev.expires_ms + (duration_secs.unwrap() - prev.duration_seconds.unwrap()) * 1000.0
        } else {
            t + duration_secs.unwrap() * 1000.0
        };

        let source_changed = e
            .get("sourceChanged")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let charge_level = e.get("charge_level").and_then(|v| v.as_i64());
        let multi_stack = bundle
            .policy
            .rules
            .get(&bno_str)
            .and_then(|r| r.max_stacks)
            .unwrap_or(1)
            > 1
            || personal_engine.has_source_bound_stacks(buff_no);
        let ambiguous = prior.as_ref().is_some_and(|p| p.ambiguous_stack_owner)
            || (source_changed && multi_stack && charge_level.is_some_and(|c| c > 1));

        let mut next = ActiveBuffEffect {
            buff_no,
            level: e.get("level").and_then(|v| v.as_i64()),
            charge_level,
            buff_instance_hash: Some(inst_hash.to_string()),
            source_actor_hash: e
                .get("sourceActorHash")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            target_actor_hash: tgt.to_string(),
            resource_change_success: e.get("resourceChangeSuccess").and_then(|v| v.as_bool()),
            ambiguous_stack_owner: ambiguous,
            expires_ms,
            raw_start_timestamp: raw_start,
            duration,
            duration_seconds: duration_secs,
            initial,
            kind: kind.to_string(),
            transport_record_ordinal: e.get("transportRecordOrdinal").and_then(|v| v.as_u64()),
            chain_providers: None,
            stack_parts: None,
        };

        if self.is_current_v49 {
            let rule = bundle.policy.rules.get(&bno_str);
            let open_map = &mut self.open_buff_history;
            let bh = &mut self.buff_history;
            let revs = &mut self.buff_revisions;
            let mut close_fn = |k: &str, end_t: f64| {
                if let Some(idx) = open_map.remove(k) {
                    if let Some(iv) = bh.get_mut(idx) {
                        *actor_entry(revs, &iv.target_actor_hash) += 1;
                        iv.end_ms = iv.end_ms.min(end_t);
                    }
                }
            };
            link_stacks_v49(
                &mut self.buffs,
                &mut self.just_removed,
                self.huanming_regular,
                &mut next,
                prior.as_ref(),
                rule,
                t,
                &mut close_fn,
            );
        }

        let resource_success = e.get("resourceChangeSuccess").map(JsonValue::as_bool);
        let provenance_changed = self.open_buff_history.get(&key)
            .and_then(|i| self.buff_history.get(*i))
            .is_some_and(|iv| iv.resource_change_success != resource_success);
        let changed = refresh || provenance_changed
            || (self.is_current_v49
                && next.chain_providers.is_some()
                && (prior.as_ref().and_then(|p| p.chain_providers.as_ref())
                    != next.chain_providers.as_ref()
                    || prior.as_ref().and_then(|p| p.stack_parts.as_ref())
                        != next.stack_parts.as_ref()))
            || prior.as_ref().is_none_or(|p| {
                p.buff_no != next.buff_no
                    || p.level != next.level
                    || p.source_actor_hash != next.source_actor_hash
                    || p.charge_level != next.charge_level
                    || p.ambiguous_stack_owner != next.ambiguous_stack_owner
                    || p.resource_change_success != next.resource_change_success
            });

        if changed {
            self.close_history_interval(&key, t);
        }

        if personal_engine.has_own_absence_rule(buff_no)
            && (next.source_actor_hash.as_deref() == Some(tgt) || next.source_actor_hash.is_none())
        {
            if self.attrs.get(tgt).is_some_and(|a| a.absent_own_personal_buffs.contains(&buff_no)) {
                let a = actor_entry(&mut self.attrs, tgt);
                Arc::make_mut(a).absent_own_personal_buffs.retain(|&id| id != buff_no);
            }
        }
        if personal_engine.has_absence_rule(buff_no) {
            if self.attrs.get(tgt).is_some_and(|a| a.absent_personal_buffs.contains(&buff_no)) {
                let a = actor_entry(&mut self.attrs, tgt);
                Arc::make_mut(a).absent_personal_buffs.retain(|&id| id != buff_no);
            }
        }
        if changed {
            self.open_history_interval(&key, &next, t, resource_success);
        }
        self.store_active_buff(key, next);
    }

    pub fn observe_encounter(&mut self, e: &JsonValue) {
        let Some(t) = e
            .get("observedAt")
            .and_then(|v| v.as_str())
            .and_then(parse_rfc3339_ms)
        else {
            return;
        };
        if t > self.last_time {
            self.last_time = t;
        }
        let kind = e.get("kind").and_then(|v| v.as_str()).unwrap_or("");
        if kind == "target-qi-state" {
            if let Some(tgt) = e.get("targetActorHash").and_then(|v| v.as_str()) {
                let weak = e.get("weak").and_then(|v| v.as_bool());
                // An explicitly unknown state is distinct from a missing actor.
                if self.weak.get(tgt) != Some(&weak) {
                    *actor_entry(&mut self.weak, tgt) = weak;
                }
            }
            return;
        }

        let ctx = e.get("identityContext").unwrap_or(e);
        if ctx.get("kind").and_then(|v| v.as_str()) == Some("encounter-identity")
            || ctx.get("npcs").and_then(|v| v.as_array()).is_some()
        {
            let initial = e.get("initial").and_then(|v| v.as_bool()).unwrap_or(false);
            let new_sh = ctx.get("spaceHash").and_then(|v| v.as_str());
            if initial && new_sh != self.space_hash.as_deref() {
                self.uncertain_targets.clear();
                self.just_removed = None;
                let keys: Vec<String> = self.open_buff_history.keys().cloned().collect();
                for k in keys {
                    self.close_history_interval(&k, t);
                }
                self.clear_active_buffs();
                self.npcs.clear();
                self.weak = Arc::default();
                self.schema_preset = None;
                self.clear_npc_identity();
            }
            if let Some(sh) = new_sh {
                self.space_hash = Some(sh.to_string());
            }
            for a in Arc::make_mut(&mut self.attrs).values_mut() {
                if a.is_boss.is_none() && a.boss_identity_basis.is_none() {
                    continue;
                }
                let a = Arc::make_mut(a);
                a.is_boss = None;
                a.boss_identity_basis = None;
            }
            self.identity_context = Some(ctx.clone());
            if let Some(pr) = ctx.get("preset").and_then(|v| v.as_u64()) {
                if pr > 0 {
                    self.schema_preset = Some(pr as u32);
                }
            }
            if let Some(npcs) = ctx.get("npcs").and_then(|v| v.as_array()) {
                for n in npcs {
                    if n.get("entityClass").and_then(|v| v.as_str()) == Some("Npc") {
                        if let Some(ah) = n.get("actorHash").and_then(|v| v.as_str()) {
                            self.npcs.insert(ah.to_string());
                            if let Some(tpl) = n.get("npcTemplateNo").and_then(|v| v.as_i64()) {
                                if tpl > 0 && self.attrs.get(ah).and_then(|a| a.npc_template_no) != Some(tpl) {
                                    let a = actor_entry(&mut self.attrs, ah);
                                    Arc::make_mut(a).npc_template_no = Some(tpl);
                                }
                            }
                        }
                    }
                }
            }
        }

        if kind != "boss-battle-state" {
            return;
        }
        let active = e.get("active").and_then(|v| v.as_bool()).unwrap_or(false);
        let initial = e.get("initial").and_then(|v| v.as_bool()).unwrap_or(false);
        let prev_active = e.get("previousActive").and_then(|v| v.as_bool());
        let sh = e
            .get("spaceHash")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let obs_at = e
            .get("observedAt")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        if initial && self.current.as_ref().is_some_and(|cur| cur.space_hash != sh) {
            self.clear_current();
            self.pending.clear();
        }
        if active && !initial && prev_active == Some(false) && !sh.is_empty()
            && e.get("stateChanged").and_then(|v| v.as_bool()) != Some(false)
            && !self.current.as_ref().is_some_and(|c| c.space_hash == sh && c.start_observed_at == obs_at)
        {
            let mut hits = Vec::new();
            for h in self.pending.drain(..) {
                if h.timestamp_ms >= t - 1000.0 && self.npcs.contains(&h.target_actor_hash) {
                    hits.push(h);
                }
            }
            self.prefix = None;
            self.current = Some(ActivePull {
                token: Arc::new(()),
                start_observed_at: obs_at,
                start_ms: t,
                end_ms: None,
                space_hash: sh,
                schema_preset: self.schema_preset,
                hits,
                npc_no: None,
                counters: None,
                stat_history: Vec::new(),
                transport_gaps: 0,
                history_incomplete: false,
                overflow: false,
            });
            self.buff_history.retain(|iv| iv.end_ms >= t - 1000.0);
            self.open_buff_history.clear();
            for (idx, iv) in self.buff_history.iter().enumerate() {
                if self.buffs.contains_key(&iv.key) {
                    self.open_buff_history.insert(iv.key.clone(), idx);
                }
            }
            self.error = None;
        } else if !active && !initial {
            if let Some(ref mut cur) = self.current {
                if cur.space_hash == sh && cur.end_ms.is_none() && t >= cur.start_ms {
                    self.prefix = None;
                    cur.end_ms = Some(t);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn observe_damage(
        &mut self,
        source_actor_hash: &str,
        target_actor_hash: &str,
        amount: f64,
        raw_skill_id: Option<i64>,
        raw_calcpoint_id: Option<i64>,
        damage_flags: Option<i64>,
        current_kungfu: Option<i64>,
        observed_at: &str,
        transport_record_ordinal: Option<u64>,
        transport_path: &str,
        sync_sub_index: Option<usize>,
        sequence: Option<u64>,
        bundle: &RdpsRuleBundle,
        baseline: &ActiveBaselineProfile,
        personal_engine: &PersonalBuffEngine,
    ) -> Option<Arc<AdmittedHit>> {
        let t = parse_rfc3339_ms(observed_at)?;
        if !amount.is_finite() || amount <= 0.0 {
            return None;
        }
        if t > self.last_time {
            self.last_time = t;
        }
        let id = format!(
            "{:?}:{}:{:?}:{}",
            transport_record_ordinal, transport_path, sync_sub_index,
            sequence.map(|seq| seq.to_string()).unwrap_or_default()
        );
        if !self.seen.insert(id.clone()) {
            return None;
        }
        self.seen_order.push_back(id.clone());
        if self.seen_order.len() > 200_000 {
            if let Some(old) = self.seen_order.pop_front() {
                self.seen.remove(&old);
            }
        }
        if source_actor_hash == target_actor_hash || !self.npcs.contains(target_actor_hash) {
            return None;
        }

        self.expire_buffs(t, personal_engine);
        let mut effects = Vec::new();
        let mut unsupported = BTreeSet::new();

        for b in self.pair_effects(source_actor_hash, target_actor_hash) {
            effects.push(b.clone());
            let bno_str = b.buff_no.to_string();
            if !bundle.policy.rules.contains_key(&bno_str)
                && !personal_engine.has_personal_rule(b.buff_no)
                && !personal_engine.has_context_rule(b.buff_no)
            {
                unsupported.insert(b.buff_no);
            }
        }

        let src_attrs = self.attrs.get(source_actor_hash).unwrap_or(&self.empty_attrs).clone();
        let tgt_attrs = self.attrs.get(target_actor_hash).unwrap_or(&self.empty_attrs).clone();
        let src_absent = src_attrs.absent_personal_buffs.clone();
        let target_state_known = !self.uncertain_targets.contains(target_actor_hash)
            && self
                .resynced
                .as_ref()
                .is_none_or(|rs| rs.contains(target_actor_hash));

        let hit_input = HitCreditInput {
            game_data_manifest_sha: self.game_data_manifest_sha.clone(),
            target_state_known,
            amount,
            source_actor_hash: source_actor_hash.to_string(),
            target_actor_hash: Some(target_actor_hash.to_string()),
            effects,
            target_attributes: tgt_attrs,
            source_attributes: src_attrs,
            source_absent_buffs: src_absent,
            current_kungfu,
            target_weak: self.weak.get(target_actor_hash).copied().flatten(),
            personal_damage_bonus: None,
            conditional_damage_eligible: None,
            raw_calcpoint_id,
            raw_skill_id,
            encounter_school: None,
            schema_preset: self.schema_preset,
            damage_flags,
            observed_at: Some(observed_at.to_string()),
            transport_record_ordinal,
            sequence,
        };

        let result = match simple_hit_credit(bundle, baseline, personal_engine, &hit_input) {
            Ok(r) => r,
            Err(err) => {
                self.error = Some(err.to_string());
                return None;
            }
        };

        let gap_unknown = self.resynced.as_ref().is_some_and(|rs| {
            !rs.contains(source_actor_hash) || !rs.contains(target_actor_hash)
        });
        let mut context_issues: Vec<String> = unsupported
            .into_iter()
            .map(|n| format!("unsupported_effect:{n}"))
            .collect();
        if gap_unknown {
            context_issues.push("buff_state_unknown_after_transport_gap".into());
        }

        let hit = Arc::new(AdmittedHit {
            id,
            transport_record_ordinal,
            timestamp_ms: t,
            source_actor_hash: source_actor_hash.to_string(),
            target_actor_hash: target_actor_hash.to_string(),
            amount,
            raw_skill_id,
            raw_calcpoint_id,
            hit_input,
            context_issues,
            result,
            school_key: None,
        });

        if let Some(ref mut cur) = self.current {
            if cur.end_ms.is_none() {
                if cur.hits.len() < 100_000 {
                    cur.hits.push(hit.clone());
                } else {
                    cur.overflow = true;
                }
                return Some(hit);
            }
        }
        self.pending.push(hit.clone());
        self.pending.retain(|x| x.timestamp_ms >= t - 1000.0);
        if self.pending.len() > 4096 {
            let drop_n = self.pending.len() - 4096;
            self.pending.drain(0..drop_n);
        }
        Some(hit)
    }

    pub fn observe_statistic(
        &mut self,
        snap: &CumulativeCounterSnapshot,
        scoped: &ScopedCatalog,
        valid_presets: &HashSet<u32>,
    ) {
        self.accept_statistic(snap, scoped, valid_presets, false);
    }

    /// Only the saved-source preparser supplies a clock verified against the
    /// selected battle and the chosen final counter. Live updates keep 2500 ms.
    pub fn observe_archived_statistic(
        &mut self,
        snap: &CumulativeCounterSnapshot,
        scoped: &ScopedCatalog,
        valid_presets: &HashSet<u32>,
        clock: Option<&JsonValue>,
    ) -> bool {
        let bound = self.mode == "replay" && clock.zip(self.current.as_ref())
            .is_some_and(|(c, pull)| same_saved_encounter(&self.session_id, pull, snap, c));
        self.accept_statistic(snap, scoped, valid_presets, bound)
    }

    fn accept_statistic(
        &mut self,
        snap: &CumulativeCounterSnapshot,
        scoped: &ScopedCatalog,
        valid_presets: &HashSet<u32>,
        bound_saved_counter: bool,
    ) -> bool {
        let Some(ref mut cur) = self.current else {
            return false;
        };
        let Some(t) = parse_rfc3339_ms(&snap.observed_at) else { return false };
        if snap.npc_no <= 0 || snap.actors.is_empty() || t < cur.start_ms
            || (!bound_saved_counter && cur.end_ms.is_some_and(|end| t > end + 2500.0))
            || cur.counters.as_ref().and_then(|s| s.transport_record_ordinal)
                .zip(snap.transport_record_ordinal).is_some_and(|(last, next)| next < last)
            || cur.counters.as_ref().and_then(|s| parse_rfc3339_ms(&s.observed_at))
                .is_some_and(|last| t < last)
        {
            return false;
        }
        if let Some(npc_no) = cur.npc_no {
            if npc_no != snap.npc_no {
                return false;
            }
        }
        let mut merged = BTreeMap::new();
        if let Some(ref prev) = cur.counters {
            for a in &prev.actors {
                merged.insert(a.id_hash.as_str(), a);
            }
            for a in &snap.actors {
                if merged.get(a.id_hash.as_str()).is_some_and(|old| a.damage < old.damage) {
                    return false;
                }
            }
        }
        for a in &snap.actors {
            merged.insert(a.id_hash.as_str(), a);
        }
        let merged_vec: Vec<_> = merged.into_values().cloned().collect();
        let actors_map = merged_vec.iter().map(|a| (a.id_hash.clone(), a.damage)).collect();
        cur.npc_no = Some(snap.npc_no);
        cur.counters = Some(CumulativeCounterSnapshot {
            observed_at: snap.observed_at.clone(),
            transport_record_ordinal: snap.transport_record_ordinal,
            npc_no: snap.npc_no,
            time_cost_seconds: snap.time_cost_seconds,
            actors: merged_vec,
        });

        // Mark confirmed Boss actor via scoped identity tuple only
        if let Some(ref ctx) = self.identity_context {
            if let Some(id_match) = resolve_scoped_identity(scoped, valid_presets, ctx, snap.npc_no) {
                if let Some(target) = id_match.boss_actor_hash {
                    let basis = "validated-scoped-encounter-tuple";
                    if self.attrs.get(target.as_str()).is_none_or(|a| {
                        a.is_boss != Some(true) || a.boss_identity_basis.as_deref() != Some(basis)
                    }) {
                        let a = Arc::make_mut(actor_entry(&mut self.attrs, &target));
                        a.is_boss = Some(true);
                        a.boss_identity_basis = Some(basis.into());
                    }
                }
            }
        }

        let live_effects = self
            .buffs
            .values()
            .filter(|b| b.expires_ms > t)
            .cloned()
            .collect();
        let jump = StatJumpSnapshot {
            target_state_known: self.resynced.is_none() && self.uncertain_targets.is_empty(),
            game_data_manifest_sha: self.game_data_manifest_sha.clone(),
            schema_preset: self.schema_preset,
            effects: live_effects,
            revisions: Arc::clone(&self.buff_revisions),
            attributes: Arc::clone(&self.attrs),
            weak: Arc::clone(&self.weak),
        };
        cur.stat_history.push(StatHistoryTick {
            t,
            transport_record_ordinal: snap.transport_record_ordinal,
            actors: actors_map,
            jump: Some(jump),
        });
        if cur.stat_history.len() > 20_000 {
            let drop_n = cur.stat_history.len() - 10_000;
            cur.stat_history.drain(0..drop_n);
            cur.history_incomplete = true;
        }
        true
    }

    pub fn snapshot(
        &mut self,
        bundle: &RdpsRuleBundle,
        baseline: &ActiveBaselineProfile,
        personal_engine: &PersonalBuffEngine,
    ) -> AttributionEstimateSnapshot {
        let unavailable = |reasons: Vec<String>| AttributionEstimateSnapshot {
            schema_version: 1,
            status: "unavailable".into(),
            mode: self.mode.clone(),
            session_id: self.session_id.clone(),
            game_data_manifest_sha: self.game_data_manifest_sha.clone(),
            model: bundle.policy.id.clone(),
            policy_sha256: bundle.policy.policy_sha256.clone(),
            baseline_config_sha256: baseline.config_sha256.clone(),
            difficulty: normal_difficulty(),
            npc_no: None,
            encounter_anchor: None,
            space_hash: None,
            through_observed_at: None,
            actors: Vec::new(),
            mechanics: Vec::new(),
            transfers: Vec::new(),
            encounter_schools: HashMap::new(),
            settlement_membership: None,
            recorded_damage: None,
            gap_seconds: Vec::new(),
            hits: 0,
            hits_with_skipped_rules: 0,
            personal_baseline_known_hits: 0,
            observed_personal_baseline_hits: 0,
            deferred_hits: 0,
            reconstructed_gap_seconds: 0,
            reconstructed_gain: 0.0,
            total_given: 0.0,
            total_taken: 0.0,
            reasons,
        };

        if !bundle.policy.enabled {
            return unavailable(vec!["policy_disabled".into()]);
        }
        if let Some(ref err) = self.error {
            return unavailable(vec![err.clone()]);
        }
        let Some(ref mut cur) = self.current else {
            return unavailable(vec!["waiting_for_encounter_and_statistics".into()]);
        };
        if cur.overflow {
            return unavailable(vec!["waiting_for_encounter_and_statistics".into()]);
        }
        let (Some(ref counters), Some(npc_no)) = (&cur.counters, cur.npc_no) else {
            return unavailable(vec!["waiting_for_encounter_and_statistics".into()]);
        };

        let actors: Vec<ActorAttributionRow> = counters
            .actors
            .iter()
            .map(|a| ActorAttributionRow {
                id: a.id_hash.clone(),
                damage: a.damage,
                observed_damage: 0.0,
                external_gain: 0.0,
                external_given: 0.0,
                reconstructed_damage: 0.0,
                reconstructed_gain: 0.0,
                reconstructed_given: 0.0,
                unreconstructed_damage: 0.0,
            })
            .collect();
        let actor_idx: HashMap<&str, usize> = counters.actors.iter()
            .enumerate()
            .map(|(i, a)| (a.id_hash.as_str(), i))
            .collect();

        let mechanics: Vec<MechanicAttributionRow> = bundle
            .policy
            .mechanic_providers
            .iter()
            .map(|(id, p)| MechanicAttributionRow {
                id: id.clone(),
                name: p.name.clone(),
                damage: 0.0,
                external_given: 0.0,
                reconstructed_given: 0.0,
                partial: false,
            })
            .collect();
        let mech_idx: HashMap<String, usize> = mechanics
            .iter()
            .enumerate()
            .map(|(i, m)| (m.id.clone(), i))
            .collect();

        let cutoff = parse_rfc3339_ms(&counters.observed_at).unwrap_or(0.0);
        // A live pull grows by appending hits. Only reuse an uninterrupted
        // prefix with exactly the same roster, cutoff ordering and rules.
        // Replays and the filtered post-fight settlement pass always scan all hits.
        let rolling = self.mode == "live" && cur.end_ms.is_none() && !cur.history_incomplete
            && cur.transport_gaps == 0 && counters.transport_record_ordinal.is_some();
        let mut old = self.prefix.take().filter(|p| rolling && p.matches(cur, counters, cutoff, bundle, baseline));
        let mut prior_gaps = old.as_mut().map(|p| std::mem::take(&mut p.gaps)).unwrap_or_default();
        let n = actors.len();
        let (from, previous_schools, mut by_actor, mut school_choices, mut direct) = match old {
            Some(p) => {
                let mut direct = p.direct;
                for (saved, next) in direct.actors.iter_mut().zip(&actors) {
                    saved.damage = next.damage;
                }
                (p.through, Some(p.school_ids), p.by_actor, p.choices, direct)
            }
            None => (0, None, vec![Vec::new(); n], SchoolChoices::default(),
                     Direct { actors, mechanics, ..Default::default() }),
        };
        let mut boundary = None;
        let mut blocked = vec![false; n];
        let mut admitted_indices = Vec::with_capacity(cur.hits.len() - from);
        let mut deferred_hits = 0usize;

        for (idx, h) in cur.hits.iter().enumerate().skip(from) {
            let after_cutoff = match (h.transport_record_ordinal, counters.transport_record_ordinal) {
                (Some(ho), Some(so)) => ho > so,
                _ => h.timestamp_ms > cutoff,
            };
            if after_cutoff {
                if rolling && boundary.is_none() {
                    boundary = Some(Boundary::at(idx, &school_choices, &direct.actors));
                }
                continue;
            }
            if actor_idx.contains_key(h.target_actor_hash.as_str()) { continue; }
            let Some(&ai) = actor_idx.get(h.source_actor_hash.as_str()) else { continue };
            // Residual matching includes notifications waiting for confirmation.
            by_actor[ai].push(idx);
            let actor = &direct.actors[ai];
            if blocked[ai] || actor.observed_damage + h.amount > actor.damage + 0.01 {
                if rolling && boundary.is_none() {
                    boundary = Some(Boundary::at(idx, &school_choices, &direct.actors));
                }
                blocked[ai] = true;
                deferred_hits += 1;
                continue;
            }
            direct.actors[ai].observed_damage += h.amount;
            admitted_indices.push((idx, ai));
            let key = (h.hit_input.raw_skill_id, h.hit_input.raw_calcpoint_id, h.hit_input.current_kungfu);
            school_choices.observe(ai, key, || resolve_encounter_school(
                &bundle.kungfu_channels, bundle.is_current_v49, key.0, key.1, key.2,
            ));
        }

        if rolling && boundary.is_none() {
            boundary = Some(Boundary::at(cur.hits.len(), &school_choices, &direct.actors));
        }
        let mut school_issues = BTreeMap::new();
        let encounter_schools = school_choices.finish(&direct.actors, &mut school_issues);
        let school_ids: Vec<_> = direct.actors.iter()
            .map(|a| encounter_schools.get(&a.id).map(|s| s.liupai_id)).collect();
        if previous_schools.is_some_and(|previous| previous != school_ids) {
            // A newly resolved school (or a conflict) can change all earlier credits.
            // The old checkpoint was taken above. The second pass starts at zero.
            return self.snapshot(bundle, baseline, personal_engine);
        }

        let mut transfer_key = String::new();
        let mut confirmed = None;
        for (idx, bi) in admitted_indices {
            if confirmed.is_none() && boundary.as_ref().is_some_and(|b| idx >= b.through) {
                confirmed = Some(direct.clone());
            }
            direct.hits_count += 1;
            let h = &mut cur.hits[idx];
            let school = encounter_schools.get(&h.source_actor_hash);
            let school_key = school.map(|s| s.liupai_id);
            if h.school_key != school_key {
                if let Ok(res) = hit_credit_in_school(bundle, baseline, personal_engine, &h.hit_input, school) {
                    let h = Arc::make_mut(h);
                    h.result = res;
                    h.school_key = school_key;
                } else {
                    boundary = None;
                }
            }
            if h.result.issues.iter().chain(h.context_issues.iter())
                .any(|r| r != "personal_damage_bonus_unobserved") {
                direct.hits_with_skipped_rules += 1;
            }
            if h.result.personal_baseline_known { direct.personal_baseline_known_hits += 1; }
            if h.result.observed_personal_entries_count != 0 { direct.observed_personal_baseline_hits += 1; }
            for reason in h.result.issues.iter().chain(h.context_issues.iter()) {
                if let Some(count) = direct.issues.get_mut(reason) {
                    *count += 1;
                } else {
                    direct.issues.insert(reason.clone(), 1);
                }
            }
            for x in &h.result.credit {
                if let Some(&pi) = actor_idx.get(x.provider_id.as_str()) {
                    direct.actors[pi].external_given += x.credited_damage;
                } else if let Some(&mi) = mech_idx.get(&x.provider_id) {
                    direct.mechanics[mi].external_given += x.credited_damage;
                } else {
                    *direct.issues.entry("provider_not_in_roster".into()).or_insert(0) += 1;
                    continue;
                }
                direct.actors[bi].external_gain += x.credited_damage;
                add_transfer(&mut direct.transfers, &mut transfer_key, x, false);
            }
        }

        if let Some(b) = boundary.filter(|b| b.through > 0) {
            let mut saved = confirmed.unwrap_or_else(|| direct.clone());
            for (a, observed) in saved.actors.iter_mut().zip(b.observed) {
                a.observed_damage = observed;
            }
            self.prefix = Some(Box::new(Prefix {
                token: cur.token.clone(), ordinal: counters.transport_record_ordinal.unwrap_or_default(), cutoff,
                policy: bundle.policy.policy_sha256.clone(), baseline: baseline.config_sha256.clone(),
                through: b.through, by_actor: Vec::new(), choices: b.choices, school_ids, direct: saved,
                gaps: Default::default(),
            }));
        }
        let Direct { mut actors, mut mechanics, mut transfers, mut issues, hits_count,
            hits_with_skipped_rules, personal_baseline_known_hits, observed_personal_baseline_hits } = direct;
        for (reason, count) in school_issues {
            *issues.entry(reason).or_default() += count;
        }

        if deferred_hits > 0 {
            issues.insert("hits_waiting_for_cumulative_confirmation".into(), deferred_hits);
        }

        // Gap-second reconstruction
        let mut reconstructed_hits = 0usize;
        let mut reconstructed_gain = 0.0f64;
        let mut gap_seconds: Vec<GapSecondRow> = Vec::new();
        // Reuse the frozen jumps in place. Each actor needs only a fresh iterator.
        let hist = cur
            .stat_history
            .iter()
            .filter(|h| {
                at_or_before(
                    h.t,
                    h.transport_record_ordinal,
                    cutoff,
                    counters.transport_record_ordinal,
                )
            });
        // Only reuse frozen ticks when the filter leaves the entire history in
        // place. An ordinal change or missing tick must never shift a cache key.
        let save_gaps = self.prefix.is_some() && hist.clone().count() == cur.stat_history.len();
        if !save_gaps || prior_gaps.schools != encounter_schools {
            prior_gaps = Default::default();
        }
        if let Some(p) = self.prefix.as_mut().filter(|_| save_gaps) {
            p.gaps.schools = encounter_schools.clone();
        }
        let history_unsafe = cur.transport_gaps > 0 || cur.history_incomplete;
        if history_unsafe {
            issues.insert("gap_reconstruction_history_incomplete".into(), 1);
        }

        for ai in 0..actors.len() {
            let aid = actors[ai].id.clone();
            let shortfall = (actors[ai].damage - actors[ai].observed_damage).max(0.0);
            if history_unsafe || shortfall <= 0.01 {
                continue;
            }
            let mut mine = ActorHits::with_capacity(by_actor[ai].len());
            for &idx in &by_actor[ai] {
                let h = &cur.hits[idx];
                mine.push(SimpleHitRef {
                    amount: h.amount,
                    timestamp_ms: h.timestamp_ms,
                    transport_record_ordinal: h.transport_record_ordinal,
                }, &h.target_actor_hash);
            }

            let windows = gap_windows(hist.clone(), &mine.hits, &aid);
            for w in windows {
                let Some(from_ms) = w.from_ms else {
                    issues.insert("gap_amount_outside_statistic_history".into(), 1);
                    continue;
                };
                if w.to_ms < from_ms {
                    issues.insert("gap_amount_outside_statistic_history".into(), 1);
                    continue;
                }
                let take = w.missing.min(shortfall - actors[ai].reconstructed_damage);
                if take <= 0.01 {
                    continue;
                }
                let target = mine.unique_target(from_ms, w.to_ms, w.transport_record_ordinal);
                let school = encounter_schools.get(&aid);
                let position = (ai, w.tick_index);
                let result = prior_gaps.take(position, target, take).map(Ok).unwrap_or_else(||
                    reconstruct_gap_jump(bundle, baseline, personal_engine, &aid, target, take, &w, school)
                );
                match result {
                    Ok(r) => {
                        for reason in &r.issues {
                            *issues.entry(format!("gap:{reason}")).or_insert(0) += 1;
                        }
                        if target.is_none() {
                            issues.insert("gap_target_unknown".into(), 1);
                        }
                        let mut gain = 0.0f64;
                        for x in &r.credit {
                            if let Some(&pi) = actor_idx.get(x.provider_id.as_str()) {
                                actors[pi].external_given += x.credited_damage;
                            } else if let Some(&mi) = mech_idx.get(&x.provider_id) {
                                mechanics[mi].external_given += x.credited_damage;
                            } else {
                                issues.insert("gap:provider_not_in_roster".into(), 1);
                                continue;
                            }
                            gain += x.credited_damage;
                            add_transfer(&mut transfers, &mut transfer_key, x, true);
                        }
                        reconstructed_hits += 1;
                        reconstructed_gain += gain;
                        actors[ai].external_gain += gain;
                        actors[ai].reconstructed_gain += gain;
                        actors[ai].reconstructed_damage += take;
                        gap_seconds.push(GapSecondRow {
                            source_actor_hash: aid.clone(),
                            target_actor_hash: target.map(str::to_owned),
                            target_basis: if target.is_some() {
                                "same-interval-captured-target-estimate".into()
                            } else {
                                "unknown".into()
                            },
                            from_ms: Some(from_ms),
                            to_ms: w.to_ms,
                            missing: take,
                            gain,
                            buff_changed_in_interval: r.buff_changed_in_interval,
                            source_allocation: None,
                            recorded_damage: false,
                            issues: match self.prefix.as_mut().filter(|_| save_gaps) {
                                Some(p) => p.gaps.remember(cur.stat_history.len(), position, target, take, r),
                                None => r.issues,
                            },
                        });
                    }
                    Err(e) => {
                        issues.insert(format!("gap_reconstruction_error:{e}"), 1);
                    }
                }
            }
        }

        if let Some(p) = &mut self.prefix {
            // Move, never copy, the per-actor hit index. The suffix is still
            // needed by gap reconstruction above, but cannot be carried forward.
            if p.through < cur.hits.len() {
                for ids in &mut by_actor {
                    ids.truncate(ids.partition_point(|&idx| idx < p.through));
                }
            }
            p.by_actor = by_actor;
        }

        for row in transfers.values() {
            if row.reconstructed {
                if let Some(&pi) = actor_idx.get(row.provider_id.as_str()) {
                    actors[pi].reconstructed_given += row.credited_damage;
                } else if let Some(&mi) = mech_idx.get(&row.provider_id) {
                    mechanics[mi].reconstructed_given += row.credited_damage;
                }
            }
        }
        for a in &mut actors {
            a.unreconstructed_damage = (a.damage - a.observed_damage - a.reconstructed_damage).max(0.0);
        }
        if reconstructed_hits > 0 {
            issues.insert("reconstructed_gap_intervals".into(), reconstructed_hits);
        }

        let mechanic_given: f64 = mechanics.iter().map(|m| m.external_given).sum();
        let total_given: f64 =
            actors.iter().map(|a| a.external_given).sum::<f64>() + mechanic_given;
        let total_taken: f64 = actors.iter().map(|a| a.external_gain).sum();
        let total_damage: f64 = actors.iter().map(|a| a.damage).sum();
        let total_attributed: f64 = actors
            .iter()
            .map(|a| a.damage - a.external_gain + a.external_given)
            .sum::<f64>()
            + mechanic_given;

        if (total_given - total_taken).abs() > 1e-9 * total_given.max(total_taken).max(1.0)
            || (total_attributed - total_damage).abs() > 1e-9 * total_damage.max(1.0)
        {
            self.prefix = None;
            return unavailable(vec!["estimate_not_conserved".into()]);
        }

        // Difficulty detection via blood-sacrifice buff interval
        let difficulty = self
            .buff_history
            .iter()
            .find(|iv| {
                self.challenge_buff_ids.contains(&iv.buff_no)
                    && actor_idx.contains_key(iv.target_actor_hash.as_str())
                    && iv.start_ms <= cutoff
                    && iv.end_ms > cur.start_ms
            })
            .map(|iv| DifficultyBadge {
                mode: "challenge".into(),
                basis: "observed-blood-sacrifice".into(),
                buff_no: Some(iv.buff_no),
            })
            .unwrap_or_else(normal_difficulty);

        let start_ms = cur.start_ms;
        let active_mechanics: Vec<MechanicAttributionRow> = mechanics
            .into_iter()
            .filter(|m| {
                m.external_given > 0.0
                    || bundle
                        .policy
                        .mechanic_providers
                        .get(&m.id)
                        .is_some_and(|spec| {
                            let rules: Vec<i64> = spec.rule_ids.iter()
                                .filter_map(|id| id.parse::<i64>().ok().filter(|n| n.to_string() == *id))
                                .collect();
                            self.buff_history.iter().any(|b| {
                                rules.contains(&b.buff_no)
                                    && actor_idx.contains_key(b.target_actor_hash.as_str())
                                    && b.start_ms <= cutoff
                                    && b.end_ms >= start_ms
                            })
                        })
            })
            .map(|mut m| {
                if let Some(spec) = bundle.policy.mechanic_providers.get(&m.id) {
                    m.partial = spec.rule_ids.iter().any(|id| {
                        issues.contains_key(&format!("resource_success_unknown:{id}"))
                            || issues.contains_key(&format!("gap:resource_success_unknown:{id}"))
                    });
                }
                m
            })
            .collect();

        AttributionEstimateSnapshot {
            schema_version: 1,
            status: "estimated".into(),
            mode: self.mode.clone(),
            session_id: self.session_id.clone(),
            game_data_manifest_sha: self.game_data_manifest_sha.clone(),
            model: bundle.policy.id.clone(),
            policy_sha256: bundle.policy.policy_sha256.clone(),
            baseline_config_sha256: baseline.config_sha256.clone(),
            difficulty,
            npc_no: Some(npc_no),
            encounter_anchor: Some(cur.start_observed_at.clone()),
            space_hash: Some(cur.space_hash.clone()),
            through_observed_at: Some(counters.observed_at.clone()),
            actors,
            mechanics: active_mechanics,
            transfers: transfers.into_values().collect(),
            encounter_schools,
            settlement_membership: None,
            recorded_damage: None,
            gap_seconds,
            hits: hits_count, hits_with_skipped_rules, personal_baseline_known_hits,
            observed_personal_baseline_hits, deferred_hits,
            reconstructed_gap_seconds: reconstructed_hits,
            reconstructed_gain,
            total_given,
            total_taken,
            reasons: issues.into_keys().collect(),
        }
    }
}

/// Settlement conservation audit buffer matching `tools/p1-settlement-details.cjs`.
pub struct SettlementAuditBuffer {
    limit: usize,
    events: VecDeque<(String, String, f64, u64)>,
    dropped_through: Option<u64>,
    last_rejected_record: Option<u64>,
    clock: Option<(String, u64, Option<u64>)>,
    npcs: HashSet<String>,
    observed_attempts: usize,
}

impl Default for SettlementAuditBuffer {
    fn default() -> Self {
        Self::new(20_000)
    }
}

impl SettlementAuditBuffer {
    pub fn new(limit: usize) -> Self {
        Self {
            limit: limit.max(1),
            events: VecDeque::new(),
            dropped_through: None,
            last_rejected_record: None,
            clock: None,
            npcs: HashSet::new(),
            observed_attempts: 0,
        }
    }

    pub fn observe_damage(&mut self, source: &str, target: &str, amount: f64, record: u64) {
        self.events
            .push_back((source.to_string(), target.to_string(), amount, record));
        if self.events.len() > self.limit {
            if let Some((_, _, _, rec)) = self.events.pop_front() {
                self.dropped_through = Some(rec);
            }
        }
    }

    pub fn reject(&mut self, record: u64) {
        self.last_rejected_record = Some(record);
    }

    pub fn mark_gap(&mut self, record: u64) {
        self.last_rejected_record = Some(self.last_rejected_record.map_or(record, |p| p.max(record)));
    }

    pub fn observe_encounter(&mut self, e: &JsonValue, record: u64) {
        let kind = e.get("kind").and_then(|v| v.as_str()).unwrap_or("");
        if kind == "boss-battle-state" {
            let initial = e.get("initial").and_then(|v| v.as_bool()).unwrap_or(false);
            let active = e.get("active").and_then(|v| v.as_bool()).unwrap_or(false);
            let prev = e.get("previousActive").and_then(|v| v.as_bool());
            let changed = e.get("stateChanged").and_then(|v| v.as_bool()).unwrap_or(false);
            let sh = e
                .get("spaceHash")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if initial {
                self.clock = None;
                self.npcs.clear();
            }
            if active && prev == Some(false) && changed && !initial {
                self.observed_attempts += 1;
                self.clock = Some((sh.clone(), record, None));
                self.npcs.clear();
                if let Some(arr) = e
                    .get("identityContext")
                    .and_then(|c| c.get("npcs"))
                    .and_then(|v| v.as_array())
                {
                    for n in arr {
                        if let Some(ah) = n.get("actorHash").and_then(|v| v.as_str()) {
                            self.npcs.insert(ah.to_string());
                        }
                    }
                }
            }
            if !active {
                if let Some((ref csh, _, ref mut end_rec)) = self.clock {
                    if csh == &sh && end_rec.is_none() {
                        *end_rec = Some(record);
                    }
                }
            }
        } else if kind == "encounter-identity" {
            let sh = e.get("spaceHash").and_then(|v| v.as_str()).unwrap_or("");
            if let Some((ref csh, _, end_rec)) = self.clock {
                if csh == sh && end_rec.is_none() {
                    if let Some(arr) = e.get("npcs").and_then(|v| v.as_array()) {
                        for n in arr {
                            if let Some(ah) = n.get("actorHash").and_then(|v| v.as_str()) {
                                self.npcs.insert(ah.to_string());
                            }
                        }
                    }
                }
            }
        }
    }

    pub fn audit(&self, detail: &JsonValue) -> JsonValue {
        if self.observed_attempts > 1 {
            return json!({
                "status": "unavailable",
                "reason": "Multiple observed attempts; detailed response lacks an attempt identifier",
                "observedAttempts": self.observed_attempts,
                "rdpsReady": false
            });
        }
        let Some((_, start_rec, Some(end_rec))) = self.clock else {
            return json!({
                "status": "unavailable",
                "reason": "Missing observed encounter boundary or enemy identities",
                "rdpsReady": false
            });
        };
        if end_rec < start_rec || self.npcs.is_empty() {
            return json!({
                "status": "unavailable",
                "reason": "Missing observed encounter boundary or enemy identities",
                "rdpsReady": false
            });
        }
        let events_complete = self.dropped_through.is_none_or(|d| d < start_rec)
            && self.last_rejected_record.is_none_or(|r| r < start_rec);

        let mut pairs: HashMap<(&str, &str), f64> = HashMap::new();
        for (src, tgt, amt, rec) in &self.events {
            if *rec < start_rec || *rec > end_rec {
                continue;
            }
            *pairs.entry((src.as_str(), tgt.as_str())).or_default() += amt;
        }

        let mut actors_out = Vec::new();
        let mut candidate_matches = 0usize;
        if let Some(arr) = detail.get("actors").and_then(|v| v.as_array()) {
            for a in arr {
                let Some(ah) = a.get("actorHash").and_then(|v| v.as_str()) else {
                    continue;
                };
                let mut expected = 0.0f64;
                let mut observed = 0.0f64;
                let mut self_excluded = 0.0f64;
                let mut unknown_excluded = 0.0f64;
                let mut ambiguous = false;
                if let Some(tarr) = a.get("targets").and_then(|v| v.as_array()) {
                    for t in tarr {
                        let Some(th) = t.get("targetActorHash").and_then(|v| v.as_str()) else {
                            continue;
                        };
                        let Some(st) = t
                            .get("categories")
                            .and_then(|c| c.get("damage"))
                            .and_then(|d| d.get("skillTotal"))
                            .and_then(|v| v.as_f64())
                        else {
                            continue;
                        };
                        if th == ah {
                            self_excluded += st;
                            continue;
                        }
                        if !self.npcs.contains(th) {
                            unknown_excluded += st;
                            continue;
                        }
                        let obs_amt = pairs.get(&(ah, th)).copied().unwrap_or(0.0);
                        let mixed = t
                            .get("categories")
                            .and_then(|c| c.get("heal"))
                            .and_then(|d| d.get("skillTotal"))
                            .and_then(|v| v.as_f64())
                            .is_some_and(|v| v > 0.0);
                        ambiguous |= mixed;
                        expected += st;
                        observed += obs_amt;
                    }
                }
                let residual = expected - observed;
                let matches = events_complete
                    && !ambiguous
                    && unknown_excluded == 0.0
                    && residual.abs() < 1e-5;
                if matches {
                    candidate_matches += 1;
                }
                actors_out.push(json!({
                    "actorHash": ah,
                    "expectedScopedDamage": expected,
                    "observedScopedAmount": observed,
                    "residual": residual,
                    "selfExcluded": self_excluded,
                    "unknownExcluded": unknown_excluded,
                    "amountMatches": matches,
                    "amountConserved": false
                }));
            }
        }
        json!({
            "schemaVersion": 1,
            "status": "candidate-comparison",
            "windowAssociation": "unverified-receive-order-context",
            "associationValidated": false,
            "rdpsReady": false,
            "window": {"startRecord": start_rec, "endRecord": end_rec},
            "eventsComplete": events_complete,
            "candidateAmountMatches": candidate_matches,
            "conservedActors": 0,
            "totalActors": actors_out.len(),
            "actors": actors_out
        })
    }
}

#[cfg(test)]
mod active_buff_index_tests {
    use super::*;
    use yysls_config::AppConfigBundle;

    const AT: &str = "2026-01-01T00:00:01Z";
    const EFFECT: i64 = 9_000_010_020_001;

    fn config() -> &'static AppConfigBundle {
        static CFG: std::sync::OnceLock<AppConfigBundle> = std::sync::OnceLock::new();
        CFG.get_or_init(|| {
            let root = crate::tests::resolve_test_resources().expect("missing rule bundle");
            AppConfigBundle::load(&root).unwrap()
        })
    }

    fn stream(bundle: &RdpsRuleBundle) -> SimpleRdpsStream {
        let manifest = bundle.is_current_v49.then(|| config().rdps_route.manifest_sha256.clone());
        SimpleRdpsStream::new("replay".into(), "synthetic".into(), Some(manifest), bundle)
    }

    fn rules() -> PersonalBuffEngine {
        PersonalBuffEngine::from_raw(json!({"rules":{"test":{"condition":{
            "sourceBuffsAbsent":[EFFECT], "sourceOwnBuffsAbsent":[EFFECT]
        }}}}))
    }

    fn apply(actor: &str, instance: &str, seconds: f64) -> JsonValue {
        json!({
            "kind":"apply_candidate", "observedAt":AT, "buffNo":EFFECT,
            "targetActorHash":actor, "sourceActorHash":actor, "buffInstanceHash":instance,
            "durationSeconds":seconds, "duration":seconds * 10.0,
            "rawStartTimestamp":10, "level":1, "charge_level":1
        })
    }

    // Original whole-map scan, deliberately independent of the range bounds.
    fn full_scan(
        s: &SimpleRdpsStream, source: &str, target: &str, t: f64,
    ) -> Vec<Arc<ActiveBuffEffect>> {
        s.buffs.values().filter(|b| {
            b.expires_ms > t && (b.target_actor_hash == source || b.target_actor_hash == target)
        }).cloned().collect()
    }

    fn check_order(actual: &[Arc<ActiveBuffEffect>], expected: &[Arc<ActiveBuffEffect>]) {
        assert_eq!(actual.len(), expected.len());
        assert!(actual.iter().zip(expected).all(|(a, b)| Arc::ptr_eq(a, b)));
    }

    #[test]
    fn prefixes_preserve_full_scan_order_even_when_equal_or_nested() {
        let bundle = &config().rdps_v49;
        let engine = rules();
        let mut s = stream(bundle);
        let actors = ["a", "a0", "a1", "a:b", "a:b:c", "aa", "z"];
        for (i, actor) in actors.iter().enumerate().rev() {
            s.observe_buff(&apply(actor, &format!("slot-{i}"), 5.0), bundle, &engine);
        }
        s.observe_buff(&apply("a", "extra", 5.0), bundle, &engine);
        for i in 0..128 {
            s.observe_buff(&apply(&format!("other-{i}"), "slot", 5.0), bundle, &engine);
        }
        assert_eq!(s.buffs.len(), actors.len() + 1 + 128);
        for source in actors.into_iter().chain(["missing"]) {
            for target in actors.into_iter().chain(["missing"]) {
                let expected = full_scan(&s, source, target, 0.0);
                let got: Vec<_> = s.pair_effects(source, target).cloned().collect();
                check_order(&got, &expected);
            }
        }

        // (2^53 + 1) + 1 and (1 + 1) + 2^53 differ by two. A naive
        // source-then-target concatenation would change the result here.
        let large = (1u64 << 53) as f64;
        let sum = s.pair_effects("a", "a0").fold(0.0_f64, |n, b| {
            n + if b.target_actor_hash == "a0" { large } else { 1.0 }
        });
        assert_eq!(sum.to_bits(), large.to_bits());
        assert_ne!(sum.to_bits(), (large + 2.0).to_bits());
    }

    #[test]
    fn expiry_includes_other_actors_both_absence_rules_and_out_of_order_events() {
        let t = parse_rfc3339_ms(AT).unwrap();
        let engine = rules();
        for bundle in [&config().rdps_legacy, &config().rdps_v49] {
            let mut s = stream(bundle);
            s.observe_buff(&apply("a", "refresh", 1.0), bundle, &engine);
            s.observe_buff(&apply("a", "refresh", 9.0), bundle, &engine);
            s.observe_buff(&apply("b", "permanent", -1.0), bundle, &engine);
            s.observe_buff(&apply("other", "own", 2.0), bundle, &engine);
            let mut foreign = apply("other", "foreign", 3.0);
            foreign["sourceActorHash"] = json!("support");
            s.observe_buff(&foreign, bundle, &engine);

            for offset in [999., 1000., 1999., 2000., 1500., 3000.] {
                let expected = full_scan(&s, "a", "b", t + offset);
                s.expire_buffs(t + offset, &engine);
                let got: Vec<_> = s.pair_effects("a", "b").cloned().collect();
                check_order(&got, &expected);
                assert_eq!(got.len(), 2);
                if offset == 2000.0 {
                    assert_eq!(s.attrs["other"].absent_own_personal_buffs, [EFFECT]);
                    assert!(s.attrs["other"].absent_personal_buffs.is_empty());
                }
            }
            assert_eq!(s.attrs["other"].absent_personal_buffs, [EFFECT]);
            assert_eq!(s.next_buff_expiry_ms, t + 9000.0);

            // A later arrival can have an earlier clock and move the
            // deadline backwards. Expired effects must not reappear.
            let mut older = apply("z", "late", 5.0);
            older["observedAt"] = json!("2026-01-01T00:00:00Z");
            s.observe_buff(&older, bundle, &engine);
            assert_eq!(s.next_buff_expiry_ms, t + 4000.0);
            s.expire_buffs(t + 4000.0, &engine);
            assert!(!s.buffs.contains_key("z:late"));
            s.expire_buffs(t + 9000.0, &engine);
            assert_eq!(s.buffs.len(), 1);
            assert!(s.buffs.contains_key("b:permanent"));
            s.mark_gap();
            assert!(s.buffs.is_empty() && s.next_buff_expiry_ms.is_infinite());
            s.observe_buff(&apply("a", "reset", 1.0), bundle, &engine);
            assert_eq!(s.next_buff_expiry_ms, t + 1000.0);
            s.observe_encounter(&json!({
                "kind":"encounter-identity","initial":true,"spaceHash":"new","observedAt":AT
            }));
            assert!(s.buffs.is_empty() && s.next_buff_expiry_ms.is_infinite());
        }
    }

    #[test]
    fn frozen_actor_tables_share_unchanged_ticks_and_never_mutate_prior_state() {
        let cfg = config();
        let presets = cfg.schema_profiles.valid_presets();
        let engine = rules();
        let hp = |actor: &str, value: i64| json!({
            "status":"decoded-observation", "targetActorHash":actor, "attribute":"HP", "value":value
        });
        let qi = |actor: &str, weak: Option<bool>| json!({
            "kind":"target-qi-state", "observedAt":AT, "targetActorHash":actor, "weak":weak
        });
        let tick = |s: &mut SimpleRdpsStream, record: u64| {
            let counter = CumulativeCounterSnapshot {
                observed_at: AT.into(), transport_record_ordinal: Some(record),
                npc_no: 1, time_cost_seconds: 1.0,
                actors: vec![CumulativeCounterActor {
                    id_hash: "actor-0".into(), damage: record as f64, heal: 0.0, absorb_dmg: 0.0,
                }],
            };
            assert!(s.accept_statistic(&counter, &cfg.scoped_catalog, &presets, false));
            s.current.as_ref().unwrap().stat_history.last().unwrap().jump.clone().unwrap()
        };
        for bundle in [&cfg.rdps_legacy, &cfg.rdps_v49] {
            let mut s = stream(bundle);
            s.observe_encounter(&json!({
                "kind":"boss-battle-state", "active":true, "previousActive":false,
                "spaceHash":"fixture", "observedAt":AT
            }));
            for i in 0..40 {
                let actor = format!("actor-{i}");
                s.observe_attribute(&hp(&actor, 100));
                s.observe_buff(&apply(&actor, "one", 10.0), bundle, &engine);
                s.observe_encounter(&qi(&actor, None));
            }
            let first = tick(&mut s, 1);
            assert_eq!(first.attributes.len(), 40);
            assert_eq!(first.revisions.len(), 40);
            assert_eq!(first.weak.len(), 40);
            for i in 2..=32 {
                s.observe_encounter(&qi("actor-0", None));
                let next = tick(&mut s, i);
                assert!(Arc::ptr_eq(&next.attributes, &first.attributes));
                assert!(Arc::ptr_eq(&next.revisions, &first.revisions));
                assert!(Arc::ptr_eq(&next.weak, &first.weak));
            }

            s.observe_attribute(&hp("actor-0", 90));
            let separated = Arc::as_ptr(&s.attrs);
            s.observe_attribute(&hp("actor-0", 80));
            assert_eq!(separated, Arc::as_ptr(&s.attrs));
            let changed = tick(&mut s, 33);
            assert!(!Arc::ptr_eq(&changed.attributes, &first.attributes));
            assert!(Arc::ptr_eq(&changed.revisions, &first.revisions));
            assert!(Arc::ptr_eq(&changed.weak, &first.weak));
            assert!(Arc::ptr_eq(&changed.attributes["actor-1"], &first.attributes["actor-1"]));
            assert!(Arc::ptr_eq(
                changed.attributes.get_key_value("actor-0").unwrap().0,
                first.attributes.get_key_value("actor-0").unwrap().0,
            ));
            assert_eq!(changed.attributes["actor-0"].current_hp, Some(80.0));

            s.observe_buff(&apply("actor-0", "one", 20.0), bundle, &engine);
            s.observe_encounter(&qi("actor-0", Some(false)));
            let refreshed = tick(&mut s, 34);
            assert!(Arc::ptr_eq(&refreshed.attributes, &changed.attributes));
            assert!(!Arc::ptr_eq(&refreshed.revisions, &first.revisions));
            assert!(!Arc::ptr_eq(&refreshed.weak, &first.weak));
            assert_eq!(refreshed.weak.get("actor-0"), Some(&Some(false)));
            assert_eq!(refreshed.revisions["actor-0"], 3);
            s.mark_gap();
            assert!(s.weak.is_empty());
            assert_eq!(first.attributes["actor-0"].current_hp, Some(100.0));
            assert_eq!(first.revisions["actor-0"], 1);
            assert_eq!(first.weak.get("actor-0"), Some(&None));
            assert!(!first.weak.contains_key("missing"));
            assert_eq!(refreshed.attributes["actor-0"].current_hp, Some(80.0));
            assert_eq!(refreshed.revisions["actor-0"], 3);
            assert_eq!(refreshed.weak.get("actor-0"), Some(&Some(false)));
        }
    }

    #[test]
    fn admitted_credit_matches_the_original_full_scan_bit_for_bit() {
        let cfg = config();
        let bundle = &cfg.rdps_v49;
        let engine = PersonalBuffEngine::from_raw(bundle.personal_buffs_raw.clone());
        let context = bundle.policy.rules["404017"].attacker_buff.unwrap();
        let mut s = stream(bundle);
        s.npcs.insert("a0".into());
        for (actor, owner, id) in [
            ("a", "a", context), ("a0", "support", 404017), ("a1", "support", 404017),
        ] {
            let mut row = apply(actor, "one", 30.0);
            row["buffNo"] = json!(id);
            row["sourceActorHash"] = json!(owner);
            s.observe_buff(&row, bundle, &engine);
        }
        let at = "2026-01-01T00:00:02Z";
        let expected = full_scan(&s, "a", "a0", parse_rfc3339_ms(at).unwrap());
        assert_eq!(expected.len(), 2);
        let hit = s.observe_damage(
            "a", "a0", 116.0, None, Some(2020420101), Some(0), None,
            at, Some(1), "synthetic", None, Some(1), bundle, &cfg.baseline, &engine,
        ).unwrap();
        check_order(&hit.hit_input.effects, &expected);
        let mut input = hit.hit_input.clone();
        input.effects = expected;
        let old = simple_hit_credit(bundle, &cfg.baseline, &engine, &input).unwrap();
        assert_eq!(hit.result.credit.len(), 1);
        assert_eq!(hit.result.gain.to_bits(), old.gain.to_bits());
        assert_eq!(json!(hit.result), json!(old));
    }
}

#[cfg(test)]
#[path = "attribution_tests.rs"]
mod attribution_tests;

#[cfg(test)]
mod archived_tests {
    use super::*;

    #[test]
    fn shared_pools_track_attacker_context_without_crediting_it_to_a_provider() {
        let cfg = yysls_config::AppConfigBundle::load(
            &crate::tests::resolve_test_resources().expect("missing rule bundle"),
        ).unwrap();
        let bundle = &cfg.rdps_v49;
        let engine = PersonalBuffEngine::from_raw(bundle.personal_buffs_raw.clone());
        let old = PersonalBuffEngine::from_raw(cfg.rdps_legacy.personal_buffs_raw.clone());
        let rule = &bundle.policy.rules["404017"];
        let context = rule.attacker_buff.unwrap();
        for id in bundle.personal_buffs_raw["contextIds"].as_array().unwrap() {
            assert!(engine.has_context_rule(id.as_i64().unwrap()));
        }
        assert!(engine.has_context_rule(context));
        assert!(!old.has_context_rule(context));
        let mut stream = SimpleRdpsStream::new(
            "replay".into(), "example".into(), Some(Some(cfg.rdps_route.manifest_sha256.clone())), bundle,
        );
        stream.npcs.insert("boss".into());
        let apply = |id: i64, actor: &str, target: &str| json!({
            "kind":"apply_candidate", "observedAt":"2026-01-01T00:00:01Z",
            "buffNo":id, "buffInstanceHash":id.to_string(), "targetActorHash":target,
            "sourceActorHash":actor, "durationSeconds":30, "duration":300,
            "rawStartTimestamp":10, "level":1, "charge_level":1,
        });
        stream.observe_buff(&apply(404017, "support", "boss"), bundle, &engine);
        let hit = |stream: &mut SimpleRdpsStream, ord: u64| stream.observe_damage(
            "attacker", "boss", 116.0, None, Some(2020420101), Some(0), None,
            "2026-01-01T00:00:02Z", Some(ord), "example", None, Some(ord),
            bundle, &cfg.baseline, &engine,
        ).unwrap();
        let ordinary = hit(&mut stream, 1);
        stream.observe_buff(&apply(context, "attacker", "attacker"), bundle, &engine);
        let personal = hit(&mut stream, 2);
        let external = rule.rate.unwrap() + rule.tag_rate.unwrap();
        let expected = 116.0 * external / (1.0 + external + rule.personal_rate.unwrap());
        assert_eq!(personal.result.observed_personal_entries_count, 1);
        assert_eq!(personal.result.credit.len(), 1);
        assert_eq!(personal.result.credit[0].provider_id, "support");
        assert!((personal.result.gain - expected).abs() < 1e-8);
        assert!(ordinary.result.gain > personal.result.gain);
        assert!((ordinary.result.gain - 116.0 * external / (1.0 + external)).abs() < 1e-8);
        let mut removal = apply(context, "attacker", "attacker");
        removal["kind"] = json!("remove_candidate");
        removal["observedAt"] = json!("2026-01-01T00:00:02Z");
        stream.observe_buff(&removal, bundle, &engine);
        assert_eq!(hit(&mut stream, 3).result.gain, ordinary.result.gain);
    }

    #[test]
    fn delayed_counter_requires_the_replayed_pull_itself() {
        let mut pull = ActivePull {
            token: Arc::new(()),
            start_observed_at: "2026-01-01T00:00:01Z".into(),
            start_ms: parse_rfc3339_ms("2026-01-01T00:00:01Z").unwrap(),
            end_ms: parse_rfc3339_ms("2026-01-01T00:00:05Z"),
            space_hash: "first".into(), schema_preset: None, hits: vec![],
            npc_no: Some(9), counters: None, stat_history: vec![],
            transport_gaps: 0, history_incomplete: false, overflow: false,
        };
        let snap = CumulativeCounterSnapshot {
            observed_at: "2026-01-01T00:00:41Z".into(), transport_record_ordinal: Some(7),
            npc_no: 9, time_cost_seconds: 4.0, actors: vec![],
        };
        let clock = json!({"source":{"sessionId":"sid"}, "npcNo":9, "spaceHash":"first",
            "startObservedAt":pull.start_observed_at, "endObservedAt":"2026-01-01T00:00:05Z"});
        assert!(same_saved_encounter("sid", &pull, &snap, &clock));
        assert!(!same_saved_encounter("other", &pull, &snap, &clock));
        pull.transport_gaps = 1;
        assert!(!same_saved_encounter("sid", &pull, &snap, &clock));
        pull.transport_gaps = 0;
        pull.end_ms = None;
        assert!(!same_saved_encounter("sid", &pull, &snap, &clock));
    }
}
