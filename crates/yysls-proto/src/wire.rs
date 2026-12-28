//! Strict Protobuf2 wire decoder for all 19 `mobile.server.lua.IGateClient` server-to-client
//! RPC methods from `common.proto` and `client_gate.proto`, enforcing required fields,
//! wire type validation, and nesting depth <= 30.

use anyhow::{anyhow, bail, Result};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

pub const MAX_NESTING_DEPTH: usize = 30;

pub fn actor_hash(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex::encode(&digest[..8])
}

#[derive(Debug, Clone)]
pub struct Md5OrIndex {
    pub md5: Option<Vec<u8>>,
    pub index: Option<i32>,
}

#[derive(Debug, Clone)]
pub enum PropScalar {
    IValue(i64),
    FValue(f32),
    DValue(f64),
    SValue(Vec<u8>),
    BValue(bool),
    SIndex(u32),
}

#[derive(Debug, Clone, Default)]
pub struct PropValue {
    pub ivalue: Option<i64>,
    pub fvalue: Option<f32>,
    pub dvalue: Option<f64>,
    pub svalue: Option<Vec<u8>>,
    pub flag: Option<u32>,
    pub itype: Option<i32>,
    pub bvalue: Option<bool>,
    pub sindex: Option<u32>,
    /// Tracks the first scalar field seen in wire/descriptor order.
    pub first_field: Option<&'static str>,
}

impl PropValue {
    pub fn primary_scalar(&self) -> Option<PropScalar> {
        // Matches Python ListFields() order (field number order: 1..8)
        if let Some(v) = self.ivalue {
            return Some(PropScalar::IValue(v));
        }
        if let Some(v) = self.fvalue {
            return Some(PropScalar::FValue(v));
        }
        if let Some(v) = self.dvalue {
            return Some(PropScalar::DValue(v));
        }
        if let Some(ref v) = self.svalue {
            return Some(PropScalar::SValue(v.clone()));
        }
        if let Some(v) = self.bvalue {
            return Some(PropScalar::BValue(v));
        }
        if let Some(v) = self.sindex {
            return Some(PropScalar::SIndex(v));
        }
        None
    }

    pub fn first_field_name(&self) -> Option<&'static str> {
        if self.ivalue.is_some() {
            return Some("ivalue");
        }
        if self.fvalue.is_some() {
            return Some("fvalue");
        }
        if self.dvalue.is_some() {
            return Some("dvalue");
        }
        if self.svalue.is_some() {
            return Some("svalue");
        }
        if self.flag.is_some() {
            return Some("flag");
        }
        if self.itype.is_some() {
            return Some("itype");
        }
        if self.bvalue.is_some() {
            return Some("bvalue");
        }
        if self.sindex.is_some() {
            return Some("sindex");
        }
        None
    }
}

#[derive(Debug, Clone, Default)]
pub struct PropDict {
    pub path: Vec<PropValue>,
    pub item: Vec<PropItem>,
}

