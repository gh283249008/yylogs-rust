//! Server Avatar ID -> `base.nickname`, `team.players_base`, `loading_data.player_data`,
//! and `SpaceData combat_stat` player names, matching `tools/p1_identity_stream.py`.

use anyhow::Result;
use serde_json::json;
use std::collections::HashMap;
use yysls_config::schema_profiles::LoadedSchemaDictionary;

use crate::msgpack_dec::IdentityRow;
use crate::wire::{
    actor_hash, GateClientMessage, PropItem, PropScalar, PropValue, SpaceData,
};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RawKey {
    SIndex(u32),
    Int(i64),
    Bool(bool),
    Bytes(Vec<u8>),
}

#[derive(Debug, Clone)]
pub enum RawVal {
    SIndex(u32),
    Int(i64),
    Float(f64),
    Bool(bool),
    Bytes(Vec<u8>),
}

pub fn prop_scalar_to_raw(v: &PropValue) -> Option<RawVal> {
    // Matches p1_encounter_identity.scalar order: ('sindex','ivalue','fvalue','dvalue','bvalue','svalue')
    if let Some(x) = v.sindex {
        return Some(RawVal::SIndex(x));
    }
    if let Some(x) = v.ivalue {
        return Some(RawVal::Int(x));
    }
    if let Some(x) = v.fvalue {
        return Some(RawVal::Float(x as f64));
    }
    if let Some(x) = v.dvalue {
        return Some(RawVal::Float(x));
    }
    if let Some(x) = v.bvalue {
        return Some(RawVal::Bool(x));
    }
    if let Some(ref x) = v.svalue {
        return Some(RawVal::Bytes(x.clone()));
    }
    None
}

pub fn prop_value_to_key(v: &PropValue) -> Option<RawKey> {
    match prop_scalar_to_raw(v)? {
        RawVal::SIndex(x) => Some(RawKey::SIndex(x)),
        RawVal::Int(x) => Some(RawKey::Int(x)),
        RawVal::Bool(x) => Some(RawKey::Bool(x)),
        RawVal::Bytes(x) => Some(RawKey::Bytes(x)),
        RawVal::Float(_) => None,
    }
}

pub fn collect_raw_properties(
    items: &[PropItem],
    parent: &[RawKey],
    out: &mut Vec<(Vec<RawKey>, RawVal, Option<u32>)>,
) {
    for item in items {
        let mut path: Vec<RawKey> = if !item.path.is_empty() {
            item.path.iter().filter_map(prop_value_to_key).collect()
        } else {
            parent.to_vec()
        };
        if let Some(ref name) = item.name {
            if let Some(k) = prop_value_to_key(name) {
                path.push(k);
            }
        }
        if let Some(ref val) = item.value {
            if let Some(rv) = prop_scalar_to_raw(val) {
                out.push((path.clone(), rv, item.oper));
            }
        }
        if let Some(ref d) = item.dict {
            collect_raw_properties(&d.item, &path, out);
        }
    }
}

fn validate_nickname_bytes(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() || bytes.len() > 256 {
        return None;
    }
    let s = std::str::from_utf8(bytes).ok()?;
    if s.trim().is_empty() || s.chars().any(|c| (c as u32) < 32 || (c as u32) == 127) {
        return None;
    }
    Some(s.to_string())
}

pub struct IdentityStream {
    base_idx: u32,
    nickname_idx: u32,
    name_idx: u32,
    team_idx: u32,
    players_base_idx: u32,
    loading_data_idx: u32,
    player_data_idx: u32,
    schema_count: usize,
    guids: HashMap<u64, String>,
    names: HashMap<String, String>,
}

impl IdentityStream {
    pub fn new(schema: &LoadedSchemaDictionary) -> Result<Self> {
        Ok(Self {
            base_idx: schema.unique_index("base")?,
            nickname_idx: schema.unique_index("nickname")?,
            name_idx: schema.unique_index("name")?,
            team_idx: schema.unique_index("team")?,
            players_base_idx: schema.unique_index("players_base")?,
            loading_data_idx: schema.unique_index("loading_data")?,
            player_data_idx: schema.unique_index("player_data")?,
            schema_count: schema.count as usize,
            guids: HashMap::new(),
            names: HashMap::new(),
        })
    }

    pub fn consume(&mut self, msg: &GateClientMessage) -> Vec<IdentityRow> {
        let mut out = self.consume_primary(msg);

        let items: &[PropItem] = match msg {
            GateClientMessage::AoiProp(ap) => &ap.props,
            GateClientMessage::AreaCreateEntityMsg(ace) => {
                ace.props.as_ref().map(|p| p.props.as_slice()).unwrap_or(&[])
            }
            _ => return out,
        };

        let mut props = Vec::new();
        collect_raw_properties(items, &[], &mut props);
        for (path, val, _) in props {
            if path.len() != 4 {
                continue;
            }
            let source = if path[0] == RawKey::SIndex(self.team_idx)
                && path[1] == RawKey::SIndex(self.players_base_idx)
            {
                "team.players_base"
            } else if path[0] == RawKey::SIndex(self.loading_data_idx)
                && path[1] == RawKey::SIndex(self.player_data_idx)
            {
                "loading_data.player_data"
            } else {
                continue;
            };
            if path[3] != RawKey::SIndex(self.nickname_idx) {
                continue;
            }
            let RawKey::Bytes(ref actor_id) = path[2] else {
                continue;
            };
            if actor_id.is_empty() || actor_id.len() > 256 {
                continue;
            }
            let RawVal::Bytes(ref nick_bytes) = val else {
                continue;
            };
            let Some(name) = validate_nickname_bytes(nick_bytes) else {
                continue;
            };
            let actor = actor_hash(actor_id);
            if self.names.get(&actor).map(String::as_str) == Some(name.as_str()) {
                continue;
            }
            self.names.insert(actor.clone(), name.clone());
            out.push(IdentityRow {
                id_hash: actor,
                name,
                name_source: format!("wire.{source}.nickname"),
                identity_evidence: json!({
                    "preset": self.schema_count,
                    "path": format!("{source}.[actorId].nickname"),
                    "actorIdFromDictionaryKey": true
                }),
            });
        }
        out
    }

