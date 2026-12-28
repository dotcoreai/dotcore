//! Evidence supplied by a controlled qualification caller.
//!
//! The caller alone evaluates responses. Only the checks defined for each fixture and timings
//! consistent with its direct request may enter a record.

use dotcore_proto::dotcore::telemetry::record::v1::WorkloadIdentity;

pub(super) use crate::telemetry::qualification::valid_verdict;
use crate::telemetry::workload::{Attempt, Plan};

/// A caller's predeclared launch identity. Planned attempts carry the verified inventory row.
#[derive(Clone, Debug)]
pub struct QualificationAttempt {
    pub(super) id: String,
    pub(super) planned: Option<Box<PlannedLaunch>>,
}

#[derive(Clone, Debug)]
pub(super) struct PlannedLaunch {
    pub(super) identity: WorkloadIdentity,
    pub(super) node_revision: String,
    pub(super) catalog_revision: String,
    pub(super) attempt: Attempt,
}

impl QualificationAttempt {
    /// Accepts a fresh nonzero 128-bit identifier encoded as lowercase hex.
    pub fn chat_v1(id: &str) -> Option<Self> {
        (id.len() == 32
            && id
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            && id.bytes().any(|b| b != b'0'))
        .then(|| Self {
            id: id.to_owned(),
            planned: None,
        })
    }