#[derive(Debug, Clone, Default)]
pub struct PropItem {
    pub oper: Option<u32>,
    pub name: Option<PropValue>,
    pub value: Option<PropValue>,
    pub dict: Option<Box<PropDict>>,
    pub msg: Option<Box<AreaMessage>>,
    pub path: Vec<PropValue>,
    pub eid: Option<Vec<u8>>,
    pub ghost: Option<bool>,
    pub flag: Option<u32>,
    pub sindex: Option<u32>,
    pub sync_stamp: Option<u32>,
    pub timestamp: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct PositionInfo {
    pub guid: Option<u64>,
    pub eid: Option<Vec<u8>>,
    pub has_known_fields: bool,
}

#[derive(Debug, Clone, Default)]
pub struct AoiInfo {
    pub pos: Vec<PositionInfo>,
}

#[derive(Debug, Clone)]
pub struct DistAoiItem {
    pub guid: u64,
    pub id: Vec<u8>,
    pub name: Vec<u8>,
}

#[derive(Debug, Clone, Default)]
pub struct DistAoi {
    pub aois: Vec<DistAoiItem>,
}

#[derive(Debug, Clone)]
pub struct AoiGuid {
    pub guid: u64,
    pub init: Vec<u64>,
    pub enter: Vec<u64>,
    pub leave: Vec<u64>,
    pub remove: Vec<u64>,
    pub dist_aoi: Option<DistAoi>,
}

#[derive(Debug, Clone, Default)]
pub struct AoiProp {
    pub guid: Option<u64>,
    pub pos: Option<PositionInfo>,
    pub props: Vec<PropItem>,
    pub aoi_info: Option<AoiInfo>,
    pub has_known_fields: bool,
}

#[derive(Debug, Clone)]
pub struct AreaMessage {
    pub id: Option<Vec<u8>>,
    pub guid: Option<u64>,
    pub method: Md5OrIndex,
    pub param: Option<Box<PropItem>>,
    pub smsgpack: Option<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub struct AreaCreateEntityMsg {
    pub name: Vec<u8>,
    pub id: Vec<u8>,
    pub guid: u64,
    pub param: Option<Box<PropItem>>,
    pub props: Option<AoiProp>,
}

#[derive(Debug, Clone, Default)]
pub struct SpaceData {
    pub key: Option<PropItem>,
    pub value: Option<PropItem>,
    pub dict: Option<PropDict>,
    pub has_known_fields: bool,
}

#[derive(Debug, Clone)]
pub enum GateClientMessage {
    SessionSeed { seed: i64 },
    Void,
    ConnectServerReply { reply_type: i32 },
    EntityInfo { has_known_fields: bool },
    EntityMessage { id: Vec<u8>, method: Md5OrIndex },
    OutBandInfo { message: Vec<u8> },
    Md5OrIndex(Md5OrIndex),
    AoiInfo(AoiInfo),
    AoiGuid(AoiGuid),
    AoiProp(AoiProp),
    AreaMessage(AreaMessage),
    AreaCreateEntityMsg(AreaCreateEntityMsg),
    SpaceData(SpaceData),
    TraceRoute { has_known_fields: bool },
    Ping { stamp: u64 },
    SpectateMessage { id: u32 },
}

impl GateClientMessage {
    pub fn descriptor_name(&self) -> &'static str {
        match self {
            Self::SessionSeed { .. } => "SessionSeed",
            Self::Void => "Void",
            Self::ConnectServerReply { .. } => "ConnectServerReply",
            Self::EntityInfo { .. } => "EntityInfo",
            Self::EntityMessage { .. } => "EntityMessage",
            Self::OutBandInfo { .. } => "OutBandInfo",
            Self::Md5OrIndex(_) => "Md5OrIndex",
            Self::AoiInfo(_) => "AoiInfo",
            Self::AoiGuid(_) => "AoiGuid",
            Self::AoiProp(_) => "AoiProp",
            Self::AreaMessage(_) => "AreaMessage",
            Self::AreaCreateEntityMsg(_) => "AreaCreateEntityMsg",
            Self::SpaceData(_) => "SpaceData",
            Self::TraceRoute { .. } => "TraceRoute",
            Self::Ping { .. } => "Ping",
            Self::SpectateMessage { .. } => "SpectateMessage",
        }
    }
}

struct WireReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> WireReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.buf.len()
    }

    fn read_varint(&mut self) -> Result<u64> {
        let mut out = 0u64;
        let mut shift = 0u32;
        for _ in 0..10 {
            if self.pos >= self.buf.len() {
                bail!("Truncated protobuf varint");
            }
            let b = self.buf[self.pos];
            self.pos += 1;
            out |= ((b & 0x7f) as u64) << shift;
            if (b & 0x80) == 0 {
                return Ok(out);
            }
            shift += 7;
        }
        bail!("Protobuf varint overflow");
    }

    fn read_tag(&mut self) -> Result<(u32, u8)> {
        let tag = self.read_varint()?;
        let wire = (tag & 7) as u8;
        let field = (tag >> 3) as u32;
        if field == 0 {
            bail!("Invalid protobuf field number 0");
        }
        Ok((field, wire))
    }

    fn read_fixed32(&mut self) -> Result<[u8; 4]> {
        if self.pos + 4 > self.buf.len() {
            bail!("Truncated protobuf fixed32");
        }
        let b: [u8; 4] = self.buf[self.pos..self.pos + 4].try_into().unwrap();
        self.pos += 4;
        Ok(b)
    }

    fn read_fixed64(&mut self) -> Result<[u8; 8]> {
        if self.pos + 8 > self.buf.len() {
            bail!("Truncated protobuf fixed64");
        }
        let b: [u8; 8] = self.buf[self.pos..self.pos + 8].try_into().unwrap();
        self.pos += 8;
        Ok(b)
    }

    fn read_bytes(&mut self) -> Result<&'a [u8]> {
        let len = self.read_varint()? as usize;
        if len > self.buf.len() - self.pos {
            bail!("Truncated protobuf length-delimited field");
        }
        let s = &self.buf[self.pos..self.pos + len];
        self.pos += len;
        Ok(s)
    }

    fn skip_field(&mut self, wire: u8, depth: usize) -> Result<()> {
        if depth > MAX_NESTING_DEPTH {
            bail!("Message nesting exceeds limit");
        }
        match wire {
            0 => {
                let _ = self.read_varint()?;
                Ok(())
            }
            1 => {
                let _ = self.read_fixed64()?;
                Ok(())
            }
            2 => {
                let _ = self.read_bytes()?;
                Ok(())
            }
            3 => {
                // Deprecated start-group: skip until matching end-group (4)
                loop {
                    let (_, w) = self.read_tag()?;
                    if w == 4 {
                        return Ok(());
                    }
                    self.skip_field(w, depth + 1)?;
                }
            }
            5 => {
                let _ = self.read_fixed32()?;
                Ok(())
            }
            _ => bail!("Invalid protobuf wire type {wire}"),
        }
    }
}

#[inline]
fn zigzag_decode_i32(v: u64) -> i32 {
    let x = v as u32;
    ((x >> 1) as i32) ^ (-((x & 1) as i32))
}

fn read_packed_or_single_u64(r: &mut WireReader<'_>, wire: u8, out: &mut Vec<u64>) -> Result<()> {
    match wire {
        0 => out.push(r.read_varint()?),
        2 => {
            let slice = r.read_bytes()?;
            let mut sub = WireReader::new(slice);
            while !sub.is_eof() {
                out.push(sub.read_varint()?);
            }
        }
        _ => bail!("Invalid wire type {wire} for repeated uint64"),
    }
    Ok(())
}

