//! MessagePack payload decoders matching:
//! - `modules/parsing/events.cjs` (`statisticFromBytes`, `damageEventFromWrapper`)
//! - `tools/p1-rdps-damage-batch.cjs` (`normalizeSyncEnvelopes`, `damageEventsFromAreaSync`)
//! - `tools/p1-hp-text-evidence.cjs` (`hpTextEvidenceFromAreaSync`)
//! - `tools/p1-identity-names.cjs` (`namesFromMatchWrapper`)
//! - `tools/p1-settlement-details.cjs` (`decodeStatisticPayload`, `settlementFromObject`)

use anyhow::{anyhow, bail, Result};
use base64::Engine;
use rmpv::Value;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map as JsonMap, Value as JsonValue};
use std::collections::BTreeMap;
use std::io::Cursor;

use crate::wire::actor_hash;

pub const STATISTIC_METHOD_INDEX: i32 = 0x2e77db68;
pub const SINGLE_SYNC_METHOD: i32 = 1164740750;
pub const BATCH_SYNC_METHOD: i32 = 1000155338;
pub const MATCH_ROSTER_METHOD: i32 = 1376711304;
pub const BEHIT_WITHOUT_ANIM_SYNC_ID: i64 = 1792714907;
pub const HARM_TIP_SYNC_ID: i64 = 1480632566;
pub const HEAL_TIP_SYNC_ID: i64 = 880462235;

const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

fn decode_mp(bytes: &[u8]) -> Result<Value> {
    let mut cur = Cursor::new(bytes);
    let val = rmpv::decode::read_value(&mut cur)
        .map_err(|e| anyhow!("Invalid MessagePack payload: {e}"))?;
    Ok(val)
}

fn mp_key_to_string(k: &Value) -> Result<String> {
    match k {
        Value::String(s) => Ok(String::from_utf8_lossy(s.as_bytes()).to_string()),
        Value::Binary(b) => Ok(String::from_utf8_lossy(b).to_string()),
        Value::Integer(i) => {
            if let Some(u) = i.as_u64() {
                Ok(u.to_string())
            } else if let Some(s) = i.as_i64() {
                Ok(s.to_string())
            } else {
                bail!("Unsupported statistic integer key")
            }
        }
        _ => bail!("Unsupported statistic dictionary key"),
    }
}

fn mp_bytes(v: &Value) -> Option<&[u8]> {
    match v {
        Value::Binary(b) => Some(b.as_slice()),
        Value::String(s) => Some(s.as_bytes()),
        _ => None,
    }
}

fn mp_as_f64_nonneg_safe(v: &Value) -> Result<f64> {
    let x = match v {
        Value::Integer(i) => {
            if let Some(u) = i.as_u64() {
                u as f64
            } else if let Some(s) = i.as_i64() {
                if s < 0 {
                    bail!("Negative numeric field: {s}");
                }
                s as f64
            } else {
                bail!("Invalid integer")
            }
        }
        Value::F32(f) => *f as f64,
        Value::F64(f) => *f,
        _ => bail!("Expected numeric value"),
    };
    if !x.is_finite() || x < 0.0 || x > MAX_SAFE_INTEGER {
        bail!("Numeric value out of bounds: {x}");
    }
    Ok(x)
}

fn mp_as_i64(v: &Value) -> Result<i64> {
    match v {
        Value::Integer(i) => i
            .as_i64()
            .or_else(|| i.as_u64().and_then(|u| i64::try_from(u).ok()))
            .ok_or_else(|| anyhow!("Integer out of i64 range")),
        _ => bail!("Expected integer"),
    }
}

fn mp_map_get<'a>(entries: &'a [(Value, Value)], key: &str) -> Option<&'a Value> {
    for (k, v) in entries {
        if let Ok(ks) = mp_key_to_string(k) {
            if ks == key {
                return Some(v);
            }
        }
    }
    None
}

