//! Encounter identity, Boss battle state, dungeon completion, and target Qi (resource 2)
//! stream projections matching:
//! - `tools/p1_encounter_identity.py`
//! - `tools/p1_encounter_schema.py`
//! - `tools/p1_target_resource_stream.py`

use anyhow::Result;
use serde_json::{json, Value as JsonValue};
use std::collections::{HashMap, HashSet};
use yysls_config::schema_profiles::LoadedSchemaDictionary;

use crate::buff_stream::{prop_value_to_elem, PathElem};
use crate::identity_stream::{collect_raw_properties, RawKey, RawVal};
use crate::wire::{
    actor_hash, AoiGuid, AoiProp, AreaMessage, GateClientMessage, PropDict, PropItem, PropValue,
    SpaceData,
};

#[derive(Debug, Clone)]
struct NpcIdentity {
    actor_hash: String,
    npc_template_no: Option<i64>,
    custom_value_id: Option<i64>,
    serial_id: Option<i64>,
}

#[derive(Debug, Clone)]
struct SpaceIdentityState {
    space_hash: String,
    dungeon_sid: Option<i64>,
    dungeon_game_id: Option<i64>,
    npc_serials: HashMap<String, i64>,
}

struct EncounterIdentity {
    no_idx: u32,
    custom_value_id_idx: u32,
    serial_id_idx: u32,
    dungeon_idx: u32,
    npcs_idx: u32,
    dungeon_sid_idx: u32,
    dungeon_game_id_idx: u32,
    schema_count: usize,
    npcs: HashMap<String, NpcIdentity>,
    spaces: HashMap<String, SpaceIdentityState>,
    guid_spaces: HashMap<u64, String>,
}

impl EncounterIdentity {
    fn new(schema: &LoadedSchemaDictionary) -> Result<Self> {
        Ok(Self {
            no_idx: schema.unique_index("No")?,
            custom_value_id_idx: schema.unique_index("custom_value_id")?,
            serial_id_idx: schema.unique_index("serial_id")?,
            dungeon_idx: schema.unique_index("dungeon")?,
            npcs_idx: schema.unique_index("npcs")?,
            dungeon_sid_idx: schema.unique_index("dungeon_sid")?,
            dungeon_game_id_idx: schema.unique_index("dungeon_game_id")?,
            schema_count: schema.count as usize,
            npcs: HashMap::new(),
            spaces: HashMap::new(),
            guid_spaces: HashMap::new(),
        })
    }

    fn context_json(&self, state: &SpaceIdentityState) -> JsonValue {
        let mut npcs = Vec::new();
        for (h, &serial) in &state.npc_serials {
            if let Some(n) = self.npcs.get(h) {
                let mut obj = serde_json::Map::new();
                obj.insert("actorHash".into(), json!(n.actor_hash));
                obj.insert("entityClass".into(), json!("Npc"));
                if let Some(v) = n.npc_template_no {
                    obj.insert("npcTemplateNo".into(), json!(v));
                }
                if let Some(v) = n.custom_value_id {
                    obj.insert("customValueId".into(), json!(v));
                }
                if let Some(v) = n.serial_id {
                    obj.insert("serialId".into(), json!(v));
                }
                obj.insert("dungeonSerialId".into(), json!(serial));
                npcs.push(JsonValue::Object(obj));
            }
        }
        json!({
            "kind": "encounter-identity",
            "spaceHash": state.space_hash,
            "dungeonSid": state.dungeon_sid,
            "dungeonGameId": state.dungeon_game_id,
            "npcs": npcs,
            "preset": self.schema_count,
            "nameSource": JsonValue::Null
        })
    }

