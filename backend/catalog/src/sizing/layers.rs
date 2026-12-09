//! Merges the layered sizing declaration of one model configuration into flat sizing per hardware
//! class and binding.
//!
//! A configuration declares its sizing equations and shared constants once, and each hardware
//! support entry sets the constants that vary by hardware class and by binding. A class or binding
//! is sized exactly when a sizing evidence mark covers it: the class's own mark covers all its
//! bindings, and a binding's mark covers that binding. Merging yields one flat sizing for every
//! covered class and binding, and reports every constant set in the wrong layer, declared twice,
//! undeclared, missing, or set where no mark covers it, so each constant has exactly one home.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;

use super::{EstimateSource, SizingSource};

/// The private sizing layers of one model configuration, as read from its catalog source.
#[derive(Clone, Debug)]
pub(crate) struct CatalogSizingSource {
    pub(crate) model_id: String,
    pub(crate) configuration_id: String,

    /// Configuration-level declaration, absent when the configuration declares no sizing.
    pub(crate) declaration: Option<ConfigurationSizingSource>,

    /// Constants set by each hardware support entry, keyed by its hardware class, in entry order.
    pub(crate) support: Vec<(String, SupportSizingSource)>,
}

impl CatalogSizingSource {
    /// Merges the layers into one flat sizing per marked hardware class and binding, skipping
    /// classes `known_class` rejects. Returns every merged sizing and every layering problem.
    pub(crate) fn flatten(
        &self,
        binding_ids: &[&str],
        known_class: impl Fn(&str) -> bool,
    ) -> (Vec<FlatSizing>, Vec<anyhow::Error>) {
        let mut flattened = Vec::new();
        let mut errors = Vec::new();
        let Some(declaration) = &self.declaration else {
            for (hardware_class_id, support) in &self.support {
                if support.sets_sizing() {
                    errors.push(anyhow::anyhow!(
                        "{} sets sizing, but the configuration declares no sizing",
                        self.class_context(hardware_class_id)
                    ));
                }
            }
            return (flattened, errors);
        };

        for name in declaration.names_in_several_layers() {
            errors.push(anyhow::anyhow!(
                "model {:?} configuration {:?} declares sizing constant {name:?} in more than one layer",
                self.model_id,
                self.configuration_id
            ));
        }
        for (hardware_class_id, support) in &self.support {
            if !known_class(hardware_class_id) {
                continue;
            }
            let context = self.class_context(hardware_class_id);
            let class_errors = errors.len();
            let binding_sizing = support.binding_sizing_by_id(&context, binding_ids, &mut errors);
            // Each covered binding with its mark: its own, else its class's.
            let covered = binding_ids
                .iter()
                .filter_map(|binding_id| {
                    binding_sizing
                        .get(binding_id)
                        .and_then(|binding| binding.evidence.as_ref())
                        .or(support.evidence.as_ref())
                        .map(|evidence| (*binding_id, evidence))
                })
                .collect::<Vec<_>>();
            if covered.is_empty() {
                // Sizing of an unknown binding is already reported as such.
                if support.evidence.is_some()
                    || !support.parameters.is_empty()
                    || !binding_sizing.is_empty()
                {
                    errors.push(anyhow::anyhow!(
                        "{context} sets sizing constants that no evidence mark covers"
                    ));
                }
                continue;
            }
            for binding_id in binding_sizing.keys() {
                if !covered
                    .iter()
                    .any(|(covered_id, _)| covered_id == binding_id)
                {
                    errors.push(anyhow::anyhow!(
                        "{context} binding {binding_id:?} sets sizing constants that no evidence mark covers"
                    ));
                }
            }
            declaration.check_class_constants(&context, &support.parameters, &mut errors);
            for (binding_id, evidence) in covered {
                let Some(binding) = binding_sizing.get(binding_id) else {
                    errors.push(anyhow::anyhow!(
                        "{context} has no sizing for binding {binding_id:?}"
                    ));
                    continue;
                };
                let binding_errors = errors.len();
                declaration.check_binding_constants(
                    &format!("{context} binding {binding_id:?}"),
                    &binding.parameters,
                    &mut errors,
                );
                if errors.len() == binding_errors && errors.len() == class_errors {
                    flattened.push(FlatSizing {
                        hardware_class_id: hardware_class_id.clone(),
                        binding_id: binding_id.to_owned(),
                        source: declaration.merged(
                            evidence,
                            &support.parameters,
                            &binding.parameters,
                        ),
                    });
                }
            }
        }
        (flattened, errors)
    }

