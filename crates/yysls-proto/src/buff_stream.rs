//! Incremental public/own-client buff evidence projection matching `tools/p1_buff_stream.py`.

use serde_json::{json, Map as JsonMap, Value as JsonValue};
use std::collections::{BTreeMap, HashMap, HashSet};
use yysls_config::rdps_policy::RdpsSimplePolicy;
use yysls_config::schema_profiles::LoadedSchemaDictionary;

use crate::wire::{
    actor_hash, AoiGuid, AoiProp, AreaMessage, GateClientMessage, PropDict,
    PropItem, PropScalar, PropValue, SpaceData,
};

#[derive(Debug, Clone, PartialEq)]
pub enum PathElem {
    Str(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    Bytes { bytes_hash: String, length: usize },
}

impl PathElem {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_int(&self) -> Option<i64> {
        match self {
            Self::Int(i) => Some(*i),
            _ => None,
        }
    }

    pub fn instance_key(&self) -> String {
        match self {
            Self::Bytes { bytes_hash, .. } => bytes_hash.clone(),
            Self::Str(s) => s.clone(),
            Self::Int(i) => i.to_string(),
            Self::Float(f) => f.to_string(),
            Self::Bool(b) => b.to_string(),
        }
    }

    pub fn to_json(&self) -> JsonValue {
        match self {
            Self::Str(s) => JsonValue::String(s.clone()),
            Self::Int(i) => json!(*i),
            Self::Float(f) => json!(*f),
            Self::Bool(b) => json!(*b),
            Self::Bytes { bytes_hash, length } => json!({
                "bytesHash": bytes_hash,
                "length": length
            }),
        }
    }
}

pub fn prop_value_to_elem(v: &PropValue, names: &HashMap<u32, String>) -> Option<PathElem> {
    match v.primary_scalar()? {
        PropScalar::SIndex(idx) => Some(PathElem::Str(
            names
                .get(&idx)
                .cloned()
                .unwrap_or_else(|| format!("sindex:{idx}")),
        )),
        PropScalar::SValue(b) => Some(PathElem::Bytes {
            bytes_hash: actor_hash(&b),
            length: b.len(),
        }),
        PropScalar::IValue(i) => Some(PathElem::Int(i)),
        PropScalar::FValue(f) => Some(PathElem::Float(f as f64)),
        PropScalar::DValue(d) => Some(PathElem::Float(d)),
        PropScalar::BValue(b) => Some(PathElem::Bool(b)),
    }
}

#[derive(Debug, Clone)]
struct BuffRow {
    target_actor_hash: Option<String>,
    target_class: Option<String>,
    initial: bool,
    path: Vec<PathElem>,
    oper: Option<u32>,
    has_value: bool,
    value: Option<PathElem>,
}

#[derive(Debug, Clone)]
struct ResourceRow {
    target: Option<String>,
    path: Vec<PathElem>,
    oper: Option<u32>,
    has_value: bool,
    value: Option<PathElem>,
}

#[derive(Debug, Clone)]
struct BuffActorStats {
    actor_hash: Option<String>,
    events: usize,
    source_present_events: usize,
    ac_events: usize,
    oc_events: usize,
    has_initial_snapshot: bool,
}

type BuffKey = (Option<String>, String, String);

pub struct BuffStream {
    pub monitor_enabled: bool,
    pub monitor_events: Vec<JsonValue>,
    pub monitor_identity: Option<String>,
    pub names: HashMap<u32, String>,
    pub schema_count: usize,
    pub guids: HashMap<u64, String>,
    pub classes: HashMap<String, String>,
    states: HashMap<BuffKey, HashMap<String, JsonValue>>,
    state_events: HashMap<BuffKey, JsonValue>,
    counts: BTreeMap<String, usize>,
    actors: HashMap<Option<String>, BuffActorStats>,
    invalidations: Vec<JsonValue>,
    pub revision: u64,
    resource_rules: HashMap<i64, i64>,
}

impl BuffStream {
    pub fn new(schema: &LoadedSchemaDictionary, policy: &RdpsSimplePolicy, monitor: bool) -> Self {
        let mut resource_rules = HashMap::new();
        for (no_str, rule) in &policy.rules {
            if rule.requires_resource_success.unwrap_or(false) {
                if let (Ok(no), Some(res)) = (no_str.parse::<i64>(), rule.resource_change_resource) {
                    resource_rules.insert(no, res);
                }
            }
        }
        Self {
            monitor_enabled: monitor,
            monitor_events: Vec::new(),
            monitor_identity: None,
            names: schema.by_index.clone(),
            schema_count: schema.count as usize,
            guids: HashMap::new(),
            classes: HashMap::new(),
            states: HashMap::new(),
            state_events: HashMap::new(),
            counts: BTreeMap::new(),
            actors: HashMap::new(),
            invalidations: Vec::new(),
            revision: 0,
            resource_rules,
        }
    }

