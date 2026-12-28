//! Immutable workload inventory and dispatch constraints.
//!
//! A host assignment is a projection of the complete inventory. The digest covers every attempt,
//! including the ones withheld by an earlier result.

use std::collections::{BTreeMap, BTreeSet};

use dotcore_proto::dotcore::telemetry::record::v1::{
    AttributedScope, DevelopmentLoad, EngineCacheState, GpuMemorySource, HostMemoryMethod,
    LaunchInputs, MemoryMethod, MemoryMode, ParameterValue, WorkloadFinish, WorkloadPressure,
    WorkloadReading, WorkloadRelation, WorkloadRole, parameter_value,
};
use serde::{Deserialize, Serialize, de};
use sha2::{Digest, Sha256};

use super::{Reason, WorkloadIdentity, WorkloadSuite, hex_id, identifier, unique, wire};

pub const MAX_PLAN_BYTES: usize = 1024 * 1024;

/// All requested launches in order. The digest is computed from this value, never from a subset.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Plan {
    pub suite: String,
    pub campaign_id: String,
    pub assessment_revision: String,
    pub node_revision: String,
    pub catalog_revision: String,
    pub generator_digest: String,
    pub node_version: String,
    pub attempts: Vec<Attempt>,
}

impl Plan {
    pub fn parse(bytes: &[u8]) -> Result<Self, &'static str> {
        let plan: Self = wire::parse(bytes, MAX_PLAN_BYTES)?;
        plan.validate()?;
        Ok(plan)
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if self.suite != "workload-v1"
            || !hex_id(&self.campaign_id, 32)
            || !identifier(&self.assessment_revision)
            || !identifier(&self.node_revision)
            || !identifier(&self.catalog_revision)
            || !hex_id(&self.generator_digest, 64)
            || !identifier(&self.node_version)
            || !(1..=256).contains(&self.attempts.len())
        {
            return Err("invalid workload version, identity or inventory");
        }
        let mut earlier = BTreeSet::new();
        let mut cells = BTreeSet::new();
        let mut scopes = BTreeMap::new();
        for attempt in &self.attempts {
            if !hex_id(&attempt.attempt_id, 32)
                || !unique(&attempt.depends_on)
                || !attempt.depends_on.iter().all(|id| earlier.contains(id))
                || !earlier.insert(&attempt.attempt_id)
            {
                return Err("invalid attempt identity or dependency");
            }
            if let Some(strict) = &attempt.strict
                && (!hex_id(&strict.manifest_digest, 64)
                    || !identifier(&strict.cell_id)
                    || strict
                        .candidate_digest
                        .as_ref()
                        .is_some_and(|d| !hex_id(d, 64))
                    || !cells.insert((&strict.manifest_digest, &strict.cell_id)))
            {
                return Err("invalid strict cell reference");
            }
            if let Some(reference) = &attempt.strict {
                if reference.dedicated_host_scope.is_some()
                    && (attempt.expected.platform != Platform::LinuxAmd64
                        || reference.candidate_digest.is_none()
                        || reference.dedicated_host_scope == Some(Scope::Allowance))
                {
                    return Err("invalid dedicated host scope");
                }
                if let Some(id) = &reference.candidate_digest
                    && scopes
                        .insert(id, reference.dedicated_host_scope)
                        .is_some_and(|previous| previous != reference.dedicated_host_scope)
                {
                    return Err("inconsistent dedicated host scope for candidate");
                }
            }
            attempt.validate()?;
        }
        Ok(())
    }

    pub fn digest(&self) -> Result<String, &'static str> {
        self.validate()?;
        let mut digest = Sha256::new();
        digest.update(b"dotcore-workload-plan-v1\0");
        digest.update(serde_json::to_vec(self).map_err(|_| "invalid workload plan")?);
        Ok(hex::encode(digest.finalize()))
    }

    pub fn identity(&self, attempt_id: &str) -> Result<WorkloadIdentity, &'static str> {
        if !self.attempts.iter().any(|a| a.attempt_id == attempt_id) {
            return Err("unknown attempt");
        }
        Ok(WorkloadIdentity {
            suite: WorkloadSuite::WorkloadV1.into(),
            campaign_id: self.campaign_id.clone(),
            plan_digest: self.digest()?,
            attempt_id: attempt_id.to_owned(),
        })
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Subset {
    pub campaign_id: String,
    pub plan_digest: String,
    pub host: u32,
    pub attempt_ids: Vec<String>,
}