fn parse_md5_or_index(buf: &[u8], depth: usize) -> Result<(Md5OrIndex, bool)> {
    if depth > MAX_NESTING_DEPTH {
        bail!("Message nesting exceeds limit");
    }
    let mut r = WireReader::new(buf);
    let mut md5 = None;
    let mut index = None;
    let mut known = false;
    while !r.is_eof() {
        let (f, w) = r.read_tag()?;
        match (f, w) {
            (1, 2) => {
                md5 = Some(r.read_bytes()?.to_vec());
                known = true;
            }
            (2, 0) => {
                index = Some(zigzag_decode_i32(r.read_varint()?));
                known = true;
            }
            (1 | 2, _) => bail!("Wire type mismatch in Md5OrIndex"),
            _ => r.skip_field(w, depth + 1)?,
        }
    }
    Ok((Md5OrIndex { md5, index }, known))
}

fn parse_space_center(buf: &[u8], depth: usize) -> Result<()> {
    if depth > MAX_NESTING_DEPTH {
        bail!("Message nesting exceeds limit");
    }
    let mut r = WireReader::new(buf);
    let (mut hx, mut hy, mut hz) = (false, false, false);
    while !r.is_eof() {
        let (f, w) = r.read_tag()?;
        match (f, w) {
            (1, 0) => {
                let _ = r.read_varint()?;
                hx = true;
            }
            (2, 0) => {
                let _ = r.read_varint()?;
                hy = true;
            }
            (3, 0) => {
                let _ = r.read_varint()?;
                hz = true;
            }
            (4, 0) => {
                let _ = r.read_varint()?;
            }
            (1..=4, _) => bail!("Wire type mismatch in SpaceCenter"),
            _ => r.skip_field(w, depth + 1)?,
        }
    }
    if !(hx && hy && hz) {
        bail!("Missing required SpaceCenter fields");
    }
    Ok(())
}

fn parse_position(buf: &[u8], depth: usize) -> Result<()> {
    if depth > MAX_NESTING_DEPTH {
        bail!("Message nesting exceeds limit");
    }
    let mut r = WireReader::new(buf);
    while !r.is_eof() {
        let (f, w) = r.read_tag()?;
        match (f, w) {
            (1..=3, 5) => {
                let _ = r.read_fixed32()?;
            }
            (4..=6, 1) => {
                let _ = r.read_fixed64()?;
            }
            (1..=6, _) => bail!("Wire type mismatch in Position"),
            _ => r.skip_field(w, depth + 1)?,
        }
    }
    Ok(())
}

fn parse_direction(buf: &[u8], depth: usize) -> Result<()> {
    if depth > MAX_NESTING_DEPTH {
        bail!("Message nesting exceeds limit");
    }
    let mut r = WireReader::new(buf);
    while !r.is_eof() {
        let (f, w) = r.read_tag()?;
        match (f, w) {
            (1..=3, 5) => {
                let _ = r.read_fixed32()?;
            }
            (1..=3, _) => bail!("Wire type mismatch in Direction"),
            _ => r.skip_field(w, depth + 1)?,
        }
    }
    Ok(())
}

fn parse_passenger(buf: &[u8], depth: usize) -> Result<()> {
    if depth > MAX_NESTING_DEPTH {
        bail!("Message nesting exceeds limit");
    }
    let mut r = WireReader::new(buf);
    while !r.is_eof() {
        let (f, w) = r.read_tag()?;
        match (f, w) {
            (1, 2) => {
                let _ = r.read_bytes()?;
            }
            (2, 5) => {
                let _ = r.read_fixed32()?;
            }
            (3 | 4, 0) => {
                let _ = r.read_varint()?;
            }
            (1..=4, _) => bail!("Wire type mismatch in Passenger"),
            _ => r.skip_field(w, depth + 1)?,
        }
    }
    Ok(())
}

fn parse_vehicle(buf: &[u8], depth: usize) -> Result<()> {
    if depth > MAX_NESTING_DEPTH {
        bail!("Message nesting exceeds limit");
    }
    let mut r = WireReader::new(buf);
    while !r.is_eof() {
        let (f, w) = r.read_tag()?;
        match (f, w) {
            (1 | 2, 2) => parse_passenger(r.read_bytes()?, depth + 1)?,
            (1 | 2, _) => bail!("Wire type mismatch in Vehicle"),
            _ => r.skip_field(w, depth + 1)?,
        }
    }
    Ok(())
}

fn parse_position_info(buf: &[u8], depth: usize) -> Result<PositionInfo> {
    if depth > MAX_NESTING_DEPTH {
        bail!("Message nesting exceeds limit");
    }
    let mut r = WireReader::new(buf);
    let mut info = PositionInfo::default();
    while !r.is_eof() {
        let (f, w) = r.read_tag()?;
        match (f, w) {
            (1, 0) => {
                info.guid = Some(r.read_varint()?);
                info.has_known_fields = true;
            }
            (2 | 3 | 8, 2) => {
                let _ = r.read_bytes()?;
                info.has_known_fields = true;
            }
            (4, 2) => {
                parse_position(r.read_bytes()?, depth + 1)?;
                info.has_known_fields = true;
            }
            (5, 2) => {
                parse_direction(r.read_bytes()?, depth + 1)?;
                info.has_known_fields = true;
            }
            (6 | 17 | 18, 5) => {
                let _ = r.read_fixed32()?;
                info.has_known_fields = true;
            }
            (7 | 10 | 11 | 12 | 13 | 15 | 19, 0) => {
                let _ = r.read_varint()?;
                info.has_known_fields = true;
            }
            (9, 2) => {
                info.eid = Some(r.read_bytes()?.to_vec());
                info.has_known_fields = true;
            }
            (14, 2) => {
                parse_space_center(r.read_bytes()?, depth + 1)?;
                info.has_known_fields = true;
            }
            (16, 2) => {
                parse_vehicle(r.read_bytes()?, depth + 1)?;
                info.has_known_fields = true;
            }
            (1..=19, _) => bail!("Wire type mismatch in PositionInfo field {f}"),
            _ => r.skip_field(w, depth + 1)?,
        }
    }
    Ok(info)
}