    fn consume(&mut self, msg: &GateClientMessage) -> Vec<JsonValue> {
        match msg {
            GateClientMessage::AreaCreateEntityMsg(ace) if ace.name.as_slice() == b"Npc" => {
                let mut row = NpcIdentity {
                    actor_hash: actor_hash(&ace.id),
                    npc_template_no: None,
                    custom_value_id: None,
                    serial_id: None,
                };
                if let Some(ref ap) = ace.props {
                    let mut props = Vec::new();
                    collect_raw_properties(&ap.props, &[], &mut props);
                    for (path, v, _) in props {
                        if path.len() == 1 {
                            if let RawVal::Int(iv) = v {
                                if path[0] == RawKey::SIndex(self.no_idx) {
                                    row.npc_template_no = Some(iv);
                                } else if path[0] == RawKey::SIndex(self.custom_value_id_idx) {
                                    row.custom_value_id = Some(iv);
                                } else if path[0] == RawKey::SIndex(self.serial_id_idx) {
                                    row.serial_id = Some(iv);
                                }
                            }
                        }
                    }
                }
                self.npcs.insert(row.actor_hash.clone(), row);
                let mut out = Vec::new();
                for s in self.spaces.values() {
                    if s.npc_serials.keys().any(|h| self.npcs.contains_key(h)) {
                        out.push(self.context_json(s));
                    }
                }
                out
            }
            GateClientMessage::AreaCreateEntityMsg(ace) if ace.name.as_slice() == b"SpaceData" => {
                let sh = actor_hash(&ace.id);
                self.guid_spaces.insert(ace.guid, sh.clone());
                self.spaces.insert(
                    sh.clone(),
                    SpaceIdentityState {
                        space_hash: sh.clone(),
                        dungeon_sid: None,
                        dungeon_game_id: None,
                        npc_serials: HashMap::new(),
                    },
                );
                let items = ace
                    .props
                    .as_ref()
                    .map(|p| p.props.as_slice())
                    .unwrap_or(&[]);
                self.consume_space_props(&sh, items)
            }
            GateClientMessage::AoiProp(ap) => {
                let Some(g) = ap.guid else {
                    return Vec::new();
                };
                let Some(sh) = self.guid_spaces.get(&g).cloned() else {
                    return Vec::new();
                };
                self.consume_space_props(&sh, &ap.props)
            }
            _ => Vec::new(),
        }
    }

    fn consume_space_props(&mut self, sh: &str, items: &[PropItem]) -> Vec<JsonValue> {
        let mut props = Vec::new();
        collect_raw_properties(items, &[], &mut props);
        let Some(state) = self.spaces.get_mut(sh) else {
            return Vec::new();
        };
        let mut changed = false;
        for (path, v, _) in props {
            if let RawVal::Int(iv) = v {
                if path.len() == 1 && path[0] == RawKey::SIndex(self.dungeon_sid_idx) {
                    state.dungeon_sid = Some(iv);
                    changed = true;
                } else if path.len() == 2
                    && path[0] == RawKey::SIndex(self.dungeon_idx)
                    && path[1] == RawKey::SIndex(self.dungeon_game_id_idx)
                {
                    state.dungeon_game_id = Some(iv);
                    changed = true;
                } else if path.len() == 3
                    && path[0] == RawKey::SIndex(self.dungeon_idx)
                    && path[1] == RawKey::SIndex(self.npcs_idx)
                {
                    if let RawKey::Bytes(ref npc_id) = path[2] {
                        state.npc_serials.insert(actor_hash(npc_id), iv);
                        changed = true;
                    }
                }
            }
        }
        if changed {
            let snap = self.spaces.get(sh).unwrap();
            vec![self.context_json(snap)]
        } else {
            Vec::new()
        }
    }
}

struct SpaceEntry {
    hash: String,
    id: Vec<u8>,
}

pub struct EncounterSchema {
    battle_state_path: [u32; 2],
    finish_path: [u32; 2],
    schema_count: usize,
    spaces: HashMap<u64, SpaceEntry>,
    pub states: HashMap<String, bool>,
    identity: EncounterIdentity,
}