impl Subset {
    pub fn parse(bytes: &[u8], plan: &Plan) -> Result<Self, &'static str> {
        let subset: Self = wire::parse(bytes, MAX_PLAN_BYTES)?;
        if subset.campaign_id != plan.campaign_id
            || subset.plan_digest != plan.digest()?
            || subset.attempt_ids.is_empty()
            || !plan
                .attempts
                .iter()
                .filter(|a| a.host == subset.host)
                .map(|a| &a.attempt_id)
                .eq(&subset.attempt_ids)
        {
            return Err("host inventory does not match plan");
        }
        Ok(subset)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Attempt {
    pub attempt_id: String,
    pub host: u32,
    pub purpose: Purpose,
    pub path: Path,
    pub duration_ms: u32,
    pub interval_ms: u32,
    pub expected: Expected,
    pub limits: Limits,
    pub scenarios: Vec<Scenario>,
    pub selected_scenario: u32,
    pub required_claims: Vec<Claim>,
    pub depends_on: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comparison_group: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bounds: Option<Vec<Bound>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict: Option<Strict>,
}

impl Attempt {
    fn validate(&self) -> Result<(), &'static str> {
        if self.host == 0
            || !(1..=3_600_000).contains(&self.duration_ms)
            || !(20..=50).contains(&self.interval_ms)
            || self.required_claims.is_empty()
            || !unique(&self.required_claims)
            || self.comparison_group == Some(0)
            || self.purpose == Purpose::Comparison && self.comparison_group.is_none()
            || !(1..=self.scenarios.len()).contains(&(self.selected_scenario as usize))
            || self.limits.max_age_ms == 0
            || self.required_claims.contains(&Claim::Fit) && self.strict.is_none()
        {
            return Err("invalid launch budget, selection or required claims");
        }
        self.expected.validate(&self.limits)?;
        if let Some(bounds) = &self.bounds
            && (bounds.is_empty()
                || bounds.len() > 32
                || !unique(
                    bounds
                        .iter()
                        .map(|b| (b.phase, b.pool, b.quantity, b.scope)),
                ))
        {
            return Err("invalid or duplicate comparison");
        }
        let mut count = 0;
        for (index, scenario) in self.scenarios.iter().enumerate() {
            count += scenario.validate(self.duration_ms)?;
            if scenario.number as usize != index + 1 || count > 256 {
                return Err("invalid scenario inventory");
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Expected {
    pub platform: Platform,
    pub runtime: Runtime,
    #[serde(deserialize_with = "wire::proto")]
    pub memory_method: MemoryMethod,
    #[serde(deserialize_with = "launch_inputs")]
    pub inputs: LaunchInputs,
}

impl Expected {
    fn validate(&self, limits: &Limits) -> Result<(), &'static str> {
        let method = &self.memory_method;
        let apple = self.platform == Platform::DarwinArm64;
        if !matches!(
            method.gpu_source(),
            GpuMemorySource::RuntimeReported | GpuMemorySource::ProcessObservations
        ) || if apple {
            self.runtime != Runtime::Native
                || method.gpu_scope() != AttributedScope::ProcessTree
                || method.host() != HostMemoryMethod::NotApplicable
                || limits.min_strict_free_bytes.is_none()
                || limits.require_normal_pressure != Some(true)
        } else {
            self.runtime != Runtime::Docker
                || method.gpu_scope() != AttributedScope::Accelerator
                || method.host() != HostMemoryMethod::CgroupChargedLessPageCache
                || self.platform == Platform::LinuxAmd64 && limits.min_device_free_bytes.is_none()
        } {
            return Err("inconsistent platform, limits or measurement method");
        }
        let inputs = &self.inputs;
        if ![
            &inputs.model_id,
            &inputs.configuration_id,
            &inputs.profile_id,
            &inputs.hardware_class_id,
            &inputs.model_artifact_id,
            &inputs.engine_release_id,
            &inputs.engine_artifact_id,
        ]
        .iter()
        .all(|id| identifier(id))
            || !inputs
                .model_artifact_binding_id
                .as_deref()
                .is_some_and(identifier)
            || inputs.memory_mode() == MemoryMode::Unspecified
            || inputs.engine_cache() == EngineCacheState::Unspecified
            || inputs.maximum_context_tokens == Some(0)
            || !inputs.launch_argument_tokens.is_empty()
            || !inputs.custom_argument_tokens.is_empty()
            || inputs.estimate.is_some()
            || inputs.whole_pool_claim.is_some()
            || inputs.free_before_start.is_some()
            || !inputs.engine_version.is_empty()
            || !unique(&inputs.auxiliary_artifact_ids)
            || !inputs
                .auxiliary_artifact_ids
                .iter()
                .all(|id| identifier(id))
            || !valid_parameters(&inputs.engine_parameter_values)
            || !unique(inputs.option_values.iter().map(|o| &o.option_id))
            || !inputs
                .option_values
                .iter()
                .all(|o| identifier(&o.option_id) && valid_parameters(&o.values))
        {
            return Err("invalid expected launch inputs");
        }
        Ok(())
    }

    /// Compares only frozen settings. Capacity and commands are not plan inputs.
    pub fn matches_inputs(&self, actual: &LaunchInputs) -> bool {
        let mut inputs = actual.clone();
        inputs.estimate = None;
        inputs.whole_pool_claim = None;
        inputs.free_before_start = None;
        inputs.engine_version.clear();
        inputs.launch_argument_tokens.clear();
        inputs == self.inputs
    }
}

fn launch_inputs<'de, D: serde::Deserializer<'de>>(decoder: D) -> Result<LaunchInputs, D::Error> {
    // Proto JSON omits empty repeated fields; a human-authored plan may spell them out.
    let mut input = serde_json::Value::deserialize(decoder)?;
    let object = input
        .as_object_mut()
        .ok_or_else(|| de::Error::custom("expected launch inputs"))?;
    for field in [
        "auxiliaryArtifactIds",
        "engineParameterValues",
        "optionValues",
    ] {
        if object
            .get(field)
            .and_then(serde_json::Value::as_array)
            .is_some_and(Vec::is_empty)
        {
            object.remove(field);
        }
    }
    if let Some(options) = object
        .get_mut("optionValues")
        .and_then(serde_json::Value::as_array_mut)
    {
        for option in options {
            if let Some(fields) = option.as_object_mut()
                && fields
                    .get("values")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(Vec::is_empty)
            {
                fields.remove("values");
            }
        }
    }
    wire::canonical(input).map_err(de::Error::custom)
}

fn valid_parameters(parameters: &[ParameterValue]) -> bool {
    unique(parameters.iter().map(|p| &p.parameter_id))
        && parameters.iter().all(|p| {
            identifier(&p.parameter_id)
                && match &p.value {
                    Some(parameter_value::Value::Choice(choice)) => identifier(choice),
                    Some(_) => true,
                    None => false,
                }
        })
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Limits {
    pub max_age_ms: u32,
    pub min_host_available_bytes: Bytes,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_strict_free_bytes: Option<Bytes>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require_normal_pressure: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_device_free_bytes: Option<Bytes>,
    pub min_disk_free_bytes: Bytes,
}

impl Limits {
    /// Checks the last runtime safety pass. Disk is checked separately by the external custodian.
    pub fn check(&self, reading: &WorkloadReading) -> Result<(), Reason> {
        if reading.age_ms.ok_or(Reason::ReadingMissing)? > self.max_age_ms {
            return Err(Reason::ReadingStale);
        }
        if self.require_normal_pressure == Some(true) {
            match reading.pressure() {
                WorkloadPressure::Unspecified => return Err(Reason::ReadingMissing),
                WorkloadPressure::Normal => {}
                _ => return Err(Reason::Pressure),
            }
        }
        for (minimum, actual) in [
            (
                Some(self.min_host_available_bytes),
                reading.host_available_bytes,
            ),
            (self.min_strict_free_bytes, reading.strict_free_bytes),
            (self.min_device_free_bytes, reading.device_free_bytes),
        ] {
            if let Some(minimum) = minimum
                && actual.ok_or(Reason::ReadingMissing)? < minimum.0
            {
                return Err(Reason::Reserve);
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct Bytes(pub u64);

impl TryFrom<String> for Bytes {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value
            .parse::<u64>()
            .ok()
            .filter(|n| n.to_string() == value)
            .map(Self)
            .ok_or("invalid byte count")
    }
}

impl From<Bytes> for String {
    fn from(value: Bytes) -> String {
        value.0.to_string()
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Scenario {
    pub number: u32,
    #[serde(deserialize_with = "wire::proto")]
    pub requested: DevelopmentLoad,
    pub fixture: Fixture,
    pub stream: bool,
    pub thinking: Thinking,
    pub temperature: u32,
    pub max_tokens: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count_to: Option<u32>,
    #[serde(with = "finishes")]
    pub finish_reasons: Vec<WorkloadFinish>,
    pub checks: Vec<Check>,
    pub request_ms: u32,
    pub wave_ms: u32,
    pub waves: Vec<Wave>,
}

impl Scenario {
    pub(super) fn validate(&self, duration_ms: u32) -> Result<usize, &'static str> {
        use Check::*;
        let checks: &[Check] = match self.fixture {
            Fixture::Counting => &[Sequence],
            Fixture::Answer => &[AnswerMatch],
            Fixture::ThinkingOn => &[AnswerMatch, ThinkingControl, ReasoningSeparated],
            Fixture::ThinkingOff => &[AnswerMatch, ThinkingControl],
            Fixture::Tool => &[ToolParsed, ArgumentsMatch],
            Fixture::Refusal => &[ExpectedRefusal],
            Fixture::Stream => &[],
        };
        if self.requested.context_tokens == 0
            || self.temperature != 0
            || !(1..=65536).contains(&self.max_tokens)
            || (self.fixture == Fixture::Counting) != self.count_to.is_some()
            || self.count_to.is_some_and(|n| !(1..=65536).contains(&n))
            || !unique(&self.checks)
            || self.checks.len() != checks.len()
            || !checks.iter().all(|c| self.checks.contains(c))
            || !unique(&self.finish_reasons)
            || self.finish_reasons.contains(&WorkloadFinish::Unspecified)
            || self.finish_reasons.is_empty() != (self.fixture == Fixture::Refusal)
            || self.finish_reasons.contains(&WorkloadFinish::ToolCalls)
                && self.fixture != Fixture::Tool
            || self.fixture == Fixture::Stream && !self.stream
            || self.stream && matches!(self.fixture, Fixture::Tool | Fixture::Refusal)
            || self.fixture == Fixture::ThinkingOn && self.thinking != Thinking::On
            || self.fixture == Fixture::ThinkingOff && self.thinking != Thinking::Off
            || self.request_ms == 0
            || self.request_ms > self.wave_ms
            || self.wave_ms > duration_ms
            || self.waves.is_empty()
            || self.waves.iter().map(|w| w.clients).max() != Some(self.requested.parallel_requests)
        {
            return Err("invalid scenario fixture, generation settings or deadline");
        }
        let mut count = 0;
        for (index, wave) in self.waves.iter().enumerate() {
            if wave.number as usize != index + 1
                || !wave.valid(&self.waves[..index])
                || wave
                    .completion_range
                    .is_some_and(|r| r[1] > self.max_tokens)
            {
                return Err("invalid wave shape or history");
            }
            count += wave.clients as usize;
            if count > 32 {
                return Err("too many requests per scenario");
            }
        }
        Ok(count)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Wave {
    pub number: u32,
    #[serde(with = "role")]
    pub role: WorkloadRole,
    pub clients: u32,
    #[serde(with = "relation")]
    pub relation: WorkloadRelation,
    pub group: u32,
    pub variant: u32,
    pub turns: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edited_turn: Option<u32>,
    pub padding_units: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_range: Option<[u32; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_range: Option<[u32; 2]>,
}

impl Wave {
    fn valid(&self, earlier: &[Self]) -> bool {
        use WorkloadRelation::*;
        if !(1..=16).contains(&self.clients)
            || self.group == 0
            || self.variant == 0
            || !(1..=32).contains(&self.turns)
            || self
                .padding_units
                .checked_mul(self.turns)
                .is_none_or(|size| size > 65536)
            || self.role == WorkloadRole::Unspecified
            || [self.prompt_range, self.completion_range]
                .into_iter()
                .flatten()
                .any(|[min, max]| min > max)
            || self
                .edited_turn
                .is_some_and(|turn| turn == 0 || turn >= self.turns)
        {
            return false;
        }
        let same = |w: &&Wave| w.group == self.group && w.variant == self.variant;
        let prior = earlier
            .iter()
            .rev()
            .find(|w| w.group == self.group && w.clients >= self.clients);
        let fresh = earlier.iter().find(same).is_none();
        match self.relation {
            Distinct => fresh && self.turns == 1 && self.edited_turn.is_none(),
            Fixed => fresh && self.edited_turn.is_none(),
            Repeat => earlier.iter().filter(same).any(|w| {
                w.clients >= self.clients
                    && w.turns == self.turns
                    && w.padding_units == self.padding_units
                    && w.edited_turn == self.edited_turn
            }),
            Continuation => earlier.iter().filter(same).any(|w| {
                w.clients >= self.clients
                    && self.turns == w.turns + 1
                    && self.padding_units == w.padding_units
                    && self.edited_turn == w.edited_turn
            }),
            Suffix | Edit => {
                fresh
                    && self.edited_turn.is_some() == (self.relation == Edit)
                    && prior.is_some_and(|w| {
                        w.turns == self.turns && w.padding_units == self.padding_units
                    })
            }
            Unspecified => false,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Strict {
    pub manifest_digest: String,
    pub cell_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dedicated_host_scope: Option<Scope>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Bound {
    pub phase: Phase,
    pub pool: Pool,
    pub quantity: Quantity,
    pub scope: Scope,
    pub bytes: Bytes,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Purpose {
    Pilot,

    Calibration,

    Challenge,

    Confirmation,

    Comparison,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Path {
    Direct,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Platform {
    #[serde(rename = "darwin/arm64")]
    DarwinArm64,

    #[serde(rename = "linux/amd64")]
    LinuxAmd64,

    #[serde(rename = "linux/arm64")]
    LinuxArm64,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Runtime {
    Native,

    Docker,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Claim {
    Transport,

    Behavior,

    Workload,

    Timing,

    Window,

    Startup,

    Ready,

    Active,

    Fit,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Startup,

    Ready,

    Scenario,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Pool {
    Host,

    Device,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Quantity {
    AttributedBytes,

    HostBytes,

    SynchronizedTotal,

    DeviceUsedBytes,

    HostUsedIncrease,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Total,

    Cache,

    Allowance,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Fixture {
    Counting,

    Answer,

    ThinkingOff,

    ThinkingOn,

    Tool,

    Refusal,

    Stream,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Thinking {
    Default,

    Off,

    On,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Check {
    Sequence,

    AnswerMatch,

    ThinkingControl,

    ReasoningSeparated,

    ToolParsed,

    ArgumentsMatch,

    ExpectedRefusal,
}

mod role {
    use super::*;

    pub(super) fn deserialize<'de, D: serde::Deserializer<'de>>(
        decoder: D,
    ) -> Result<WorkloadRole, D::Error> {
        let mut value = serde_json::Value::deserialize(decoder)?;

        wire::expand(&mut value, "WORKLOAD_ROLE").map_err(de::Error::custom)?;

        serde_json::from_value(value).map_err(de::Error::custom)
    }

    pub(super) fn serialize<S: serde::Serializer>(
        value: &WorkloadRole,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value
            .as_str_name()
            .trim_start_matches("WORKLOAD_ROLE_")
            .to_ascii_lowercase()
            .serialize(serializer)
    }
}

mod relation {
    use super::*;

    pub(super) fn deserialize<'de, D: serde::Deserializer<'de>>(
        decoder: D,
    ) -> Result<WorkloadRelation, D::Error> {
        let mut value = serde_json::Value::deserialize(decoder)?;

        wire::expand(&mut value, "WORKLOAD_RELATION").map_err(de::Error::custom)?;

        serde_json::from_value(value).map_err(de::Error::custom)
    }

    pub(super) fn serialize<S: serde::Serializer>(
        value: &WorkloadRelation,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value
            .as_str_name()
            .trim_start_matches("WORKLOAD_RELATION_")
            .to_ascii_lowercase()
            .serialize(serializer)
    }
}

mod finishes {
    use super::*;

    pub(super) fn deserialize<'de, D: serde::Deserializer<'de>>(
        decoder: D,
    ) -> Result<Vec<WorkloadFinish>, D::Error> {
        let mut value = serde_json::Value::deserialize(decoder)?;
        for item in value
            .as_array_mut()
            .ok_or_else(|| de::Error::custom("expected finish reasons"))?
        {
            wire::expand(item, "WORKLOAD_FINISH").map_err(de::Error::custom)?;
        }
        serde_json::from_value(value).map_err(de::Error::custom)
    }

    pub(super) fn serialize<S: serde::Serializer>(
        value: &[WorkloadFinish],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value
            .iter()
            .map(|v| {
                v.as_str_name()
                    .trim_start_matches("WORKLOAD_FINISH_")
                    .to_ascii_lowercase()
            })
            .collect::<Vec<_>>()
            .serialize(serializer)
    }
}