fn parse_aoi_info(buf: &[u8], depth: usize) -> Result<(AoiInfo, bool)> {
    if depth > MAX_NESTING_DEPTH {
        bail!("Message nesting exceeds limit");
    }
    let mut r = WireReader::new(buf);
    let mut out = AoiInfo::default();
    let mut known = false;
    while !r.is_eof() {
        let (f, w) = r.read_tag()?;
        match (f, w) {
            (1, 2) => {
                out.pos.push(parse_position_info(r.read_bytes()?, depth + 1)?);
                known = true;
            }
            (1, _) => bail!("Wire type mismatch in AoiInfo"),
            _ => r.skip_field(w, depth + 1)?,
        }
    }
    Ok((out, known))
}

fn parse_dist_aoi_item(buf: &[u8], depth: usize) -> Result<DistAoiItem> {
    if depth > MAX_NESTING_DEPTH {
        bail!("Message nesting exceeds limit");
    }
    let mut r = WireReader::new(buf);
    let mut guid = None;
    let mut id = None;
    let mut name = None;
    while !r.is_eof() {
        let (f, w) = r.read_tag()?;
        match (f, w) {
            (1, 0) => guid = Some(r.read_varint()?),
            (2, 2) => id = Some(r.read_bytes()?.to_vec()),
            (3, 2) => name = Some(r.read_bytes()?.to_vec()),
            (4, 2) => parse_position(r.read_bytes()?, depth + 1)?,
            (1..=4, _) => bail!("Wire type mismatch in DistAoiItem"),
            _ => r.skip_field(w, depth + 1)?,
        }
    }
    Ok(DistAoiItem {
        guid: guid.ok_or_else(|| anyhow!("Missing required DistAoiItem.guid"))?,
        id: id.ok_or_else(|| anyhow!("Missing required DistAoiItem.id"))?,
        name: name.ok_or_else(|| anyhow!("Missing required DistAoiItem.name"))?,
    })
}

fn parse_dist_aoi(buf: &[u8], depth: usize) -> Result<DistAoi> {
    if depth > MAX_NESTING_DEPTH {
        bail!("Message nesting exceeds limit");
    }
    let mut r = WireReader::new(buf);
    let mut out = DistAoi::default();
    while !r.is_eof() {
        let (f, w) = r.read_tag()?;
        match (f, w) {
            (1, 2) => out.aois.push(parse_dist_aoi_item(r.read_bytes()?, depth + 1)?),
            (2 | 3, 2) => {
                let _ = r.read_bytes()?;
            }
            (1..=3, _) => bail!("Wire type mismatch in DistAoi"),
            _ => r.skip_field(w, depth + 1)?,
        }
    }
    Ok(out)
}

fn parse_aoi_guid(buf: &[u8], depth: usize) -> Result<(AoiGuid, bool)> {
    if depth > MAX_NESTING_DEPTH {
        bail!("Message nesting exceeds limit");
    }
    let mut r = WireReader::new(buf);
    let mut guid = None;
    let mut init = Vec::new();
    let mut enter = Vec::new();
    let mut leave = Vec::new();
    let mut remove = Vec::new();
    let mut dist_aoi = None;
    let mut known = false;
    while !r.is_eof() {
        let (f, w) = r.read_tag()?;
        match (f, w) {
            (1, 0) => {
                guid = Some(r.read_varint()?);
                known = true;
            }
            (2, _) => {
                read_packed_or_single_u64(&mut r, w, &mut init)?;
                known = true;
            }
            (3, _) => {
                read_packed_or_single_u64(&mut r, w, &mut enter)?;
                known = true;
            }
            (4, _) => {
                read_packed_or_single_u64(&mut r, w, &mut leave)?;
                known = true;
            }
            (5, _) => {
                read_packed_or_single_u64(&mut r, w, &mut remove)?;
                known = true;
            }
            (6, 2) => {
                dist_aoi = Some(parse_dist_aoi(r.read_bytes()?, depth + 1)?);
                known = true;
            }
            (7, 2) => {
                parse_space_center(r.read_bytes()?, depth + 1)?;
                known = true;
            }
            (1 | 6 | 7, _) => bail!("Wire type mismatch in AoiGuid"),
            _ => r.skip_field(w, depth + 1)?,
        }
    }
    let guid = guid.ok_or_else(|| anyhow!("Missing required AoiGuid.guid"))?;
    Ok((
        AoiGuid {
            guid,
            init,
            enter,
            leave,
            remove,
            dist_aoi,
        },
        known,
    ))
}

