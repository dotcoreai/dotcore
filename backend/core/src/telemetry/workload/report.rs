//! Caller observations for one acknowledged window.
//!
//! The recorder and reader independently check local identities, arithmetic and timing.
//! A bad answer is valid evidence of failure, not an invalid control.

use dotcore_proto::dotcore::telemetry::record::v1::{
    CheckOutcome, MeasurementOutcome, RequestLoad, WorkloadChecks, WorkloadFinish,
    WorkloadMismatch, WorkloadRelation, WorkloadReport, WorkloadRequest, WorkloadStop,
    WorkloadTerminal,
};
use serde_json::Value;

use super::{Check, Fixture, Scenario, Wave, wire};

/// Maximum bytes before the newline, including the optional activity proof.
pub const MAX_END_BYTES: usize = 22_003;

/// Decodes only the report object, before admitting its observations against a frozen scenario.
pub fn parse_report(bytes: &[u8]) -> Result<WorkloadReport, &'static str> {
    let mut value: Value = wire::parse(bytes, MAX_END_BYTES)?;
    wire::expand(
        value.get_mut("stop").ok_or("missing stop")?,
        "WORKLOAD_STOP",
    )?;
    let rows = value
        .get_mut("requests")
        .and_then(Value::as_array_mut)
        .ok_or("missing request rows")?;
    if !(1..=32).contains(&rows.len()) {
        return Err("invalid request count");
    }
    for row in rows {
        for (field, prefix) in [
            ("role", "WORKLOAD_ROLE"),
            ("relation", "WORKLOAD_RELATION"),
            ("terminal", "WORKLOAD_TERMINAL"),
            ("finishReason", "WORKLOAD_FINISH"),
            ("mismatch", "WORKLOAD_MISMATCH"),
        ] {
            if let Some(name) = row.get_mut(field) {
                wire::expand(name, prefix)?;
            }
        }
        let checks = row
            .get_mut("checks")
            .and_then(Value::as_object_mut)
            .ok_or("missing request checks")?;
        for check in checks.values_mut() {
            wire::expand(check, "CHECK_OUTCOME")?;
        }
    }
    wire::canonical(value)
}

impl Scenario {
    /// Validates a settled report against its acknowledged duration, independent of sampler coverage.
    pub fn validate_report(
        &self,
        report: &WorkloadReport,
        observed: &RequestLoad,
        elapsed_us: u64,
    ) -> Result<MeasurementOutcome, &'static str> {
        let count = self.validate(3_600_000)?;
        if count != report.requests.len() || report.stop() == WorkloadStop::Unspecified {
            return Err("invalid report inventory or stop");
        }
        let mut rows = report.requests.iter();
        let mut aggregate = RequestLoad::default();
        let mut previous_end = 0;
        let mut failed = Failures::default();
        for wave in &self.waves {
            let stopped = failed.any();
            let mut intervals = Vec::new();
            let mut wave_end = previous_end;
            for client in 1..=wave.clients {
                let row = rows.next().ok_or("missing request")?;
                if row.wave != wave.number || row.client != client || row.role() != wave.role {
                    return Err("unexpected request identity");
                }
                if row.terminal() == WorkloadTerminal::Unrun {
                    if *row
                        != (WorkloadRequest {
                            wave: wave.number,
                            client,
                            role: wave.role.into(),
                            terminal: WorkloadTerminal::Unrun.into(),
                            checks: Some(WorkloadChecks::default()),
                            ..Default::default()
                        })
                    {
                        return Err("unsent request has observations");
                    }
                    failed.unrun = true;
                    continue;
                }
                if stopped || failed.unrun {
                    return Err("request dispatched after stop");
                }
                let (send, finish) = timing(row, previous_end, elapsed_us)?;
                wave_end = wave_end.max(finish);
                intervals.push((send, finish));
                self.validate_row(row, wave, &mut failed)?;
                accumulate(&mut aggregate, row)?;
            }
            previous_end = wave_end;
            aggregate.most_at_once = aggregate.most_at_once.max(peak_concurrency(&intervals));
        }
        if aggregate != *observed {
            return Err("aggregate does not match observations");
        }
        failed.outcome(report.stop())
    }

    fn validate_row(
        &self,
        row: &WorkloadRequest,
        wave: &Wave,
        failed: &mut Failures,
    ) -> Result<(), &'static str> {
        if row.relation() == WorkloadRelation::Unspecified
            || row.group.is_none_or(|g| g == 0)
            || row.variant.is_none_or(|v| v == 0)
            || row.turns.is_none_or(|t| !(1..=32).contains(&t))
            || row.padding_units.is_none_or(|p| {
                p.checked_mul(row.turns.unwrap_or_default())
                    .is_none_or(|size| size > 65536)
            })
            || row
                .edited_turn
                .is_some_and(|t| t == 0 || Some(t) >= row.turns)
            || row.stream_complete.is_some() != self.stream
            || row
                .reused_tokens
                .is_some_and(|n| row.prompt_tokens.is_none_or(|p| n > p))
            || WorkloadFinish::try_from(row.finish_reason).is_err()
            || WorkloadMismatch::try_from(row.mismatch).is_err()
        {
            return Err("invalid request construction, stream state or usage");
        }
        failed.check |= row.relation() != wave.relation
            || row.group != Some(wave.group)
            || row.variant != Some(wave.variant)
            || row.turns != Some(wave.turns)
            || row.edited_turn != wave.edited_turn
            || row.padding_units != Some(wave.padding_units);
        let success = row.terminal() == WorkloadTerminal::Succeeded;
        let refusal =
            row.terminal() == WorkloadTerminal::Rejected && self.fixture == Fixture::Refusal;
        failed.transport |= !success && !refusal;
        if success {
            if row.stream_complete == Some(false) || self.stream && row.first_content_us.is_none() {
                return Err("incomplete stream reported as successful");
            }
            failed.check |= self.fixture == Fixture::Refusal
                || !self.finish_reasons.contains(&row.finish_reason());
            failed.usage |= !within(row.prompt_tokens, wave.prompt_range)
                || !within(row.completion_tokens, wave.completion_range)
                || row.completion_tokens.is_some_and(|n| n > self.max_tokens);
        }
        let checks = row.checks.as_ref().ok_or("missing assertions")?;
        let mut mismatch = false;
        for (check, code) in [
            (Check::Sequence, checks.sequence),
            (Check::AnswerMatch, checks.answer_match),
            (Check::ThinkingControl, checks.thinking_control),
            (Check::ReasoningSeparated, checks.reasoning_separated),
            (Check::ToolParsed, checks.tool_parsed),
            (Check::ArgumentsMatch, checks.arguments_match),
            (Check::ExpectedRefusal, checks.expected_refusal),
        ] {
            let result = CheckOutcome::try_from(code).map_err(|_| "unknown check result")?;
            if self.checks.contains(&check) != (result != CheckOutcome::Unspecified) {
                return Err("unexpected check inventory");
            }
            match result {
                CheckOutcome::Unspecified => {}
                CheckOutcome::Pass
                    if (check == Check::ExpectedRefusal && !refusal)
                        || (check != Check::ExpectedRefusal && !success) =>
                {
                    return Err("unsupported positive check");
                }
                CheckOutcome::Pass => {}
                CheckOutcome::Unsupported => failed.unsupported = true,
                CheckOutcome::Fail | CheckOutcome::Unobserved => {
                    failed.check = true;
                    mismatch |= result == CheckOutcome::Fail;
                }
            }
        }
        if row.mismatch() != WorkloadMismatch::Unspecified && !mismatch
            || row.mismatch_position.is_some_and(|n| {
                n == 0
                    || row.mismatch() == WorkloadMismatch::Unspecified
                    || self.count_to.is_some_and(|last| n > last.saturating_add(1))
            })
        {
            return Err("inconsistent mismatch");
        }
        Ok(())
    }
}