    /// Every evidence mark of the configuration's support entries, each with the class or binding
    /// it marks, in entry order.
    pub(crate) fn marks(&self) -> Vec<(String, &SizingEvidence)> {
        let mut marks = Vec::new();
        for (hardware_class_id, support) in &self.support {
            let context = self.class_context(hardware_class_id);
            if let Some(evidence) = &support.evidence {
                marks.push((context.clone(), evidence));
            }
            for binding in &support.binding_sizing {
                if let Some(evidence) = &binding.evidence {
                    marks.push((
                        format!("{context} binding {:?}", binding.binding_id),
                        evidence,
                    ));
                }
            }
        }
        marks
    }

    fn class_context(&self, hardware_class_id: &str) -> String {
        format!(
            "model {:?} configuration {:?} hardware class {hardware_class_id:?}",
            self.model_id, self.configuration_id
        )
    }
}

/// One merged sizing for a hardware class and binding of a configuration.
#[derive(Clone, Debug)]
pub(crate) struct FlatSizing {
    pub(crate) hardware_class_id: String,
    pub(crate) binding_id: String,
    pub(crate) source: SizingSource,
}

/// The configuration-level sizing declaration: equations, derived parameters, constants shared by
/// every class and binding, and the names of the constants each support entry sets once for its
/// class and once per binding.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ConfigurationSizingSource {
    #[serde(default)]
    class_parameters: Vec<String>,
    #[serde(default)]
    binding_parameters: Vec<String>,
    #[serde(default)]
    parameters: BTreeMap<String, u64>,
    #[serde(default)]
    derived_parameters: BTreeMap<String, String>,
    estimates: BTreeMap<String, EstimateSource>,
}

impl ConfigurationSizingSource {
    /// Names declared more than once across the class, binding and shared constant layers.
    fn names_in_several_layers(&self) -> BTreeSet<&str> {
        let mut seen = BTreeSet::new();
        self.class_parameters
            .iter()
            .chain(&self.binding_parameters)
            .chain(self.parameters.keys())
            .map(String::as_str)
            .filter(|name| !seen.insert(*name))
            .collect()
    }

    fn check_class_constants(
        &self,
        context: &str,
        values: &BTreeMap<String, u64>,
        errors: &mut Vec<anyhow::Error>,
    ) {
        for name in values.keys() {
            if self.class_parameters.contains(name) {
                continue;
            }
            errors.push(if self.parameters.contains_key(name) {
                anyhow::anyhow!(
                    "{context} sets shared sizing constant {name:?}, which support entries cannot override"
                )
            } else if self.binding_parameters.contains(name) {
                anyhow::anyhow!(
                    "{context} sets binding sizing constant {name:?} for the whole class; set it per binding"
                )
            } else {
                anyhow::anyhow!("{context} sets undeclared sizing constant {name:?}")
            });
        }
        for name in &self.class_parameters {
            if !values.contains_key(name) {
                errors.push(anyhow::anyhow!(
                    "{context} does not set class sizing constant {name:?}"
                ));
            }
        }
    }

    fn check_binding_constants(
        &self,
        context: &str,
        values: &BTreeMap<String, u64>,
        errors: &mut Vec<anyhow::Error>,
    ) {
        for name in values.keys() {
            if self.binding_parameters.contains(name) {
                continue;
            }
            errors.push(if self.parameters.contains_key(name) {
                anyhow::anyhow!(
                    "{context} sets shared sizing constant {name:?}, which support entries cannot override"
                )
            } else if self.class_parameters.contains(name) {
                anyhow::anyhow!(
                    "{context} sets class sizing constant {name:?}; set it once for the class"
                )
            } else {
                anyhow::anyhow!("{context} sets undeclared sizing constant {name:?}")
            });
        }
        for name in &self.binding_parameters {
            if !values.contains_key(name) {
                errors.push(anyhow::anyhow!(
                    "{context} does not set binding sizing constant {name:?}"
                ));
            }
        }
    }