    fn consume_primary(&mut self, msg: &GateClientMessage) -> Vec<IdentityRow> {
        match msg {
            GateClientMessage::SpaceData(sd) => return self.combat_names(sd),
            GateClientMessage::AoiGuid(ag) => {
                for &g in &ag.leave {
                    self.guids.remove(&g);
                }
                for &g in &ag.remove {
                    self.guids.remove(&g);
                }
                return Vec::new();
            }
            _ => {}
        }

        let (actor, items, typ): (String, &[PropItem], &str) = match msg {
            GateClientMessage::AreaCreateEntityMsg(ace) => {
                self.guids.remove(&ace.guid);
                if ace.name.as_slice() != b"Avatar" {
                    return Vec::new();
                }
                let actor = actor_hash(&ace.id);
                self.guids.insert(ace.guid, actor.clone());
                let slice = ace
                    .props
                    .as_ref()
                    .map(|p| p.props.as_slice())
                    .unwrap_or(&[]);
                (actor, slice, "AreaCreateEntityMsg")
            }
            GateClientMessage::AoiProp(ap) => {
                let Some(g) = ap.guid else {
                    return Vec::new();
                };
                let Some(actor) = self.guids.get(&g).cloned() else {
                    return Vec::new();
                };
                (actor, &ap.props, "AoiProp")
            }
            _ => return Vec::new(),
        };

        let mut props = Vec::new();
        collect_raw_properties(items, &[], &mut props);
        let mut out = Vec::new();
        for (path, val, _) in props {
            if path.len() != 2
                || path[0] != RawKey::SIndex(self.base_idx)
                || path[1] != RawKey::SIndex(self.nickname_idx)
            {
                continue;
            }
            let RawVal::Bytes(ref nick_bytes) = val else {
                continue;
            };
            let Some(name) = validate_nickname_bytes(nick_bytes) else {
                continue;
            };
            if self.names.get(&actor).map(String::as_str) == Some(name.as_str()) {
                continue;
            }
            self.names.insert(actor.clone(), name.clone());
            out.push(IdentityRow {
                id_hash: actor.clone(),
                name,
                name_source: "wire.avatar.base.nickname".into(),
                identity_evidence: json!({
                    "preset": self.schema_count,
                    "propertyIndexes": [self.base_idx, self.nickname_idx],
                    "entityClass": "Avatar",
                    "message": typ
                }),
            });
        }
        out
    }

    fn combat_names(&mut self, sd: &SpaceData) -> Vec<IdentityRow> {
        let mut out = Vec::new();
        if let Some(ref k) = sd.key {
            self.walk_combat_item(k, &[], &mut out);
        }
        if let Some(ref v) = sd.value {
            self.walk_combat_item(v, &[], &mut out);
        }
        if let Some(ref d) = sd.dict {
            for item in &d.item {
                self.walk_combat_item(item, &[], &mut out);
            }
        }
        out
    }

    fn walk_combat_item(&mut self, item: &PropItem, parent: &[RawKey], out: &mut Vec<IdentityRow>) {
        let mut path: Vec<RawKey> = if !item.path.is_empty() {
            item.path.iter().filter_map(prop_value_to_key).collect()
        } else {
            parent.to_vec()
        };
        if let Some(ref name) = item.name {
            if let Some(k) = prop_value_to_key(name) {
                path.push(k);
            }
        }
        if path.len() == 5
            && matches!(&path[0], RawKey::Bytes(b) if b.as_slice() == b"combat_stat")
            && matches!(&path[2], RawKey::Bytes(b) if b.as_slice() == b"combat_stat_detail" || b.as_slice() == b"own_skill_detail")
            && path[4] == RawKey::SIndex(self.name_idx)
        {
            if let (RawKey::Bytes(actor_id), Some(val)) = (&path[3], &item.value) {
                if let Some(PropScalar::SValue(nick_bytes)) = val.primary_scalar() {
                    if let Some(name) = validate_nickname_bytes(&nick_bytes) {
                        let actor = actor_hash(actor_id);
                        if self.names.get(&actor).map(String::as_str) != Some(name.as_str()) {
                            self.names.insert(actor.clone(), name.clone());
                            let bucket = match &path[2] {
                                RawKey::Bytes(b) => String::from_utf8_lossy(b).to_string(),
                                _ => String::new(),
                            };
                            out.push(IdentityRow {
                                id_hash: actor,
                                name,
                                name_source: "wire.combat_stat_detail.name".into(),
                                identity_evidence: json!({
                                    "preset": self.schema_count,
                                    "path": format!("combat_stat.*.{bucket}.[actorId].name"),
                                    "actorIdFromDictionaryKey": true
                                }),
                            });
                        }
                    }
                }
            }
        }
        if let Some(ref d) = item.dict {
            for sub in &d.item {
                self.walk_combat_item(sub, &path, out);
            }
        }
        if let Some(ref am) = item.msg {
            if let Some(ref p) = am.param {
                self.walk_combat_item(p, &path, out);
            }
        }
    }
}
