//! Per-host shard placement (pure) and the capacity ledger (SQLite).
//!
//! Each host is planned independently from its own accounts. Every stripe
//! gets k+m distinct eligible accounts of that host; the profile never
//! shrinks and different indexes never share an account. A host that cannot
//! comply is reported blocked with a reason. Another host's account count
//! never changes a plan.
//!
//! Eligibility is independent per account: lifecycle (only `active` takes new
//! shards), current availability, known limits (an unknown byte quota, slot
//! limit, or object-size limit makes the account ineligible for new data, never
//! "unlimited"), object size, repair headroom, and existing reservations.
//!
//! Selection is greedy and deterministic: each stripe takes the k+m accounts
//! that can still take the most objects (the tighter of byte room and object
//! slots), then the most bytes, then the lowest account id. For equal-size
//! objects this spreads load evenly and places as many stripes as fit; a
//! randomized comparison against the exact bound found no counterexample, and
//! a bytes-only order provably can fall short (see the unit tests). A plan
//! holds `stripes x (k+m)` account ids in memory.

mod ledger;

pub use ledger::{CapacityLedger, PlacementError, Reservation};
pub(crate) use ledger::{
    HostRoom, ReserveRequest, host_room, plan_missing_in, reserve_in, reserve_mirror_in,
};

use crate::hosts::{AccountId, HostId, Lifecycle, Limit, Usage};
use crate::storage::format::{FormatError, Profile, VersionIdentity};

/// Default share of each account's byte limit kept free for repairs.
pub const DEFAULT_REPAIR_HEADROOM_PERCENT: u8 = 10;
/// Largest configurable headroom.
pub const MAX_REPAIR_HEADROOM_PERCENT: u8 = 50;

/// Why space is being placed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Purpose {
    /// New file data: must leave the repair headroom free.
    Write,
    /// Restoring protection: may use the headroom.
    Repair,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlacementPolicy {
    repair_headroom_percent: u8,
}

impl PlacementPolicy {
    pub fn new(repair_headroom_percent: u8) -> Option<Self> {
        (repair_headroom_percent <= MAX_REPAIR_HEADROOM_PERCENT).then_some(Self {
            repair_headroom_percent,
        })
    }

    pub fn repair_headroom_percent(&self) -> u8 {
        self.repair_headroom_percent
    }
}

impl Default for PlacementPolicy {
    fn default() -> Self {
        Self {
            repair_headroom_percent: DEFAULT_REPAIR_HEADROOM_PERCENT,
        }
    }
}

/// Object sizes of a version's stripes: all stripes share one size except
/// possibly the last.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StripeSizes {
    pub count: u64,
    pub object_len: u64,
    pub last_object_len: u64,
}

impl StripeSizes {
    pub fn of(identity: &VersionIdentity) -> Result<Self, FormatError> {
        let count = identity.stripe_count();
        Ok(Self {
            count,
            object_len: identity.object_len(0)?,
            last_object_len: identity.object_len(count - 1)?,
        })
    }

    pub fn len_of(&self, stripe: u64) -> u64 {
        if stripe + 1 == self.count {
            self.last_object_len
        } else {
            self.object_len
        }
    }

    /// The largest object any account would have to accept.
    pub fn max_object_len(&self) -> u64 {
        if self.count == 0 {
            0
        } else if self.count == 1 {
            self.last_object_len
        } else {
            self.object_len.max(self.last_object_len)
        }
    }
}

/// The latest observed capacity of an account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CapacityObservation {
    pub bytes: Usage,
    pub objects: Usage,
    pub max_object_bytes: Limit,
    pub observed_at_ms: i64,
}

/// Everything placement needs to know about one account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccountCandidate {
    pub account: AccountId,
    pub lifecycle: Lifecycle,
    /// The caller's current view of authentication and reachability.
    pub available: bool,
    pub capacity: Option<CapacityObservation>,
    pub reserved_bytes: u64,
    pub reserved_objects: u64,
}

/// Why an account cannot take any shard of this version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ineligible {
    Lifecycle(Lifecycle),
    Unavailable,
    NoCapacityObservation,
    BytesUnknown,
    ObjectSlotsUnknown,
    ObjectSizeUnknown,
    ObjectTooLarge { limit: u64 },
}

