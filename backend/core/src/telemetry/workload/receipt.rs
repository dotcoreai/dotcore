//! Portable dispositions for individual launch attempts.
//!
//! Missing terminal delivery is distinct from a failed session. A copy receipt identifies exact
//! original lines and cannot manufacture a missing publication acknowledgement.

use dotcore_proto::dotcore::telemetry::record::v1::{
    LaunchKey, MeasurementOutcome, WorkloadPressure, WorkloadReading,
};
use serde::{Deserialize, Serialize, de};
use serde_json::Value;

use super::{Plan, hex_id, identifier, unique, wire};

pub const MAX_RECEIPT_BYTES: usize = 128 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Receipt {
    pub campaign_id: String,
    pub plan_digest: String,
    pub attempt_id: String,
    pub disposition: Disposition,
    pub reason: Reason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual: Option<Actual>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(with = "reading")]
    pub preflight: Option<WorkloadReading>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(with = "reading")]
    pub postflight: Option<WorkloadReading>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<Terminal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy_verified: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub records: Option<Vec<Original>>,
}

/// Checks a batch of receipts against one immutable plan. Its digest covers every attempt.
pub(crate) struct ReceiptParser<'a> {
    plan: &'a Plan,
    digest: String,
}

impl<'a> ReceiptParser<'a> {
    pub(crate) fn new(plan: &'a Plan) -> Result<Self, &'static str> {
        Ok(Self {
            plan,
            digest: plan.digest()?,
        })
    }

    pub(crate) fn digest(&self) -> &str {
        &self.digest
    }

    pub(crate) fn parse(&self, bytes: &[u8]) -> Result<Receipt, &'static str> {
        let receipt: Receipt = wire::parse(bytes, MAX_RECEIPT_BYTES)?;
        let attempt = self
            .plan
            .attempts
            .iter()
            .find(|a| a.attempt_id == receipt.attempt_id)
            .ok_or("unknown attempt")?;
        if receipt.campaign_id != self.plan.campaign_id || receipt.plan_digest != self.digest {
            return Err("receipt has different campaign or plan");
        }
        receipt.validate(attempt.scenarios.len())?;
        Ok(receipt)
    }
}