fn parse_prop_value(buf: &[u8], depth: usize) -> Result<PropValue> {
    if depth > MAX_NESTING_DEPTH {
        bail!("Message nesting exceeds limit");
    }
    let mut r = WireReader::new(buf);
    let mut v = PropValue::default();
    while !r.is_eof() {
        let (f, w) = r.read_tag()?;
        match (f, w) {
            (1, 0) => v.ivalue = Some(r.read_varint()? as i64),
            (2, 5) => v.fvalue = Some(f32::from_le_bytes(r.read_fixed32()?)),
            (3, 1) => v.dvalue = Some(f64::from_le_bytes(r.read_fixed64()?)),
            (4, 2) => v.svalue = Some(r.read_bytes()?.to_vec()),
            (5, 0) => v.flag = Some(r.read_varint()? as u32),
            (6, 0) => v.itype = Some(r.read_varint()? as i32),
            (7, 0) => v.bvalue = Some(r.read_varint()? != 0),
            (8, 0) => v.sindex = Some(r.read_varint()? as u32),
            (1..=8, _) => bail!("Wire type mismatch in PropValue field {f}"),
            _ => r.skip_field(w, depth + 1)?,
        }
    }
    v.first_field = v.first_field_name();
    Ok(v)
}

fn parse_prop_dict(buf: &[u8], depth: usize) -> Result<PropDict> {
    if depth > MAX_NESTING_DEPTH {
        bail!("Message nesting exceeds limit");
    }
    let mut r = WireReader::new(buf);
    let mut d = PropDict::default();
    while !r.is_eof() {
        let (f, w) = r.read_tag()?;
        match (f, w) {
            (1, 2) => d.path.push(parse_prop_value(r.read_bytes()?, depth + 1)?),
            (2, 2) => d.item.push(parse_prop_item(r.read_bytes()?, depth + 1)?),
            (1 | 2, _) => bail!("Wire type mismatch in PropDict"),
            _ => r.skip_field(w, depth + 1)?,
        }
    }
    Ok(d)
}

fn parse_prop_item(buf: &[u8], depth: usize) -> Result<PropItem> {
    if depth > MAX_NESTING_DEPTH {
        bail!("Message nesting exceeds limit");
    }
    let mut r = WireReader::new(buf);
    let mut item = PropItem::default();
    while !r.is_eof() {
        let (f, w) = r.read_tag()?;
        match (f, w) {
            (1, 0) => item.oper = Some(r.read_varint()? as u32),
            (2, 2) => item.name = Some(parse_prop_value(r.read_bytes()?, depth + 1)?),
            (3, 2) => item.value = Some(parse_prop_value(r.read_bytes()?, depth + 1)?),
            (4, 2) => item.dict = Some(Box::new(parse_prop_dict(r.read_bytes()?, depth + 1)?)),
            (5, 2) => {
                let (am, _) = parse_area_message(r.read_bytes()?, depth + 1)?;
                item.msg = Some(Box::new(am));
            }
            (6, 2) => item.path.push(parse_prop_value(r.read_bytes()?, depth + 1)?),
            (7, 2) => item.eid = Some(r.read_bytes()?.to_vec()),
            (8, 0) => item.ghost = Some(r.read_varint()? != 0),
            (9, 0) => item.flag = Some(r.read_varint()? as u32),
            (10, 0) => item.sindex = Some(r.read_varint()? as u32),
            (11, 0) => item.sync_stamp = Some(r.read_varint()? as u32),
            (12, 0) => item.timestamp = Some(r.read_varint()?),
            (1..=12, _) => bail!("Wire type mismatch in PropItem field {f}"),
            _ => r.skip_field(w, depth + 1)?,
        }
    }
    Ok(item)
}

fn parse_aoi_prop(buf: &[u8], depth: usize) -> Result<(AoiProp, bool)> {
    if depth > MAX_NESTING_DEPTH {
        bail!("Message nesting exceeds limit");
    }
    let mut r = WireReader::new(buf);
    let mut ap = AoiProp::default();
    while !r.is_eof() {
        let (f, w) = r.read_tag()?;
        match (f, w) {
            (1, 0) => {
                ap.guid = Some(r.read_varint()?);
                ap.has_known_fields = true;
            }
            (2, 2) => {
                ap.pos = Some(parse_position_info(r.read_bytes()?, depth + 1)?);
                ap.has_known_fields = true;
            }
            (3, 2) => {
                ap.props.push(parse_prop_item(r.read_bytes()?, depth + 1)?);
                ap.has_known_fields = true;
            }
            (4, 2) => {
                let (ai, _) = parse_aoi_info(r.read_bytes()?, depth + 1)?;
                ap.aoi_info = Some(ai);
                ap.has_known_fields = true;
            }
            (1..=4, _) => bail!("Wire type mismatch in AoiProp"),
            _ => r.skip_field(w, depth + 1)?,
        }
    }
    let known = ap.has_known_fields;
    Ok((ap, known))
}

