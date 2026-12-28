//! Assesses a frozen workload inventory against its original records.
//!
//! Receipt custody, behavioral checks and memory comparisons answer different questions.
//! A dispatch gate covers only its prerequisites and unresolved work on the target host.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use dotcore_catalog::Catalog;
use dotcore_proto::dotcore::telemetry::record::v1::{
    self as r, MeasurementOutcome as Outcome, record_line::Line,
};
use serde::Serialize;
use serde_json::{Value, json};

use super::{
    comparisons::{self, Frozen},
    metrics::Metrics,
    package,
};
use crate::{
    model::engine::EngineContext,
    telemetry::workload::{
        Attempt, Claim, Disposition, Plan, Platform, Reason, Receipt, ReceiptParser,
    },
};

/// Checks a package or validates a frozen plan without reading its attempts.
/// A gate never reports campaign success, even when the next launch is permitted.
pub fn assess_workload(
    catalog: &Catalog,
    revision: &str,
    plan: &Plan,
    root: &Path,
    before: Option<&str>,
    validate_only: bool,
) -> Value {
    let fail = |reason: &str| json!({"suite":"workload-v1","passed":false,"reason":reason});
    let Ok(parser) = ReceiptParser::new(plan) else {
        return fail("invalid_plan");
    };
    if plan.assessment_revision != revision
        || catalog.revision() != Some(plan.catalog_revision.as_str())
    {
        return fail("revision_mismatch");
    }
    let Ok(mut frozen) = Frozen::load(plan, root) else {
        return fail("invalid_strict_reference");
    };
    let mut report = json!({"suite":plan.suite,"planDigest":parser.digest()});
    if validate_only {
        report["valid"] = json!(before.is_none());
        return report;
    }
    let target = before.and_then(|id| plan.attempts.iter().position(|a| a.attempt_id == id));
    if before.is_some() && target.is_none() {
        return fail("unknown_attempt");
    }
    let mut issues = BTreeSet::new();
    let mut receipts = BTreeMap::new();
    let mut hashes = BTreeMap::new();
    match package::receipts(root) {
        Ok(files) => {
            for (id, bytes) in files {
                let Ok(receipt) = parser.parse(&bytes) else {
                    issues.insert(package::Issue::Malformed);
                    continue;
                };
                if receipt.attempt_id != id {
                    issues.insert(package::Issue::Conflict);
                    continue;
                }
                for original in receipt.records.iter().flatten() {
                    if hashes
                        .insert(original.record_id.clone(), original.sha256.clone())
                        .is_some()
                    {
                        issues.insert(package::Issue::Conflict);
                    }
                }
                receipts.insert(id, receipt);
            }
        }
        Err(issue) => {
            issues.insert(issue);
        }
    }
    let mut lines = BTreeMap::new();
    let mut unverified = 0;
    match package::read(root, &hashes, package::LIMITS) {
        Ok(evidence) => {
            issues.extend(evidence.issues);
            unverified = evidence.unverified.len();
            let mut generations = BTreeSet::new();
            for line in evidence.lines {
                if let (Some(Line::Launch(_)), Some(key)) = (&line.line, &line.key)
                    && !generations.insert((key.deployment_id.clone(), key.lifecycle_generation))
                {
                    issues.insert(package::Issue::Conflict);
                }
                lines.insert(line.record_id.clone(), line);
            }
        }
        Err(issue) => {
            issues.insert(issue);
        }
    }
    let mut rows = Vec::new();
    let mut projected = Vec::new();
    let mut passed = BTreeSet::<String>::new();
    let mut uncertain = BTreeSet::new();
    for (index, attempt) in plan.attempts.iter().enumerate() {
        let receipt = receipts.get(&attempt.attempt_id);
        if receipt.map_or(target.is_none_or(|i| index < i), |r| !released(r)) {
            uncertain.insert(attempt.host);
        }
        if target.is_some_and(|i| index >= i) {
            continue;
        }
        let records = receipt
            .into_iter()
            .flat_map(|r| r.records.iter().flatten())
            .filter_map(|entry| lines.get(&entry.record_id))
            .collect::<Vec<_>>();
        let identity = r::WorkloadIdentity {
            suite: r::WorkloadSuite::WorkloadV1.into(),
            campaign_id: plan.campaign_id.clone(),
            plan_digest: parser.digest().to_owned(),
            attempt_id: attempt.attempt_id.clone(),
        };
        let mut row = Row::new(attempt, receipt, &records);
        if let Some(receipt) = receipt {
            let trial = Trial {
                catalog,
                plan,
                attempt,
                receipt,
                identity,
                records,
            };
            if let Err(reason) =
                trial.evaluate(&mut row, &mut projected, &mut frozen, issues.is_empty())
            {
                row.custody = Decision::missing(reason);
            }
        }
        if row.metrics.waves.is_empty() {
            for scenario in &attempt.scenarios {
                row.metrics.add(scenario, None);
            }
        }
        if receipt.is_some_and(|r| r.terminal.is_some()) && !row.custody.ok() {
            uncertain.insert(attempt.host);
        }
        rows.push(row);
    }
    frozen.score(catalog, &projected, &mut rows);
    for (attempt, row) in plan.attempts.iter().zip(&mut rows) {
        row.dependencies = attempt.depends_on.iter().all(|id| passed.contains(id));
        row.passed = issues.is_empty() && row.success() && row.dependencies;
        if row.passed {
            passed.insert(attempt.attempt_id.clone());
        }
    }
    report["issues"] = json!(issues);
    report["unverifiedRecords"] = json!(unverified);
    report["attempts"] = Value::Array(rows.iter().map(Row::report).collect());
    report["comparisons"] = Value::Array(super::metrics::comparisons(&rows));
    if let Some(index) = target {
        let next = &plan.attempts[index];
        let reason = if !issues.is_empty() {
            "invalid_package"
        } else if receipts.contains_key(&next.attempt_id) {
            "already_attempted"
        } else if uncertain.contains(&next.host) {
            "cleanup_unknown"
        } else if !next.depends_on.iter().all(|id| passed.contains(id)) {
            "prerequisite_failed"
        } else {
            "allowed"
        };
        report["gate"] =
            json!({"attemptId":next.attempt_id,"allowed":reason=="allowed","reason":reason});
    } else {
        report["passed"] = json!(passed.len() == plan.attempts.len());
    }
    report
}

