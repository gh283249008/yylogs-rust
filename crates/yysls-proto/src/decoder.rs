//! Unified in-process `LiveProtoDecoder` replacing `tools/p1-live-proto.py` with zero
//! Python runtime, zero subprocesses, and zero JSON-over-stdio serialization overhead!

use anyhow::Result;
use serde_json::Value as JsonValue;
use std::path::Path;
use yysls_config::rdps_policy::RdpsSimplePolicy;
use yysls_config::schema_profiles::LoadedSchemaDictionary;

use crate::attribute_stream::{AttrProvenance, AttributeStream};
use crate::buff_stream::BuffStream;
use crate::encounter_stream::{EncounterSchema, TargetResourceStream};
use crate::identity_stream::IdentityStream;
use crate::msgpack_dec::{
    IdentityRow, BATCH_SYNC_METHOD, MATCH_ROSTER_METHOD, SINGLE_SYNC_METHOD,
    STATISTIC_METHOD_INDEX,
};
use crate::wire::{
    actor_hash, parse_rpc_body, AreaMessage, GateClientMessage, PropItem, SpaceData,
    MAX_NESTING_DEPTH,
};

#[derive(Debug, Clone)]
pub struct ExtractedSyncWrapper {
    pub method_index: i32,
    pub target_actor_hash: Option<String>,
    pub path: String,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct ExtractedIdentityWrapper {
    pub method_index: i32,
    pub path: String,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Default)]
pub struct DecodedRpcOutput {
    pub method_index: u16,
    pub statistics_payloads: Vec<Vec<u8>>,
    pub sync_wrappers: Vec<ExtractedSyncWrapper>,
    pub identity_wrappers: Vec<ExtractedIdentityWrapper>,
    pub identity_rows: Vec<IdentityRow>,
    pub encounter_events: Vec<JsonValue>,
    pub buff_events: Vec<JsonValue>,
    pub monitor_events: Vec<JsonValue>,
    pub attribute_events: Vec<JsonValue>,
}

#[derive(Debug, Clone)]
pub struct TransportGapResetOutput {
    pub buff_coverage: JsonValue,
    pub attribute_coverage: JsonValue,
    pub monitor_events: Vec<JsonValue>,
}

pub struct LiveProtoDecoder {
    pub schema_profile: LoadedSchemaDictionary,
    pub identity_stream: IdentityStream,
    pub encounter_schema: EncounterSchema,
    pub buff_stream: BuffStream,
    pub attribute_stream: AttributeStream,
    pub target_resource_stream: TargetResourceStream,
}

impl LiveProtoDecoder {
    pub fn new(
        resource_root: &Path,
        schema: LoadedSchemaDictionary,
        policy: &RdpsSimplePolicy,
        monitor_buffs: bool,
    ) -> Result<Self> {
        let identity_stream = IdentityStream::new(&schema)?;
        let encounter_schema = EncounterSchema::new(&schema)?;
        let buff_stream = BuffStream::new(&schema, policy, monitor_buffs);
        let attribute_stream = AttributeStream::new(resource_root, &schema, 4096)?;
        let target_resource_stream = TargetResourceStream::new(&schema);
        Ok(Self {
            schema_profile: schema,
            identity_stream,
            encounter_schema,
            buff_stream,
            attribute_stream,
            target_resource_stream,
        })
    }

    pub fn transport_gap(&mut self) -> TransportGapResetOutput {
        self.buff_stream.invalidate("transport_gap", None, true);
        self.target_resource_stream.invalidate(None);
        self.attribute_stream.invalidate("transport_gap", None);
        self.attribute_stream.last_ordinal = None;
        self.encounter_schema.clear_states();
        TransportGapResetOutput {
            buff_coverage: self.buff_stream.coverage(),
            attribute_coverage: self.attribute_stream.coverage(),
            monitor_events: self.buff_stream.drain_monitor_events(),
        }
    }

    pub fn decode_rpc_body(
        &mut self,
        body: &[u8],
        prov: &AttrProvenance,
    ) -> Result<DecodedRpcOutput> {
        let (mi, msg, _has_known) = parse_rpc_body(body)?;
        let mut out = DecodedRpcOutput {
            method_index: mi,
            ..Default::default()
        };

        walk_area_messages(
            &msg,
            msg.descriptor_name(),
            0,
            &mut out.statistics_payloads,
            &mut out.sync_wrappers,
            &mut out.identity_wrappers,
        )?;

        out.encounter_events = self.encounter_schema.consume(&msg);
        out.encounter_events
            .extend(self.target_resource_stream.consume(&msg));
        out.attribute_events = self.attribute_stream.consume(&msg, prov);
        out.buff_events = self.buff_stream.consume(&msg);
        out.monitor_events = self.buff_stream.drain_monitor_events();
        out.identity_rows = self.identity_stream.consume(&msg);

        Ok(out)
    }