    fn merged(
        &self,
        evidence: &SizingEvidence,
        class_values: &BTreeMap<String, u64>,
        binding_values: &BTreeMap<String, u64>,
    ) -> SizingSource {
        let mut parameters = self.parameters.clone();
        parameters.extend(class_values.clone());
        parameters.extend(binding_values.clone());
        SizingSource {
            evidence: evidence.clone(),
            parameters,
            binding_parameters: self.binding_parameters.iter().cloned().collect(),
            derived_parameters: self.derived_parameters.clone(),
            estimates: self.estimates.clone(),
        }
    }
}

/// The sizing one hardware support entry sets: the class's evidence mark and constants and, per
/// binding, the binding's mark and constants.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SupportSizingSource {
    #[serde(default)]
    evidence: Option<SizingEvidence>,
    #[serde(default)]
    parameters: BTreeMap<String, u64>,
    #[serde(default)]
    binding_sizing: Vec<BindingSizingSource>,
}

impl SupportSizingSource {
    /// Whether the entry sets any sizing: a mark, class constants or binding sizing.
    fn sets_sizing(&self) -> bool {
        self.evidence.is_some() || !self.parameters.is_empty() || !self.binding_sizing.is_empty()
    }

    /// Indexes the entry's binding sizing by binding, reporting unknown and repeated bindings.
    fn binding_sizing_by_id<'a>(
        &'a self,
        context: &str,
        binding_ids: &[&str],
        errors: &mut Vec<anyhow::Error>,
    ) -> BTreeMap<&'a str, &'a BindingSizingSource> {
        let mut by_id = BTreeMap::new();
        for binding in &self.binding_sizing {
            let binding_id = binding.binding_id.as_str();
            if !binding_ids.contains(&binding_id) {
                errors.push(anyhow::anyhow!(
                    "{context} sizes unknown binding {binding_id:?}"
                ));
            } else if by_id.insert(binding_id, binding).is_some() {
                errors.push(anyhow::anyhow!(
                    "{context} sizes binding {binding_id:?} more than once"
                ));
            }
        }
        by_id
    }
}

/// The evidence mark and binding constants one hardware support entry sets for one binding.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BindingSizingSource {
    binding_id: String,
    #[serde(default)]
    evidence: Option<SizingEvidence>,
    #[serde(default)]
    parameters: BTreeMap<String, u64>,
}

/// A sizing evidence mark: how well a class's or binding's sizing is established, when its
/// constants were last established, and the engine release the configuration ran when they were
/// set. Dotcore derives the sizing status from the level and the release; the reference points
/// sizing work at the measurements behind the mark.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SizingEvidence {
    pub(crate) level: SizingLevel,
    // A mark without one reads as empty, which loading rejects by naming the mark.
    #[serde(default)]
    pub(crate) date: String,
    // A mark without one reads as empty, which loading rejects by naming the mark.
    #[serde(default)]
    pub(crate) engine_release_id: String,
    #[expect(
        dead_code,
        reason = "only people doing sizing work read the reference, in the catalog source"
    )]
    #[serde(default)]
    reference: Option<String>,
}

impl SizingEvidence {
    #[cfg(test)]
    pub(crate) fn new(level: SizingLevel, engine_release_id: &str) -> Self {
        Self {
            level,
            date: "2026-11-01".to_owned(),
            engine_release_id: engine_release_id.to_owned(),
            reference: None,
        }
    }
}