fn parse_area_message(buf: &[u8], depth: usize) -> Result<(AreaMessage, bool)> {
    if depth > MAX_NESTING_DEPTH {
        bail!("Message nesting exceeds limit");
    }
    let mut r = WireReader::new(buf);
    let mut id = None;
    let mut guid = None;
    let mut method = None;
    let mut param = None;
    let mut smsgpack = None;
    let mut known = false;
    while !r.is_eof() {
        let (f, w) = r.read_tag()?;
        match (f, w) {
            (1, 2) => {
                id = Some(r.read_bytes()?.to_vec());
                known = true;
            }
            (2, 0) => {
                guid = Some(r.read_varint()?);
                known = true;
            }
            (3, 2) => {
                let (m, _) = parse_md5_or_index(r.read_bytes()?, depth + 1)?;
                method = Some(m);
                known = true;
            }
            (4, 2) => {
                param = Some(Box::new(parse_prop_item(r.read_bytes()?, depth + 1)?));
                known = true;
            }
            (5 | 8 | 11, 2) => {
                let _ = r.read_bytes()?;
                known = true;
            }
            (6 | 7 | 9 | 10, 0) => {
                let _ = r.read_varint()?;
                known = true;
            }
            (12, 2) => {
                smsgpack = Some(r.read_bytes()?.to_vec());
                known = true;
            }
            (1..=12, _) => bail!("Wire type mismatch in AreaMessage field {f}"),
            _ => r.skip_field(w, depth + 1)?,
        }
    }
    let method = method.ok_or_else(|| anyhow!("Missing required AreaMessage.method"))?;
    Ok((
        AreaMessage {
            id,
            guid,
            method,
            param,
            smsgpack,
        },
        known,
    ))
}

fn parse_area_create_entity(buf: &[u8], depth: usize) -> Result<(AreaCreateEntityMsg, bool)> {
    if depth > MAX_NESTING_DEPTH {
        bail!("Message nesting exceeds limit");
    }
    let mut r = WireReader::new(buf);
    let mut name = None;
    let mut id = None;
    let mut guid = None;
    let mut param = None;
    let mut props = None;
    let mut known = false;
    while !r.is_eof() {
        let (f, w) = r.read_tag()?;
        match (f, w) {
            (1, 2) => {
                name = Some(r.read_bytes()?.to_vec());
                known = true;
            }
            (2, 2) => {
                id = Some(r.read_bytes()?.to_vec());
                known = true;
            }
            (3, 0) => {
                guid = Some(r.read_varint()?);
                known = true;
            }
            (4 | 9, 0) => {
                let _ = r.read_varint()?;
                known = true;
            }
            (5, 2) => {
                param = Some(Box::new(parse_prop_item(r.read_bytes()?, depth + 1)?));
                known = true;
            }
            (6, 2) => {
                let (ap, _) = parse_aoi_prop(r.read_bytes()?, depth + 1)?;
                props = Some(ap);
                known = true;
            }
            (7 | 8, 2) => {
                let _ = r.read_bytes()?;
                known = true;
            }
            (1..=9, _) => bail!("Wire type mismatch in AreaCreateEntityMsg field {f}"),
            _ => r.skip_field(w, depth + 1)?,
        }
    }
    Ok((
        AreaCreateEntityMsg {
            name: name.ok_or_else(|| anyhow!("Missing required AreaCreateEntityMsg.name"))?,
            id: id.ok_or_else(|| anyhow!("Missing required AreaCreateEntityMsg.id"))?,
            guid: guid.ok_or_else(|| anyhow!("Missing required AreaCreateEntityMsg.guid"))?,
            param,
            props,
        },
        known,
    ))
}

fn parse_space_data(buf: &[u8], depth: usize) -> Result<(SpaceData, bool)> {
    if depth > MAX_NESTING_DEPTH {
        bail!("Message nesting exceeds limit");
    }
    let mut r = WireReader::new(buf);
    let mut sd = SpaceData::default();
    while !r.is_eof() {
        let (f, w) = r.read_tag()?;
        match (f, w) {
            (1, 2) => {
                sd.key = Some(parse_prop_item(r.read_bytes()?, depth + 1)?);
                sd.has_known_fields = true;
            }
            (2, 2) => {
                sd.value = Some(parse_prop_item(r.read_bytes()?, depth + 1)?);
                sd.has_known_fields = true;
            }
            (3, 2) => {
                sd.dict = Some(parse_prop_dict(r.read_bytes()?, depth + 1)?);
                sd.has_known_fields = true;
            }
            (1..=3, _) => bail!("Wire type mismatch in SpaceData"),
            _ => r.skip_field(w, depth + 1)?,
        }
    }
    let known = sd.has_known_fields;
    Ok((sd, known))
}

fn parse_string_indexes(buf: &[u8], depth: usize) -> Result<()> {
    if depth > MAX_NESTING_DEPTH {
        bail!("Message nesting exceeds limit");
    }
    let mut r = WireReader::new(buf);
    let (mut hp, mut hh) = (false, false);
    while !r.is_eof() {
        let (f, w) = r.read_tag()?;
        match (f, w) {
            (1, 2) => {
                let _ = r.read_bytes()?;
            }
            (2, 0) => {
                let _ = r.read_varint()?;
                hp = true;
            }
            (3, 0) => {
                let _ = r.read_varint()?;
                hh = true;
            }
            (1..=3, _) => bail!("Wire type mismatch in StringIndexes"),
            _ => r.skip_field(w, depth + 1)?,
        }
    }
    if !(hp && hh) {
        bail!("Missing required StringIndexes fields");
    }
    Ok(())
}