fn released(receipt: &Receipt) -> bool {
    matches!(
        receipt.disposition,
        Disposition::Withheld | Disposition::StoppedByPriorResult
    ) || receipt
        .terminal
        .as_ref()
        .is_some_and(|t| t.cleanup_confirmed)
}

#[derive(Clone, Copy, Serialize)]
pub(super) struct Decision {
    pub(super) result: &'static str,
    pub(super) reason: &'static str,
}

impl Decision {
    pub(super) fn supported(reason: &'static str) -> Self {
        Self {
            result: "supported",
            reason,
        }
    }
    pub(super) fn missing(reason: &'static str) -> Self {
        Self {
            result: "insufficient",
            reason,
        }
    }
    pub(super) fn negative(reason: &'static str) -> Self {
        Self {
            result: "contradicted",
            reason,
        }
    }
    pub(super) fn inapplicable(reason: &'static str) -> Self {
        Self {
            result: "not_applicable",
            reason,
        }
    }
    pub(super) fn ok(self) -> bool {
        self.result == "supported"
    }
}

pub(super) struct Row<'a> {
    pub(super) attempt: &'a Attempt,
    receipt: Option<&'a Receipt>,
    ids: Vec<String>,
    custody: Decision,
    provenance: Decision,
    safety: Decision,
    dependencies: bool,
    ready: bool,
    session: bool,
    closed: bool,
    pub(super) metrics: Metrics,
    pub(super) claims: BTreeMap<Claim, Decision>,
    pub(super) bounds: Vec<Value>,
    pub(super) strict: Option<Value>,
    pub(super) eligible: bool,
    pub(super) unsafe_observation: bool,
    pub(super) passed: bool,
}

impl<'a> Row<'a> {
    pub(super) fn new(
        attempt: &'a Attempt,
        receipt: Option<&'a Receipt>,
        records: &[&r::RecordLine],
    ) -> Self {
        let claims = attempt
            .required_claims
            .iter()
            .map(|&claim| (claim, Decision::missing("missing_evidence")))
            .collect();
        Self {
            attempt,
            receipt,
            ids: records.iter().map(|r| r.record_id.clone()).collect(),
            custody: Decision::missing("missing_receipt"),
            provenance: Decision::missing("unverified_provenance"),
            safety: Decision::missing("missing_readings"),
            dependencies: false,
            ready: false,
            session: false,
            closed: false,
            metrics: Metrics::default(),
            claims,
            bounds: Vec::new(),
            strict: None,
            eligible: false,
            unsafe_observation: false,
            passed: false,
        }
    }

