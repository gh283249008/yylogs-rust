//! A single checkpoint of ordinary credits. Data after the first unsettled hit,
//! reconstructed gaps and settlement adjustments are always evaluated afresh.
use super::*;

#[derive(Clone, Default)]
pub(super) struct Direct {
    pub actors: Vec<ActorAttributionRow>,
    pub mechanics: Vec<MechanicAttributionRow>,
    pub transfers: BTreeMap<String, TransferRow>,
    pub issues: BTreeMap<String, usize>,
    pub hits_count: usize,
    pub hits_with_skipped_rules: usize,
    pub personal_baseline_known_hits: usize,
    pub observed_personal_baseline_hits: usize,
}

pub(super) struct Boundary {
    pub through: usize,
    pub choices: SchoolChoices,
    pub observed: Vec<f64>,
}

impl Boundary {
    pub fn at(through: usize, choices: &SchoolChoices, actors: &[ActorAttributionRow]) -> Self {
        // A snapshot may have seen thousands of distinct (and unknown) skills.
        // Only the last concrete evidence and conflict state are needed per actor.
        let mut keep = SchoolChoices {
            by_actor: choices.by_actor.clone(),
            conflicts: choices.conflicts.clone(),
            ..Default::default()
        };
        for &(_, key) in keep.by_actor.values() {
            keep.resolved.insert(key, choices.resolved[&key].clone());
        }
        Self {
            through,
            choices: keep,
            observed: actors.iter().map(|a| a.observed_damage).collect(),
        }
    }
}

pub(super) struct Prefix {
    pub token: Arc<()>,
    pub ordinal: u64,
    pub cutoff: f64,
    pub policy: String,
    pub baseline: String,
    pub through: usize,
    pub by_actor: Vec<Vec<usize>>,
    pub choices: SchoolChoices,
    pub school_ids: Vec<Option<i64>>,
    pub gaps: SavedGaps,
    pub direct: Direct,
}

impl Prefix {
    pub fn matches(
        &self,
        cur: &ActivePull,
        counters: &CumulativeCounterSnapshot,
        cutoff: f64,
        bundle: &RdpsRuleBundle,
        baseline: &ActiveBaselineProfile,
    ) -> bool {
        Arc::ptr_eq(&self.token, &cur.token)
            && self.through <= cur.hits.len()
            && self.ordinal <= counters.transport_record_ordinal.unwrap_or_default()
            && self.cutoff <= cutoff
            && self.policy == bundle.policy.policy_sha256
            && self.baseline == baseline.config_sha256
            && self.direct.actors.len() == counters.actors.len()
            && self
                .direct
                .actors
                .iter()
                .zip(&counters.actors)
                .all(|(prev, next)| prev.id == next.id_hash && prev.damage <= next.damage)
    }
}

use crate::gap_reconstruct::ReconstructedGapResult;

struct SavedGap {
    position: (usize, usize),
    target: Option<String>,
    amount: f64,
    result: ReconstructedGapResult,
}

/// An append-only history fixes each tick's attributes, effects and previous
/// counter per actor. Withdrawals and newly observed targets still change the
/// residual. Match those inputs again every time. Never cache a gap total.
#[derive(Default)]
pub(super) struct SavedGaps {
    pub schools: HashMap<String, EncounterSchool>,
    rows: VecDeque<SavedGap>,
}

impl SavedGaps {
    pub fn take(
        &mut self,
        position: (usize, usize),
        target: Option<&str>,
        amount: f64,
    ) -> Option<ReconstructedGapResult> {
        while self.rows.front().is_some_and(|row| row.position < position) {
            self.rows.pop_front();
        }
        if self.rows.front()?.position != position {
            return None;
        }
        let row = self.rows.pop_front()?;
        (row.amount.to_bits() == amount.to_bits() && row.target.as_deref() == target)
            .then_some(row.result)
    }

    pub fn remember(
        &mut self,
        limit: usize,
        position: (usize, usize),
        target: Option<&str>,
        amount: f64,
        result: ReconstructedGapResult,
    ) -> Vec<String> {
        // Keep at most one entry per history tick across the entire group.
        if self.rows.len() >= limit {
            return result.issues;
        }
        let issues = result.issues.clone();
        self.rows.push_back(SavedGap {
            position,
            target: target.map(str::to_owned),
            amount,
            result,
        });
        issues
    }
}
