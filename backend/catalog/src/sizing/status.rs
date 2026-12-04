//! Derives the sizing status of one configuration's hardware class and binding on the engine release
//! it runs.
//!
//! The status says whether sizing exists and how far it can be trusted on that release: sizing
//! established on the release, or on one its engine line declares holds memory the same way for the
//! configuration, keeps its level; sizing established elsewhere, or on no recorded release, is
//! carried over. Every caller reads the status from here, so the console, the API and the fit agree.

use std::collections::BTreeSet;

use dotcore_proto::dotcore::{
    catalog::v1::EngineLine,
    model::v1::{SizingLevel as ProtoSizingLevel, SizingStatus as ProtoSizingStatus},
};

use super::layers::{SizingEvidence, SizingLevel};

/// How well one configuration's binding is sized on one hardware class for the engine release it
/// runs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SizingStatus {
    /// No evidence mark covers the class and binding, so the deployment has no estimates.
    NotSized,

    /// The sizing was established on the release it runs, or on one that holds memory the same way
    /// for this configuration.
    Sized {
        level: SizingLevel,
        established_on: String,
    },

    /// The sizing was established on another release, or on one the mark doesn't record, and is
    /// reused on this release unchecked.
    CarriedOver {
        level: SizingLevel,
        established_on: Option<String>,
    },
}

impl SizingStatus {
    /// The transport form of the status: its level, the release it was established on and whether
    /// it is carried over.
    pub fn to_proto(&self) -> ProtoSizingStatus {
        let level = |level: &SizingLevel| match level {
            SizingLevel::Rough => ProtoSizingLevel::Rough,
            SizingLevel::Fitted => ProtoSizingLevel::Fitted,
            SizingLevel::Validated => ProtoSizingLevel::Validated,
        };
        let (level, established_on, carried_over) = match self {
            Self::NotSized => (ProtoSizingLevel::NotSized, None, false),
            Self::Sized {
                level: sized,
                established_on,
            } => (level(sized), Some(established_on), false),
            Self::CarriedOver {
                level: sized,
                established_on,
            } => (level(sized), established_on.as_ref(), true),
        };
        ProtoSizingStatus {
            level: level as i32,
            established_on_engine_release_id: established_on.cloned().unwrap_or_default(),
            carried_over,
        }
    }
}

/// Derives the status of the sizing a mark covers for a configuration of `line` that runs
/// `engine_release_id`.
pub(super) fn sizing_status(
    evidence: &SizingEvidence,
    line: &EngineLine,
    model_id: &str,
    configuration_id: &str,
    engine_release_id: &str,
) -> SizingStatus {
    match &evidence.engine_release_id {
        Some(established_on)
            if shares_sizing(
                line,
                model_id,
                configuration_id,
                established_on,
                engine_release_id,
            ) =>
        {
            SizingStatus::Sized {
                level: evidence.level,
                established_on: established_on.clone(),
            }
        }
        established_on => SizingStatus::CarriedOver {
            level: evidence.level,
            established_on: established_on.clone(),
        },
    }
}