/// Counts concurrent requests on half-open intervals. A finish and a start at the same time do not overlap.
pub(crate) fn peak_concurrency(intervals: &[(u32, u32)]) -> u32 {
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

#[derive(Default)]
struct Failures {
    unrun: bool,
    transport: bool,
    check: bool,
    usage: bool,
    unsupported: bool,
}

impl Failures {
    fn any(&self) -> bool {
        self.unrun || self.transport || self.check || self.usage || self.unsupported
    }

    fn outcome(&self, stop: WorkloadStop) -> Result<MeasurementOutcome, &'static str> {
        match stop {
            WorkloadStop::Complete if !self.any() => Ok(MeasurementOutcome::Finished),
            WorkloadStop::Deadline | WorkloadStop::Cancelled => Ok(MeasurementOutcome::Interrupted),
            WorkloadStop::CheckFailed if self.check => Ok(MeasurementOutcome::Failed),
            WorkloadStop::UsageFailed if self.usage => Ok(MeasurementOutcome::Failed),
            WorkloadStop::TransportFailed if self.transport => Ok(MeasurementOutcome::Failed),
            WorkloadStop::Unsupported if self.unsupported || self.unrun => {
                Ok(MeasurementOutcome::Failed)
            }
            _ => Err("inconsistent stop reason"),
        }
    }
}

fn timing(
    row: &WorkloadRequest,
    previous_end: u32,
    elapsed_us: u64,
) -> Result<(u32, u32), &'static str> {
    let (Some(send), Some(finish)) = (row.send_us, row.finish_us) else {
        return Err("missing request boundary");
    };
    if send < previous_end
        || send > finish
        || u64::from(finish) > elapsed_us
        || finish > 3_600_000_000
    {
        return Err("invalid request boundary");
    }
    match (row.first_content_us, row.last_content_us) {
        (Some(first), Some(last)) if send <= first && first <= last && last <= finish => {}
        (None, None) => {}
        _ => return Err("invalid answer boundary"),
    }
    Ok((send, finish))
}

fn within(value: Option<u32>, range: Option<[u32; 2]>) -> bool {
    value.is_some_and(|n| range.is_none_or(|[min, max]| (min..=max).contains(&n)))
}

fn accumulate(load: &mut RequestLoad, row: &WorkloadRequest) -> Result<(), &'static str> {
    // At most 32 u32 pairs fit in this sum, including the individual context addition.
    load.started += 1;
    match row.terminal() {
        WorkloadTerminal::Succeeded => load.succeeded += 1,
        WorkloadTerminal::Rejected => load.rejected += 1,
        WorkloadTerminal::MemoryRefused => load.memory_refused += 1,
        WorkloadTerminal::OtherError => load.other_errors += 1,
        WorkloadTerminal::Cancelled => load.cancelled += 1,
        _ => return Err("invalid terminal class"),
    }
    load.prompt_tokens += u64::from(row.prompt_tokens.unwrap_or_default());
    load.completion_tokens += u64::from(row.completion_tokens.unwrap_or_default());
    if let (Some(prompt), Some(completion)) = (row.prompt_tokens, row.completion_tokens) {
        load.largest_context_tokens = load
            .largest_context_tokens
            .max(u64::from(prompt) + u64::from(completion));
    }
    Ok(())
}