fn raw_event_value(v: &Value) -> JsonValue {
    match v {
        Value::Nil => JsonValue::Null,
        Value::Boolean(b) => JsonValue::Bool(*b),
        Value::Integer(i) => {
            if let Some(s) = i.as_i64() {
                if (-9_007_199_254_740_991..=9_007_199_254_740_991).contains(&s) {
                    json!(s)
                } else {
                    json!({"type": "integer64", "value": s.to_string()})
                }
            } else if let Some(u) = i.as_u64() {
                if u <= 9_007_199_254_740_991 {
                    json!(u)
                } else {
                    json!({"type": "integer64", "value": u.to_string()})
                }
            } else {
                JsonValue::Null
            }
        }
        Value::F32(f) => json!(*f),
        Value::F64(f) => json!(*f),
        Value::String(s) => json!({
            "type": "msgpack-string-bytes",
            "base64": base64::engine::general_purpose::STANDARD.encode(s.as_bytes())
        }),
        Value::Binary(b) => json!({
            "type": "msgpack-string-bytes",
            "base64": base64::engine::general_purpose::STANDARD.encode(b)
        }),
        Value::Array(arr) => JsonValue::Array(arr.iter().map(raw_event_value).collect()),
        Value::Map(entries) => {
            let mut m = JsonMap::new();
            for (k, val) in entries {
                if let Ok(ks) = mp_key_to_string(k) {
                    m.insert(ks, raw_event_value(val));
                }
            }
            JsonValue::Object(m)
        }
        Value::Ext(_, b) => json!({
            "type": "msgpack-ext-bytes",
            "base64": base64::engine::general_purpose::STANDARD.encode(b)
        }),
    }
}