/// Why a host gets no placement for this version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Blocked {
    /// Fewer eligible accounts than the profile needs (an undersized host).
    TooFewEligibleAccounts { needed: u8, eligible: usize },
    /// Eligible accounts exist, but fewer than k+m have room for this stripe.
    InsufficientCapacity {
        stripe: u64,
        needed: u8,
        fitting: usize,
    },
}

/// Bytes and objects planned for one account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccountTotal {
    pub account: AccountId,
    pub bytes: u64,
    pub objects: u64,
}

/// Accounts per stripe: `stripes[s][i]` holds shard index `i` of stripe `s`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placement {
    pub stripes: Vec<Vec<AccountId>>,
    /// Per-account totals in account-id order.
    pub totals: Vec<AccountTotal>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostPlan {
    pub host: HostId,
    pub profile: Profile,
    /// Accounts excluded before selection, with reasons, for display.
    pub ineligible: Vec<(AccountId, Ineligible)>,
    pub outcome: Result<Placement, Blocked>,
}

/// Remaining room under a limit after usage, reservations, and headroom.
fn room(usage: Usage, reserved: u64, headroom_percent: u8) -> Option<u64> {
    match usage.limit {
        Limit::Unknown => None,
        Limit::Unlimited => Some(u64::MAX),
        Limit::Finite(limit) => {
            let kept = u128::from(limit) * u128::from(headroom_percent) / 100;
            // kept <= limit, so this fits in u64.
            let usable = limit - kept as u64;
            Some(usable.saturating_sub(usage.used.saturating_add(reserved)))
        }
    }
}

/// Shards one stripe needs on a host.
#[derive(Clone, Debug)]
pub(crate) struct StripeNeed {
    pub(crate) stripe: u64,
    pub(crate) object_len: u64,
    /// How many shards to place, each on its own account.
    pub(crate) count: usize,
    /// Accounts that already hold another index of the stripe.
    pub(crate) taken: Vec<AccountId>,
}

struct Slot {
    account: AccountId,
    bytes: u64,
    objects: u64,
    planned_bytes: u64,
    planned_objects: u64,
}

fn eligibility(
    candidate: &AccountCandidate,
    max_object_len: u64,
    headroom_percent: u8,
) -> Result<Slot, Ineligible> {
    if candidate.lifecycle != Lifecycle::Active {
        return Err(Ineligible::Lifecycle(candidate.lifecycle));
    }
    if !candidate.available {
        return Err(Ineligible::Unavailable);
    }
    let capacity = candidate
        .capacity
        .ok_or(Ineligible::NoCapacityObservation)?;
    let bytes = room(capacity.bytes, candidate.reserved_bytes, headroom_percent)
        .ok_or(Ineligible::BytesUnknown)?;
    let objects = room(capacity.objects, candidate.reserved_objects, 0)
        .ok_or(Ineligible::ObjectSlotsUnknown)?;
    match capacity.max_object_bytes {
        Limit::Unknown => return Err(Ineligible::ObjectSizeUnknown),
        Limit::Finite(limit) if max_object_len > limit => {
            return Err(Ineligible::ObjectTooLarge { limit });
        }
        _ => {}
    }
    Ok(Slot {
        account: candidate.account,
        bytes,
        objects,
        planned_bytes: 0,
        planned_objects: 0,
    })
}

/// Bytes `candidate` could take for new data, or `None` if it is not
/// eligible for any.
fn free_bytes(candidate: &AccountCandidate, policy: PlacementPolicy) -> Option<u64> {
    eligibility(candidate, 0, policy.repair_headroom_percent)
        .ok()
        .filter(|slot| slot.objects > 0)
        .map(|slot| slot.bytes)
}