    pub(super) fn set(&mut self, claim: Claim, decision: Decision) {
        if let Some(current) = self.claims.get_mut(&claim) {
            *current = decision;
        }
    }

    fn success(&self) -> bool {
        self.eligible
            && !self.unsafe_observation
            && self.claims.values().all(|d| d.ok())
            && self.strict.as_ref().is_none_or(|s| s["passed"] == true)
            && self.attempt.strict.is_some() == self.strict.is_some()
    }

    fn report(&self) -> Value {
        let mut claims = json!(self.claims);
        for key in [
            "transport",
            "behavior",
            "workload",
            "timing",
            "window",
            "startup",
            "ready",
            "active",
            "fit",
        ] {
            if claims.get(key).is_none() {
                claims[key] = json!({"result":"not_requested","reason":"not_requested"});
            }
        }
        claims["custody"] = json!(self.custody);
        claims["provenance"] = json!(self.provenance);
        claims["safety"] = json!(self.safety);
        let terminal = self.receipt.and_then(|r| r.terminal.as_ref());
        json!({"attemptId":self.attempt.attempt_id,"disposition":self.receipt.map(|r|r.disposition),"reason":self.receipt.map(|r|r.reason),
            "recordIds":self.ids,"forecastExceeded":self.unsafe_observation,"dependenciesMet":self.dependencies,"selectedScenario":self.attempt.selected_scenario,"passed":self.passed,"claims":claims,
            "ready":self.ready,"session":self.session,"physicalClosure":self.closed,"cleanupConfirmed":terminal.map(|t|t.cleanup_confirmed),
            "publicationConfirmed":terminal.map(|t|t.publication_confirmed),"copyVerified":self.receipt.and_then(|r|r.copy_verified),
            "instrumentation":"direct_client","waves":self.metrics.waves,"bounds":self.bounds,"strict":self.strict})
    }
}

struct Trial<'a> {
    catalog: &'a Catalog,
    plan: &'a Plan,
    attempt: &'a Attempt,
    receipt: &'a Receipt,
    identity: r::WorkloadIdentity,
    records: Vec<&'a r::RecordLine>,
}