/// Whether two releases of a line hold memory the same way for one configuration: they are the same
/// release, or a chain of the line's same-sizing entries links them, each entry read in either
/// direction and none of them excepting the configuration.
pub(crate) fn shares_sizing(
    line: &EngineLine,
    model_id: &str,
    configuration_id: &str,
    release_id: &str,
    other_release_id: &str,
) -> bool {
    let entries = line
        .same_sizing
        .iter()
        .filter(|entry| {
            !entry.except.iter().any(|exception| {
                exception.model_id == model_id && exception.configuration_id == configuration_id
            })
        })
        .collect::<Vec<_>>();
    let mut reached = BTreeSet::from([release_id]);
    let mut frontier = vec![release_id];
    while let Some(current) = frontier.pop() {
        if current == other_release_id {
            return true;
        }
        for entry in &entries {
            let next = if entry.release == current {
                entry.r#as.as_str()
            } else if entry.r#as == current {
                entry.release.as_str()
            } else {
                continue;
            };
            if reached.insert(next) {
                frontier.push(next);
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::catalog::v1::{
        EngineLine, EngineLineSameSizing, ModelConfigurationReference,
    };

    use super::{SizingEvidence, SizingLevel, SizingStatus, shares_sizing, sizing_status};

    #[test]
    fn a_mark_keeps_its_level_only_on_the_release_it_was_established_on() {
        let line = line(&[]);
        let status = |release: Option<&str>| {
            sizing_status(
                &SizingEvidence::new(SizingLevel::Fitted, release),
                &line,
                "model",
                "local",
                "current",
            )
        };

        assert_eq!(
            status(Some("current")),
            SizingStatus::Sized {
                level: SizingLevel::Fitted,
                established_on: "current".to_owned(),
            }
        );
        assert_eq!(
            status(Some("previous")),
            SizingStatus::CarriedOver {
                level: SizingLevel::Fitted,
                established_on: Some("previous".to_owned()),
            }
        );
        assert_eq!(
            status(None),
            SizingStatus::CarriedOver {
                level: SizingLevel::Fitted,
                established_on: None,
            }
        );
    }

    #[test]
    fn a_mark_keeps_its_level_on_a_release_that_shares_its_sizing() {
        let line = line(&[entry("current", "previous", &[])]);

        assert_eq!(
            sizing_status(
                &SizingEvidence::new(SizingLevel::Validated, Some("previous")),
                &line,
                "model",
                "local",
                "current",
            ),
            SizingStatus::Sized {
                level: SizingLevel::Validated,
                established_on: "previous".to_owned(),
            }
        );
    }

    #[test]
    fn same_sizing_links_releases_directly_in_either_direction() {
        let line = line(&[entry("b", "a", &[])]);

        assert!(shares_sizing(&line, "model", "local", "a", "a"));
        assert!(shares_sizing(&line, "model", "local", "a", "b"));
        assert!(shares_sizing(&line, "model", "local", "b", "a"));
        assert!(!shares_sizing(&line, "model", "local", "a", "c"));
    }

    #[test]
    fn same_sizing_chains_through_entries_written_either_way() {
        let line = line(&[entry("b", "a", &[]), entry("b", "c", &[])]);

        assert!(shares_sizing(&line, "model", "local", "a", "c"));
        assert!(shares_sizing(&line, "model", "local", "c", "a"));
        assert!(!shares_sizing(&line, "model", "local", "a", "d"));
    }

    #[test]
    fn an_exception_breaks_the_link_only_for_its_configuration() {
        let line = line(&[
            entry("b", "a", &[]),
            entry("c", "b", &[("model", "excepted")]),
        ]);

        assert!(shares_sizing(&line, "model", "excepted", "a", "b"));
        assert!(!shares_sizing(&line, "model", "excepted", "a", "c"));
        assert!(!shares_sizing(&line, "model", "excepted", "b", "c"));
        assert!(shares_sizing(&line, "model", "local", "a", "c"));
        assert!(shares_sizing(&line, "other-model", "excepted", "a", "c"));
        assert_eq!(
            sizing_status(
                &SizingEvidence::new(SizingLevel::Fitted, Some("a")),
                &line,
                "model",
                "excepted",
                "c",
            ),
            SizingStatus::CarriedOver {
                level: SizingLevel::Fitted,
                established_on: Some("a".to_owned()),
            }
        );
    }

    fn line(same_sizing: &[EngineLineSameSizing]) -> EngineLine {
        EngineLine {
            engine_line_id: "line".to_owned(),
            default: "current".to_owned(),
            same_sizing: same_sizing.to_vec(),
            ..Default::default()
        }
    }

    fn entry(release: &str, r#as: &str, except: &[(&str, &str)]) -> EngineLineSameSizing {
        EngineLineSameSizing {
            release: release.to_owned(),
            r#as: r#as.to_owned(),
            except: except
                .iter()
                .map(|(model_id, configuration_id)| ModelConfigurationReference {
                    model_id: (*model_id).to_owned(),
                    configuration_id: (*configuration_id).to_owned(),
                })
                .collect(),
        }
    }
}
