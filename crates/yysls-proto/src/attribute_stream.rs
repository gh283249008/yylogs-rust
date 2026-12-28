//! Receive-time numeric attribute projection matching `tools/p1_attribute_stream.py`.
//! Handles salted XOR-64 IEEE-754 float64 attributes, atomic initial snapshot salt binding,
//! direct literal resources (`SELF_HP_SHIELD`, `TOTAL_HP_SHIELD`, `COMBAT_RESOURCE_53`, `CONTROLLED`),
//! and legacy `supplemental-index-names.json` scoped strictly to its recorded session ID.

use anyhow::{bail, Result};
use serde::Deserialize;
use serde_json::{json, Value as JsonValue};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use yysls_config::schema_profiles::{LoadedSchemaDictionary, LEGACY_INDEX_SHA};

use crate::buff_stream::{prop_value_to_elem, PathElem};
use crate::wire::{
    actor_hash, AoiGuid, AoiProp, AreaMessage, GateClientMessage, PropDict, PropItem, PropValue,
    SpaceData,
};

pub const SUPPLEMENT_SHA: &str =
    "99d39fc6da4f13fb35bf976e74ba371e8eac29a09bce0e47a554c2652842f853";

pub const TRACKED_FIELDS: &[&str] = &[
    "W_DEF",
    "W_ATK_PEN_RDC",
    "W_ATK_PEN",
    "CORRECTABLE_W_ATK_PEN_RDC",
    "CORRECTABLE_W_ATK_PEN",
    "ATK_PEN_CORRECT_PARA",
    "MIN_W_ATK",
    "MAX_W_ATK",
    "W_ATK_IGR",
    "W_ATK_IGR_RDC",
    "W_ATK_SCALE",
    "W_DEF_SCALE",
    "PRO_DEF_A",
    "PRO_DEF_B",
    "PRO_DEF_C",
    "PRO_DEF_D",
    "PRO_DEF_E",
    "HP",
    "HP_MAX",
    "SELF_HP_SHIELD",
    "TOTAL_HP_SHIELD",
    "COMBAT_RESOURCE_53",
    "CONTROLLED",
    "FINAL_EFFECTIVE_CRI_PROB",
    "FINAL_EFFECTIVE_BASH_PROB",
];

