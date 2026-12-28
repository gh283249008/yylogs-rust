//! Evidence from the original stream, including excluded hits. Records kept
//! here are never appended to the admitted hit ledger.
use super::*;
use crate::attribution_stream::ActivePull;
use serde_json::{json, Value};
use std::sync::Arc;

pub(super) struct Observation<'a> {
    pub source: &'a str,
    pub target: &'a str,
    pub amount: f64,
    pub calcpoint: Option<i64>,
    pub time: Option<f64>,
    pub record: Option<u64>,
    pub sequence: Option<u64>,
    pub schema: Option<u32>,
    pub included: bool,
    pub current: Option<&'a ActivePull>,
}

#[derive(Clone)]
struct Origin {
    record: u64,
    sequence: u64,
    time: f64,
    amount: f64,
    calcpoint: Option<i64>,
    schema: Option<u32>,
    pull: Option<Arc<()>>,
}

#[derive(Default)]
pub(super) struct EarlyWindow {
    invalid: bool,
    origins: Vec<Origin>,
    refs: HashSet<(u64, u64)>,
}

impl EarlyWindow {
    pub fn observe(
        &mut self,
        e: &Observation<'_>,
        open: &windows::Event,
        rule: &RecordedModelRule,
        engine: &PersonalBuffEngine,
        count: &mut usize,
        limit: usize,
    ) {
        if self.invalid || open.source.as_deref() != Some(e.source) || open.target != e.target {
            return;
        }
        let Some(record) = ordinal(e.record).filter(|r| *r >= open.record) else {
            self.invalid = true;
            return;
        };
        if record == open.record || e.amount == 0.0 {
            return;
        }
        let eligible = rule.calcpoint_tag.and_then(|tag| engine.calcpoint_has_tag(e.calcpoint, tag, e.schema));
        if eligible == Some(false) {
            return;
        }
        if *count >= limit {
            *count = limit.saturating_add(1);
            return;
        }
        let (Some(sequence), Some(time)) = (ordinal(e.sequence), e.time) else {
            self.invalid = true;
            return;
        };
        if eligible != Some(true) || time < open.time || !time.is_finite()
            || !e.amount.is_finite() || e.amount <= 0.0
            || !self.refs.insert((record, sequence))
            || self.origins.last().is_some_and(|h| record < h.record || time < h.time)
            || !rule.prestart.as_ref().is_some_and(|p| self.origins.len() < p.max_origins_per_window)
        {
            self.invalid = true;
            return;
        }
        *count += 1;
        self.origins.push(Origin {
            record, sequence, time, amount: e.amount, calcpoint: e.calcpoint, schema: e.schema,
            pull: e.current.filter(|_| e.included).map(|p| p.token.clone()),
        });
    }

    pub fn proof(
        &self,
        pull: &ActivePull,
        window: &RecordedWindow,
        hits: &[&AdmittedHit],
    ) -> Option<Value> {
        if self.invalid || self.origins.is_empty() || self.origins.len() != hits.len() {
            return None;
        }
        let mut index = HashMap::new();
        for hit in hits {
            let key = (ordinal(hit.transport_record_ordinal)?, ordinal(hit.hit_input.sequence)?);
            if index.insert(key, hit).is_some() {
                return None;
            }
        }
        for e in &self.origins {
            let h = index.get(&(e.record, e.sequence))?;
            if !Arc::ptr_eq(e.pull.as_ref()?, &pull.token)
                || e.time < pull.start_ms || e.time > pull.end_ms? || e.record >= window.remove.record
                || h.amount != e.amount || h.raw_calcpoint_id != e.calcpoint
                || h.hit_input.schema_preset != e.schema || h.timestamp_ms != e.time
                || Some(h.source_actor_hash.as_str()) != window.apply.source.as_deref()
                || h.target_actor_hash != window.apply.target
            {
                return None;
            }
        }
        Some(json!({"basis":"complete-observed-origins-in-same-encounter",
            "originals":hits.len(), "applyRecord":window.apply.record}))
    }
}

pub(super) struct Excluded {
    pub source: String,
    pub target: String,
    pub amount: f64,
    pub time: f64,
    pub record: u64,
    pub sequence: u64,
}

impl Excluded {
    pub fn proof(&self) -> Value {
        json!({"record":self.record, "sequence":self.sequence, "source":self.source,
            "target":self.target, "amount":self.amount})
    }
}

#[derive(Default)]
pub(super) struct Ledger {
    pull: Option<Arc<()>>,
    invalid: bool,
    events: Vec<Excluded>,
    refs: HashSet<(u64, u64)>,
}

impl Ledger {
    pub fn observe(&mut self, e: &Observation<'_>, limit: usize) {
        let Some(pull) = e.current else { return };
        if !self.pull.as_ref().is_some_and(|a| Arc::ptr_eq(a, &pull.token)) {
            *self = Self { pull: Some(pull.token.clone()), ..Self::default() };
        }
        if self.invalid || e.included || e.amount == 0.0 {
            return;
        }
        let (Some(record), Some(sequence), Some(time)) =
            (ordinal(e.record), ordinal(e.sequence), e.time) else {
            self.invalid = true;
            return;
        };
        if e.source.is_empty() || e.target.is_empty() || !e.amount.is_finite()
            || e.amount <= 0.0 || !time.is_finite() || self.refs.contains(&(record, sequence))
            || self.events.last().is_some_and(|h| record < h.record) || self.events.len() >= limit
        {
            self.invalid = true;
            return;
        }
        if time >= pull.start_ms {
            self.refs.insert((record, sequence));
            self.events.push(Excluded {
                record, sequence, time, amount: e.amount,
                source: e.source.to_owned(), target: e.target.to_owned(),
            });
        }
    }

    pub fn events(&self, pull: &ActivePull) -> Option<&[Excluded]> {
        (!self.invalid && Arc::ptr_eq(self.pull.as_ref()?, &pull.token)).then_some(self.events.as_slice())
    }
}