impl EncounterSchema {
    pub fn new(schema: &LoadedSchemaDictionary) -> Result<Self> {
        let dungeon = schema.unique_index("dungeon")?;
        let is_in_boss_battle = schema.unique_index("is_in_boss_battle")?;
        let dungeon_finish = schema.unique_index("dungeon_finish")?;
        Ok(Self {
            battle_state_path: [dungeon, is_in_boss_battle],
            finish_path: [dungeon, dungeon_finish],
            schema_count: schema.count as usize,
            spaces: HashMap::new(),
            states: HashMap::new(),
            identity: EncounterIdentity::new(schema)?,
        })
    }

    pub fn clear_states(&mut self) {
        self.states.clear();
    }

    pub fn consume(&mut self, msg: &GateClientMessage) -> Vec<JsonValue> {
        let mut out = self.identity.consume(msg);
        let (initial, guid, space_hash, space_id, props): (
            bool,
            u64,
            String,
            Vec<u8>,
            &[PropItem],
        ) = match msg {
            GateClientMessage::AreaCreateEntityMsg(ace) => {
                if ace.name.as_slice() != b"SpaceData" {
                    return out;
                }
                let sh = actor_hash(&ace.id);
                self.spaces.insert(
                    ace.guid,
                    SpaceEntry {
                        hash: sh.clone(),
                        id: ace.id.clone(),
                    },
                );
                let slice = ace
                    .props
                    .as_ref()
                    .map(|p| p.props.as_slice())
                    .unwrap_or(&[]);
                (true, ace.guid, sh, ace.id.clone(), slice)
            }
            GateClientMessage::AoiProp(ap) => {
                let Some(g) = ap.guid else {
                    return out;
                };
                let Some(sp) = self.spaces.get(&g) else {
                    return out;
                };
                (false, g, sp.hash.clone(), sp.id.clone(), &ap.props)
            }
            _ => return out,
        };
        let _ = guid;

        for item in props {
            self.walk_space_item(item, &[], initial, &space_hash, &space_id, &mut out);
        }
        out
    }

    fn walk_space_item(
        &mut self,
        item: &PropItem,
        parent: &[u32],
        initial: bool,
        space_hash: &str,
        space_id: &[u8],
        out: &mut Vec<JsonValue>,
    ) {
        if let Some(ref eid) = item.eid {
            if eid.as_slice() != space_id {
                return;
            }
        }
        let mut path: Vec<u32> = if !item.path.is_empty() {
            item.path.iter().filter_map(|v| v.sindex).collect()
        } else {
            parent.to_vec()
        };
        if let Some(ref name) = item.name {
            if let Some(si) = name.sindex {
                path.push(si);
            }
        }

        if path.as_slice() == self.finish_path && !initial {
            if let Some(ref val) = item.value {
                let finished = val.ivalue == Some(1) || val.bvalue == Some(true);
                if finished {
                    if let Some(sp_state) = self.identity.spaces.get(space_hash) {
                        let ctx = self.identity.context_json(sp_state);
                        out.push(json!({
                            "kind": "dungeon-completed",
                            "spaceHash": space_hash,
                            "identityContext": ctx,
                            "initial": false,
                            "propertyPath": ["dungeon", "dungeon_finish"],
                            "propertyIndexes": self.finish_path,
                            "preset": self.schema_count
                        }));
                    }
                }
            }
        }

        if path.as_slice() == self.battle_state_path {
            if let Some(ref val) = item.value {
                let active = if let Some(b) = val.bvalue {
                    Some(b)
                } else if let Some(i @ (0 | 1)) = val.ivalue {
                    Some(i == 1)
                } else {
                    None
                };
                if let Some(active) = active {
                    let prev = self.states.get(space_hash).copied();
                    if initial || prev.is_none() || prev != Some(active) {
                        if let Some(sp_state) = self.identity.spaces.get(space_hash) {
                            let ctx = self.identity.context_json(sp_state);
                            out.push(json!({
                                "kind": "boss-battle-state",
                                "active": active,
                                "initial": initial,
                                "previousActive": prev,
                                "stateChanged": prev.is_some() && prev != Some(active),
                                "spaceHash": space_hash,
                                "identityContext": ctx,
                                "propertyPath": ["dungeon", "is_in_boss_battle"],
                                "propertyIndexes": self.battle_state_path,
                                "preset": self.schema_count,
                                "timingBasis": "server_state_received; packet reception, not a server event timestamp"
                            }));
                        }
                    }
                    self.states.insert(space_hash.to_string(), active);
                }
            }
        }

        if let Some(ref d) = item.dict {
            for sub in &d.item {
                self.walk_space_item(sub, &path, initial, space_hash, space_id, out);
            }
        }
    }
}

