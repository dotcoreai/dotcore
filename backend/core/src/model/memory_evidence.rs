//! Decides how a model deployment counts in its node's memory from what its node reports of it.
//!
//! The model projection gathers, for each deployment a node hosts, what its declaration asks and
//! what its node reports of it, and this module turns those facts into how capacity counts it:
//! claiming its estimate, holding its measured use, or holding only use still measured for it. A
//! claim ends on the node's evidence, never on intent alone or on missing evidence.

use dotcore_proto::dotcore::model::v1::ModelDeployment;

use crate::capacity::WorkloadPhase;

/// One projected model deployment and the node evidence that decides how it holds memory.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ProjectedDeployment {
    pub(crate) deployment: ModelDeployment,

    /// Absent for a deployment no node hosts, such as an upstream one, which holds no memory.
    pub(crate) memory: Option<MemoryEvidence>,
}

/// The facts that decide how one node-hosted model deployment counts in its node's memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MemoryEvidence {
    /// Whether its declaration asks it to run, rather than to pause or be removed.
    pub(crate) should_run: bool,

    /// Whether its node confirmed its process stopped at its declared generation: paused, or
    /// failed with no process left. The confirmation stays true when the node goes silent.
    pub(crate) confirmed_stop: bool,

    /// What its node's current status reports of it; absent when no current status covers it.
    pub(crate) report: Option<NodeReport>,
}

impl MemoryEvidence {
    /// How the deployment counts in its node's memory pools. A confirmed stop holds only use still
    /// measured for it. Without a current report, nothing measures its use, so it claims its
    /// estimate. Reported starting, or loaded but not measured yet, it claims its estimate less
    /// its measured use; loaded and measured, or never measurable, it is ready; reported stopped,
    /// it holds only use still measured for it.
    pub(crate) fn phase(&self) -> WorkloadPhase {
        if self.confirmed_stop {
            return WorkloadPhase::Other;
        }
        let Some(report) = self.report else {
            return WorkloadPhase::Starting;
        };
        match (report.process, report.reading) {
            (Process::Starting, _) | (Process::Loaded, Reading::Pending) => WorkloadPhase::Starting,
            (Process::Loaded, Reading::Measured | Reading::NotMeasurable) => WorkloadPhase::Ready,
            (Process::Stopped, _) => WorkloadPhase::Other,
        }
    }

    /// Whether the deployment runs its profile: it should run and holds memory. One being paused
    /// or removed still holds memory until its node confirms it, but no longer runs.
    pub(crate) fn runs(&self) -> bool {
        self.should_run && self.phase() != WorkloadPhase::Other
    }
}

/// What a node's current status reports of one of its deployments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NodeReport {
    pub(crate) process: Process,
    pub(crate) reading: Reading,
}

/// Where a deployment's process is, as its node reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Process {
    /// Not known to be loaded: queued, preparing, downloading, loading or warming up, or failed
    /// while its process may still run.
    Starting,

    /// Loaded: its engine is ready, serving or not, pausing or stopping, or unable to serve while
    /// its process may still run.
    Loaded,

    /// Gone: the node reports it paused, or reports no process left for it.
    Stopped,
}

/// What a node's reading says of a deployment's memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reading {
    /// A reading measured the memory its processes use.
    Measured,

    /// No reading measured it yet, since none was taken since its process started.
    Pending,

    /// Nothing can measure it, or its reading failed.
    NotMeasurable,
}

#[cfg(test)]
mod tests {
    use super::{MemoryEvidence, NodeReport, Process, Reading};
    use crate::capacity::WorkloadPhase;

    #[test]
    fn every_input_combination_counts_as_the_decision_table_says() {
        use Process::{Loaded, Starting, Stopped};
        use Reading::{Measured, NotMeasurable, Pending};
        use WorkloadPhase::{Other, Ready};

        let reported = |process, reading| Some(NodeReport { process, reading });
        // (confirmed stop, report, phase, runs when it should run)
        let table = [
            // Row 1: a confirmed stop holds only use still measured, whatever is reported.
            (true, None, Other, false),
            (true, reported(Starting, Measured), Other, false),
            (true, reported(Starting, Pending), Other, false),
            (true, reported(Starting, NotMeasurable), Other, false),
            (true, reported(Loaded, Measured), Other, false),
            (true, reported(Loaded, Pending), Other, false),
            (true, reported(Loaded, NotMeasurable), Other, false),
            (true, reported(Stopped, Measured), Other, false),
            (true, reported(Stopped, Pending), Other, false),
            (true, reported(Stopped, NotMeasurable), Other, false),
            // Row 2: no current report, so it claims its estimate.
            (false, None, WorkloadPhase::Starting, true),
            // Row 3: starting claims its estimate less measured use, whatever the reading.
            (
                false,
                reported(Starting, Measured),
                WorkloadPhase::Starting,
                true,
            ),
            (
                false,
                reported(Starting, Pending),
                WorkloadPhase::Starting,
                true,
            ),
            (
                false,
                reported(Starting, NotMeasurable),
                WorkloadPhase::Starting,
                true,
            ),
            // Row 4: loaded but not measured yet still claims.
            (
                false,
                reported(Loaded, Pending),
                WorkloadPhase::Starting,
                true,
            ),
            // Rows 5 and 6: loaded and measured, or never measurable, is ready.
            (false, reported(Loaded, Measured), Ready, true),
            (false, reported(Loaded, NotMeasurable), Ready, true),
            // Row 7: a stopped process holds only use still measured.
            (false, reported(Stopped, Measured), Other, false),
            (false, reported(Stopped, Pending), Other, false),
            (false, reported(Stopped, NotMeasurable), Other, false),
        ];

        for (confirmed_stop, report, phase, runs) in table {
            for should_run in [true, false] {
                let evidence = MemoryEvidence {
                    should_run,
                    confirmed_stop,
                    report,
                };
                assert_eq!(
                    (evidence.phase(), evidence.runs()),
                    (phase, runs && should_run),
                    "{evidence:?}"
                );
            }
        }
    }
}