impl Receipt {
    fn validate(&self, scenario_count: usize) -> Result<(), &'static str> {
        if self.actual.as_ref().is_some_and(|actual| {
            !hex_id(&actual.generator_digest, 64) || !identifier(&actual.node_version)
        }) {
            return Err("invalid caller provenance");
        }
        if self.disposition == Disposition::Completed && self.terminal.is_none() {
            return Err("completion without terminal acknowledgement");
        }
        let originals = self.records.as_deref().unwrap_or_default();
        if originals.len() > scenario_count + 1
            || !unique(originals.iter().map(|r| &r.record_id))
            || originals
                .iter()
                .any(|r| !hex_id(&r.record_id, 32) || !hex_id(&r.sha256, 64))
            || self.copy_verified == Some(true) && originals.is_empty()
        {
            return Err("invalid selected record inventory");
        }
        if matches!(
            self.disposition,
            Disposition::Withheld | Disposition::StoppedByPriorResult
        ) && (self.terminal.is_some() || !originals.is_empty())
        {
            return Err("undispatched attempt has launch evidence");
        }
        if let Some(terminal) = &self.terminal {
            terminal.validate(scenario_count)?;
            if self.copy_verified == Some(true) && terminal.publication_confirmed {
                let mut published = terminal
                    .launch_record_id
                    .iter()
                    .chain(terminal.scenario_records.iter().map(|s| &s.record_id));
                if originals.len() != terminal.scenario_records.len() + 1
                    || !published.all(|id| originals.iter().any(|r| &r.record_id == id))
                {
                    return Err("verified copies do not match publication");
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Actual {
    pub generator_digest: String,
    pub node_version: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Terminal {
    #[serde(with = "outcome")]
    pub outcome: MeasurementOutcome,
    #[serde(with = "outcome")]
    pub session_outcome: MeasurementOutcome,
    pub reason: Reason,
    pub cleanup_confirmed: bool,
    pub publication_confirmed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(with = "key")]
    pub launch_key: Option<LaunchKey>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_record_id: Option<String>,
    pub scenario_records: Vec<ScenarioRecord>,
}

impl Terminal {
    fn validate(&self, scenarios: usize) -> Result<(), &'static str> {
        if self.publication_confirmed {
            if !self.launch_key.as_ref().is_some_and(|k| {
                identifier(&k.deployment_id) && k.lifecycle_generation > 0 && k.engine_start > 0
            }) || !self
                .launch_record_id
                .as_deref()
                .is_some_and(|id| hex_id(id, 32))
                || self.scenario_records.len() > scenarios
                || !unique(
                    self.launch_record_id
                        .iter()
                        .chain(self.scenario_records.iter().map(|s| &s.record_id)),
                )
                || self
                    .scenario_records
                    .iter()
                    .enumerate()
                    .any(|(i, s)| s.number as usize != i + 1 || !hex_id(&s.record_id, 32))
            {
                return Err("invalid terminal publication");
            }
        } else if self.launch_key.is_some()
            || self.launch_record_id.is_some()
            || !self.scenario_records.is_empty()
        {
            return Err("unconfirmed publication has terminal identities");
        }
        if self.outcome == MeasurementOutcome::Finished
            && (self.session_outcome != MeasurementOutcome::Finished
                || !self.cleanup_confirmed
                || !self.publication_confirmed
                || self.reason != Reason::Finished)
        {
            return Err("inconsistent successful terminal");
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ScenarioRecord {
    pub number: u32,
    pub record_id: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Original {
    pub record_id: String,
    pub sha256: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    Withheld,

    PreparationFailed,

    Interrupted,

    StoppedByPriorResult,

    Completed,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    Finished,

    Withheld,

    PriorResult,

    MissingWeights,

    PreparationFailed,

    Unsupported,

    ProvenanceMismatch,

    SettingsMismatch,

    ReadingMissing,

    ReadingStale,

    Pressure,

    Reserve,

    Disk,

    Interference,

    Unauthorized,

    Deadline,

    Cancelled,

    EngineExited,

    EngineNotReady,

    RuntimeIdentityLost,

    InputUnavailable,

    InputClosed,

    OutputClosed,

    InvalidControl,

    InvalidInterval,

    InvalidCapacityComparison,

    InvalidBegin,

    InvalidEnd,

    InvalidActivityOpen,

    InvalidActivityClose,

    InvalidActivityProof,

    InvalidScenarioWork,

    InvalidVerdict,

    ActivityStillOpen,

    ScenarioStillOpen,

    ControlDuringClose,

    LaunchFactsMissing,

    EndpointMissing,

    EngineBindingFailed,

    InsufficientStartedContext,

    LaunchFailed,

    CleanupUnconfirmed,

    CleanupDeadline,

    RecordingUnconfirmed,

    CopyFailed,

    MissingTerminal,

    CheckFailed,

    UsageFailed,

    TransportFailed,
}

mod key {
    use super::*;

    pub(super) fn deserialize<'de, D: serde::Deserializer<'de>>(
        decoder: D,
    ) -> Result<Option<LaunchKey>, D::Error> {
        wire::proto(decoder).map(Some)
    }

    pub(super) fn serialize<S: serde::Serializer>(
        key: &Option<LaunchKey>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        key.serialize(serializer)
    }
}

mod outcome {
    use super::*;

    pub(super) fn deserialize<'de, D: serde::Deserializer<'de>>(
        decoder: D,
    ) -> Result<MeasurementOutcome, D::Error> {
        let mut value = Value::deserialize(decoder)?;
        wire::expand(&mut value, "MEASUREMENT_OUTCOME").map_err(de::Error::custom)?;
        wire::canonical(value).map_err(de::Error::custom)
    }

    pub(super) fn serialize<S: serde::Serializer>(
        outcome: &MeasurementOutcome,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        outcome
            .as_str_name()
            .trim_start_matches("MEASUREMENT_OUTCOME_")
            .to_ascii_lowercase()
            .serialize(serializer)
    }
}

mod reading {
    use super::*;

    pub(super) fn deserialize<'de, D: serde::Deserializer<'de>>(
        decoder: D,
    ) -> Result<Option<WorkloadReading>, D::Error> {
        let mut value = Value::deserialize(decoder)?;
        if let Some(level) = value.get_mut("pressure") {
            wire::expand(level, "WORKLOAD_PRESSURE").map_err(de::Error::custom)?;
        }
        let reading: WorkloadReading = wire::canonical(value).map_err(de::Error::custom)?;
        if reading.age_ms.is_none() || reading.host_available_bytes.is_none() {
            return Err(de::Error::custom("missing reading"));
        }
        Ok(Some(reading))
    }

    pub(super) fn serialize<S: serde::Serializer>(
        reading: &Option<WorkloadReading>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let mut value = serde_json::to_value(reading).map_err(serde::ser::Error::custom)?;
        if let Some(reading) = reading
            && reading.pressure() != WorkloadPressure::Unspecified
        {
            value["pressure"] = Value::from(
                reading
                    .pressure()
                    .as_str_name()
                    .trim_start_matches("WORKLOAD_PRESSURE_")
                    .to_ascii_lowercase(),
            );
        }
        value.serialize(serializer)
    }
}
