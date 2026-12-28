//! Assign recovery evidence to physical, stable Claude slots. This ledger is
//! advisory only: it never withholds a real free account from a request.
//! In particular, one free slot cannot prove two simultaneous recoveries.
use super::{Authority, TransferInput};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Default)]
pub(super) struct Claim {
    at: u64,
    candidates: BTreeSet<String>,
    free: BTreeMap<String, usize>,
}

impl Claim {
    pub fn active(&self) -> bool {
        !self.candidates.is_empty()
    }

    pub fn stale(&self, now: u64) -> bool {
        self.active() && now.saturating_sub(self.at) > 5000
    }

    /// Existing verified claims have priority. Prefer identities with fewer
    /// other interested scopes so a flexible source can leave the one
    /// compatible identity to a rarer model on the next inventory update.
    pub fn allocate(
        scopes: &BTreeMap<String, Authority>,
        key: &str,
        input: &TransferInput,
        now: u64,
    ) -> Option<(usize, Self)> {
        let scope = scopes.get(key)?;
        let model = scope.models.get(&input.attempt.model)?;
        if input.stable_identities.is_empty()
            || (scope.opened_ms.is_none() && model.claim.candidates.is_empty())
        {
            return None;
        }
        let mut demand = if scope.opened_ms.is_some() {
            input.demand.max(model.claim_size(now))
        } else {
            input.demand
        };
        let mut interest = BTreeMap::<&str, (usize, usize)>::new();
        for (other_key, other) in scopes {
            for (name, source) in &other.models {
                if (key == other_key && *name == input.attempt.model) || source.claim.stale(now) {
                    continue;
                }
                for id in &source.claim.candidates {
                    let entry = interest.entry(id).or_default();
                    entry.0 += 1;
                    entry.1 += source.claim.free.get(id).copied().unwrap_or_default();
                }
            }
        }
        let mut observed = Self {
            at: now,
            ..Self::default()
        };
        let mut stable = 0usize;
        let mut slots = Vec::new();
        for (id, free, held) in &input.stable_identities {
            if !observed.candidates.insert(id.clone()) {
                continue;
            }
            let (competition, reserved) = interest.get(id.as_str()).copied().unwrap_or_default();
            let available = free.saturating_sub(reserved);
            stable = stable.saturating_add(available).saturating_add(*held);
            demand = demand.saturating_sub(*held);
            if available != 0 {
                slots.push((competition, id, available));
            }
        }
        slots.sort_unstable();
        for (_, id, allowed) in slots {
            if demand == 0 {
                break;
            }
            let granted = demand.min(allowed);
            observed.free.insert(id.clone(), granted);
            demand -= granted;
        }
        Some((input.stable_capacity.min(stable), observed))
    }
}
