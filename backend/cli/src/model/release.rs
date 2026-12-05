//! The engine releases a configuration can run, as the server's estimate answers them.
//!
//! The estimate lists each release with its version, upstream date and sizing status for the
//! target, newest first, and names the one the server picks when the operator names none. This
//! module words that answer for the dry run and the guided deploy in the server's order; it
//! applies no release rule of its own.

use dotcore_proto::dotcore::model::v1::{
    EngineReleaseChoice, EstimateLocalModelResourcesResponse, SizingLevel, SizingStatus,
};

use crate::terminal::Message;

/// The releases the estimate offers, with the one the server picks.
pub(super) struct Releases<'a> {
    pub(super) choices: &'a [EngineReleaseChoice],

    /// The release the server runs when the request names none.
    pub(super) picked: &'a str,
}

impl<'a> Releases<'a> {
    /// The releases of the first hardware class entry that offers a choice, or none when no
    /// release has an alternative.
    pub(super) fn of(estimate: &'a EstimateLocalModelResourcesResponse) -> Option<Self> {
        estimate
            .hardware_class_estimates
            .iter()
            .find(|entry| entry.engine_release_choices.len() > 1)
            .map(|entry| Self {
                choices: &entry.engine_release_choices,
                picked: &entry.resolved_engine_release_id,
            })
    }

    /// The choice with this release ID.
    pub(super) fn choice(&self, id: &str) -> Option<&'a EngineReleaseChoice> {
        self.choices
            .iter()
            .find(|choice| choice.engine_release_id == id)
    }

    /// A choice in one phrase: its version and upstream date, and "unsized" where the
    /// configuration has no sizing of its own on it.
    pub(super) fn describe(&self, choice: &EngineReleaseChoice) -> String {
        let release = format!("{} · {}", choice.engine_version, choice.released_on);
        match unsized_label(choice.sizing_status.as_ref()) {
            "" => release,
            label => format!("{release} · {label}"),
        }
    }
}

/// The release the server picks when the request names none, as the estimate answers it.
pub(super) fn picked(estimate: &EstimateLocalModelResourcesResponse) -> Option<&str> {
    estimate
        .hardware_class_estimates
        .iter()
        .map(|entry| entry.resolved_engine_release_id.as_str())
        .find(|id| !id.is_empty())
}

/// The dry run's table of releases, in the server's order: each with its version, upstream date
/// and whether it is unsized, marking the one used without the flag.
pub(super) fn release_messages(estimate: &EstimateLocalModelResourcesResponse) -> Vec<Message> {
    let Some(releases) = Releases::of(estimate) else {
        return Vec::new();
    };
    let rows = releases
        .choices
        .iter()
        .map(|choice| {
            let mark = if choice.engine_release_id == releases.picked {
                "(used without the flag)"
            } else {
                ""
            };
            vec![
                choice.engine_release_id.clone(),
                choice.engine_version.clone(),
                choice.released_on.clone(),
                unsized_label(choice.sizing_status.as_ref()).to_owned(),
                mark.to_owned(),
            ]
        })
        .collect();
    vec![
        Message::Heading("Engine releases, set with --engine-release <release>".to_owned()),
        Message::Table {
            header: ["Release", "Version", "Released", "Sizing", ""]
                .map(str::to_owned)
                .to_vec(),
            rows,
        },
    ]
}

/// "unsized" where the configuration has no sizing of its own on a release, carried over or not
/// sized; empty where it has.
fn unsized_label(status: Option<&SizingStatus>) -> &'static str {
    match status {
        Some(status)
            if !status.carried_over
                && status.level() != SizingLevel::NotSized
                && status.level() != SizingLevel::Unspecified =>
        {
            ""
        }
        _ => "unsized",
    }
}