impl Trial<'_> {
    fn evaluate(
        &self,
        row: &mut Row<'_>,
        projected: &mut Vec<r::RecordLine>,
        frozen: &mut Frozen,
        clean: bool,
    ) -> Result<(), &'static str> {
        let a = self.attempt;
        let receipt = self.receipt;
        let mut launches = self.records.iter().filter_map(|line| match &line.line {
            Some(Line::Launch(l)) => Some((*line, l)),
            _ => None,
        });
        let (line, launch) = launches.next().ok_or("missing_launch")?;
        if launches.next().is_some() {
            return Err("ambiguous_launch");
        }
        let run = launch
            .development
            .as_ref()
            .and_then(|d| d.controlled.as_ref())
            .ok_or("not_controlled")?;
        let planned = run.workload.as_ref().ok_or("missing_workload")?;
        if planned.identity.as_ref() != Some(&self.identity)
            || run.attempt_id.as_ref() != Some(&a.attempt_id)
            || Outcome::try_from(run.outcome) != Ok(Outcome::Unspecified)
            || Outcome::try_from(run.session_outcome) != Ok(Outcome::Unspecified)
            || r::QualificationSuite::try_from(run.suite) != Ok(r::QualificationSuite::Unspecified)
        {
            return Err("identity_mismatch");
        }
        let policy = comparisons::policy(self.plan, a);
        let inputs = launch.inputs.as_ref().ok_or("missing_inputs")?;
        let declarations = policy
            .target
            .declarations(self.catalog, launch, inputs)
            .map_err(|_| "catalog_mismatch")?;
        let growing = EngineContext::configuration_grows_after_ready(
            declarations.engine_release.engine_kind,
            &declarations.configuration,
        );
        if !self.matches_launch(launch) || !a.expected.matches_inputs(inputs) {
            return Err("provenance_mismatch");
        }
        let mut scenarios = BTreeMap::new();
        for record in &self.records {
            let Some(Line::Memory(memory)) = &record.line else {
                continue;
            };
            let scenario = memory.scenario.as_ref().ok_or("unrelated_record")?;
            if record.key != line.key
                || memory.stop.is_some()
                || memory.hour_since_ready != 0
                || Outcome::try_from(scenario.outcome) != Ok(Outcome::Unspecified)
                || scenario.verdict.is_some()
                || scenario.workload.as_ref().and_then(|w| w.identity.as_ref())
                    != Some(&self.identity)
                || scenario.number == 0
                || scenario.number as usize > a.scenarios.len()
                || !matches!(scenario.requested,Some(load) if load==a.scenarios[scenario.number as usize-1].requested)
                || scenarios
                    .insert(scenario.number, (*record, memory))
                    .is_some()
            {
                return Err("scenario_mismatch");
            }
        }
        let terminal = receipt.terminal.as_ref();
        if let Some(t) = terminal.filter(|t| t.publication_confirmed)
            && (t.launch_key != line.key
                || t.launch_record_id.as_ref() != Some(&line.record_id)
                || t.scenario_records.iter().any(|s| {
                    scenarios
                        .get(&s.number)
                        .is_some_and(|(r, _)| r.record_id != s.record_id)
                }))
        {
            return Err("terminal_identity_mismatch");
        }
        let actual = receipt.actual.as_ref().is_some_and(|v| {
            v.node_version == self.plan.node_version
                && v.generator_digest == self.plan.generator_digest
        });
        row.provenance = if actual {
            Decision::supported("matched")
        } else {
            Decision::missing("caller_mismatch")
        };
        let safety = planned
            .preflight
            .as_ref()
            .is_some_and(|r| a.limits.check(r).is_ok())
            && [receipt.preflight.as_ref(), receipt.postflight.as_ref()]
                .iter()
                .all(|r| {
                    r.is_some_and(|r| {
                        a.limits.check(r).is_ok()
                            && r.disk_free_bytes
                                .is_some_and(|v| v >= a.limits.min_disk_free_bytes.0)
                    })
                });
        row.safety = if safety {
            Decision::supported("verified_reserve")
        } else {
            Decision::missing("reserve_unverified")
        };
        row.custody = match terminal {
            None => Decision::missing("missing_terminal"),
            Some(t) if !t.cleanup_confirmed || run.cleanup_confirmed != Some(true) => {
                Decision::missing("cleanup_unknown")
            }
            Some(t)
                if !t.publication_confirmed
                    || receipt.copy_verified != Some(true)
                    || !clean
                    || t.scenario_records.len() != scenarios.len() =>
            {
                Decision::missing("incomplete_publication")
            }
            Some(t)
                if t.outcome != planned.outcome()
                    || t.session_outcome != planned.session_outcome() =>
            {
                Decision::negative("outcome_mismatch")
            }
            Some(_) => Decision::supported("matched"),
        };
        let verified = row.custody.ok() && actual;
        row.ready = launch
            .startup
            .as_ref()
            .is_some_and(|s| s.outcome() == r::StartupOutcome::Ready && s.failure.is_none());
        row.session = receipt.disposition == Disposition::Completed
            && receipt.reason == Reason::Finished
            && planned.outcome() == Outcome::Finished
            && planned.session_outcome() == Outcome::Finished;
        row.closed = true;
        let mut successful = true;
        let mut last = launch.startup.as_ref().map_or(0, |s| s.duration_ms);
        for expected in &a.scenarios {
            let pair = scenarios.get(&expected.number).map(|(_, m)| *m);
            let valid = pair.and_then(|m| {
                let scenario = m.scenario.as_ref()?;
                let workload = scenario.workload.as_ref()?;
                let peak = m.peak.as_ref()?;
                let window = peak.coverage.as_ref()?;
                let end = scenario.end_received_since_launch_ms?;
                let start = window.start_since_launch_ms;
                if start < last
                    || window.end_since_launch_ms <= start
                    || start > end
                    || end > window.end_since_launch_ms
                    || window.end_since_launch_ms > u64::from(a.duration_ms)
                    || peak.interval_ms != a.interval_ms
                    || window.end_since_launch_ms > run.end_since_launch_ms?
                {
                    return None;
                }
                last = window.end_since_launch_ms;
                row.closed &= workload.closure() == Outcome::Finished;
                let report = workload.report.as_ref()?;
                // The launch-relative boundaries are floored independently to milliseconds.
                let elapsed = (end - start).checked_mul(1000)?.checked_add(999)?;
                let result = expected
                    .validate_report(report, scenario.observed.as_ref()?, elapsed)
                    .ok()?;
                if result != workload.result() {
                    return None;
                }
                successful &= result == Outcome::Finished;
                Some(report)
            });
            row.closed &= valid.is_some();
            row.metrics.add(expected, valid);
        }
        let m = &row.metrics;
        let transport = if m.transport_failed {
            Decision::negative("transport_failed")
        } else if m.incomplete {
            Decision::missing("incomplete_requests")
        } else {
            Decision::supported("completed")
        };
        let behavior = if m.behavior_failed {
            Decision::negative("assertion_failed")
        } else if !successful || m.incomplete {
            Decision::missing("checks_incomplete")
        } else {
            Decision::supported("checks_passed")
        };
        let workload = if m.incomplete {
            Decision::missing("incomplete_requests")
        } else if m.missed_load || !successful {
            Decision::negative("load_not_met")
        } else {
            Decision::supported("load_met")
        };
        let timing = if m.incomplete || m.missing_timing || !m.measured {
            Decision::missing("timing_unavailable")
        } else {
            Decision::supported("observed")
        };
        if verified {
            row.set(Claim::Transport, transport);
            row.set(Claim::Behavior, behavior);
            row.set(Claim::Workload, workload);
            row.set(Claim::Timing, timing);
        }
        row.eligible = verified
            && row.safety.ok()
            && row.session
            && row.ready
            && row.closed
            && transport.ok()
            && behavior.ok()
            && workload.ok();
        let selected = scenarios.get(&a.selected_scenario);
        comparisons::measure(
            row,
            &policy,
            launch,
            selected.map(|(_, m)| *m),
            growing,
            frozen,
            self.catalog,
        );
        if (a.strict.is_some() || a.required_claims.contains(&Claim::Active))
            && row.eligible
            && !row.unsafe_observation
            && row.claims.get(&Claim::Timing).is_none_or(|d| d.ok())
            && let Some((selected, _)) = selected
        {
            let binding = comparisons::binding(line, selected, a.selected_scenario);
            // Only this private projection can reach existing strict admission. Never persist it.
            let start = projected.len();
            for record in &self.records {
                let mut copy = (**record).clone();
                match copy.line.as_mut().unwrap() {
                    Line::Launch(l) => {
                        let c = l.development.as_mut().unwrap().controlled.as_mut().unwrap();
                        c.workload = None;
                        c.set_outcome(Outcome::Finished);
                        c.set_session_outcome(Outcome::Finished);
                    }
                    Line::Memory(m) => {
                        let s = m.scenario.as_mut().unwrap();
                        s.workload = None;
                        s.set_outcome(Outcome::Finished);
                    }
                    _ => unreachable!(),
                }
                projected.push(copy);
            }
            comparisons::select(
                row,
                policy,
                binding,
                &projected[start..],
                frozen,
                self.catalog,
            );
        }
        Ok(())
    }

    fn matches_launch(&self, l: &r::LaunchLine) -> bool {
        let (os, arch, architecture) = match self.attempt.expected.platform {
            Platform::LinuxAmd64 => ("linux", "amd64", r::MemoryArchitecture::Dedicated),
            Platform::LinuxArm64 => ("linux", "arm64", r::MemoryArchitecture::Unified),
            Platform::DarwinArm64 => ("darwin", "arm64", r::MemoryArchitecture::Unified),
        };
        l.build.as_ref().is_some_and(|b| {
            !b.development_build
                && b.node_revision == self.plan.node_revision
                && b.catalog_revision == self.plan.catalog_revision
        }) && l.started_at_unix_ms.is_some()
            && l.eligibility.as_ref().is_some_and(|e| {
                !e.simulated
                    && e.source() == r::LaunchSource::Development
                    && matches!(
                        e.catalog_origin(),
                        r::CatalogOrigin::Master | r::CatalogOrigin::Unspecified
                    )
            })
            && l.memory_method == Some(self.attempt.expected.memory_method)
            && l.machine.as_ref().is_some_and(|m| {
                m.os == os
                    && m.architecture == arch
                    && !m.gpus.is_empty()
                    && m.gpus
                        .iter()
                        .all(|g| g.memory_architecture() == architecture && !g.model.is_empty())
            })
    }
}