/// Parses a normalized RPC body (2-byte LE method index + protobuf payload) under `IGateClient`.
pub fn parse_rpc_body(body: &[u8]) -> Result<(u16, GateClientMessage, bool)> {
    if body.len() < 2 {
        bail!("Short RPC body");
    }
    let method_index = u16::from_le_bytes([body[0], body[1]]);
    let payload = &body[2..];
    match method_index {
        0 => {
            // seed_reply -> SessionSeed (req seed=1, opt crypto=2, opt enable_zstd=3)
            let mut r = WireReader::new(payload);
            let mut seed = None;
            let mut known = false;
            while !r.is_eof() {
                let (f, w) = r.read_tag()?;
                match (f, w) {
                    (1, 0) => {
                        seed = Some(r.read_varint()? as i64);
                        known = true;
                    }
                    (2 | 3, 0) => {
                        let _ = r.read_varint()?;
                        known = true;
                    }
                    (1..=3, _) => bail!("Wire type mismatch in SessionSeed"),
                    _ => r.skip_field(w, 1)?,
                }
            }
            let seed = seed.ok_or_else(|| anyhow!("Missing required SessionSeed.seed"))?;
            Ok((0, GateClientMessage::SessionSeed { seed }, known))
        }
        1 | 18 => {
            // session_key_ok / switch_first_connection -> Void
            let mut r = WireReader::new(payload);
            while !r.is_eof() {
                let (_, w) = r.read_tag()?;
                r.skip_field(w, 1)?;
            }
            Ok((method_index, GateClientMessage::Void, false))
        }
        2 => {
            // connect_reply -> ConnectServerReply (opt routes=1, req type=2, opt sindexes=3)
            let mut r = WireReader::new(payload);
            let mut rtype = None;
            let mut known = false;
            while !r.is_eof() {
                let (f, w) = r.read_tag()?;
                match (f, w) {
                    (1, 2) => {
                        let _ = r.read_bytes()?;
                        known = true;
                    }
                    (2, 0) => {
                        let v = r.read_varint()? as i32;
                        if !(0..=6).contains(&v) {
                            bail!("Invalid ConnectServerReply.ReplyType enum {v}");
                        }
                        rtype = Some(v);
                        known = true;
                    }
                    (3, 2) => {
                        parse_string_indexes(r.read_bytes()?, 1)?;
                        known = true;
                    }
                    (1..=3, _) => bail!("Wire type mismatch in ConnectServerReply"),
                    _ => r.skip_field(w, 1)?,
                }
            }
            let reply_type =
                rtype.ok_or_else(|| anyhow!("Missing required ConnectServerReply.type"))?;
            Ok((2, GateClientMessage::ConnectServerReply { reply_type }, known))
        }
        3 | 4 => {
            // create_entity / destroy_entity -> EntityInfo
            let mut r = WireReader::new(payload);
            let mut known = false;
            while !r.is_eof() {
                let (f, w) = r.read_tag()?;
                match (f, w) {
                    (1 | 3 | 4, 2) => {
                        let _ = r.read_bytes()?;
                        known = true;
                    }
                    (2, 2) => {
                        let _ = parse_md5_or_index(r.read_bytes()?, 1)?;
                        known = true;
                    }
                    (1..=4, _) => bail!("Wire type mismatch in EntityInfo"),
                    _ => r.skip_field(w, 1)?,
                }
            }
            Ok((
                method_index,
                GateClientMessage::EntityInfo {
                    has_known_fields: known,
                },
                known,
            ))
        }
        5 => {
            // entity_message -> EntityMessage (opt routes=1, req id=2, req method=3, opt parameters=4)
            let mut r = WireReader::new(payload);
            let mut id = None;
            let mut method = None;
            let mut known = false;
            while !r.is_eof() {
                let (f, w) = r.read_tag()?;
                match (f, w) {
                    (1 | 4, 2) => {
                        let _ = r.read_bytes()?;
                        known = true;
                    }
                    (2, 2) => {
                        id = Some(r.read_bytes()?.to_vec());
                        known = true;
                    }
                    (3, 2) => {
                        let (m, _) = parse_md5_or_index(r.read_bytes()?, 1)?;
                        method = Some(m);
                        known = true;
                    }
                    (1..=4, _) => bail!("Wire type mismatch in EntityMessage"),
                    _ => r.skip_field(w, 1)?,
                }
            }
            Ok((
                5,
                GateClientMessage::EntityMessage {
                    id: id.ok_or_else(|| anyhow!("Missing required EntityMessage.id"))?,
                    method: method
                        .ok_or_else(|| anyhow!("Missing required EntityMessage.method"))?,
                },
                known,
            ))
        }
        6 => {
            // chat_to_client -> OutBandInfo (opt routes=1, req message=2)
            let mut r = WireReader::new(payload);
            let mut message = None;
            let mut known = false;
            while !r.is_eof() {
                let (f, w) = r.read_tag()?;
                match (f, w) {
                    (1, 2) => {
                        let _ = r.read_bytes()?;
                        known = true;
                    }
                    (2, 2) => {
                        message = Some(r.read_bytes()?.to_vec());
                        known = true;
                    }
                    (1 | 2, _) => bail!("Wire type mismatch in OutBandInfo"),
                    _ => r.skip_field(w, 1)?,
                }
            }
            Ok((
                6,
                GateClientMessage::OutBandInfo {
                    message: message.ok_or_else(|| anyhow!("Missing required OutBandInfo.message"))?,
                },
                known,
            ))
        }
        7 => {
            // reg_md5_index -> Md5OrIndex
            let (m, known) = parse_md5_or_index(payload, 0)?;
            Ok((7, GateClientMessage::Md5OrIndex(m), known))
        }
        8 => {
            // update_aoi_info -> AoiInfo
            let (ai, known) = parse_aoi_info(payload, 0)?;
            Ok((8, GateClientMessage::AoiInfo(ai), known))
        }
        9 => {
            // update_aoi_guid -> AoiGuid
            let (ag, known) = parse_aoi_guid(payload, 0)?;
            Ok((9, GateClientMessage::AoiGuid(ag), known))
        }
        10 => {
            // update_aoi_props -> AoiProp
            let (ap, known) = parse_aoi_prop(payload, 0)?;
            Ok((10, GateClientMessage::AoiProp(ap), known))
        }
        11 | 13 => {
            // entity_method / filter_entity_method -> AreaMessage
            let (am, known) = parse_area_message(payload, 0)?;
            Ok((method_index, GateClientMessage::AreaMessage(am), known))
        }
        12 => {
            // area_create_entity -> AreaCreateEntityMsg
            let (ace, known) = parse_area_create_entity(payload, 0)?;
            Ok((12, GateClientMessage::AreaCreateEntityMsg(ace), known))
        }
        14 => {
            // set_space_data -> SpaceData
            let (sd, known) = parse_space_data(payload, 0)?;
            Ok((14, GateClientMessage::SpaceData(sd), known))
        }
        15 => {
            // traceroute -> TraceRoute
            let mut r = WireReader::new(payload);
            let mut known = false;
            while !r.is_eof() {
                let (f, w) = r.read_tag()?;
                match (f, w) {
                    (1, 2) => {
                        let _ = r.read_bytes()?;
                        known = true;
                    }
                    (2..=9, 0) => {
                        let _ = r.read_varint()?;
                        known = true;
                    }
                    (1..=9, _) => bail!("Wire type mismatch in TraceRoute"),
                    _ => r.skip_field(w, 1)?,
                }
            }
            Ok((
                15,
                GateClientMessage::TraceRoute {
                    has_known_fields: known,
                },
                known,
            ))
        }
        16 => {
            // ping -> Ping (req clientid=1, req entityid=2, req stamp=3, opt data=4)
            let mut r = WireReader::new(payload);
            let (mut hc, mut he, mut stamp) = (false, false, None);
            let mut known = false;
            while !r.is_eof() {
                let (f, w) = r.read_tag()?;
                match (f, w) {
                    (1, 2) => {
                        let _ = r.read_bytes()?;
                        hc = true;
                        known = true;
                    }
                    (2, 2) => {
                        let _ = r.read_bytes()?;
                        he = true;
                        known = true;
                    }
                    (3, 0) => {
                        stamp = Some(r.read_varint()?);
                        known = true;
                    }
                    (4, 2) => {
                        let _ = r.read_bytes()?;
                        known = true;
                    }
                    (1..=4, _) => bail!("Wire type mismatch in Ping"),
                    _ => r.skip_field(w, 1)?,
                }
            }
            if !hc || !he || stamp.is_none() {
                bail!("Missing required Ping fields");
            }
            Ok((
                16,
                GateClientMessage::Ping {
                    stamp: stamp.unwrap(),
                },
                known,
            ))
        }
        17 => {
            // spectate_message -> SpectateMessage (req data=1, req id=2)
            let mut r = WireReader::new(payload);
            let (mut hd, mut id) = (false, None);
            let mut known = false;
            while !r.is_eof() {
                let (f, w) = r.read_tag()?;
                match (f, w) {
                    (1, 2) => {
                        let _ = r.read_bytes()?;
                        hd = true;
                        known = true;
                    }
                    (2, 0) => {
                        id = Some(r.read_varint()? as u32);
                        known = true;
                    }
                    (1 | 2, _) => bail!("Wire type mismatch in SpectateMessage"),
                    _ => r.skip_field(w, 1)?,
                }
            }
            if !hd || id.is_none() {
                bail!("Missing required SpectateMessage fields");
            }
            Ok((
                17,
                GateClientMessage::SpectateMessage { id: id.unwrap() },
                known,
            ))
        }
        _ => bail!("Server method index {method_index} outside recorded schema (0..19)"),
    }
}