/// Target Qi (resource 2) stream matching `tools/p1_target_resource_stream.py`.
pub struct TargetResourceStream {
    names: HashMap<u32, String>,
    guids: HashMap<u64, String>,
    classes: HashMap<String, String>,
    positive: HashSet<String>,
}

impl TargetResourceStream {
    pub fn new(schema: &LoadedSchemaDictionary) -> Self {
        Self {
            names: schema.by_index.clone(),
            guids: HashMap::new(),
            classes: HashMap::new(),
            positive: HashSet::new(),
        }
    }

    pub fn invalidate(&mut self, actor: Option<&str>) {
        match actor {
            None => self.positive.clear(),
            Some(a) => {
                self.positive.remove(a);
            }
        }
    }

    fn value_elem(&self, v: &PropValue) -> Option<PathElem> {
        if let Some(ref b) = v.svalue {
            if b.as_slice() == b"2" {
                return Some(PathElem::Str("2".into()));
            }
        }
        prop_value_to_elem(v, &self.names)
    }

    fn record_guid_id(&mut self, guid: u64, id: &[u8], class_name: Option<&[u8]>) {
        if id.is_empty() {
            return;
        }
        let actor = actor_hash(id);
        if let Some(prev) = self.guids.get(&guid).cloned() {
            if prev != actor {
                self.invalidate(Some(&prev));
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
            if let Some(actor) = self.guids.get(&g).cloned() {
                self.invalidate(Some(&actor));
            }
        }
        for &g in &ag.remove {
            if let Some(actor) = self.guids.get(&g).cloned() {
                self.invalidate(Some(&actor));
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

    pub fn consume(&mut self, msg: &GateClientMessage) -> Vec<JsonValue> {
        let old = self.positive.clone();
        self.scan_ids_msg(msg);
        let mut out = Vec::new();
        for actor in old.difference(&self.positive) {
            out.push(json!({
                "targetActorHash": actor,
                "kind": "target-qi-state",
                "weak": JsonValue::Null,
                "reason": "identity-invalidated"
            }));
        }
        let initial = matches!(msg, GateClientMessage::AreaCreateEntityMsg(_));
        match msg {
            GateClientMessage::AoiProp(ap) => {
                self.walk_aoi_prop(ap, &[], None, initial, &mut out);
            }
            GateClientMessage::AreaMessage(am) => {
                self.walk_area_msg(am, &[], None, initial, &mut out);
            }
            GateClientMessage::AreaCreateEntityMsg(ace) => {
                let actor = self.guids.get(&ace.guid).cloned();
                if let Some(ref p) = ace.param {
                    self.walk_prop_item(p, &[], actor.clone(), initial, &mut out);
                }
                if let Some(ref ap) = ace.props {
                    self.walk_aoi_prop(ap, &[], actor, initial, &mut out);
                }
            }
            GateClientMessage::SpaceData(sd) => {
                self.walk_space_data(sd, initial, &mut out);
            }
            _ => {}
        }
        out
    }

    fn walk_prop_item(
        &mut self,
        item: &PropItem,
        parent: &[PathElem],
        mut actor: Option<String>,
        initial: bool,
        out: &mut Vec<JsonValue>,
    ) {
        if let Some(ref eid) = item.eid {
            if !eid.is_empty() {
                actor = Some(actor_hash(eid));
            }
        }
        let mut path: Vec<PathElem> = if !item.path.is_empty() {
            item.path
                .iter()
                .filter_map(|v| self.value_elem(v))
                .collect()
        } else {
            parent.to_vec()
        };
        if let Some(ref name) = item.name {
            if let Some(ne) = self.value_elem(name) {
                path.push(ne);
            }
        }

        if path.len() == 3
            && path[0].as_str() == Some("attr")
            && path[1].as_str() == Some("dynamic_attr")
            && (path[2].as_str() == Some("2") || path[2].as_int() == Some(2))
        {
            if let (Some(ref val_pb), Some(ref act)) = (&item.value, &actor) {
                if self.classes.get(act).map(String::as_str) == Some("Npc") {
                    if initial {
                        self.positive.remove(act);
                    }
                    let num = match self.value_elem(val_pb) {
                        Some(PathElem::Int(i)) => Some(i as f64),
                        Some(PathElem::Float(f)) => Some(f),
                        _ => None,
                    };
                    if let Some(val) = num {
                        if val.is_finite() && val >= 0.0 {
                            if val > 0.0 {
                                self.positive.insert(act.clone());
                            }
                            let weak: Option<bool> = if val > 0.0 {
                                Some(false)
                            } else if self.positive.contains(act) {
                                Some(true)
                            } else {
                                None
                            };
                            out.push(json!({
                                "kind": "target-qi-state",
                                "targetActorHash": act,
                                "currentQi": val,
                                "weak": weak,
                                "initial": initial,
                                "operation": item.oper,
                                "basis": "received resource2 state; prior positive value establishes nonzero capacity; no attacker output inferred"
                            }));
                        }
                    }
                }
            }
        }

        if let Some(ref d) = item.dict {
            self.walk_prop_dict(d, &path, actor.clone(), initial, out);
        }
        if let Some(ref am) = item.msg {
            self.walk_area_msg(am, &path, actor, initial, out);
        }
    }

    fn walk_prop_dict(
        &mut self,
        d: &PropDict,
        parent: &[PathElem],
        actor: Option<String>,
        initial: bool,
        out: &mut Vec<JsonValue>,
    ) {
        for sub in &d.item {
            self.walk_prop_item(sub, parent, actor.clone(), initial, out);
        }
    }

    fn walk_area_msg(
        &mut self,
        am: &AreaMessage,
        parent: &[PathElem],
        mut actor: Option<String>,
        initial: bool,
        out: &mut Vec<JsonValue>,
    ) {
        if let Some(g) = am.guid {
            if let Some(a) = self.guids.get(&g) {
                actor = Some(a.clone());
            }
        }
        if let Some(ref p) = am.param {
            self.walk_prop_item(p, parent, actor, initial, out);
        }
    }

    fn walk_aoi_prop(
        &mut self,
        ap: &AoiProp,
        parent: &[PathElem],
        mut actor: Option<String>,
        initial: bool,
        out: &mut Vec<JsonValue>,
    ) {
        if let Some(g) = ap.guid {
            if let Some(a) = self.guids.get(&g) {
                actor = Some(a.clone());
            }
        }
        for p in &ap.props {
            self.walk_prop_item(p, parent, actor.clone(), initial, out);
        }
    }

    fn walk_space_data(&mut self, sd: &SpaceData, initial: bool, out: &mut Vec<JsonValue>) {
        if let Some(ref k) = sd.key {
            self.walk_prop_item(k, &[], None, initial, out);
        }
        if let Some(ref v) = sd.value {
            self.walk_prop_item(v, &[], None, initial, out);
        }
        if let Some(ref d) = sd.dict {
            self.walk_prop_dict(d, &[], None, initial, out);
        }
    }
}