    /// Binds a launch to the complete inventory rather than trusting a caller-supplied subset.
    pub fn workload_v1(plan: &Plan, id: &str, digest: &str) -> Result<Self, &'static str> {
        let identity = plan.identity(id)?;
        if identity.plan_digest != digest {
            return Err("plan digest mismatch");
        }
        let attempt = plan
            .attempts
            .iter()
            .find(|a| a.attempt_id == id)
            .ok_or("unknown attempt")?
            .clone();
        Ok(Self {
            id: id.to_owned(),
            planned: Some(Box::new(PlannedLaunch {
                identity,
                node_revision: plan.node_revision.clone(),
                catalog_revision: plan.catalog_revision.clone(),
                attempt,
            })),
        })
    }
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::telemetry::record::v1::StreamTiming;
    use dotcore_proto::dotcore::telemetry::record::v1::{
        CheckOutcome, QualificationCase, QualificationVerdict, RequestLoad, TimingSource,
    };
    use std::time::Duration;

    use super::*;

    #[test]
    fn attempts_are_nonzero_random_identifiers_not_free_text() {
        assert!(QualificationAttempt::chat_v1("210708ff7faa41b5be15e282f2094f4e").is_some());
        for invalid in [
            "",
            "PRIVATE_SENTINEL",
            &"0".repeat(32),
            &"A".repeat(32),
            &"a".repeat(33),
        ] {
            assert!(QualificationAttempt::chat_v1(invalid).is_none());
        }
    }

    #[test]
    fn an_unsupported_feature_never_requires_inventing_a_request() {
        let mut verdict = QualificationVerdict {
            case: QualificationCase::Tool.into(),
            tool_parsed: CheckOutcome::Unsupported.into(),
            arguments_match: CheckOutcome::Unobserved.into(),
            ..Default::default()
        };
        let empty = RequestLoad::default();
        assert!(valid_verdict(&verdict, &empty, Duration::ZERO));
        verdict.set_tool_parsed(CheckOutcome::Pass);
        assert!(!valid_verdict(&verdict, &empty, Duration::ZERO));
        let inconsistent = RequestLoad {
            started: 1,
            succeeded: 1,
            most_at_once: 1,
            largest_context_tokens: 4,
            prompt_tokens: 4,
            completion_tokens: 2,
            ..Default::default()
        };
        assert!(!valid_verdict(&verdict, &inconsistent, Duration::ZERO));
    }

    #[test]
    fn checks_match_the_case_not_just_transport_success() {
        let mut load = RequestLoad {
            started: 1,
            succeeded: 1,
            most_at_once: 1,
            ..Default::default()
        };
        let pass = CheckOutcome::Pass;
        let mut verdict = QualificationVerdict {
            case: QualificationCase::ThinkingOn.into(),
            answer_match: CheckOutcome::Fail.into(),
            reasoning_separated: pass.into(),
            thinking_control: CheckOutcome::Unsupported.into(),
            ..Default::default()
        };
        let valid =
            |v: &QualificationVerdict, load: &RequestLoad| valid_verdict(v, load, Duration::ZERO);
        assert!(valid(&verdict, &load));
        verdict.reasoning_separated = 999;
        assert!(!valid(&verdict, &load));
        verdict.reasoning_separated = CheckOutcome::Unobserved.into();
        verdict.set_case(QualificationCase::Answer);
        assert!(!valid(&verdict, &load));
        verdict = QualificationVerdict {
            case: QualificationCase::Tool.into(),
            tool_parsed: CheckOutcome::Fail.into(),
            arguments_match: pass.into(),
            ..Default::default()
        };
        assert!(!valid(&verdict, &load));
        verdict.set_arguments_match(CheckOutcome::Unobserved);
        assert!(valid(&verdict, &load));
        verdict.set_tool_parsed(pass);
        verdict.set_arguments_match(pass);
        assert!(valid(&verdict, &load));
        load.succeeded = 0;
        load.rejected = 1;
        assert!(!valid(&verdict, &load));
        verdict = QualificationVerdict {
            case: QualificationCase::Refusal.into(),
            expected_refusal: pass.into(),
            ..Default::default()
        };
        assert!(valid(&verdict, &load));
        load.rejected = 0;
        load.other_errors = 1;
        assert!(!valid(&verdict, &load));
    }

    #[test]
    fn stream_rate_uses_only_post_content_tokens_and_measured_repetitions() {
        let load = RequestLoad {
            started: 1,
            succeeded: 1,
            most_at_once: 1,
            completion_tokens: 100,
            largest_context_tokens: 100,
            ..Default::default()
        };
        let mut samples = Vec::new();
        for (case, first, finish) in [
            (QualificationCase::StreamWarmup, 1000, 2000),
            (QualificationCase::StreamOne, 100000, 1090000),
            (QualificationCase::StreamTwo, 90000, 420000),
            (QualificationCase::StreamThree, 80000, 575000),
        ] {
            let verdict = QualificationVerdict {
                case: case.into(),
                timing: Some(StreamTiming {
                    source: TimingSource::DirectCaller.into(),
                    first_content_us: Some(first),
                    finish_us: Some(finish),
                    remaining_tokens: Some(99),
                }),
                ..Default::default()
            };
            let valid = |v: &QualificationVerdict| valid_verdict(v, &load, Duration::from_secs(2));
            assert!(valid(&verdict));
            for invalid in [
                StreamTiming {
                    source: TimingSource::Engine.into(),
                    ..verdict.timing.unwrap()
                },
                StreamTiming {
                    first_content_us: Some(finish),
                    ..verdict.timing.unwrap()
                },
                StreamTiming {
                    finish_us: Some(2_000_001),
                    ..verdict.timing.unwrap()
                },
                StreamTiming {
                    remaining_tokens: Some(100),
                    ..verdict.timing.unwrap()
                },
            ] {
                assert!(!valid(&QualificationVerdict {
                    timing: Some(invalid),
                    ..verdict
                }));
            }
            let line = serde_json::to_string(&verdict).unwrap();
            let stored: QualificationVerdict = serde_json::from_str(&line).unwrap();
            if stored.case() != QualificationCase::StreamWarmup {
                let t = stored.timing.unwrap();
                let first = t.first_content_us.unwrap();
                samples.push((
                    first,
                    u64::from(t.remaining_tokens.unwrap()) * 1_000_000
                        / (t.finish_us.unwrap() - first),
                ));
            }
        }
        assert_eq!(samples, [(100000, 100), (90000, 300), (80000, 200)]);
        let (mut first_content, mut rates): (Vec<_>, Vec<_>) = samples.into_iter().unzip();
        first_content.sort_unstable();
        rates.sort_unstable();
        assert_eq!(first_content[1], 90000);
        assert_eq!(rates[1], 200);
    }
}
