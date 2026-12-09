//! Derives the sizing status of one configuration's hardware class and binding on an engine
//! release, and exposes the sizing record it derives from.
//!
//! A binding with a sizing record is sized, at the record's level, on the release its
//! configuration runs and on any release its engine line declares holds memory the same way as that
//! one or as the one the record was set on; on any other release it is not sized. The record's
//! date and release are provenance only. Every caller reads the status from here, so launches, the
//! API and the sizing work list agree.

use std::collections::BTreeSet;

use dotcore_proto::dotcore::{
    catalog::v1::EngineLine,
    model::v1::{SizingLevel as ProtoSizingLevel, SizingStatus as ProtoSizingStatus},
};

use super::layers::SizingLevel;

/// How well one configuration's binding is sized on one hardware class for one engine release.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SizingStatus {
    /// No sizing counts on the release, so the deployment has no estimates there by default.
    NotSized,

    /// The sizing counts on the release, at its level.
    Sized(SizingLevel),
}

impl SizingStatus {
    /// The transport form of the status.
    pub fn to_proto(self) -> ProtoSizingStatus {
        let level = match self {
            Self::NotSized => ProtoSizingLevel::NotSized,
            Self::Sized(SizingLevel::Rough) => ProtoSizingLevel::Rough,
            Self::Sized(SizingLevel::Fitted) => ProtoSizingLevel::Fitted,
        };
        ProtoSizingStatus {
            level: level as i32,
        }
    }
}

/// The sizing record of one configuration's binding on one hardware class: how well its constants
/// are established, when, and on which engine release the configuration ran when they were set.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SizingRecord<'a> {
    /// How well the constants are established.
    pub level: SizingLevel,

    /// The day the constants were last established, as YYYY-MM-DD.
    pub date: &'a str,

    /// The engine release the configuration ran when the constants were set.
    pub engine_release_id: &'a str,
}

/// Derives the status of `record` for a configuration of `line` that runs `running_release_id`,
/// on `engine_release_id`.
pub(crate) fn sizing_status(
    record: &SizingRecord<'_>,
    line: &EngineLine,
    model_id: &str,
    configuration_id: &str,
    running_release_id: Option<&str>,
    engine_release_id: &str,
) -> SizingStatus {
    let links = |release_id: &str| {
        shares_sizing(
            line,
            model_id,
            configuration_id,
            release_id,
            engine_release_id,
        )
    };
    if running_release_id.is_some_and(links) || links(record.engine_release_id) {
        SizingStatus::Sized(record.level)
    } else {
        SizingStatus::NotSized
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

    use super::{SizingLevel, SizingRecord, SizingStatus, shares_sizing, sizing_status};

    #[test]
    fn a_record_counts_on_the_release_run_whatever_release_it_names() {
        let line = line(&[]);
        let status = |record_release: &str, asked: &str| {
            sizing_status(
                &record(SizingLevel::Fitted, record_release),
                &line,
                "model",
                "local",
                Some("current"),
                asked,
            )
        };

        assert_eq!(
            status("current", "current"),
            SizingStatus::Sized(SizingLevel::Fitted)
        );
        assert_eq!(
            status("previous", "current"),
            SizingStatus::Sized(SizingLevel::Fitted)
        );
        // A release the record names, though the configuration runs another.
        assert_eq!(
            status("previous", "previous"),
            SizingStatus::Sized(SizingLevel::Fitted)
        );
        assert_eq!(status("previous", "other"), SizingStatus::NotSized);
    }

    #[test]
    fn a_record_counts_on_a_release_linked_to_the_one_run_or_the_one_it_names() {
        let line = line(&[
            entry("next", "current", &[]),
            entry("kept", "previous", &[]),
        ]);
        let status = |asked: &str| {
            sizing_status(
                &record(SizingLevel::Rough, "previous"),
                &line,
                "model",
                "local",
                Some("current"),
                asked,
            )
        };

        assert_eq!(status("next"), SizingStatus::Sized(SizingLevel::Rough));
        assert_eq!(status("kept"), SizingStatus::Sized(SizingLevel::Rough));
        assert_eq!(status("other"), SizingStatus::NotSized);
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
                &record(SizingLevel::Fitted, "a"),
                &line,
                "model",
                "excepted",
                Some("b"),
                "c",
            ),
            SizingStatus::NotSized
        );
    }

    fn record(level: SizingLevel, engine_release_id: &str) -> SizingRecord<'_> {
        SizingRecord {
            level,
            date: "2026-11-01",
            engine_release_id,
        }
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
            date: "2026-11-26".to_owned(),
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