pub fn decode_salted_float64(value: i64, salt: i64) -> Result<f64> {
    if value == 0 {
        return Ok(0.0);
    }
    let bits = (value as u64) ^ (salt as u64);
    let result = f64::from_le_bytes(bits.to_le_bytes());
    if !result.is_finite() {
        bail!("nonfinite_decoded_attribute");
    }
    Ok(result)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SupplementFile {
    schema_preset: usize,
    base_index_names_sha256: String,
    same_session_id: String,
    rows: Vec<SupplementRow>,
}

#[derive(Debug, Deserialize)]
struct SupplementRow {
    index: u32,
    name: String,
}

#[derive(Debug, Clone)]
struct ActorAttrState {
    salt: Option<i64>,
    generation: u64,
    fields: BTreeSet<String>,
}

#[derive(Debug, Clone)]
struct AttrRow {
    target_actor_hash: Option<String>,
    target_class: Option<String>,
    initial: bool,
    path: Vec<PathElem>,
    oper: Option<u32>,
    has_value: bool,
    value: Option<PathElem>,
    wire_value_kind: Option<&'static str>,
    direct_resource: bool,
}

#[derive(Debug, Clone, Default)]
pub struct AttrProvenance {
    pub session_id: Option<String>,
    pub observed_at: Option<String>,
    pub record_ordinal: Option<u64>,
}

pub struct AttributeStream {
    base_names: HashMap<u32, String>,
    names: HashMap<u32, String>,
    supplement_names: HashMap<u32, String>,
    supplement_session: String,
    max_actors: usize,
    guids: HashMap<u64, String>,
    classes: HashMap<String, String>,
    states: HashMap<String, ActorAttrState>,
    counts: BTreeMap<String, usize>,
    invalidations: Vec<JsonValue>,
    pub generation_sequence: u64,
    pub session: Option<String>,
    pub last_ordinal: Option<u64>,
    pub revision: u64,
    pub pending_invalidations: Vec<JsonValue>,
    tracked_set: HashSet<&'static str>,
}

impl AttributeStream {
    pub fn new(
        resource_root: &Path,
        schema: &LoadedSchemaDictionary,
        max_actors: usize,
    ) -> Result<Self> {
        let supp_path = resource_root.join("evidence/p1/rdps-rules/supplemental-index-names.json");
        let supp_bytes = std::fs::read(&supp_path)?;
        let sha = hex::encode(Sha256::digest(&supp_bytes));
        if sha != SUPPLEMENT_SHA {
            bail!("Attribute schema supplement evidence changed");
        }
        let supp: SupplementFile = serde_json::from_slice(&supp_bytes)?;
        if supp.schema_preset != 10012 || supp.base_index_names_sha256 != LEGACY_INDEX_SHA {
            bail!("Attribute schema supplement base mismatch");
        }
        let mut supplement_names = HashMap::new();
        if schema.sha256.eq_ignore_ascii_case(LEGACY_INDEX_SHA) {
            for r in supp.rows {
                if let Some(existing) = schema.by_index.get(&r.index) {
                    if existing != &r.name {
                        bail!("Attribute schema supplement conflicts with base");
                    }
                }
                supplement_names.insert(r.index, r.name);
            }
        }
        Ok(Self {
            base_names: schema.by_index.clone(),
            names: schema.by_index.clone(),
            supplement_names,
            supplement_session: supp.same_session_id,
            max_actors: max_actors.max(1),
            guids: HashMap::new(),
            classes: HashMap::new(),
            states: HashMap::new(),
            counts: BTreeMap::new(),
            invalidations: Vec::new(),
            generation_sequence: 0,
            session: None,
            last_ordinal: None,
            revision: 0,
            pending_invalidations: Vec::new(),
            tracked_set: TRACKED_FIELDS.iter().copied().collect(),
        })
    }

    fn value_elem(&self, v: &PropValue) -> Option<PathElem> {
        if let Some(ref b) = v.svalue {
            if b.as_slice() == b"self_hp_shield"
                || b.as_slice() == b"hp_shield"
                || b.as_slice() == b"53"
            {
                return Some(PathElem::Str(String::from_utf8_lossy(b).to_string()));
            }
        }
        prop_value_to_elem(v, &self.names)
    }

    pub fn invalidate(&mut self, reason: &str, actor: Option<&str>) {
        self.pending_invalidations.push(json!({
            "status": "invalidated",
            "targetActorHash": actor,
            "reason": reason,
            "attribute": JsonValue::Null
        }));
        self.generation_sequence += 1;
        match actor {
            None => self.states.clear(),
            Some(a) => {
                self.states.remove(a);
            }
        }
        if reason.starts_with("observed_aoi_") || reason == "guid_rebound" {
            match actor {
                None => {
                    self.guids.clear();
                    self.classes.clear();
                }
                Some(a) => {
                    self.guids.retain(|_, v| v != a);
                    self.classes.remove(a);
                }
            }
        }
        self.revision += 1;
        *self.counts.entry(format!("invalidation:{reason}")).or_insert(0) += 1;
        self.invalidations.push(json!({
            "reason": reason,
            "actorHash": actor
        }));
        if self.invalidations.len() > 100 {
            let drop_n = self.invalidations.len() - 100;
            self.invalidations.drain(0..drop_n);
        }
    }

    fn capacity_reset(&mut self) {
        self.invalidate("identity_capacity", None);
        self.guids.clear();
        self.classes.clear();
    }

    fn ensure_session(&mut self, session_id: Option<&str>) {
        if let Some(sid) = session_id {
            if self.session.as_deref() != Some(sid) {
                self.invalidate("session_boundary", None);
                self.guids.clear();
                self.classes.clear();
                self.session = Some(sid.to_string());
                self.last_ordinal = None;
                self.names = self.base_names.clone();
                if sid == self.supplement_session {
                    for (&k, v) in &self.supplement_names {
                        self.names.insert(k, v.clone());
                    }
                }
            }
        }
    }

    fn ensure_actor_state(&mut self, actor: &str) -> &mut ActorAttrState {
        if !self.states.contains_key(actor) && self.states.len() >= self.max_actors {
            self.capacity_reset();
        }
        let gen = self.generation_sequence;
        self.states
            .entry(actor.to_string())
            .or_insert_with(|| ActorAttrState {
                salt: None,
                generation: gen,
                fields: BTreeSet::new(),
            })
    }

    fn record_guid_id(&mut self, guid: u64, id: &[u8], class_name: Option<&[u8]>) {
        if id.is_empty() {
            return;
        }
        let actor = actor_hash(id);
        if let Some(prev) = self.guids.get(&guid).cloned() {
            if prev != actor {
                self.invalidate("guid_rebound", Some(&prev));
            }
        }
        if (!self.guids.contains_key(&guid) && self.guids.len() >= self.max_actors)
            || (!self.classes.contains_key(&actor) && self.classes.len() >= self.max_actors)
            || (!self.states.contains_key(&actor) && self.states.len() >= self.max_actors)
        {
            self.capacity_reset();
        }
        self.guids.insert(guid, actor.clone());
        if let Some(cn) = class_name {
            self.classes
                .insert(actor, String::from_utf8_lossy(cn).to_string());
        }
    }

    fn scan_ids_aoi_guid(&mut self, ag: &AoiGuid) {
        for &g in &ag.leave {
            if let Some(actor) = self.guids.get(&g).cloned() {
                self.invalidate("observed_aoi_leave", Some(&actor));
            }
        }
        for &g in &ag.remove {
            if let Some(actor) = self.guids.get(&g).cloned() {
                self.invalidate("observed_aoi_remove", Some(&actor));
            }
        }
        if let Some(ref d) = ag.dist_aoi {
            for item in &d.aois {
                self.record_guid_id(item.guid, &item.id, None);
            }
        }
    }

    fn scan_ids_prop_item(&mut self, item: &PropItem) {
        if let Some(ref d) = item.dict {
            for sub in &d.item {
                self.scan_ids_prop_item(sub);
            }
        }
        if let Some(ref am) = item.msg {
            self.scan_ids_area_msg(am);
        }
    }

    fn scan_ids_area_msg(&mut self, am: &AreaMessage) {
        if let (Some(g), Some(ref id)) = (am.guid, &am.id) {
            self.record_guid_id(g, id, None);
        }
        if let Some(ref p) = am.param {
            self.scan_ids_prop_item(p);
        }
    }

    fn scan_ids_aoi_prop(&mut self, ap: &AoiProp) {
        for p in &ap.props {
            self.scan_ids_prop_item(p);
        }
    }

    fn scan_ids_msg(&mut self, msg: &GateClientMessage) {
        match msg {
            GateClientMessage::AoiGuid(ag) => self.scan_ids_aoi_guid(ag),
            GateClientMessage::AoiProp(ap) => self.scan_ids_aoi_prop(ap),
            GateClientMessage::AreaMessage(am) => self.scan_ids_area_msg(am),
            GateClientMessage::AreaCreateEntityMsg(ace) => {
                self.record_guid_id(ace.guid, &ace.id, Some(&ace.name));
                if let Some(ref p) = ace.param {
                    self.scan_ids_prop_item(p);
                }
                if let Some(ref ap) = ace.props {
                    self.scan_ids_aoi_prop(ap);
                }
            }
            GateClientMessage::SpaceData(sd) => {
                if let Some(ref k) = sd.key {
                    self.scan_ids_prop_item(k);
                }
                if let Some(ref v) = sd.value {
                    self.scan_ids_prop_item(v);
                }
                if let Some(ref d) = sd.dict {
                    for sub in &d.item {
                        self.scan_ids_prop_item(sub);
                    }
                }
            }
            _ => {}
        }
    }

    fn walk_prop_item(
        &self,
        item: &PropItem,
        parent_path: &[PathElem],
        mut actor: Option<String>,
        initial: bool,
        rows: &mut Vec<AttrRow>,
    ) {
        if let Some(ref eid) = item.eid {
            if !eid.is_empty() {
                actor = Some(actor_hash(eid));
            }
        }
        let mut path: Vec<PathElem> = if !item.path.is_empty() {
            item.path
                .iter()
                .filter_map(|x| self.value_elem(x))
                .collect()
        } else {
            parent_path.to_vec()
        };
        if let Some(ref name) = item.name {
            if let Some(ne) = self.value_elem(name) {
                path.push(ne);
            }
        }

        let direct_field: Option<&'static str> =
            if path.len() == 2 && path[0].as_str() == Some("buffs_data") {
                match path[1].as_str() {
                    Some("self_hp_shield") => Some("SELF_HP_SHIELD"),
                    Some("hp_shield") => Some("TOTAL_HP_SHIELD"),
                    _ => None,
                }
            } else if path.len() == 3
                && path[0].as_str() == Some("attr")
                && path[1].as_str() == Some("dynamic_attr")
                && (path[2].as_str() == Some("53") || path[2].as_int() == Some(53))
            {
                Some("COMBAT_RESOURCE_53")
            } else if path.len() == 3
                && path[0].as_str() == Some("buffs_data")
                && path[1].as_str() == Some("buff_ctrl")
                && path[2].as_str() == Some("bid")
            {
                Some("CONTROLLED")
            } else {
                None
            };

        let has_dict = item.dict.is_some();
        if path.len() == 1 && path[0].as_str() == Some("buffs_data") && !initial && !has_dict {
            for f in ["SELF_HP_SHIELD", "TOTAL_HP_SHIELD", "CONTROLLED"] {
                rows.push(AttrRow {
                    target_actor_hash: actor.clone(),
                    target_class: None,
                    initial: false,
                    path: vec![PathElem::Str("attr".into()), PathElem::Str(f.into())],
                    oper: item.oper,
                    has_value: false,
                    value: None,
                    wire_value_kind: None,
                    direct_resource: true,
                });
            }
        }
        if path.len() == 2 && !initial && !has_dict {
            if path[0].as_str() == Some("attr") && path[1].as_str() == Some("dynamic_attr") {
                rows.push(AttrRow {
                    target_actor_hash: actor.clone(),
                    target_class: None,
                    initial: false,
                    path: vec![
                        PathElem::Str("attr".into()),
                        PathElem::Str("COMBAT_RESOURCE_53".into()),
                    ],
                    oper: item.oper,
                    has_value: false,
                    value: None,
                    wire_value_kind: None,
                    direct_resource: true,
                });
            } else if path[0].as_str() == Some("buffs_data")
                && path[1].as_str() == Some("buff_ctrl")
            {
                rows.push(AttrRow {
                    target_actor_hash: actor.clone(),
                    target_class: None,
                    initial: false,
                    path: vec![
                        PathElem::Str("attr".into()),
                        PathElem::Str("CONTROLLED".into()),
                    ],
                    oper: item.oper,
                    has_value: false,
                    value: None,
                    wire_value_kind: None,
                    direct_resource: true,
                });
            }
        }

        if direct_field.is_some()
            || (!path.is_empty() && path[0].as_str() == Some("attr") && path.len() <= 2)
        {
            let emitted_path = if let Some(df) = direct_field {
                vec![PathElem::Str("attr".into()), PathElem::Str(df.into())]
            } else {
                path.clone()
            };
            rows.push(AttrRow {
                target_actor_hash: actor.clone(),
                target_class: actor.as_ref().and_then(|a| self.classes.get(a).cloned()),
                initial,
                path: emitted_path,
                oper: item.oper,
                has_value: item.value.is_some(),
                value: item.value.as_ref().and_then(|v| self.value_elem(v)),
                wire_value_kind: item.value.as_ref().and_then(|v| v.first_field),
                direct_resource: direct_field.is_some(),
            });
        }

        if let Some(ref d) = item.dict {
            self.walk_prop_dict(d, &path, actor.clone(), initial, rows);
        }
        if let Some(ref am) = item.msg {
            self.walk_area_msg(am, &path, actor, initial, rows);
        }
    }

    fn walk_prop_dict(
        &self,
        d: &PropDict,
        parent_path: &[PathElem],
        actor: Option<String>,
        initial: bool,
        rows: &mut Vec<AttrRow>,
    ) {
        for sub in &d.item {
            self.walk_prop_item(sub, parent_path, actor.clone(), initial, rows);
        }
    }

    fn walk_area_msg(
        &self,
        am: &AreaMessage,
        parent_path: &[PathElem],
        mut actor: Option<String>,
        initial: bool,
        rows: &mut Vec<AttrRow>,
    ) {
        if let Some(g) = am.guid {
            if let Some(a) = self.guids.get(&g) {
                actor = Some(a.clone());
            }
        }
        if let Some(ref p) = am.param {
            self.walk_prop_item(p, parent_path, actor, initial, rows);
        }
    }

    fn walk_aoi_prop(
        &self,
        ap: &AoiProp,
        parent_path: &[PathElem],
        mut actor: Option<String>,
        initial: bool,
        rows: &mut Vec<AttrRow>,
    ) {
        if let Some(g) = ap.guid {
            if let Some(a) = self.guids.get(&g) {
                actor = Some(a.clone());
            }
        }
        for p in &ap.props {
            self.walk_prop_item(p, parent_path, actor.clone(), initial, rows);
        }
    }

    fn walk_space_data(&self, sd: &SpaceData, rows: &mut Vec<AttrRow>) {
        if let Some(ref k) = sd.key {
            self.walk_prop_item(k, &[], None, false, rows);
        }
        if let Some(ref v) = sd.value {
            self.walk_prop_item(v, &[], None, false, rows);
        }
        if let Some(ref d) = sd.dict {
            self.walk_prop_dict(d, &[], None, false, rows);
        }
    }

    pub fn consume(&mut self, msg: &GateClientMessage, prov: &AttrProvenance) -> Vec<JsonValue> {
        self.pending_invalidations.clear();
        self.ensure_session(prov.session_id.as_deref());
        self.scan_ids_msg(msg);

        let mut rows = Vec::new();
        match msg {
            GateClientMessage::AoiProp(ap) => {
                self.walk_aoi_prop(ap, &[], None, false, &mut rows);
            }
            GateClientMessage::AreaMessage(am) => {
                self.walk_area_msg(am, &[], None, false, &mut rows);
            }
            GateClientMessage::AreaCreateEntityMsg(ace) => {
                let actor = if !ace.id.is_empty() {
                    Some(actor_hash(&ace.id))
                } else {
                    self.guids.get(&ace.guid).cloned()
                };
                if let Some(ref act) = actor {
                    rows.push(AttrRow {
                        target_actor_hash: Some(act.clone()),
                        target_class: None,
                        initial: true,
                        path: Vec::new(),
                        oper: None,
                        has_value: false,
                        value: None,
                        wire_value_kind: None,
                        direct_resource: false,
                    });
                }
                if let Some(ref p) = ace.param {
                    self.walk_prop_item(p, &[], actor.clone(), true, &mut rows);
                }
                if let Some(ref ap) = ace.props {
                    self.walk_aoi_prop(ap, &[], actor, true, &mut rows);
                }
            }
            GateClientMessage::SpaceData(sd) => {
                self.walk_space_data(sd, &mut rows);
            }
            _ => {}
        }

        let events = self.consume_rows(&rows, prov);
        let mut combined = std::mem::take(&mut self.pending_invalidations);
        combined.extend(events);
        combined
    }

    fn consume_rows(&mut self, rows: &[AttrRow], prov: &AttrProvenance) -> Vec<JsonValue> {
        self.ensure_session(prov.session_id.as_deref());
        if let Some(ord) = prov.record_ordinal {
            if self.last_ordinal.is_some_and(|prev| ord <= prev) {
                self.invalidate("nonmonotonic_record", None);
                return Vec::new();
            }
            self.last_ordinal = Some(ord);
        }

        // Atomic initial snapshots: collect all initial actors and bind their unique salt first
        let mut initial_actors: BTreeSet<String> = BTreeSet::new();
        for r in rows {
            if r.initial {
                if let Some(ref act) = r.target_actor_hash {
                    initial_actors.insert(act.clone());
                }
            }
        }
        for actor in initial_actors {
            self.invalidate("initial_snapshot", Some(&actor));
            let mut salt_keys: HashSet<i64> = HashSet::new();
            let mut invalid_salt = false;
            for r in rows {
                if r.initial
                    && r.target_actor_hash.as_deref() == Some(actor.as_str())
                    && r.path.len() == 2
                    && r.path[0].as_str() == Some("attr")
                    && r.path[1].as_str() == Some("salt")
                    && r.has_value
                {
                    match r.value {
                        Some(PathElem::Int(sv)) => {
                            salt_keys.insert(sv);
                        }
                        _ => {
                            invalid_salt = true;
                        }
                    }
                }
            }
            let st = self.ensure_actor_state(&actor);
            if invalid_salt {
                *self.counts.entry("invalid_initial_salt".into()).or_insert(0) += 1;
            } else if salt_keys.len() == 1 {
                st.salt = salt_keys.into_iter().next();
            } else if salt_keys.len() > 1 {
                *self.counts.entry("ambiguous_initial_salt".into()).or_insert(0) += 1;
            }
        }

        let mut output = Vec::new();
        for r in rows {
            if r.path.is_empty() || r.path[0].as_str() != Some("attr") {
                continue;
            }
            if r.path.len() == 1 && !r.initial {
                self.invalidate(
                    "unresolved_attribute_container_operation",
                    r.target_actor_hash.as_deref(),
                );
                continue;
            }
            if r.path.len() != 2 {
                continue;
            }
            let Some(field) = r.path[1].as_str() else {
                continue;
            };
            if field != "salt" && !self.tracked_set.contains(field) {
                continue;
            }
            if field == "salt" {
                if r.initial {
                    continue;
                }
                self.invalidate("salt_update", r.target_actor_hash.as_deref());
                if let Some(ref act) = r.target_actor_hash {
                    if r.has_value && r.oper == Some(7) {
                        if let Some(PathElem::Int(sv)) = r.value {
                            let st = self.ensure_actor_state(act);
                            st.salt = Some(sv);
                        } else {
                            *self.counts.entry("invalid_salt_update".into()).or_insert(0) += 1;
                        }
                    } else {
                        let _ = self.ensure_actor_state(act);
                    }
                }
                continue;
            }

            let (salt_gen, salt_val) = if let Some(ref act) = r.target_actor_hash {
                let st = self.ensure_actor_state(act);
                (Some(st.generation), st.salt)
            } else {
                (None, None)
            };

            let decode_res: Result<(f64, &'static str)> = (|| {
                if r.target_actor_hash.is_none() {
                    bail!("unknown_actor");
                }
                if !r.has_value {
                    bail!("missing_property_value");
                }
                let op = r.oper.unwrap_or(0);
                let mut allowed_ok = if r.initial {
                    matches!(op, 45 | 46)
                } else {
                    op == 7
                };
                if !allowed_ok
                    && matches!(field, "SELF_HP_SHIELD" | "TOTAL_HP_SHIELD")
                    && r.direct_resource
                    && matches!(r.wire_value_kind, Some("fvalue" | "dvalue"))
                    && op == 8
                {
                    allowed_ok = true;
                }
                if !allowed_ok {
                    bail!("unvalidated_property_operation");
                }
                let kind = r.wire_value_kind;
                if field == "CONTROLLED" && r.direct_resource {
                    if kind != Some("svalue") {
                        bail!("invalid_control_bid");
                    }
                    let Some(PathElem::Bytes { length, .. }) = r.value else {
                        bail!("invalid_control_bid");
                    };
                    return Ok((
                        if length > 0 { 1.0 } else { 0.0 },
                        "direct_buff_ctrl_bid_length",
                    ));
                }
                if matches!(
                    field,
                    "SELF_HP_SHIELD" | "TOTAL_HP_SHIELD" | "COMBAT_RESOURCE_53"
                ) && r.direct_resource
                {
                    if !matches!(kind, Some("ivalue" | "fvalue" | "dvalue")) {
                        bail!("invalid_self_shield");
                    }
                    let num = match r.value {
                        Some(PathElem::Int(i)) => i as f64,
                        Some(PathElem::Float(f)) => f,
                        _ => bail!("invalid_self_shield"),
                    };
                    if !num.is_finite() || num < 0.0 {
                        bail!("invalid_self_shield");
                    }
                    let codec = match field {
                        "SELF_HP_SHIELD" => "direct_buffs_data_self_hp_shield",
                        "TOTAL_HP_SHIELD" => "direct_buffs_data_hp_shield",
                        _ => "direct_dynamic_resource_53",
                    };
                    return Ok((num, codec));
                }
                if matches!(
                    field,
                    "SELF_HP_SHIELD" | "TOTAL_HP_SHIELD" | "COMBAT_RESOURCE_53" | "CONTROLLED"
                ) {
                    bail!("unvalidated_direct_resource_path");
                }
                if matches!(kind, Some("fvalue" | "dvalue")) {
                    let num = match r.value {
                        Some(PathElem::Float(f)) if f.is_finite() => f,
                        _ => bail!("invalid_direct_float"),
                    };
                    return Ok((num, "direct_protobuf_float"));
                }
                if matches!(kind, None | Some("ivalue")) {
                    let Some(salt) = salt_val else {
                        bail!("salt_unknown");
                    };
                    let Some(PathElem::Int(raw_i)) = r.value else {
                        bail!("exact_integer_required");
                    };
                    let val = decode_salted_float64(raw_i, salt)?;
                    return Ok((val, "native_rm_salt_xor64_double"));
                }
                bail!("unsupported_wire_value_kind")
            })();

            let mut ev = json!({
                "targetActorHash": r.target_actor_hash,
                "targetClass": r.target_class,
                "attribute": field,
                "initial": r.initial,
                "rawOperation": r.oper,
                "wireValueKind": r.wire_value_kind,
                "saltGeneration": salt_gen,
                "saltKnown": salt_val.is_some(),
                "status": "unavailable",
                "value": JsonValue::Null,
                "attributionReady": false,
                "timingBasis": "packet-reception property observation; hit-time applicability unvalidated"
            });

            if let Some(obj) = ev.as_object_mut() {
                if let Some(ref sid) = prov.session_id {
                    obj.insert("source".into(), json!({"sessionId": sid}));
                }
                if let Some(ref obs) = prov.observed_at {
                    obj.insert("observedAt".into(), json!(obs));
                }
                if let Some(ord) = prov.record_ordinal {
                    obj.insert("transportRecordOrdinal".into(), json!(ord));
                }
                match decode_res {
                    Ok((val, codec)) => {
                        obj.insert("status".into(), json!("decoded-observation"));
                        obj.insert("value".into(), json!(val));
                        obj.insert("codec".into(), json!(codec));
                        obj.insert("numericDecodeValidated".into(), json!(true));
                        if let Some(ref act) = r.target_actor_hash {
                            if let Some(st) = self.states.get_mut(act) {
                                st.fields.insert(field.to_string());
                            }
                        }
                        *self.counts.entry("decoded-observation".into()).or_insert(0) += 1;
                    }
                    Err(e) => {
                        obj.insert("reason".into(), json!(e.to_string()));
                        if let Some(ref act) = r.target_actor_hash {
                            if let Some(st) = self.states.get_mut(act) {
                                st.fields.remove(field);
                            }
                        }
                        *self.counts.entry("unavailable".into()).or_insert(0) += 1;
                    }
                }
            }
            output.push(ev);
        }

        if !output.is_empty() {
            self.revision += 1;
        }
        output
    }

    pub fn coverage(&self) -> JsonValue {
        let session_matched = self.session.as_deref() == Some(self.supplement_session.as_str());
        let mut applied_indices: Vec<u32> = if session_matched {
            self.supplement_names.keys().copied().collect()
        } else {
            Vec::new()
        };
        applied_indices.sort();
        let actors: Vec<JsonValue> = self
            .states
            .iter()
            .map(|(actor, s)| {
                json!({
                    "actorHash": actor,
                    "saltKnown": s.salt.is_some(),
                    "saltGeneration": s.generation,
                    "decodedFields": s.fields.iter().collect::<Vec<_>>()
                })
            })
            .collect();
        json!({
            "schemaVersion": 1,
            "counts": self.counts,
            "schemaSupplement": {
                "sha256": SUPPLEMENT_SHA,
                "sessionMatched": session_matched,
                "appliedIndices": applied_indices
            },
            "capacity": {
                "maxActors": self.max_actors,
                "states": self.states.len(),
                "guids": self.guids.len(),
                "classes": self.classes.len(),
                "generationSequence": self.generation_sequence
            },
            "actors": actors,
            "recentInvalidations": self.invalidations,
            "numericCodecValidated": true,
            "complete": false,
            "attributionReady": false,
            "limits": [
                "OWN_CLIENT fields are not complete for teammates.",
                "Receive-time values are not validated hit-time attributes.",
                "Missing correction or penetration fields are unknown, never zero.",
                "No historical decode with later salt; AOI and session changes invalidate state."
            ]
        })
    }
}