fn mp_to_flag_string(v: &Value) -> String {
    match v {
        Value::Integer(i) => {
            if let Some(s) = i.as_i64() {
                s.to_string()
            } else if let Some(u) = i.as_u64() {
                u.to_string()
            } else {
                "0".into()
            }
        }
        Value::Nil => "null".into(),
        Value::Boolean(b) => b.to_string(),
        Value::F32(f) => f.to_string(),
        Value::F64(f) => f.to_string(),
        Value::String(s) => String::from_utf8_lossy(s.as_bytes()).to_string(),
        Value::Binary(b) => String::from_utf8_lossy(b).to_string(),
        _ => format!("{v}"),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatisticActor {
    pub id_hash: String,
    pub damage: f64,
    pub heal: f64,
    pub absorb_dmg: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CumulativeStatistic {
    pub npc_no: i64,
    pub stat_type: i64,
    pub time_cost_seconds: f64,
    pub actors: Vec<StatisticActor>,
}

#[derive(Debug, Clone)]
pub enum DecodedStatistic {
    Cumulative(CumulativeStatistic),
    DetailedSettlement(JsonValue),
}

pub fn decode_statistic(bytes: &[u8]) -> Result<DecodedStatistic> {
    let val = decode_mp(bytes)?;
    let Value::Array(arr) = val else {
        bail!("Unexpected statistic arguments");
    };
    if arr.len() != 1 {
        bail!("Unexpected statistic arguments");
    }
    let Value::Map(ref entries) = arr[0] else {
        bail!("Invalid statistic schema");
    };
    let stat_type = mp_map_get(entries, "stat_type")
        .ok_or_else(|| anyhow!("Invalid statistic schema (missing stat_type)"))
        .and_then(mp_as_i64)?;

    if stat_type == 2 {
        let settlement = settlement_from_map(entries)?;
        return Ok(DecodedStatistic::DetailedSettlement(settlement));
    }

    let time_cost = mp_map_get(entries, "time_cost")
        .ok_or_else(|| anyhow!("Invalid statistic schema (missing time_cost)"))
        .and_then(mp_as_f64_nonneg_safe)?;
    let npc_no = mp_map_get(entries, "npc_no")
        .ok_or_else(|| anyhow!("Invalid statistic schema (missing npc_no)"))
        .and_then(mp_as_i64)?;
    let Some(Value::Map(stat_map)) = mp_map_get(entries, "statistic") else {
        bail!("Invalid statistic schema (missing statistic map)");
    };
    let mut actors = Vec::with_capacity(stat_map.len());
    for (k, v) in stat_map {
        let id_bytes = mp_bytes(k).ok_or_else(|| anyhow!("Invalid statistic actor key"))?;
        let Value::Map(actor_entries) = v else {
            bail!("Invalid actor total object");
        };
        let damage = mp_map_get(actor_entries, "damage")
            .ok_or_else(|| anyhow!("Missing actor damage"))
            .and_then(mp_as_f64_nonneg_safe)?;
        let heal = mp_map_get(actor_entries, "heal")
            .ok_or_else(|| anyhow!("Missing actor heal"))
            .and_then(mp_as_f64_nonneg_safe)?;
        let absorb_dmg = mp_map_get(actor_entries, "absorb_dmg")
            .ok_or_else(|| anyhow!("Missing actor absorb_dmg"))
            .and_then(mp_as_f64_nonneg_safe)?;
        actors.push(StatisticActor {
            id_hash: actor_hash(id_bytes),
            damage,
            heal,
            absorb_dmg,
        });
    }
    Ok(DecodedStatistic::Cumulative(CumulativeStatistic {
        npc_no,
        stat_type,
        time_cost_seconds: time_cost,
        actors,
    }))
}

fn parse_settlement_totals(v: &Value) -> Result<(f64, f64, f64)> {
    let Value::Map(entries) = v else {
        bail!("Missing actor totals");
    };
    let damage = mp_map_get(entries, "damage")
        .ok_or_else(|| anyhow!("Invalid settlement total damage"))
        .and_then(mp_as_f64_nonneg_safe)?;
    let heal = mp_map_get(entries, "heal")
        .ok_or_else(|| anyhow!("Invalid settlement total heal"))
        .and_then(mp_as_f64_nonneg_safe)?;
    let absorb = mp_map_get(entries, "absorb_dmg")
        .ok_or_else(|| anyhow!("Invalid settlement total absorb_dmg"))
        .and_then(mp_as_f64_nonneg_safe)?;
    Ok((damage, heal, absorb))
}

fn parse_settlement_category(v: &Value) -> Result<(JsonValue, f64)> {
    let Value::Map(entries) = v else {
        bail!("Invalid target category");
    };
    let mut skills = Vec::new();
    let mut breakdown = JsonMap::new();
    let mut skill_total = 0.0f64;
    for (k, val) in entries {
        let key = mp_key_to_string(k)?;
        let amount = mp_as_f64_nonneg_safe(val)?;
        if !key.is_empty() && key.bytes().all(|b| b.is_ascii_digit()) {
            skill_total += amount;
            skills.push(json!({"skillId": key, "amount": amount}));
        } else {
            breakdown.insert(key, json!(amount));
        }
    }
    if !skill_total.is_finite() || skill_total > MAX_SAFE_INTEGER {
        bail!("Settlement skill total overflow");
    }
    Ok((
        json!({
            "skills": skills,
            "skillTotal": skill_total,
            "breakdown": breakdown,
            "breakdownPolicy": "Alternative breakdown of the same output; never added to skillTotal"
        }),
        skill_total,
    ))
}

fn parse_own_skill_details(details: Option<&Value>, counters: Option<&Value>) -> Result<JsonValue> {
    let mut targets = Vec::new();
    let mut skill_counters = Vec::new();

    if let Some(d_val) = details {
        let Value::Map(d_entries) = d_val else {
            bail!("Invalid own skill details");
        };
        for (tk, tv) in d_entries {
            let target_str = mp_key_to_string(tk)?;
            let Value::Map(t_entries) = tv else {
                bail!("Invalid own skill detail target");
            };
            let mut categories = JsonMap::new();
            for kind in ["damage", "heal", "absorb_dmg"] {
                if let Some(kv) = mp_map_get(t_entries, kind) {
                    let Value::Map(skill_entries) = kv else {
                        bail!("Invalid own skill detail category");
                    };
                    let mut skills = Vec::new();
                    for (sk, sv) in skill_entries {
                        let skill_id = mp_key_to_string(sk)?;
                        if skill_id.is_empty() || !skill_id.bytes().all(|b| b.is_ascii_digit()) {
                            bail!("Invalid own skill min/max/count");
                        }
                        let Value::Map(sm) = sv else {
                            bail!("Invalid own skill min/max/count");
                        };
                        let count = mp_map_get(sm, "count")
                            .ok_or_else(|| anyhow!("Invalid own skill count"))
                            .and_then(mp_as_i64)?;
                        let min = mp_map_get(sm, "min")
                            .ok_or_else(|| anyhow!("Invalid own skill min"))
                            .and_then(mp_as_f64_nonneg_safe)?;
                        let max = mp_map_get(sm, "max")
                            .ok_or_else(|| anyhow!("Invalid own skill max"))
                            .and_then(mp_as_f64_nonneg_safe)?;
                        if count < 0 || min > max {
                            bail!("Invalid own skill min/max/count");
                        }
                        skills.push(json!({"skillId": skill_id, "count": count, "min": min, "max": max}));
                    }
                    categories.insert(kind.into(), JsonValue::Array(skills));
                }
            }
            targets.push(json!({
                "targetActorHash": actor_hash(target_str.as_bytes()),
                "categories": categories
            }));
        }
    }

    if let Some(c_val) = counters {
        let Value::Map(c_entries) = c_val else {
            bail!("Invalid own skill counters");
        };
        for (sk, cv) in c_entries {
            let skill_id = mp_key_to_string(sk)?;
            let count = mp_as_i64(cv)?;
            if skill_id.is_empty() || !skill_id.bytes().all(|b| b.is_ascii_digit()) || count < 0 {
                bail!("Invalid own skill counter");
            }
            skill_counters.push(json!({"skillId": skill_id, "count": count}));
        }
    }

    Ok(json!({
        "targets": targets,
        "skillCounters": skill_counters,
        "perHit": false,
        "meaning": "Server per-skill min/max/count summary; counters retain server naming, not inferred casts or execution timestamps."
    }))
}

fn settlement_from_map(entries: &[(Value, Value)]) -> Result<JsonValue> {
    let time_cost = mp_map_get(entries, "time_cost")
        .ok_or_else(|| anyhow!("Invalid detailed settlement schema"))
        .and_then(mp_as_f64_nonneg_safe)?;
    let Some(Value::Map(combat_stat)) = mp_map_get(entries, "combat_stat") else {
        bail!("Invalid detailed settlement schema");
    };
    let mut actors = Vec::new();
    for (id_k, a_v) in combat_stat {
        let id = mp_key_to_string(id_k)?;
        if id.is_empty() {
            bail!("Invalid settlement actor");
        }
        let Value::Map(a_entries) = a_v else {
            bail!("Invalid settlement actor");
        };
        let Some(Value::Map(detail_entries)) = mp_map_get(a_entries, "combat_stat_detail") else {
            bail!("Invalid settlement actor");
        };
        let (tot_dmg, tot_heal, tot_abs) = mp_map_get(a_entries, "combat_stat")
            .ok_or_else(|| anyhow!("Missing actor totals"))
            .and_then(parse_settlement_totals)?;

        let mut targets = Vec::new();
        let mut sum_dmg = 0.0f64;
        let mut sum_heal = 0.0f64;
        let mut sum_abs = 0.0f64;
        for (tk, tv) in detail_entries {
            let target = mp_key_to_string(tk)?;
            if target.is_empty() {
                bail!("Invalid settlement target");
            }
            let Value::Map(t_entries) = tv else {
                bail!("Invalid settlement target");
            };
            let mut categories = JsonMap::new();
            for kind in ["damage", "heal", "absorb_dmg"] {
                if let Some(kv) = mp_map_get(t_entries, kind) {
                    let (cat_json, cat_sum) = parse_settlement_category(kv)?;
                    match kind {
                        "damage" => sum_dmg += cat_sum,
                        "heal" => sum_heal += cat_sum,
                        "absorb_dmg" => sum_abs += cat_sum,
                        _ => {}
                    }
                    categories.insert(kind.into(), cat_json);
                }
            }
            targets.push(json!({
                "targetActorHash": actor_hash(target.as_bytes()),
                "categories": categories
            }));
        }

        let own_skill_details = parse_own_skill_details(
            mp_map_get(a_entries, "own_skill_detail"),
            mp_map_get(a_entries, "own_skill_counter"),
        )?;

        actors.push(json!({
            "actorHash": actor_hash(id.as_bytes()),
            "totals": {"damage": tot_dmg, "heal": tot_heal, "absorb_dmg": tot_abs},
            "targets": targets,
            "targetSumResiduals": {
                "damage": tot_dmg - sum_dmg,
                "heal": tot_heal - sum_heal,
                "absorb_dmg": tot_abs - sum_abs
            },
            "ownSkillDetails": own_skill_details
        }));
    }
    if actors.is_empty() {
        bail!("Empty detailed settlement");
    }
    Ok(json!({
        "schemaVersion": 1,
        "kind": "server-detailed-settlement",
        "statType": 2,
        "timeCostSeconds": time_cost,
        "actors": actors,
        "resource": "HP-statistic-categories",
        "perHit": false,
        "limits": [
            "End settlement has no per-hit timestamp or buff snapshot.",
            "Numeric skill totals and hit-result breakdowns are alternative views, not additive.",
            "Damage totals may include self/friendly damage; target hostility must be established separately.",
            "absorb_dmg retains server naming; not treated as qi output.",
            "Boss identity is contextual unless explicitly present in the payload."
        ]
    }))
}

#[derive(Debug, Clone)]
pub struct NormalizedSyncItem {
    pub sync_id: i64,
    pub batch_index: Option<usize>,
    pub envelope_method: i32,
    pub inner_bytes: Vec<u8>,
    pub extra_bytes: Option<Vec<u8>>,
}

pub fn normalize_sync_envelopes(bytes: &[u8], method_index: i32) -> Result<Vec<NormalizedSyncItem>> {
    if method_index != SINGLE_SYNC_METHOD && method_index != BATCH_SYNC_METHOD {
        return Ok(Vec::new());
    }
    let args = decode_mp(bytes)?;
    let items: Vec<Value> = if method_index == SINGLE_SYNC_METHOD {
        vec![args]
    } else {
        let Value::Array(outer) = args else {
            bail!("Invalid batch sync envelope");
        };
        if outer.len() != 1 {
            bail!("Invalid batch sync envelope");
        }
        let Value::Array(inner) = outer.into_iter().next().unwrap() else {
            bail!("Invalid batch sync envelope");
        };
        if inner.len() > 4096 {
            bail!("Batch sync size limit exceeded");
        }
        inner
    };

    let mut out = Vec::with_capacity(items.len());
    for (idx, item) in items.into_iter().enumerate() {
        let Value::Array(elems) = item else {
            bail!("Invalid sync item at batch index {idx}");
        };
        if elems.len() < 2 || elems.len() > 3 {
            bail!("Invalid sync item at batch index {idx}");
        }
        let sync_id = mp_as_i64(&elems[0])?;
        let inner = mp_bytes(&elems[1])
            .ok_or_else(|| anyhow!("Invalid sync item at batch index {idx}"))?
            .to_vec();
        let extra = if method_index == BATCH_SYNC_METHOD {
            if elems.len() != 3 {
                bail!("Invalid batch extra payload at index {idx}");
            }
            let e = mp_bytes(&elems[2])
                .ok_or_else(|| anyhow!("Invalid batch extra payload at index {idx}"))?
                .to_vec();
            Some(e)
        } else if elems.len() == 3 {
            mp_bytes(&elems[2]).map(|b| b.to_vec())
        } else {
            None
        };
        out.push(NormalizedSyncItem {
            sync_id,
            batch_index: if method_index == BATCH_SYNC_METHOD {
                Some(idx)
            } else {
                None
            },
            envelope_method: method_index,
            inner_bytes: inner,
            extra_bytes: extra,
        });
    }
    Ok(out)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecodedDamageEvent {
    pub event_kind: String,
    pub sync_id: i64,
    pub source_actor_hash: String,
    pub target_actor_hash: Option<String>,
    pub amount: f64,
    pub hurt: f64,
    pub raw_skill_id: JsonValue,
    pub raw_calcpoint_id: JsonValue,
    pub strength: JsonValue,
    pub absorbed_heal: JsonValue,
    pub damage_flags: String,
    pub behit_param: String,
    pub server_timestamp: Option<f64>,
    pub timestamp_basis: String,
    pub semantic_status: String,
    pub sync_sub_index: Option<usize>,
    pub envelope_method: i32,
}

#[derive(Debug, Clone)]
pub struct RejectedSyncItem {
    pub sync_id: Option<i64>,
    pub sync_sub_index: Option<usize>,
    pub reason: String,
}

#[derive(Debug, Clone, Default)]
pub struct DamageSyncResult {
    pub events: Vec<DecodedDamageEvent>,
    pub rejected: Vec<RejectedSyncItem>,
}

pub fn damage_events_from_area_sync(
    bytes: &[u8],
    target_actor_hash: Option<&str>,
    method_index: i32,
) -> DamageSyncResult {
    if method_index != SINGLE_SYNC_METHOD && method_index != BATCH_SYNC_METHOD {
        return DamageSyncResult::default();
    }
    let args = match decode_mp(bytes) {
        Ok(v) => v,
        Err(e) => {
            return DamageSyncResult {
                events: Vec::new(),
                rejected: vec![RejectedSyncItem {
                    sync_id: None,
                    sync_sub_index: None,
                    reason: format!("Invalid outer MessagePack: {e}"),
                }],
            };
        }
    };
    let items: Vec<Value> = if method_index == SINGLE_SYNC_METHOD {
        vec![args]
    } else {
        match args {
            Value::Array(mut outer) if outer.len() == 1 => match outer.pop().unwrap() {
                Value::Array(inner) if inner.len() <= 4096 => inner,
                _ => {
                    return DamageSyncResult {
                        events: Vec::new(),
                        rejected: vec![RejectedSyncItem {
                            sync_id: None,
                            sync_sub_index: None,
                            reason: "Invalid or oversized batch envelope".into(),
                        }],
                    };
                }
            },
            _ => {
                return DamageSyncResult {
                    events: Vec::new(),
                    rejected: vec![RejectedSyncItem {
                        sync_id: None,
                        sync_sub_index: None,
                        reason: "Invalid or oversized batch envelope".into(),
                    }],
                };
            }
        }
    };

    let mut result = DamageSyncResult::default();
    for (i, item) in items.into_iter().enumerate() {
        let sync_sub_index = if method_index == BATCH_SYNC_METHOD {
            Some(i)
        } else {
            None
        };
        let parse_one = || -> Result<Option<DecodedDamageEvent>> {
            let Value::Array(elems) = item else {
                bail!("Invalid sync item");
            };
            if elems.len() < 2 || elems.len() > 3 {
                bail!("Invalid sync item");
            }
            let sync_id = mp_as_i64(&elems[0])?;
            let inner = mp_bytes(&elems[1]).ok_or_else(|| anyhow!("Invalid sync item"))?;
            if method_index == BATCH_SYNC_METHOD && (elems.len() != 3 || mp_bytes(&elems[2]).is_none())
            {
                bail!("Invalid batch extra payload");
            }
            if sync_id != BEHIT_WITHOUT_ANIM_SYNC_ID {
                return Ok(None);
            }
            let d_val = decode_mp(inner)?;
            let Value::Array(d) = d_val else {
                bail!("Unrecognized BehitWithoutAnim argument layout");
            };
            if d.len() != 17 {
                bail!("Unrecognized BehitWithoutAnim argument layout");
            }
            let amount = mp_as_f64_nonneg_safe(&d[0])
                .map_err(|_| anyhow!("Unsupported numeric damage event field 0"))?;
            let hurt = mp_as_f64_nonneg_safe(&d[1])
                .map_err(|_| anyhow!("Unsupported numeric damage event field 1"))?;
            let src_bytes = mp_bytes(&d[2]).ok_or_else(|| anyhow!("Damage event source ID missing"))?;
            if src_bytes.is_empty() {
                bail!("Damage event source ID missing");
            }
            Ok(Some(DecodedDamageEvent {
                event_kind: "server_behit_without_anim".into(),
                sync_id,
                source_actor_hash: actor_hash(src_bytes),
                target_actor_hash: target_actor_hash.map(|s| s.to_string()),
                amount,
                hurt,
                raw_skill_id: raw_event_value(&d[3]),
                raw_calcpoint_id: raw_event_value(&d[4]),
                strength: raw_event_value(&d[8]),
                absorbed_heal: raw_event_value(&d[11]),
                damage_flags: mp_to_flag_string(&d[14]),
                behit_param: mp_to_flag_string(&d[13]),
                server_timestamp: None,
                timestamp_basis: "packet_capture_completion; not server event time".into(),
                semantic_status: "static BEHIT_ARGS mapping and one solo sample conservation; completeness beyond sample unverified".into(),
                sync_sub_index,
                envelope_method: method_index,
            }))
        };
        match parse_one() {
            Ok(Some(ev)) => result.events.push(ev),
            Ok(None) => {}
            Err(e) => result.rejected.push(RejectedSyncItem {
                sync_id: None,
                sync_sub_index,
                reason: e.to_string(),
            }),
        }
    }
    result
}

#[derive(Debug, Clone, Default)]
pub struct HpTextResult {
    pub events: Vec<JsonValue>,
    pub rejected: Vec<RejectedSyncItem>,
}

pub fn hp_text_evidence_from_area_sync(
    bytes: &[u8],
    target_actor_hash: Option<&str>,
    method_index: i32,
) -> HpTextResult {
    let mut res = HpTextResult::default();
    let envelopes = match normalize_sync_envelopes(bytes, method_index) {
        Ok(v) => v,
        Err(e) => {
            res.rejected.push(RejectedSyncItem {
                sync_id: None,
                sync_sub_index: None,
                reason: format!("Invalid sync carrier: {e}"),
            });
            return res;
        }
    };
    for item in envelopes {
        if item.sync_id != HARM_TIP_SYNC_ID && item.sync_id != HEAL_TIP_SYNC_ID {
            continue;
        }
        let parse_tip = || -> Result<JsonValue> {
            let Value::Array(args) = decode_mp(&item.inner_bytes)? else {
                bail!("Invalid number-tip payload");
            };
            if args.len() != 2 && args.len() != 3 {
                bail!("Invalid number-tip payload");
            }
            let amount = mp_as_f64_nonneg_safe(&args[0])?;
            let src_hash = match &args[1] {
                Value::Nil => None,
                Value::String(s) if s.as_bytes().is_empty() => None,
                Value::Binary(b) if b.is_empty() => None,
                Value::String(s) => Some(actor_hash(s.as_bytes())),
                Value::Binary(b) => Some(actor_hash(b)),
                _ => bail!("Number-tip source ID must be bytes/string"),
            };
            let raw_skill_id = if args.len() == 3 {
                let id_i = mp_as_i64(&args[2])
                    .map_err(|_| anyhow!("Number-tip skill ID must be an exact integer"))?;
                Some(id_i.to_string())
            } else {
                None
            };
            let mut reason: Option<i64> = None;
            if let Some(ref extra_bytes) = item.extra_bytes {
                if !extra_bytes.is_empty() {
                    if let Ok(Value::Map(m)) = decode_mp(extra_bytes) {
                        if let Some(rv) = mp_map_get(&m, "reason") {
                            if let Ok(ri) = mp_as_i64(rv) {
                                reason = Some(ri);
                            }
                        }
                    }
                }
            }
            Ok(json!({
                "schemaVersion": 1,
                "kind": if item.sync_id == HARM_TIP_SYNC_ID { "hp-harm-number-tip" } else { "hp-heal-number-tip" },
                "sourceActorHash": src_hash,
                "targetActorHash": target_actor_hash,
                "amount": amount,
                "rawSkillId": raw_skill_id,
                "skillIdPresent": args.len() == 3,
                "argumentCount": args.len(),
                "reason": reason,
                "syncId": item.sync_id,
                "syncSubIndex": item.batch_index,
                "envelopeMethod": method_index,
                "resource": "hp",
                "fullDamageEvent": false,
                "attributionReady": false,
                "includeInDps": false,
                "recipientCoverage": "Direct damage to ordinary NPC is source-client-only; captured recipient does not imply team coverage",
                "semanticEvidence": "Exact shipped SyncHarmtext registration and behit_base direct_damage two-argument sender; display notification only, execution clock/damage flags/deduplication versus Behit not validated"
            }))
        };
        match parse_tip() {
            Ok(ev) => res.events.push(ev),
            Err(e) => res.rejected.push(RejectedSyncItem {
                sync_id: Some(item.sync_id),
                sync_sub_index: item.batch_index,
                reason: e.to_string(),
            }),
        }
    }
    res
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IdentityRow {
    pub id_hash: String,
    pub name: String,
    pub name_source: String,
    pub identity_evidence: JsonValue,
}

pub fn names_from_match_wrapper(bytes: &[u8], method_index: i32) -> Result<Vec<IdentityRow>> {
    if method_index != MATCH_ROSTER_METHOD {
        return Ok(Vec::new());
    }
    let Value::Array(a) = decode_mp(bytes)? else {
        return Ok(Vec::new());
    };
    if a.len() != 3 || mp_as_i64(&a[0]).ok() != Some(3) || mp_as_i64(&a[1]).ok() != Some(0) {
        return Ok(Vec::new());
    }
    let Value::Map(ref outer) = a[2] else {
        return Ok(Vec::new());
    };
    let Some(Value::Map(players)) = mp_map_get(outer, "players_data") else {
        return Ok(Vec::new());
    };
    let mut rows = Vec::new();
    let mut ordered = BTreeMap::new();
    for (k, v) in players {
        let Ok(id) = mp_key_to_string(k) else {
            continue;
        };
        if id.is_empty() {
            continue;
        }
        let Value::Map(p_entries) = v else {
            continue;
        };
        let Some(pid_v) = mp_map_get(p_entries, "pid") else {
            continue;
        };
        let Ok(pid) = mp_key_to_string(pid_v) else {
            continue;
        };
        if pid != id {
            continue;
        }
        let Some(nick_v) = mp_map_get(p_entries, "nickname") else {
            continue;
        };
        let Some(nick_bytes) = mp_bytes(nick_v) else {
            continue;
        };
        let Ok(nickname) = std::str::from_utf8(nick_bytes) else {
            continue;
        };
        if nickname.trim().is_empty()
            || nickname.len() > 256
            || nickname.chars().any(|c| (c as u32) < 32 || (c as u32) == 127)
        {
            continue;
        }
        ordered.insert(id, nickname.to_string());
    }
    for (id, nickname) in ordered {
        rows.push(IdentityRow {
            id_hash: actor_hash(id.as_bytes()),
            name: nickname,
            name_source: "wire.match.players_data.nickname".into(),
            identity_evidence: json!({
                "methodIndex": MATCH_ROSTER_METHOD,
                "argumentPath": "args[2].players_data[pid].nickname",
                "pidEqualsDictionaryKey": true
            }),
        });
    }
    Ok(rows)
}
