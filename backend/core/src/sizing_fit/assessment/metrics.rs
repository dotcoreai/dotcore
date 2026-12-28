//! Direct client timing from previously validated request boundaries.
//!
//! Rates cover measured waves only. Each wave keeps slow and failed requests in the time span,
//! and overlap uses half-open intervals on the client's clock, not the recorder clock.

use dotcore_proto::dotcore::telemetry::record::v1::{
    CheckOutcome, WorkloadReport, WorkloadRequest, WorkloadRole, WorkloadTerminal,
};
use serde_json::{Value, json};

use crate::telemetry::workload::{Fixture, Scenario};

#[derive(Default)]
pub(super) struct Metrics {
    pub(super) waves: Vec<Value>,
    pub(super) transport_failed: bool,
    pub(super) behavior_failed: bool,
    pub(super) incomplete: bool,
    pub(super) missed_load: bool,
    pub(super) missing_timing: bool,
    pub(super) measured: bool,
}

impl Metrics {
    pub(super) fn add(&mut self, scenario: &Scenario, report: Option<&WorkloadReport>) {
        for wave in &scenario.waves {
            let rows = report
                .into_iter()
                .flat_map(|r| &r.requests)
                .filter(|row| row.wave == wave.number)
                .collect::<Vec<_>>();
            let missing = wave.clients - rows.len() as u32;
            let unrun = rows
                .iter()
                .filter(|r| r.terminal() == WorkloadTerminal::Unrun)
                .count();
            self.incomplete |= missing != 0 || unrun != 0;
            let in_flight = overlap(&rows, false);
            let measured = wave.role == WorkloadRole::Measured;
            self.measured |= measured;
            let refusal = scenario.fixture == Fixture::Refusal;
            let (tokens, requests) = if measured && !refusal {
                rates(&rows)
            } else {
                (None, None)
            };
            self.missing_timing |= measured && (tokens.is_none() || requests.is_none());
            self.missed_load |= wave.clients > 1 && in_flight < wave.clients;
            let mut successes = 0;
            let mut details = Vec::new();
            for row in &rows {
                let success = row.terminal() == WorkloadTerminal::Succeeded;
                if success {
                    successes += 1usize;
                }
                self.transport_failed |= row.terminal() != WorkloadTerminal::Unrun
                    && !(success || refusal && row.terminal() == WorkloadTerminal::Rejected);
                self.behavior_failed |= row.checks.as_ref().is_some_and(|c| {
                    [
                        c.answer_match(),
                        c.thinking_control(),
                        c.reasoning_separated(),
                        c.tool_parsed(),
                        c.arguments_match(),
                        c.expected_refusal(),
                        c.sequence(),
                    ]
                    .contains(&CheckOutcome::Fail)
                }) || success
                    && !scenario.finish_reasons.contains(&row.finish_reason());
                let latency =
                    |end: Option<u32>| row.send_us.zip(end).map(|(start, end)| end - start);
                let delivery = row
                    .first_content_us
                    .zip(row.last_content_us)
                    .and_then(|(a, b)| (b > a).then_some(b - a));
                self.missed_load |=
                    latency(row.finish_us).is_some_and(|t| t > scenario.request_ms * 1000);
                details.push(json!({"client":row.client,"terminal":row.terminal(),"checks":row.checks,
                    "mismatch":row.mismatch(),"mismatchPosition":row.mismatch_position,
                    "promptTokens":row.prompt_tokens,"completionTokens":row.completion_tokens,"reusedTokens":row.reused_tokens,
                    "firstContentUs":latency(row.first_content_us),"completionUs":latency(row.finish_us),"deliveryUs":delivery}));
            }
            let duration = span(&rows);
            self.missed_load |= duration.is_some_and(|us| us > scenario.wave_ms * 1000);
            self.waves.push(json!({"scenario":scenario.number,"stop":report.map(|r|r.stop()),"wave":wave.number,"role":wave.role,"relation":wave.relation,
                "clients":wave.clients,"successes":successes,"failures":rows.len()-successes-unrun,"unknown":missing,"unrun":unrun,
                "inFlight":in_flight,"contentOverlap":overlap(&rows,true),"elapsedUs":duration,
                "completionTokensPerSecond":tokens,"requestsPerSecond":requests,"requests":details}));
        }
    }
}