    pub fn buff_coverage(&self) -> JsonValue {
        self.buff_stream.coverage()
    }

    pub fn attribute_coverage(&self) -> JsonValue {
        self.attribute_stream.coverage()
    }
}

fn walk_area_messages(
    msg: &GateClientMessage,
    path: &str,
    depth: usize,
    stats: &mut Vec<Vec<u8>>,
    syncs: &mut Vec<ExtractedSyncWrapper>,
    ids: &mut Vec<ExtractedIdentityWrapper>,
) -> Result<()> {
    if depth > MAX_NESTING_DEPTH {
        anyhow::bail!("Message nesting exceeds limit");
    }
    match msg {
        GateClientMessage::AreaMessage(am) => {
            walk_area_msg(am, path, depth, stats, syncs, ids)?;
        }
        GateClientMessage::AoiProp(ap) => {
            for (idx, item) in ap.props.iter().enumerate() {
                let p = format!("{path}.props[{idx}]");
                walk_prop_item(item, &p, depth + 1, stats, syncs, ids)?;
            }
        }
        GateClientMessage::AreaCreateEntityMsg(ace) => {
            if let Some(ref item) = ace.param {
                let p = format!("{path}.param");
                walk_prop_item(item, &p, depth + 1, stats, syncs, ids)?;
            }
            if let Some(ref ap) = ace.props {
                for (idx, item) in ap.props.iter().enumerate() {
                    let p = format!("{path}.props.props[{idx}]");
                    walk_prop_item(item, &p, depth + 2, stats, syncs, ids)?;
                }
            }
        }
        GateClientMessage::SpaceData(sd) => {
            walk_space_data(sd, path, depth, stats, syncs, ids)?;
        }
        _ => {}
    }
    Ok(())
}

fn walk_area_msg(
    am: &AreaMessage,
    path: &str,
    depth: usize,
    stats: &mut Vec<Vec<u8>>,
    syncs: &mut Vec<ExtractedSyncWrapper>,
    ids: &mut Vec<ExtractedIdentityWrapper>,
) -> Result<()> {
    if depth > MAX_NESTING_DEPTH {
        anyhow::bail!("Message nesting exceeds limit");
    }
    if let Some(idx) = am.method.index {
        let data = am.smsgpack.clone().unwrap_or_default();
        if idx == STATISTIC_METHOD_INDEX {
            stats.push(data);
        } else if idx == SINGLE_SYNC_METHOD || idx == BATCH_SYNC_METHOD {
            let target = am
                .id
                .as_ref()
                .filter(|b| !b.is_empty())
                .map(|b| actor_hash(b));
            syncs.push(ExtractedSyncWrapper {
                method_index: idx,
                target_actor_hash: target,
                path: path.to_string(),
                data,
            });
        } else if idx == MATCH_ROSTER_METHOD {
            ids.push(ExtractedIdentityWrapper {
                method_index: idx,
                path: path.to_string(),
                data,
            });
        }
    }
    if let Some(ref item) = am.param {
        let p = format!("{path}.param");
        walk_prop_item(item, &p, depth + 1, stats, syncs, ids)?;
    }
    Ok(())
}

fn walk_prop_item(
    item: &PropItem,
    path: &str,
    depth: usize,
    stats: &mut Vec<Vec<u8>>,
    syncs: &mut Vec<ExtractedSyncWrapper>,
    ids: &mut Vec<ExtractedIdentityWrapper>,
) -> Result<()> {
    if depth > MAX_NESTING_DEPTH {
        anyhow::bail!("Message nesting exceeds limit");
    }
    if let Some(ref d) = item.dict {
        for (idx, sub) in d.item.iter().enumerate() {
            let p = format!("{path}.dict.item[{idx}]");
            walk_prop_item(sub, &p, depth + 2, stats, syncs, ids)?;
        }
    }
    if let Some(ref am) = item.msg {
        let p = format!("{path}.msg");
        walk_area_msg(am, &p, depth + 1, stats, syncs, ids)?;
    }
    Ok(())
}

fn walk_space_data(
    sd: &SpaceData,
    path: &str,
    depth: usize,
    stats: &mut Vec<Vec<u8>>,
    syncs: &mut Vec<ExtractedSyncWrapper>,
    ids: &mut Vec<ExtractedIdentityWrapper>,
) -> Result<()> {
    if let Some(ref k) = sd.key {
        walk_prop_item(k, &format!("{path}.key"), depth + 1, stats, syncs, ids)?;
    }
    if let Some(ref v) = sd.value {
        walk_prop_item(v, &format!("{path}.value"), depth + 1, stats, syncs, ids)?;
    }
    if let Some(ref d) = sd.dict {
        for (idx, sub) in d.item.iter().enumerate() {
            let p = format!("{path}.dict.item[{idx}]");
            walk_prop_item(sub, &p, depth + 2, stats, syncs, ids)?;
        }
    }
    Ok(())
}
