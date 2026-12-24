//! Records the ordered memory pools of a capacity comparison.
//!
//! The record keeps the facts a later solver needs without identifying devices or workloads.
//! Replay does not fill in missing measurements or claims.

use dotcore_proto::dotcore::telemetry::record::v1::{
    CapacityPolicy, CapacityPoolInput, CapacityPoolKind,
};

use super::{Occupancy, Policy, Pool, PoolKind, TargetCapacity};

/// Whether the target was built with an authoritative inventory of competing claims.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaimInventory {
    /// The target accounted for every workload known to its claim authority.
    Known,

    /// No claim inventory was read for the target.
    Unavailable,
}

/// Why recorded memory pools cannot support a capacity comparison.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum CapacityReplayError {
    #[error("capacity comparison has no supported policy")]
    UnsupportedPolicy,

    #[error("capacity comparison requires device pools followed by exactly one host pool")]
    InvalidPoolOrder,

    #[error("capacity pool at index {index} is invalid: {reason}")]
    InvalidPool { index: usize, reason: &'static str },

    #[error("capacity pool at index {index} has insufficient evidence: {reason}")]
    InsufficientPool { index: usize, reason: &'static str },
}

impl TargetCapacity {
    /// Records the pools in solver order, without device or workload identities.
    /// Claims are absent when the inventory was not read, even if the pools count none.
    pub(crate) fn record_pool_inputs(&self, claims: ClaimInventory) -> Vec<CapacityPoolInput> {
        self.pools
            .iter()
            .map(|pool| CapacityPoolInput {
                kind: match pool.kind {
                    PoolKind::Device => CapacityPoolKind::Device,
                    PoolKind::Host => CapacityPoolKind::Host,
                }
                .into(),
                total_bytes: pool.total_bytes,
                measured_used_bytes: pool.occupancy.measured_bytes,
                known_claimed_bytes: (claims == ClaimInventory::Known)
                    .then_some(pool.occupancy.known_claimed_bytes),
                has_unknown_claims: (claims == ClaimInventory::Known)
                    .then_some(!pool.occupancy.unknown_claims.is_empty()),
                working_set_limit_bytes: pool.working_set_limit_bytes,
            })
            .collect()
    }

    /// Rebuilds the ordered pools for the recorded comparison policy, not for a placement view.
    /// A free-memory comparison needs measured use and complete, known claims. A total-memory
    /// comparison uses the totals alone. Callers check that the pool list covers the launch target.
    pub(crate) fn replay_pool_inputs(
        inputs: &[CapacityPoolInput],
        recorded_policy: CapacityPolicy,
    ) -> Result<(Self, Policy), CapacityReplayError> {
        let policy = match recorded_policy {
            CapacityPolicy::FreeNow => Policy::FREE_NOW,
            CapacityPolicy::Total => Policy::TOTAL,
            CapacityPolicy::Unspecified => return Err(CapacityReplayError::UnsupportedPolicy),
        };
        validate_pool_inputs(inputs)?;
        let pools = inputs
            .iter()
            .enumerate()
            .map(|(index, input)| replay_pool(index, input, policy))
            .collect::<Result<_, _>>()?;
        Ok((Self { pools }, policy))
    }
}

fn validate_pool_inputs(inputs: &[CapacityPoolInput]) -> Result<(), CapacityReplayError> {
    let (host, devices) = inputs
        .split_last()
        .ok_or(CapacityReplayError::InvalidPoolOrder)?;
    if host.kind() != CapacityPoolKind::Host
        || devices
            .iter()
            .any(|pool| pool.kind() != CapacityPoolKind::Device)
    {
        return Err(CapacityReplayError::InvalidPoolOrder);
    }

    for (index, input) in inputs.iter().enumerate() {
        let reason = if input.total_bytes == Some(0) {
            "pool total is zero"
        } else if input
            .measured_used_bytes
            .zip(input.total_bytes)
            .is_some_and(|(used, total)| used > total)
        {
            "measured use exceeds the pool total"
        } else if input.working_set_limit_bytes.is_some() && !devices.is_empty() {
            "working-set limit belongs only to a unified pool"
        } else {
            continue;
        };
        return Err(CapacityReplayError::InvalidPool { index, reason });
    }
    Ok(())
}

fn replay_pool(
    index: usize,
    input: &CapacityPoolInput,
    policy: Policy,
) -> Result<Pool, CapacityReplayError> {
    let insufficient = |reason| CapacityReplayError::InsufficientPool { index, reason };
    let total_bytes = input
        .total_bytes
        .ok_or_else(|| insufficient("pool total is missing"))?;
    let occupancy = if policy == Policy::FREE_NOW {
        match input.has_unknown_claims {
            Some(false) => {}
            Some(true) => return Err(insufficient("a competing claim has unknown size")),
            None => return Err(insufficient("competing claim status is missing")),
        }
        Occupancy {
            measured_bytes: Some(
                input
                    .measured_used_bytes
                    .ok_or_else(|| insufficient("measured use is missing or stale"))?,
            ),
            known_claimed_bytes: input
                .known_claimed_bytes
                .ok_or_else(|| insufficient("known claim total is missing"))?,
            ..Occupancy::default()
        }
    } else {
        // The total policy ignores occupancy. Keeping it unavailable also prevents the replay
        // from treating incomplete claims as zero if used for a free-memory comparison.
        Occupancy::default()
    };
    Ok(Pool {
        kind: match input.kind() {
            CapacityPoolKind::Device => PoolKind::Device,
            CapacityPoolKind::Host => PoolKind::Host,
            CapacityPoolKind::Unspecified => return Err(CapacityReplayError::InvalidPoolOrder),
        },
        device: None,
        total_bytes: Some(total_bytes),
        working_set_limit_bytes: input.working_set_limit_bytes,
        occupancy,
    })
}

#[cfg(test)]
mod tests {
    use dotcore_domain::MemoryArchitecture;
    use dotcore_proto::dotcore::telemetry::record::v1::{
        CapacityPolicy, CapacityPoolInput, CapacityPoolKind,
    };

    use crate::capacity::{
        Estimate, LargestTotalContext, Occupancy, Policy, Pool, PoolDevice, PoolKind,
        TargetCapacity, Workload, WorkloadKey, WorkloadPhase,
        decision_inputs::{CapacityReplayError, ClaimInventory},
        demand, largest_total_context, whole_pool_claim,
    };

    #[test]
    fn records_and_replays_anonymous_pools_in_solver_order() {
        let target = TargetCapacity {
            pools: vec![
                device("gpu-z", 1_000, 100),
                device("gpu-a", 2_000, 150),
                host(4_000, 200),
            ],
        };
        let inputs = target.record_pool_inputs(ClaimInventory::Known);
        assert_eq!(
            inputs
                .iter()
                .map(|pool| (
                    pool.kind(),
                    pool.total_bytes,
                    pool.measured_used_bytes,
                    pool.known_claimed_bytes,
                    pool.has_unknown_claims,
                ))
                .collect::<Vec<_>>(),
            [
                (
                    CapacityPoolKind::Device,
                    Some(1_000),
                    Some(100),
                    Some(0),
                    Some(false)
                ),
                (
                    CapacityPoolKind::Device,
                    Some(2_000),
                    Some(150),
                    Some(0),
                    Some(false)
                ),
                (
                    CapacityPoolKind::Host,
                    Some(4_000),
                    Some(200),
                    Some(0),
                    Some(false)
                ),
            ]
        );
        let (replayed, policy) =
            TargetCapacity::replay_pool_inputs(&inputs, CapacityPolicy::FreeNow)
                .expect("replay dedicated pools");
        assert_eq!(policy, Policy::FREE_NOW);
        assert_eq!(replayed.record_pool_inputs(ClaimInventory::Known), inputs);
        assert!(replayed.pools.iter().all(|pool| pool.device.is_none()));
        assert_eq!(
            demand(
                &Estimate {
                    accelerator_bytes: Some(5),
                    host_bytes: Some(1),
                },
                &replayed,
            )
            .expect("demand on replayed pools")
            .bytes(),
            [3, 2, 1],
        );
    }

    #[test]
    fn replay_counts_competing_claims_only_beyond_measured_use() {
        let target = dedicated();
        let inputs = target.record_pool_inputs(ClaimInventory::Known);
        let (empty, policy) = TargetCapacity::replay_pool_inputs(&inputs, CapacityPolicy::FreeNow)
            .expect("replay without competing claims");
        assert_eq!(
            largest(&empty, policy),
            Some(LargestTotalContext::Bounded(890))
        );

        let claiming = |accelerator_bytes| Workload {
            key: WorkloadKey::inference("competing"),
            phase: WorkloadPhase::Starting,
            expects_use: true,
            claim_while_running: false,
            memory_architecture: MemoryArchitecture::Dedicated,
            device_ids: vec!["gpu-z".to_owned()],
            estimate: Estimate {
                accelerator_bytes,
                host_bytes: Some(5),
            },
            attributed: Some([("gpu-z".to_owned(), 40)].into_iter().collect()),
        };
        let claimed = target.clone().with_workloads(&[claiming(Some(240))]);
        let inputs = claimed.record_pool_inputs(ClaimInventory::Known);
        assert_eq!(inputs[0].measured_used_bytes, Some(100));
        assert_eq!(inputs[0].known_claimed_bytes, Some(200));
        assert_eq!(inputs[1].known_claimed_bytes, Some(5));
        let (replayed, policy) =
            TargetCapacity::replay_pool_inputs(&inputs, CapacityPolicy::FreeNow)
                .expect("replay known competing claim");
        assert_eq!(
            largest(&replayed, policy),
            Some(LargestTotalContext::Bounded(690))
        );
        assert_eq!(largest(&replayed, policy), largest(&claimed, policy));

        let unknown = target.with_workloads(&[claiming(None)]);
        let inputs = unknown.record_pool_inputs(ClaimInventory::Known);
        assert_eq!(inputs[0].known_claimed_bytes, Some(0));
        assert_eq!(inputs[0].has_unknown_claims, Some(true));
        assert_insufficient_for_free(&inputs);
        let (replayed, policy) = TargetCapacity::replay_pool_inputs(&inputs, CapacityPolicy::Total)
            .expect("total replay ignores unknown competing claim");
        assert_eq!(
            largest(&replayed, policy),
            Some(LargestTotalContext::Bounded(1_000))
        );
    }

    #[test]
    fn missing_measurements_and_claims_stay_unknown_for_free_but_not_total() {
        let target = dedicated();
        let unknown = target.record_pool_inputs(ClaimInventory::Unavailable);
        assert_eq!(
            unknown
                .iter()
                .map(|pool| (
                    pool.measured_used_bytes,
                    pool.known_claimed_bytes,
                    pool.has_unknown_claims
                ))
                .collect::<Vec<_>>(),
            [(Some(100), None, None), (Some(0), None, None)]
        );
        assert_insufficient_for_free(&unknown);

        let known = target.record_pool_inputs(ClaimInventory::Known);
        let mut no_use = known.clone();
        no_use[0].measured_used_bytes = None;
        let mut no_claim_size = known.clone();
        no_claim_size[0].known_claimed_bytes = None;
        let mut no_claim_status = known.clone();
        no_claim_status[0].has_unknown_claims = None;
        for inputs in [unknown, no_use, no_claim_size, no_claim_status] {
            assert_insufficient_for_free(&inputs);
            let (replayed, policy) =
                TargetCapacity::replay_pool_inputs(&inputs, CapacityPolicy::Total)
                    .expect("total replay only requires pool totals");
            assert_eq!(policy, Policy::TOTAL);
            assert_eq!(
                largest(&replayed, policy),
                Some(LargestTotalContext::Bounded(1_000))
            );
            assert_eq!(largest(&replayed, Policy::FREE_NOW), None);
        }

        let mut no_total = known;
        no_total[0].total_bytes = None;
        for policy in [CapacityPolicy::FreeNow, CapacityPolicy::Total] {
            assert!(matches!(
                TargetCapacity::replay_pool_inputs(&no_total, policy),
                Err(CapacityReplayError::InsufficientPool { index: 0, .. }),
            ));
        }
    }

    #[test]
    fn preserves_unified_working_set_limit_without_applying_it_to_context_fit() {
        let target = TargetCapacity {
            pools: vec![Pool {
                working_set_limit_bytes: Some(500),
                ..host(1_000, 100)
            }],
        };
        let inputs = target.record_pool_inputs(ClaimInventory::Known);
        assert_eq!(inputs[0].kind(), CapacityPoolKind::Host);
        assert_eq!(inputs[0].working_set_limit_bytes, Some(500));
        let (replayed, policy) =
            TargetCapacity::replay_pool_inputs(&inputs, CapacityPolicy::FreeNow)
                .expect("replay unified pool");
        assert_eq!(replayed.pools, target.pools);
        assert_eq!(
            whole_pool_claim(&replayed).expect("whole-pool claim").bytes,
            500
        );
        assert_eq!(
            largest(&replayed, policy),
            Some(LargestTotalContext::Bounded(775))
        );
    }

    #[test]
    fn rejects_invalid_order_unknown_kinds_and_contradictory_pool_values() {
        let known = dedicated().record_pool_inputs(ClaimInventory::Known);
        assert_eq!(
            TargetCapacity::replay_pool_inputs(&known, CapacityPolicy::Unspecified),
            Err(CapacityReplayError::UnsupportedPolicy),
        );
        let mut unknown_kind = known.clone();
        unknown_kind[0].kind = i32::MAX;
        for inputs in [
            vec![],
            known[..1].to_vec(),
            vec![known[1].clone(), known[0].clone()],
            vec![known[1].clone(), known[1].clone()],
            unknown_kind,
        ] {
            assert_eq!(
                TargetCapacity::replay_pool_inputs(&inputs, CapacityPolicy::Total),
                Err(CapacityReplayError::InvalidPoolOrder),
            );
        }

        let mut device_limit = known.clone();
        device_limit[0].working_set_limit_bytes = Some(500);
        let mut dedicated_host_limit = known.clone();
        dedicated_host_limit[1].working_set_limit_bytes = Some(500);
        let mut zero_total = known.clone();
        zero_total[0].total_bytes = Some(0);
        let mut excessive_use = known;
        excessive_use[0].measured_used_bytes = Some(1_001);
        for (inputs, index) in [
            (device_limit, 0),
            (dedicated_host_limit, 1),
            (zero_total, 0),
            (excessive_use, 0),
        ] {
            for policy in [CapacityPolicy::FreeNow, CapacityPolicy::Total] {
                assert!(matches!(
                    TargetCapacity::replay_pool_inputs(&inputs, policy),
                    Err(CapacityReplayError::InvalidPool { index: invalid, .. }) if invalid == index,
                ));
            }
        }
    }

    fn assert_insufficient_for_free(inputs: &[CapacityPoolInput]) {
        assert!(matches!(
            TargetCapacity::replay_pool_inputs(inputs, CapacityPolicy::FreeNow),
            Err(CapacityReplayError::InsufficientPool { index: 0, .. }),
        ));
    }

    fn largest(target: &TargetCapacity, policy: Policy) -> Option<LargestTotalContext> {
        let estimate = |bytes| {
            demand(
                &Estimate {
                    accelerator_bytes: Some(bytes),
                    host_bytes: None,
                },
                target,
            )
            .expect("demand for a solver probe")
        };
        largest_total_context(
            target,
            None,
            policy,
            None,
            (1, &estimate(1)),
            (2, &estimate(2)),
        )
    }

    fn dedicated() -> TargetCapacity {
        TargetCapacity {
            pools: vec![device("gpu-z", 1_000, 100), host(4_000, 0)],
        }
    }

    fn device(id: &str, total: u64, used: u64) -> Pool {
        Pool {
            kind: PoolKind::Device,
            device: Some(PoolDevice {
                id: id.to_owned(),
                ..PoolDevice::default()
            }),
            ..host(total, used)
        }
    }

    fn host(total: u64, used: u64) -> Pool {
        Pool {
            kind: PoolKind::Host,
            device: None,
            total_bytes: Some(total),
            working_set_limit_bytes: None,
            occupancy: Occupancy {
                measured_bytes: Some(used),
                ..Occupancy::default()
            },
        }
    }
}