fn span(rows: &[&WorkloadRequest]) -> Option<u32> {
    let mut first = u32::MAX;
    let mut last = 0;
    for row in rows {
        first = first.min(row.send_us?);
        last = last.max(row.finish_us?);
    }
    last.checked_sub(first).filter(|n| *n > 0)
}

fn rates(rows: &[&WorkloadRequest]) -> (Option<f64>, Option<f64>) {
    let Some(us) = span(rows) else {
        return (None, None);
    };
    let per_second = |n: u64| n as f64 * 1_000_000.0 / f64::from(us);
    let accepted = rows
        .iter()
        .filter(|row| row.terminal() == WorkloadTerminal::Succeeded);
    let tokens = accepted
        .clone()
        .map(|row| row.completion_tokens.map(u64::from))
        .sum::<Option<u64>>();
    (
        tokens.map(per_second),
        Some(per_second(accepted.count() as u64)),
    )
}

fn overlap(rows: &[&WorkloadRequest], content: bool) -> u32 {
    let intervals = rows
        .iter()
        .filter_map(|r| {
            if content {
                r.first_content_us.zip(r.last_content_us)
            } else {
                r.send_us.zip(r.finish_us)
            }
        })
        .collect::<Vec<_>>();
    intervals
        .iter()
        .map(|(t, _)| {
            intervals
                .iter()
                .filter(|(start, end)| start <= t && t < end)
                .count() as u32
        })
        .max()
        .unwrap_or(0)
}

pub(super) fn comparisons(rows: &[super::campaign::Row<'_>]) -> Vec<Value> {
    let mut groups = std::collections::BTreeMap::<u32, Vec<_>>::new();
    for row in rows {
        if let Some(group) = row.attempt.comparison_group {
            groups.entry(group).or_default().push(row);
        }
    }
    groups
        .into_iter()
        .map(|(id, group)| {
            let first = group[0].attempt;
            let schedule = serde_json::to_value(&first.scenarios).ok();
            let expected = serde_json::to_value(&first.expected).ok();
            let identical = group
                .iter()
                .all(|row| serde_json::to_value(&row.attempt.expected).ok() == expected);
            let comparable = group.len() > 1
                && identical
                && group.iter().all(|row| {
                    row.passed
                        && row.attempt.host == first.host
                        && row.attempt.interval_ms == first.interval_ms
                        && row.metrics.measured
                        && !row.metrics.missing_timing
                        && serde_json::to_value(&row.attempt.scenarios).ok() == schedule
                });
            let launches = group
                .iter()
                .map(|row| {
                    let mut rates = row
                        .metrics
                        .waves
                        .iter()
                        .filter_map(|w| w["completionTokensPerSecond"].as_f64())
                        .collect::<Vec<_>>();
                    rates.sort_by(f64::total_cmp);
                    let count = rates.len();
                    let median =
                        (count > 0).then(|| (rates[(count - 1) / 2] + rates[count / 2]) / 2.0);
                    json!({
                        "attemptId":row.attempt.attempt_id,
                        "measuredWaves":count,
                        "median":median,
                        "minimum":rates.first(),
                        "maximum":rates.last()
                    })
                })
                .collect::<Vec<_>>();
            json!({
                "group":id,
                "launchCount":group.len(),
                "comparable":comparable,
                "sameSettings":identical,
                "launches":launches
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ties_do_not_prove_overlap_and_failures_stay_in_the_denominator() {
        let first = WorkloadRequest {
            send_us: Some(0),
            finish_us: Some(500_000),
            first_content_us: Some(100),
            last_content_us: Some(100),
            terminal: WorkloadTerminal::Succeeded.into(),
            completion_tokens: Some(10),
            ..Default::default()
        };
        let mut last = WorkloadRequest {
            send_us: Some(500_000),
            finish_us: Some(2_000_000),
            terminal: WorkloadTerminal::OtherError.into(),
            ..Default::default()
        };
        let rows = [&first, &last];
        assert_eq!(overlap(&rows, false), 1);
        assert_eq!(overlap(&rows, true), 0);
        assert_eq!(rates(&rows), (Some(5.0), Some(0.5)));
        last.finish_us = None;
        assert_eq!(rates(&[&first, &last]), (None, None));
    }
}