    pub fn invalidate(&mut self, reason: &str, actor: Option<&str>, clear: bool) {
        if self.monitor_enabled {
            self.monitor_events.push(json!({
                "kind": "monitor_invalidate",
                "targetActorHash": actor,
                "reason": reason
            }));
            if actor.is_none() || actor == self.monitor_identity.as_deref() {
                self.monitor_identity = None;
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
        if clear {
            self.states.retain(|k, _| match actor {
                None => false,
                Some(a) => k.0.as_deref() != Some(a),
            });
            self.state_events.retain(|k, _| match actor {
                None => false,
                Some(a) => k.0.as_deref() != Some(a),
            });
        }
    }

    fn record_guid_id(&mut self, guid: u64, id: &[u8], class_name: Option<&[u8]>) {
        if id.is_empty() {
            return;
        }
        let actor = actor_hash(id);
        if let Some(prev) = self.guids.get(&guid).cloned() {
            if prev != actor {
                self.invalidate("guid_rebound", Some(&prev), true);
            }
        }
        self.guids.insert(guid, actor.clone());
        if let Some(cn) = class_name {
            self.classes
                .insert(actor, String::from_utf8_lossy(cn).to_string());
        }
    }

    fn scan_ids_aoi_guid(&mut self, ag: &AoiGuid) {
        for &g in &ag.leave {
            let actor = self.guids.get(&g).cloned();
            self.invalidate("observed_aoi_leave", actor.as_deref(), false);
        }
        for &g in &ag.remove {
            let actor = self.guids.get(&g).cloned();
            self.invalidate("observed_aoi_remove", actor.as_deref(), false);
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
        &mut self,
        item: &PropItem,
        parent_path: &[PathElem],
        mut actor: Option<String>,
        initial: bool,
        rows: &mut Vec<BuffRow>,
        resource_rows: &mut Vec<ResourceRow>,
    ) {
        if let Some(ref eid) = item.eid {
            if !eid.is_empty() {
                actor = Some(actor_hash(eid));
            }
        }
        let mut path: Vec<PathElem> = if !item.path.is_empty() {
            item.path
                .iter()
                .filter_map(|x| prop_value_to_elem(x, &self.names))
                .collect()
        } else {
            parent_path.to_vec()
        };
        if let Some(ref name) = item.name {
            if let Some(ne) = prop_value_to_elem(name, &self.names) {
                path.push(ne);
            }
        }

        if self.monitor_enabled {
            if let Some(ref act) = actor {
                if path.len() >= 2 && path[0].as_str() == Some("buffs_data") {
                    if let Some(bag @ ("oc_buffs" | "oc_flags" | "oc_flags_src")) = path[1].as_str()
                    {
                        if self.monitor_identity.as_deref() != Some(act.as_str()) {
                            self.monitor_events.push(json!({
                                "kind": "monitor_identity",
                                "targetActorHash": act,
                                "identityBasis": format!("buffs_data.{bag}")
                            }));
                            self.monitor_identity = Some(act.clone());
                        }
                    }
                    if path.len() == 2 {
                        if let Some(bag @ ("oc_buffs" | "ac_buffs")) = path[1].as_str() {
                            if initial || matches!(item.oper, Some(11 | 49)) {
                                self.monitor_events.push(json!({
                                    "kind": "monitor_invalidate",
                                    "targetActorHash": act,
                                    "bag": bag,
                                    "reason": "bag_snapshot"
                                }));
                            }
                        }
                    }
                }
            }
        }

        if path.len() >= 2
            && path[0].as_str() == Some("buffs_data")
            && path[1].as_str() == Some("res_changed_record")
        {
            resource_rows.push(ResourceRow {
                target: actor.clone(),
                path: path.clone(),
                oper: item.oper,
                has_value: item.value.is_some(),
                value: item
                    .value
                    .as_ref()
                    .and_then(|v| prop_value_to_elem(v, &self.names)),
            });
        }

        if path.len() >= 2
            && path[0].as_str() == Some("buffs_data")
            && matches!(path[1].as_str(), Some("ac_buffs" | "oc_buffs"))
        {
            let has_dict = item.dict.is_some();
            if path.len() == 2 && !initial && !has_dict {
                let op_str = item.oper.map(|o| o.to_string()).unwrap_or_else(|| "None".into());
                self.invalidate(
                    &format!("unresolved_bag_operation_{op_str}"),
                    actor.as_deref(),
                    true,
                );
            }
            rows.push(BuffRow {
                target_actor_hash: actor.clone(),
                target_class: actor.as_ref().and_then(|a| self.classes.get(a).cloned()),
                initial,
                path: path.clone(),
                oper: item.oper,
                has_value: item.value.is_some(),
                value: item
                    .value
                    .as_ref()
                    .and_then(|v| prop_value_to_elem(v, &self.names)),
            });
        }

        if let Some(ref d) = item.dict {
            self.walk_prop_dict(d, &path, actor.clone(), initial, rows, resource_rows);
        }
        if let Some(ref am) = item.msg {
            self.walk_area_msg(am, &path, actor, initial, rows, resource_rows);
        }
    }

    fn walk_prop_dict(
        &mut self,
        d: &PropDict,
        parent_path: &[PathElem],
        actor: Option<String>,
        initial: bool,
        rows: &mut Vec<BuffRow>,
        resource_rows: &mut Vec<ResourceRow>,
    ) {
        for sub in &d.item {
            self.walk_prop_item(sub, parent_path, actor.clone(), initial, rows, resource_rows);
        }
    }

    fn walk_area_msg(
        &mut self,
        am: &AreaMessage,
        parent_path: &[PathElem],
        mut actor: Option<String>,
        initial: bool,
        rows: &mut Vec<BuffRow>,
        resource_rows: &mut Vec<ResourceRow>,
    ) {
        if let Some(g) = am.guid {
            if let Some(a) = self.guids.get(&g) {
                actor = Some(a.clone());
            }
        }
        if let Some(ref p) = am.param {
            self.walk_prop_item(p, parent_path, actor, initial, rows, resource_rows);
        }
    }

    fn walk_aoi_prop(
        &mut self,
        ap: &AoiProp,
        parent_path: &[PathElem],
        mut actor: Option<String>,
        initial: bool,
        rows: &mut Vec<BuffRow>,
        resource_rows: &mut Vec<ResourceRow>,
    ) {
        if let Some(g) = ap.guid {
            if let Some(a) = self.guids.get(&g) {
                actor = Some(a.clone());
            }
        }
        for p in &ap.props {
            self.walk_prop_item(p, parent_path, actor.clone(), initial, rows, resource_rows);
        }
    }

    fn walk_space_data(
        &mut self,
        sd: &SpaceData,
        rows: &mut Vec<BuffRow>,
        resource_rows: &mut Vec<ResourceRow>,
    ) {
        if let Some(ref k) = sd.key {
            self.walk_prop_item(k, &[], None, false, rows, resource_rows);
        }
        if let Some(ref v) = sd.value {
            self.walk_prop_item(v, &[], None, false, rows, resource_rows);
        }
        if let Some(ref d) = sd.dict {
            self.walk_prop_dict(d, &[], None, false, rows, resource_rows);
        }
    }

    pub fn consume(&mut self, msg: &GateClientMessage) -> Vec<JsonValue> {
        self.scan_ids_msg(msg);
        let mut rows = Vec::new();
        let mut resource_rows = Vec::new();
        match msg {
            GateClientMessage::AoiProp(ap) => {
                self.walk_aoi_prop(ap, &[], None, false, &mut rows, &mut resource_rows);
            }
            GateClientMessage::AreaMessage(am) => {
                self.walk_area_msg(am, &[], None, false, &mut rows, &mut resource_rows);
            }
            GateClientMessage::AreaCreateEntityMsg(ace) => {
                let actor = self.guids.get(&ace.guid).cloned();
                if let Some(ref p) = ace.param {
                    self.walk_prop_item(p, &[], actor.clone(), true, &mut rows, &mut resource_rows);
                }
                if let Some(ref ap) = ace.props {
                    self.walk_aoi_prop(ap, &[], actor, true, &mut rows, &mut resource_rows);
                }
            }
            GateClientMessage::SpaceData(sd) => {
                self.walk_space_data(sd, &mut rows, &mut resource_rows);
            }
            _ => {}
        }

        let row_key = |r: &BuffRow| -> BuffKey {
            (
                r.target_actor_hash.clone(),
                r.path[1].as_str().unwrap_or_default().to_string(),
                r.path[2].instance_key(),
            )
        };

        struct Group {
            root: BuffRow,
            children: Vec<BuffRow>,
        }
        let mut groups: Vec<Group> = Vec::new();
        for r in rows {
            if r.path.len() < 3 {
                continue;
            }
            if r.path.len() == 3 {
                groups.push(Group {
                    root: r,
                    children: Vec::new(),
                });
            } else if groups
                .last()
                .is_some_and(|g| row_key(&r) == row_key(&g.root))
            {
                groups.last_mut().unwrap().children.push(r);
            } else {
                let mut root = r.clone();
                root.path.truncate(3);
                root.oper = None;
                groups.push(Group {
                    root,
                    children: vec![r],
                });
            }
        }

        let mut out = Vec::new();
        for group in groups {
            let r = &group.root;
            let k = row_key(r);
            let op = r.oper;
            let before = self.states.get(&k).cloned().unwrap_or_default();
            let mut s = if matches!(op, Some(11 | 49)) {
                HashMap::new()
            } else {
                before.clone()
            };
            let mut changes = JsonMap::new();
            for child in &group.children {
                let suffix = &child.path[3..];
                if child.has_value && suffix.len() == 1 {
                    if let Some(field) = suffix[0].as_str() {
                        let jval = child
                            .value
                            .as_ref()
                            .map(PathElem::to_json)
                            .unwrap_or(JsonValue::Null);
                        s.insert(field.to_string(), jval.clone());
                        changes.insert(field.to_string(), jval);
                    }
                }
            }

            let kind = match op {
                Some(11) => "apply_candidate",
                Some(12) => "update",
                Some(49) => "snapshot",
                Some(4) => "remove_candidate",
                None => "field_patch",
                Some(_) => "unknown_operation",
            };

            if ["No", "start_ts", "duration", "fromid"]
                .iter()
                .any(|n| changes.get(*n).is_some() && changes.get(*n) != before.get(*n))
            {
                s.remove("_resourceChangeRemaining");
            }
            *self.counts.entry(kind.to_string()).or_insert(0) += 1;
            if k.0.is_none() {
                *self.counts.entry("unknownTarget".to_string()).or_insert(0) += 1;
            }
            if kind == "unknown_operation" {
                let op_str = op.map(|x| x.to_string()).unwrap_or_else(|| "None".into());
                self.invalidate(
                    &format!("unknown_instance_opcode_{op_str}"),
                    k.0.as_deref(),
                    true,
                );
            }

            let v = if op == Some(4) { &before } else { &s };
            let extract_source = |map: &HashMap<String, JsonValue>| -> Option<String> {
                let obj = map.get("fromid")?.as_object()?;
                let len = obj.get("length")?.as_u64()?;
                if len > 0 {
                    obj.get("bytesHash")?.as_str().map(|x| x.to_string())
                } else {
                    None
                }
            };
            let source = extract_source(v);
            let prior = extract_source(&before);

            let raw_start = v.get("start_ts").and_then(|x| x.as_f64());
            let duration = v.get("duration").and_then(|x| x.as_f64());
            let start_secs = raw_start.map(|x| x * 0.1 + 1_576_080_000.0);
            let duration_secs = duration.map(|x| x * 0.1);
            let nominal_expiry = match (start_secs, duration_secs) {
                (Some(st), Some(du)) if du >= 0.0 => Some(st + du),
                _ => None,
            };

            let buff_no_val = v.get("No").cloned().unwrap_or(JsonValue::Null);
            let buff_no_i64 = buff_no_val.as_i64();
            let complete_fields = ["No", "fromid", "duration", "start_ts"]
                .iter()
                .all(|n| s.contains_key(*n));

            let mut ev = json!({
                "targetActorHash": r.target_actor_hash,
                "targetClass": r.target_class,
                "initial": r.initial,
                "kind": kind,
                "rawOperation": op,
                "buffInstanceHash": k.2,
                "bag": k.1,
                "buffNo": buff_no_val,
                "level": v.get("level").cloned().unwrap_or(JsonValue::Null),
                "charge_level": v.get("charge_level").cloned().unwrap_or(JsonValue::Null),
                "duration": v.get("duration").cloned().unwrap_or(JsonValue::Null),
                "durationSeconds": duration_secs,
                "rawStartTimestamp": v.get("start_ts").cloned().unwrap_or(JsonValue::Null),
                "startTimestampSeconds": start_secs,
                "nominalExpirySeconds": nominal_expiry,
                "skill_id": v.get("skill_id").cloned().unwrap_or(JsonValue::Null),
                "sourceActorHash": source,
                "sourceIdPresent": source.is_some(),
                "sourceEqualsTarget": source.as_ref().map(|src| Some(src.as_str()) == k.0.as_deref()),
                "sourceChanged": prior.is_some() && prior != source,
                "previousSourceActorHash": prior,
                "completeFields": complete_fields,
                "hadKnownState": !before.is_empty(),
                "changes": changes,
                "attributionReady": false,
                "appliesOnlyToSource": JsonValue::Null,
                "visibility": if k.1 == "ac_buffs" { "ALL_CLIENTS projection" } else { "OWN_CLIENT projection" },
                "timingBasis": "packet reception and nominal buff clock; no validated hit execution clock",
                "semanticEvidence": "Preset fields and static getters validated; lifecycle opcode labels are candidates, not authoritative ownership"
            });

            if let Some(bno) = buff_no_i64 {
                if self.resource_rules.contains_key(&bno) {
                    let rem = v.get("_resourceChangeRemaining").and_then(|x| x.as_f64());
                    attach_resource_fields(&mut ev, rem);
                }
            }

            out.push(ev.clone());
            if self.monitor_enabled {
                self.monitor_events.push(ev.clone());
            }

            let entry = self
                .actors
                .entry(k.0.clone())
                .or_insert_with(|| BuffActorStats {
                    actor_hash: k.0.clone(),
                    events: 0,
                    source_present_events: 0,
                    ac_events: 0,
                    oc_events: 0,
                    has_initial_snapshot: false,
                });
            entry.events += 1;
            if source.is_some() {
                entry.source_present_events += 1;
            }
            if k.1 == "ac_buffs" {
                entry.ac_events += 1;
            } else {
                entry.oc_events += 1;
            }
            if kind == "snapshot" {
                entry.has_initial_snapshot = true;
            }

            if op == Some(4) {
                self.states.remove(&k);
                self.state_events.remove(&k);
            } else if kind != "unknown_operation" {
                self.states.insert(k.clone(), s);
                if buff_no_i64.is_some_and(|bno| self.resource_rules.contains_key(&bno)) {
                    self.state_events.insert(k, ev);
                } else {
                    self.state_events.remove(&k);
                }
            }
        }

        // Apply `res_changed_record` counter updates strictly to unique recipient buff instances
        let mut resource_changes: HashMap<(Option<String>, i64), Option<f64>> = HashMap::new();
        let all_resources: HashSet<i64> = self.resource_rules.values().copied().collect();
        for r in resource_rows {
            if r.path.len() == 2 {
                if matches!(r.oper, Some(2 | 11 | 49)) {
                    for &res in &all_resources {
                        resource_changes.insert((r.target.clone(), res), None);
                    }
                }
            } else if r.path.len() == 3 {
                if let Some(res_id) = r.path[2].as_int() {
                    let numeric = match r.value {
                        Some(PathElem::Int(i)) => Some(i as f64),
                        Some(PathElem::Float(f)) => Some(f),
                        _ => None,
                    };
                    let valid = numeric.filter(|x| x.is_finite() && *x >= 0.0);
                    let rem = if r.has_value
                        && matches!(r.oper, Some(7 | 8 | 39 | 40 | 45 | 49))
                    {
                        valid
                    } else {
                        None
                    };
                    resource_changes.insert((r.target.clone(), res_id), rem);
                }
            }
        }

        for ((actor, resource), mut remaining) in resource_changes {
            let matching_keys: Vec<BuffKey> = self
                .states
                .iter()
                .filter(|(k, s)| {
                    k.0 == actor
                        && s.get("No")
                            .and_then(|x| x.as_i64())
                            .and_then(|bno| self.resource_rules.get(&bno))
                            == Some(&resource)
                })
                .map(|(k, _)| k.clone())
                .collect();
            let distinct_instances: HashSet<&str> =
                matching_keys.iter().map(|k| k.2.as_str()).collect();
            if distinct_instances.len() != 1 {
                remaining = None;
            }
            for k in matching_keys {
                if let Some(st) = self.states.get_mut(&k) {
                    st.insert(
                        "_resourceChangeRemaining".into(),
                        remaining.map(|x| json!(x)).unwrap_or(JsonValue::Null),
                    );
                }
                let Some(base) = self.state_events.get(&k).cloned() else {
                    continue;
                };
                let mut event = base;
                if let Some(obj) = event.as_object_mut() {
                    obj.insert("kind".into(), json!("field_patch"));
                    obj.insert("rawOperation".into(), JsonValue::Null);
                    obj.insert("initial".into(), json!(false));
                    obj.insert(
                        "changes".into(),
                        json!({"res_changed_record": {resource.to_string(): remaining}}),
                    );
                    obj.insert("hadKnownState".into(), json!(true));
                }
                attach_resource_fields(&mut event, remaining);
                self.state_events.insert(k.clone(), event.clone());
                out.push(event.clone());
                if self.monitor_enabled {
                    self.monitor_events.push(event.clone());
                }
                *self.counts.entry("field_patch".to_string()).or_insert(0) += 1;
                if let Some(a) = self.actors.get_mut(&k.0) {
                    a.events += 1;
                    if event
                        .get("sourceIdPresent")
                        .and_then(|x| x.as_bool())
                        .unwrap_or(false)
                    {
                        a.source_present_events += 1;
                    }
                    if k.1 == "ac_buffs" {
                        a.ac_events += 1;
                    } else {
                        a.oc_events += 1;
                    }
                }
            }
        }

        if !out.is_empty() {
            self.revision += 1;
        }
        out
    }

    pub fn drain_monitor_events(&mut self) -> Vec<JsonValue> {
        std::mem::take(&mut self.monitor_events)
    }

    pub fn coverage(&self) -> JsonValue {
        let total_events: usize = self.actors.values().map(|a| a.events).sum();
        let actors_list: Vec<JsonValue> = self
            .actors
            .values()
            .map(|a| {
                json!({
                    "actorHash": a.actor_hash,
                    "events": a.events,
                    "sourcePresentEvents": a.source_present_events,
                    "acEvents": a.ac_events,
                    "ocEvents": a.oc_events,
                    "hasInitialSnapshot": a.has_initial_snapshot
                })
            })
            .collect();
        json!({
            "schemaVersion": 1,
            "preset": self.schema_count,
            "events": total_events,
            "kinds": self.counts,
            "actors": actors_list,
            "recentInvalidations": self.invalidations,
            "attributionReady": false,
            "complete": false,
            "timingValidated": false,
            "sourceOwnershipValidated": false,
            "snapshotValidated": false,
            "privateBuffCoverageComplete": false,
            "aoiClosureValidated": false,
            "lifecycleOpcodesValidated": false,
            "limits": [
                "Public visibility does not prove complete teammate private state.",
                "Removal/clear and AOI closure semantics remain unvalidated; absence is never zero gain.",
                "Provider changes are observations; historical stack ownership remains unknown.",
                "Nominal expiry is not authoritative execution time; never expire for attribution by receive clock."
            ]
        })
    }
}

fn attach_resource_fields(event: &mut JsonValue, remaining: Option<f64>) {
    if let Some(obj) = event.as_object_mut() {
        obj.insert(
            "resourceChangeRemaining".into(),
            remaining.map(|x| json!(x)).unwrap_or(JsonValue::Null),
        );
        obj.insert(
            "resourceChangeSuccess".into(),
            remaining
                .map(|x| json!(x == 0.0))
                .unwrap_or(JsonValue::Null),
        );
        obj.insert(
            "resourceChangeBasis".into(),
            json!("observed res_changed_record; unique recipient buff instance"),
        );
    }
}