#[derive(Debug, Clone)]
pub struct OfflineSchemaVerification {
    pub valid: bool,
    pub checked_records: usize,
    pub distinct_methods: usize,
    pub records_with_known_fields: usize,
    pub error: Option<String>,
}

/// Pure-Rust equivalent of `tools/verify-rpc-bodies-offline.py`.
pub fn verify_rpc_bodies_offline(bodies: &[&[u8]], min_records: usize) -> OfflineSchemaVerification {
    let mut methods = HashSet::new();
    let mut nonempty = 0usize;
    let mut checked = 0usize;
    for body in bodies {
        match parse_rpc_body(body) {
            Ok((mi, _, has_known)) => {
                methods.insert(mi);
                if has_known {
                    nonempty += 1;
                }
                checked += 1;
            }
            Err(e) => {
                return OfflineSchemaVerification {
                    valid: false,
                    checked_records: checked,
                    distinct_methods: methods.len(),
                    records_with_known_fields: nonempty,
                    error: Some(e.to_string()),
                };
            }
        }
    }
    let valid = checked >= min_records && methods.len() >= 2 && nonempty >= 3;
    OfflineSchemaVerification {
        valid,
        checked_records: checked,
        distinct_methods: methods.len(),
        records_with_known_fields: nonempty,
        error: None,
    }
}