/// How well a sizing is established, from the least to the most: rough (copied, derived or
/// unclear) or fitted (measured on its hardware class).
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SizingLevel {
    Rough,
    Fitted,
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::{
        CatalogSizingSource, ConfigurationSizingSource, SizingEvidence, SizingLevel,
        SupportSizingSource,
    };

    #[test]
    fn layers_merge_into_one_flat_sizing_per_class_and_binding() {
        let source = sizing_source(
            declaration(&["offset"], &["base"], &[("shared", 7)]),
            vec![
                (
                    "small",
                    support(&[("offset", 1)], &[("a", &[("base", 10)])]),
                ),
                (
                    "large",
                    support(&[("offset", 2)], &[("a", &[("base", 20)])]),
                ),
            ],
        );

        let (flattened, errors) = source.flatten(&["a"], |_| true);

        assert!(errors.is_empty(), "{errors:?}");
        let merged = flattened
            .iter()
            .map(|flat| {
                (
                    flat.hardware_class_id.as_str(),
                    flat.binding_id.as_str(),
                    flat.source.parameters.clone(),
                    flat.source.binding_parameters.clone(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            merged,
            vec![
                (
                    "small",
                    "a",
                    parameters(&[("base", 10), ("offset", 1), ("shared", 7)]),
                    BTreeSet::from(["base".to_owned()]),
                ),
                (
                    "large",
                    "a",
                    parameters(&[("base", 20), ("offset", 2), ("shared", 7)]),
                    BTreeSet::from(["base".to_owned()]),
                ),
            ]
        );
    }

    #[test]
    fn each_constant_has_exactly_one_home() {
        let cases: [(&str, ConfigurationSizingSource, SupportSizingSource, &str); 7] = [
            (
                "class entry overrides a shared constant",
                declaration(&[], &["base"], &[("shared", 7)]),
                support(&[("shared", 1)], &[("a", &[("base", 1)])]),
                "sets shared sizing constant \"shared\", which support entries cannot override",
            ),
            (
                "binding entry overrides a shared constant",
                declaration(&[], &["base"], &[("shared", 7)]),
                support(&[], &[("a", &[("base", 1), ("shared", 1)])]),
                "binding \"a\" sets shared sizing constant \"shared\", which support entries cannot override",
            ),
            (
                "binding constant set for the whole class",
                declaration(&[], &["base"], &[]),
                support(&[("base", 1)], &[("a", &[("base", 1)])]),
                "sets binding sizing constant \"base\" for the whole class; set it per binding",
            ),
            (
                "class constant set per binding",
                declaration(&["offset"], &[], &[]),
                support(&[("offset", 1)], &[("a", &[("offset", 1)])]),
                "binding \"a\" sets class sizing constant \"offset\"; set it once for the class",
            ),
            (
                "undeclared constant",
                declaration(&[], &["base"], &[]),
                support(&[], &[("a", &[("base", 1), ("extra", 1)])]),
                "binding \"a\" sets undeclared sizing constant \"extra\"",
            ),
            (
                "missing class constant",
                declaration(&["offset"], &[], &[]),
                support(&[], &[("a", &[])]),
                "does not set class sizing constant \"offset\"",
            ),
            (
                "missing binding constant",
                declaration(&[], &["base"], &[]),
                support(&[], &[("a", &[])]),
                "binding \"a\" does not set binding sizing constant \"base\"",
            ),
        ];
        for (label, declaration, support, expected) in cases {
            let source = sizing_source(declaration, vec![("nvidia", support)]);

            let (flattened, errors) = source.flatten(&["a"], |_| true);

            assert!(flattened.is_empty(), "{label}");
            assert_eq!(
                messages(&errors),
                vec![format!(
                    "model \"fixture-model\" configuration \"local\" hardware class \"nvidia\" {expected}"
                )],
                "{label}"
            );
        }
    }

    #[test]
    fn a_name_declared_in_two_layers_is_rejected() {
        let source = sizing_source(
            declaration(&["base"], &["base", "margin"], &[("margin", 1)]),
            vec![(
                "nvidia",
                support(&[("base", 1)], &[("a", &[("margin", 1)])]),
            )],
        );

        let (_, errors) = source.flatten(&["a"], |_| true);

        assert_eq!(
            messages(&errors)[..2],
            [
                "model \"fixture-model\" configuration \"local\" declares sizing constant \"base\" in more than one layer",
                "model \"fixture-model\" configuration \"local\" declares sizing constant \"margin\" in more than one layer",
            ]
        );
    }

    #[test]
    fn every_binding_needs_sizing_in_every_support_entry() {
        let source = sizing_source(
            declaration(&[], &[], &[]),
            vec![(
                "nvidia",
                support(&[], &[("a", &[]), ("a", &[]), ("unknown", &[])]),
            )],
        );

        let (flattened, errors) = source.flatten(&["a", "b"], |_| true);

        assert_eq!(
            messages(&errors),
            [
                "model \"fixture-model\" configuration \"local\" hardware class \"nvidia\" sizes binding \"a\" more than once",
                "model \"fixture-model\" configuration \"local\" hardware class \"nvidia\" sizes unknown binding \"unknown\"",
                "model \"fixture-model\" configuration \"local\" hardware class \"nvidia\" has no sizing for binding \"b\"",
            ]
        );
        assert!(flattened.is_empty());
    }

    #[test]
    fn unknown_classes_are_skipped_and_unsized_configurations_take_no_constants() {
        let unknown = sizing_source(
            declaration(&[], &["base"], &[]),
            vec![("missing", support(&[], &[]))],
        );
        let (flattened, errors) = unknown.flatten(&["a"], |id| id != "missing");
        assert!(flattened.is_empty());
        assert!(errors.is_empty(), "{errors:?}");

        let unsized_configuration = CatalogSizingSource {
            declaration: None,
            ..sizing_source(
                declaration(&[], &[], &[]),
                vec![("nvidia", support(&[], &[("a", &[])]))],
            )
        };
        let (_, errors) = unsized_configuration.flatten(&["a"], |_| true);
        assert_eq!(
            messages(&errors),
            [
                "model \"fixture-model\" configuration \"local\" hardware class \"nvidia\" sets sizing, but the configuration declares no sizing"
            ]
        );
    }

    #[test]
    fn a_class_or_binding_is_sized_only_where_an_evidence_mark_covers_it_and_a_binding_mark_wins() {
        let source = sizing_source(
            declaration(&["offset"], &["base"], &[]),
            vec![
                (
                    "class-marked",
                    support(
                        &[("offset", 1)],
                        &[("a", &[("base", 10)]), ("b", &[("base", 20)])],
                    ),
                ),
                (
                    "binding-marked",
                    marked_bindings(&[("offset", 2)], &[("a", &[("base", 30)])], &["a"]),
                ),
                ("not-sized", marked_bindings(&[], &[], &[])),
                ("both-marked", {
                    let mut support = support(
                        &[("offset", 3)],
                        &[("a", &[("base", 40)]), ("b", &[("base", 50)])],
                    );
                    support.binding_sizing[0].evidence =
                        Some(SizingEvidence::new(SizingLevel::Rough, "binding-release"));
                    support
                }),
            ],
        );

        let (flattened, errors) = source.flatten(&["a", "b"], |_| true);

        assert!(errors.is_empty(), "{errors:?}");
        let marks = flattened
            .iter()
            .map(|flat| {
                (
                    flat.hardware_class_id.as_str(),
                    flat.binding_id.as_str(),
                    flat.source.evidence.level,
                    flat.source.evidence.engine_release_id.as_str(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            marks,
            [
                ("class-marked", "a", SizingLevel::Fitted, "release"),
                ("class-marked", "b", SizingLevel::Fitted, "release"),
                ("binding-marked", "a", SizingLevel::Rough, "release"),
                ("both-marked", "a", SizingLevel::Rough, "binding-release"),
                ("both-marked", "b", SizingLevel::Fitted, "release"),
            ]
        );
    }

    #[test]
    fn sizing_no_mark_covers_is_rejected() {
        let cases: [(&str, SupportSizingSource, &str); 4] = [
            (
                "class constants without a mark",
                marked_bindings(&[("offset", 1)], &[], &[]),
                "hardware class \"nvidia\" sets sizing constants that no evidence mark covers",
            ),
            (
                "binding constants without a mark",
                marked_bindings(&[], &[("a", &[("base", 1)])], &[]),
                "hardware class \"nvidia\" sets sizing constants that no evidence mark covers",
            ),
            (
                "an unmarked binding beside a marked one",
                marked_bindings(
                    &[("offset", 1)],
                    &[("a", &[("base", 1)]), ("b", &[("base", 2)])],
                    &["a"],
                ),
                "hardware class \"nvidia\" binding \"b\" sets sizing constants that no evidence mark covers",
            ),
            (
                "only an unknown binding, reported once as unknown",
                marked_bindings(&[], &[("unknown", &[("base", 1)])], &[]),
                "hardware class \"nvidia\" sizes unknown binding \"unknown\"",
            ),
        ];
        for (label, support, expected) in cases {
            let source = sizing_source(
                declaration(&["offset"], &["base"], &[]),
                vec![("nvidia", support)],
            );

            let (_, errors) = source.flatten(&["a", "b"], |_| true);

            assert_eq!(
                messages(&errors),
                vec![format!(
                    "model \"fixture-model\" configuration \"local\" {expected}"
                )],
                "{label}"
            );
        }
    }

    #[test]
    fn a_marked_binding_needs_its_class_constants() {
        let source = sizing_source(
            declaration(&["offset"], &["base"], &[]),
            vec![(
                "nvidia",
                marked_bindings(&[], &[("a", &[("base", 1)])], &["a"]),
            )],
        );

        let (flattened, errors) = source.flatten(&["a"], |_| true);

        assert!(flattened.is_empty());
        assert_eq!(
            messages(&errors),
            [
                "model \"fixture-model\" configuration \"local\" hardware class \"nvidia\" does not set class sizing constant \"offset\""
            ]
        );
    }

    fn sizing_source(
        declaration: ConfigurationSizingSource,
        support: Vec<(&str, SupportSizingSource)>,
    ) -> CatalogSizingSource {
        CatalogSizingSource {
            model_id: "fixture-model".to_owned(),
            configuration_id: "local".to_owned(),
            declaration: Some(declaration),
            support: support
                .into_iter()
                .map(|(class, support)| (class.to_owned(), support))
                .collect(),
        }
    }

    fn declaration(
        class_parameters: &[&str],
        binding_parameters: &[&str],
        shared: &[(&str, u64)],
    ) -> ConfigurationSizingSource {
        serde_json::from_value(serde_json::json!({
            "classParameters": class_parameters,
            "bindingParameters": binding_parameters,
            "parameters": parameters(shared),
            "estimates": {
                "acceleratorMemory": { "unit": "bytes", "equation": "${total-context}" }
            },
        }))
        .expect("sizing declaration")
    }

    /// A support entry whose class mark covers every binding.
    fn support(
        class_values: &[(&str, u64)],
        bindings: &[(&str, &[(&str, u64)])],
    ) -> SupportSizingSource {
        serde_json::from_value(serde_json::json!({
            "evidence": { "level": "FITTED", "engineReleaseId": "release" },
            "parameters": parameters(class_values),
            "bindingSizing": bindings
                .iter()
                .map(|(binding_id, values)| serde_json::json!({
                    "bindingId": binding_id,
                    "parameters": parameters(values),
                }))
                .collect::<Vec<_>>(),
        }))
        .expect("support sizing")
    }

    /// A support entry with no class mark, whose bindings in `marked` carry their own mark.
    fn marked_bindings(
        class_values: &[(&str, u64)],
        bindings: &[(&str, &[(&str, u64)])],
        marked: &[&str],
    ) -> SupportSizingSource {
        serde_json::from_value(serde_json::json!({
            "parameters": parameters(class_values),
            "bindingSizing": bindings
                .iter()
                .map(|(binding_id, values)| {
                    let mut binding = serde_json::json!({
                        "bindingId": binding_id,
                        "parameters": parameters(values),
                    });
                    if marked.contains(binding_id) {
                        binding["evidence"] =
                            serde_json::json!({ "level": "ROUGH", "engineReleaseId": "release" });
                    }
                    binding
                })
                .collect::<Vec<_>>(),
        }))
        .expect("support sizing")
    }

    fn parameters(values: &[(&str, u64)]) -> BTreeMap<String, u64> {
        values
            .iter()
            .map(|(name, value)| ((*name).to_owned(), *value))
            .collect()
    }

    fn messages(errors: &[anyhow::Error]) -> Vec<String> {
        errors.iter().map(ToString::to_string).collect()
    }
}