/// Plans one host. Pure: no I/O and no shared state.
pub fn plan_host(
    host: HostId,
    accounts: &[AccountCandidate],
    profile: Profile,
    sizes: StripeSizes,
    purpose: Purpose,
    policy: PlacementPolicy,
) -> HostPlan {
    let headroom = match purpose {
        Purpose::Write => policy.repair_headroom_percent,
        Purpose::Repair => 0,
    };
    let mut ineligible = Vec::new();
    let mut slots = Vec::new();
    for candidate in accounts {
        match eligibility(candidate, sizes.max_object_len(), headroom) {
            Ok(slot) => slots.push(slot),
            Err(reason) => ineligible.push((candidate.account, reason)),
        }
    }
    ineligible.sort_by_key(|(id, _)| *id);
    let needed = profile.total_shards();
    let n = usize::from(needed);
    let outcome = if slots.len() < n {
        Err(Blocked::TooFewEligibleAccounts {
            needed,
            eligible: slots.len(),
        })
    } else {
        let needs = (0..sizes.count).map(|stripe| StripeNeed {
            stripe,
            object_len: sizes.len_of(stripe),
            count: n,
            taken: Vec::new(),
        });
        select(&mut slots, needs, sizes.max_object_len())
    };
    HostPlan {
        host,
        profile,
        ineligible,
        outcome,
    }
}

/// Plans only the shards in `needs`, beside what the host already holds
/// (ADR 0013 section 4). `stripes[i]` of the placement belongs to
/// `needs[i]`. Restores protection, so it may use the repair headroom.
pub(crate) fn plan_missing(
    accounts: &[AccountCandidate],
    total_shards: u8,
    needs: Vec<StripeNeed>,
) -> Result<Placement, Blocked> {
    let largest = needs.iter().map(|n| n.object_len).max().unwrap_or(0);
    let mut slots: Vec<Slot> = accounts
        .iter()
        .filter_map(|candidate| eligibility(candidate, largest, 0).ok())
        .collect();
    for need in &needs {
        let free = slots
            .iter()
            .filter(|s| !need.taken.contains(&s.account))
            .count();
        if free < need.count {
            return Err(Blocked::TooFewEligibleAccounts {
                needed: total_shards,
                eligible: free + need.taken.len(),
            });
        }
    }
    select(&mut slots, needs.into_iter(), largest)
}

fn select(
    slots: &mut [Slot],
    needs: impl Iterator<Item = StripeNeed>,
    max_object_len: u64,
) -> Result<Placement, Blocked> {
    let mut stripes = Vec::new();
    let mut order: Vec<usize> = (0..slots.len()).collect();
    // Objects an account can still take: the tighter of its byte room and
    // its object slots. Ordering by bytes alone can strand slot-limited
    // accounts and place fewer stripes than fit.
    let unit = max_object_len.max(1);
    let units = |s: &Slot| (s.bytes / unit).min(s.objects);
    for need in needs {
        let len = need.object_len;
        order.sort_by(|&a, &b| {
            units(&slots[b])
                .cmp(&units(&slots[a]))
                .then(slots[b].bytes.cmp(&slots[a].bytes))
                .then(slots[a].account.cmp(&slots[b].account))
        });
        let chosen: Vec<usize> = order
            .iter()
            .copied()
            .filter(|&i| {
                slots[i].bytes >= len
                    && slots[i].objects >= 1
                    && !need.taken.contains(&slots[i].account)
            })
            .take(need.count)
            .collect();
        if chosen.len() < need.count {
            return Err(Blocked::InsufficientCapacity {
                stripe: need.stripe,
                needed: u8::try_from(need.count).unwrap_or(u8::MAX),
                fitting: chosen.len(),
            });
        }
        let mut accounts = Vec::with_capacity(need.count);
        for i in chosen {
            let slot = &mut slots[i];
            slot.bytes -= len;
            slot.objects -= 1;
            slot.planned_bytes += len;
            slot.planned_objects += 1;
            accounts.push(slot.account);
        }
        stripes.push(accounts);
    }
    let mut totals: Vec<AccountTotal> = slots
        .iter()
        .filter(|s| s.planned_objects > 0)
        .map(|s| AccountTotal {
            account: s.account,
            bytes: s.planned_bytes,
            objects: s.planned_objects,
        })
        .collect();
    totals.sort_by_key(|t| t.account);
    Ok(Placement { stripes, totals })
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    fn observed(bytes: u64, objects: Limit, max_object: Limit) -> CapacityObservation {
        CapacityObservation {
            bytes: Usage {
                used: 0,
                limit: Limit::Finite(bytes),
            },
            objects: Usage {
                used: 0,
                limit: objects,
            },
            max_object_bytes: max_object,
            observed_at_ms: 0,
        }
    }

    fn account(id: i64, bytes: u64) -> AccountCandidate {
        AccountCandidate {
            account: AccountId::new(id),
            lifecycle: Lifecycle::Active,
            available: true,
            capacity: Some(observed(bytes, Limit::Unlimited, Limit::Unlimited)),
            reserved_bytes: 0,
            reserved_objects: 0,
        }
    }

    fn host(first_id: i64, count: usize, bytes: u64) -> Vec<AccountCandidate> {
        (0..count)
            .map(|i| account(first_id + i as i64, bytes))
            .collect()
    }

    fn sizes(count: u64, len: u64) -> StripeSizes {
        StripeSizes {
            count,
            object_len: len,
            last_object_len: len,
        }
    }

    fn plan(accounts: &[AccountCandidate], profile: Profile, s: StripeSizes) -> HostPlan {
        plan_host(
            HostId::new(1),
            accounts,
            profile,
            s,
            Purpose::Write,
            PlacementPolicy::default(),
        )
    }

    fn placed(plan: &HostPlan) -> &Placement {
        plan.outcome
            .as_ref()
            .unwrap_or_else(|b| panic!("blocked: {b:?}"))
    }

    #[test]
    fn hosts_of_five_eight_and_thirteen_each_place_three_two_locally() {
        for (first, count) in [(100, 5), (200, 8), (300, 13)] {
            let accounts = host(first, count, GIB);
            let plan = plan(&accounts, Profile::ThreeTwo, sizes(40, 1 << 20));
            let placement = placed(&plan);
            assert_eq!(placement.stripes.len(), 40);
            for stripe in &placement.stripes {
                assert_eq!(stripe.len(), 5);
                let mut distinct = stripe.clone();
                distinct.sort();
                distinct.dedup();
                assert_eq!(distinct.len(), 5, "no co-location");
                assert!(
                    stripe
                        .iter()
                        .all(|a| accounts.iter().any(|c| c.account == *a))
                );
            }
            // Equal capacities: load differs by at most one object.
            let counts: Vec<u64> = placement.totals.iter().map(|t| t.objects).collect();
            assert_eq!(counts.len(), count, "every account used");
            let (min, max) = (counts.iter().min(), counts.iter().max());
            assert!(max.zip(min).is_some_and(|(a, b)| a - b <= 1), "{counts:?}");
            assert_eq!(counts.iter().sum::<u64>(), 200);
        }
    }

    #[test]
    fn missing_shards_never_join_an_account_that_holds_another_index() {
        let mut accounts = host(1, 5, GIB);
        // The accounts already used have the most room.
        for taken in &mut accounts[..3] {
            taken.capacity = Some(observed(4 * GIB, Limit::Unlimited, Limit::Unlimited));
        }
        let need = |count| StripeNeed {
            stripe: 7,
            object_len: 1000,
            count,
            taken: (1..=3).map(AccountId::new).collect(),
        };
        let placement = plan_missing(&accounts, 5, vec![need(2)]);
        assert_eq!(
            placement.map(|p| p.stripes),
            Ok(vec![vec![AccountId::new(4), AccountId::new(5)]])
        );
        accounts.pop();
        assert_eq!(
            plan_missing(&accounts, 5, vec![need(2)]),
            Err(Blocked::TooFewEligibleAccounts {
                needed: 5,
                eligible: 4
            })
        );
    }

    #[test]
    fn undersized_hosts_are_blocked_never_narrowed() {
        for count in 0..5 {
            let plan = plan(&host(1, count, GIB), Profile::ThreeTwo, sizes(1, 1000));
            assert_eq!(
                plan.outcome,
                Err(Blocked::TooFewEligibleAccounts {
                    needed: 5,
                    eligible: count
                }),
                "{count} accounts"
            );
            assert_eq!(plan.profile, Profile::ThreeTwo);
        }
        // Three accounts can hold a 1+2 small file, two cannot.
        assert!(
            plan(&host(1, 3, GIB), Profile::OneTwo, sizes(1, 1000))
                .outcome
                .is_ok()
        );
        assert_eq!(
            plan(&host(1, 2, GIB), Profile::OneTwo, sizes(1, 1000)).outcome,
            Err(Blocked::TooFewEligibleAccounts {
                needed: 3,
                eligible: 2
            })
        );
    }

    #[test]
    fn each_ineligibility_is_reported_and_never_worked_around() {
        let mut accounts = host(1, 13, GIB);
        accounts[0].lifecycle = Lifecycle::Disabled;
        accounts[1].lifecycle = Lifecycle::Draining;
        accounts[2].lifecycle = Lifecycle::DeclaredLost;
        accounts[3].lifecycle = Lifecycle::Removed;
        accounts[4].available = false;
        accounts[5].capacity = None;
        accounts[6].capacity = Some(CapacityObservation {
            bytes: Usage {
                used: 0,
                limit: Limit::Unknown,
            },
            ..observed(GIB, Limit::Unlimited, Limit::Unlimited)
        });
        accounts[7].capacity = Some(observed(GIB, Limit::Unknown, Limit::Unlimited));
        accounts[8].capacity = Some(observed(GIB, Limit::Unlimited, Limit::Unknown));
        accounts[9].capacity = Some(observed(GIB, Limit::Unlimited, Limit::Finite(999)));
        let plan = plan(&accounts, Profile::ThreeTwo, sizes(3, 1000));
        let reasons: Vec<Ineligible> = plan.ineligible.iter().map(|(_, r)| *r).collect();
        assert_eq!(
            reasons,
            [
                Ineligible::Lifecycle(Lifecycle::Disabled),
                Ineligible::Lifecycle(Lifecycle::Draining),
                Ineligible::Lifecycle(Lifecycle::DeclaredLost),
                Ineligible::Lifecycle(Lifecycle::Removed),
                Ineligible::Unavailable,
                Ineligible::NoCapacityObservation,
                Ineligible::BytesUnknown,
                Ineligible::ObjectSlotsUnknown,
                Ineligible::ObjectSizeUnknown,
                Ineligible::ObjectTooLarge { limit: 999 },
            ]
        );
        // Three eligible accounts remain: a 3+2 host is blocked, not narrowed.
        assert_eq!(
            plan.outcome,
            Err(Blocked::TooFewEligibleAccounts {
                needed: 5,
                eligible: 3
            })
        );
    }

    #[test]
    fn capacity_reservations_slots_and_headroom_limit_placement() {
        // Five accounts of 1000 bytes with 10% headroom: 900 usable each.
        let accounts = host(1, 5, 1000);
        assert!(
            plan(&accounts, Profile::ThreeTwo, sizes(9, 100))
                .outcome
                .is_ok()
        );
        assert_eq!(
            plan(&accounts, Profile::ThreeTwo, sizes(10, 100)).outcome,
            Err(Blocked::InsufficientCapacity {
                stripe: 9,
                needed: 5,
                fitting: 0
            })
        );
        // A repair may use the headroom.
        let repair = plan_host(
            HostId::new(1),
            &accounts,
            Profile::ThreeTwo,
            sizes(10, 100),
            Purpose::Repair,
            PlacementPolicy::default(),
        );
        assert!(repair.outcome.is_ok());

        // Usage and reservations both count.
        let mut busy = accounts.clone();
        busy[0].reserved_bytes = 850;
        let p = plan(&busy, Profile::ThreeTwo, sizes(1, 100));
        assert_eq!(
            p.outcome,
            Err(Blocked::InsufficientCapacity {
                stripe: 0,
                needed: 5,
                fitting: 4
            })
        );
        let mut used = accounts.clone();
        used[1].capacity = Some(CapacityObservation {
            bytes: Usage {
                used: 850,
                limit: Limit::Finite(1000),
            },
            ..observed(1000, Limit::Unlimited, Limit::Unlimited)
        });
        assert!(
            plan(&used, Profile::ThreeTwo, sizes(1, 100))
                .outcome
                .is_err()
        );

        // Object slots.
        let mut slots = accounts.clone();
        slots[2].capacity = Some(observed(1000, Limit::Finite(2), Limit::Unlimited));
        assert!(
            plan(&slots, Profile::ThreeTwo, sizes(2, 10))
                .outcome
                .is_ok()
        );
        assert!(
            plan(&slots, Profile::ThreeTwo, sizes(3, 10))
                .outcome
                .is_err()
        );
        slots[2].reserved_objects = 1;
        assert!(
            plan(&slots, Profile::ThreeTwo, sizes(2, 10))
                .outcome
                .is_err()
        );
    }

    #[test]
    fn spare_accounts_absorb_what_full_ones_cannot() {
        // Eight accounts; two are nearly full. Every stripe avoids them once
        // they lack room, and nothing is co-located.
        let mut accounts = host(1, 8, 10_000);
        accounts[0].reserved_bytes = 8_950;
        accounts[1].reserved_bytes = 8_950;
        let plan = plan(&accounts, Profile::ThreeTwo, sizes(20, 100));
        let placement = placed(&plan);
        for t in &placement.totals {
            if t.account.get() <= 2 {
                assert!(t.bytes <= 50, "{t:?}");
            }
        }
        assert_eq!(placement.totals.iter().map(|t| t.objects).sum::<u64>(), 100);
    }

    #[test]
    fn slot_limited_accounts_are_not_stranded() {
        // (objects of room, object slots) per account; four 1+2 stripes fit
        // exactly. Choosing by bytes alone places only three.
        let shape = [(6, 3), (7, 1), (6, 4), (8, 7), (0, 5)];
        let accounts: Vec<_> = shape
            .iter()
            .enumerate()
            .map(|(i, &(room, slots))| {
                let mut a = account(i as i64 + 1, room * 1000);
                a.capacity = Some(observed(
                    room * 1000,
                    Limit::Finite(slots),
                    Limit::Unlimited,
                ));
                a
            })
            .collect();
        let repair = |count| {
            plan_host(
                HostId::new(1),
                &accounts,
                Profile::OneTwo,
                sizes(count, 1000),
                Purpose::Repair,
                PlacementPolicy::default(),
            )
        };
        assert_eq!(repair(4).outcome.map(|p| p.stripes.len()), Ok(4));
        assert_eq!(
            repair(5).outcome,
            Err(Blocked::InsufficientCapacity {
                stripe: 4,
                needed: 3,
                fitting: 1
            })
        );
    }

    #[test]
    fn selection_prefers_room_then_account_id_and_is_deterministic() {
        let mut accounts = host(1, 6, 10_000);
        accounts[5].capacity = Some(observed(20_000, Limit::Unlimited, Limit::Unlimited));
        let a = plan(&accounts, Profile::ThreeTwo, sizes(1, 100));
        let ids: Vec<i64> = placed(&a).stripes[0].iter().map(|a| a.get()).collect();
        assert_eq!(ids, [6, 1, 2, 3, 4]);
        assert_eq!(a, plan(&accounts, Profile::ThreeTwo, sizes(1, 100)));
    }

    #[test]
    fn the_last_stripe_may_be_smaller_and_unlimited_accounts_work() {
        let accounts: Vec<AccountCandidate> = (1..=5)
            .map(|i| AccountCandidate {
                capacity: Some(CapacityObservation {
                    bytes: Usage {
                        used: 0,
                        limit: Limit::Unlimited,
                    },
                    ..observed(0, Limit::Unlimited, Limit::Finite(500))
                }),
                ..account(i, 0)
            })
            .collect();
        let s = StripeSizes {
            count: 3,
            object_len: 500,
            last_object_len: 120,
        };
        let placement = placed(&plan(&accounts, Profile::ThreeTwo, s)).clone();
        assert_eq!(
            placement.totals.iter().map(|t| t.bytes).sum::<u64>(),
            5 * 1120
        );
        let too_big = StripeSizes {
            object_len: 501,
            ..s
        };
        assert_eq!(
            plan(&accounts, Profile::ThreeTwo, too_big).outcome,
            Err(Blocked::TooFewEligibleAccounts {
                needed: 5,
                eligible: 0
            })
        );
    }

    #[test]
    fn headroom_policy_is_bounded() {
        assert!(PlacementPolicy::new(50).is_some());
        assert!(PlacementPolicy::new(51).is_none());
        assert_eq!(PlacementPolicy::default().repair_headroom_percent(), 10);
    }
}
