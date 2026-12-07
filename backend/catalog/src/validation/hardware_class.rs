//! Validates the shared hardware class declarations: each one's identity, display name and
//! selector, and the single hierarchy the master catalog's classes form.
//!
//! A hardware class names the accelerator vendors it covers and may narrow them to one platform,
//! one memory architecture, or exact device models.
//! Driver minimums belong to engine artifacts, so a class selector never sets one, and every
//! problem is reported rather than only the first.

use std::collections::{BTreeMap, BTreeSet};

use dotcore_domain::{Accelerator, ExecutionPlatform, valid_id};
use dotcore_proto::dotcore::catalog::v1::HardwareClass;

use super::{CatalogDiagnostic, common::valid_selector_memory_architecture};
use crate::selector::{SelectorRelation, selector_relation};

pub fn validate_hardware_class(hardware_class: &HardwareClass) -> Vec<anyhow::Error> {
    let mut errors = Vec::new();
    let id = &hardware_class.hardware_class_id;
    if !valid_id(id) || hardware_class.display_name.is_empty() {
        errors.push(anyhow::anyhow!(
            "hardware class {id:?} requires a valid identity and display name"
        ));
    }
    let Some(selector) = hardware_class.selector.as_ref() else {
        errors.push(anyhow::anyhow!("hardware class {id:?} requires a selector"));
        return errors;
    };
    if let Some(platform) = selector.platform.as_ref()
        && ExecutionPlatform::try_from(platform).is_err()
    {
        errors.push(anyhow::anyhow!(
            "hardware class {id:?} selector names an unsupported platform"
        ));
    }
    let mut vendors = BTreeSet::new();
    if selector.accelerators.is_empty()
        || selector.accelerators.iter().any(|name| {
            Accelerator::from_catalog_name(name).is_none() || !vendors.insert(name.as_str())
        })
    {
        errors.push(anyhow::anyhow!(
            "hardware class {id:?} selector requires distinct accelerators, each nvidia or apple"
        ));
    }
    if !valid_selector_memory_architecture(selector) {
        errors.push(anyhow::anyhow!(
            "hardware class {id:?} selector memory architecture must be unified, dedicated or unspecified"
        ));
    }
    let mut models = BTreeSet::new();
    if selector
        .device_models
        .iter()
        .any(|model| model.trim().is_empty() || !models.insert(model.as_str()))
    {
        errors.push(anyhow::anyhow!(
            "hardware class {id:?} selector requires distinct, non-empty device models"
        ));
    }
    if selector.minimum_nvidia_driver_major_version != 0 {
        errors.push(anyhow::anyhow!(
            "hardware class {id:?} selector takes no minimum NVIDIA driver major version"
        ));
    }
    errors
}

/// Reports every pair of master catalog classes that neither nest nor stay apart, since the
/// classes would then have no single hierarchy.
pub(super) fn report_classes_outside_the_hierarchy(
    hardware_classes: &[(String, HardwareClass)],
    master_ids: &BTreeSet<String>,
    diagnostics: &mut Vec<CatalogDiagnostic>,
) {
    let mut earlier: Vec<&HardwareClass> = Vec::new();
    for (location, class) in hardware_classes {
        let id = &class.hardware_class_id;
        if !master_ids.contains(id) {
            continue;
        }
        for known in &earlier {
            let known_id = &known.hardware_class_id;
            // A repeated identity is reported as a duplicate declaration.
            if known_id != id
                && matches!(
                    relation(known, class),
                    Some(SelectorRelation::Equal | SelectorRelation::Overlapping)
                )
            {
                diagnostics.push(CatalogDiagnostic::new(
                    location,
                    anyhow::anyhow!(
                        "master catalog hardware classes {known_id:?} and {id:?} must nest one in the other or match no target in common"
                    ),
                ));
            }
        }
        earlier.push(class);
    }
}

/// The narrowest master catalog class wider than each class, keyed by class id; a class no master
/// class is wider than has none.
pub(super) fn parent_classes(
    hardware_classes: &BTreeMap<String, HardwareClass>,
    master_ids: &BTreeSet<String>,
) -> BTreeMap<String, String> {
    let masters = master_ids
        .iter()
        .filter_map(|id| hardware_classes.get(id))
        .collect::<Vec<_>>();
    hardware_classes
        .iter()
        .filter_map(|(id, class)| {
            // The master classes wider than one class nest in each other, so one is narrowest.
            let parent = masters
                .iter()
                .filter(|master| relation(class, master) == Some(SelectorRelation::Narrower))
                .reduce(|narrowest, master| {
                    if relation(master, narrowest) == Some(SelectorRelation::Narrower) {
                        master
                    } else {
                        narrowest
                    }
                })?;
            Some((id.clone(), parent.hardware_class_id.clone()))
        })
        .collect()
}

fn relation(first: &HardwareClass, second: &HardwareClass) -> Option<SelectorRelation> {
    Some(selector_relation(
        first.selector.as_ref()?,
        second.selector.as_ref()?,
    ))
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::{
        catalog::v1::{HardwareClass, OciPlatform, Selector},
        observation::v1::AcceleratorMemoryArchitecture,
    };

    use super::validate_hardware_class;
    use crate::CatalogBuilder;

    #[test]
    fn a_vendor_class_with_an_optional_platform_is_valid() {
        let mut darwin = hardware_class("apple", &["apple"]);
        darwin.selector.as_mut().expect("selector").platform = Some(OciPlatform {
            operating_system: "darwin".to_owned(),
            architecture: "arm64".to_owned(),
            variant: None,
        });

        assert!(errors(&hardware_class("nvidia", &["nvidia"])).is_empty());
        assert!(errors(&darwin).is_empty());
    }

    #[test]
    fn invalid_identity_selector_vendors_and_driver_minimum_are_each_reported() {
        let mut invalid = hardware_class("Not Valid", &["nvidia", "nvidia", "amd"]);
        invalid.display_name.clear();
        invalid
            .selector
            .as_mut()
            .expect("selector")
            .minimum_nvidia_driver_major_version = 580;
        let mut no_selector = hardware_class("bare", &[]);
        no_selector.selector = None;

        assert_eq!(
            errors(&invalid),
            [
                "hardware class \"Not Valid\" requires a valid identity and display name",
                "hardware class \"Not Valid\" selector requires distinct accelerators, each nvidia or apple",
                "hardware class \"Not Valid\" selector takes no minimum NVIDIA driver major version",
            ]
        );
        assert_eq!(
            errors(&hardware_class("any", &[])),
            [
                "hardware class \"any\" selector requires distinct accelerators, each nvidia or apple"
            ]
        );
        assert_eq!(
            errors(&no_selector),
            ["hardware class \"bare\" requires a selector"]
        );
    }

    #[test]
    fn an_unknown_memory_architecture_is_reported() {
        let mut unified = hardware_class("unified", &["nvidia"]);
        unified
            .selector
            .as_mut()
            .expect("selector")
            .set_memory_architecture(AcceleratorMemoryArchitecture::Unified);
        let mut unknown = hardware_class("unknown", &["nvidia"]);
        unknown
            .selector
            .as_mut()
            .expect("selector")
            .memory_architecture = 99;

        assert!(errors(&unified).is_empty());
        assert_eq!(
            errors(&unknown),
            [
                "hardware class \"unknown\" selector memory architecture must be unified, dedicated or unspecified"
            ]
        );
    }

    #[test]
    fn device_models_must_be_distinct_and_non_empty() {
        let with_models = |models: &[&str]| {
            let mut class = hardware_class("gpu-a", &["nvidia"]);
            class.selector.as_mut().expect("selector").device_models =
                models.iter().map(|&model| model.to_owned()).collect();
            class
        };

        assert!(errors(&with_models(&["GPU A", "GPU B"])).is_empty());
        for models in [&["GPU A", "GPU A"][..], &["GPU A", " "]] {
            assert_eq!(
                errors(&with_models(models)),
                ["hardware class \"gpu-a\" selector requires distinct, non-empty device models"],
                "{models:?}"
            );
        }
    }

    #[test]
    fn master_classes_must_nest_or_stay_apart() {
        let errors = |classes: Vec<HardwareClass>| {
            classes
                .into_iter()
                .fold(CatalogBuilder::new(), |builder, class| {
                    builder.hardware_class(format!("{}.yaml", class.hardware_class_id), class)
                })
                .build()
                .map(|_| ())
                .map_err(|error| error.to_string())
        };
        let outside = |location: &str, first: &str, second: &str| {
            Err(format!(
                "Catalog diagnostics: {location}.yaml: master catalog hardware classes {first:?} and {second:?} must nest one in the other or match no target in common"
            ))
        };
        let nvidia = || hardware_class("nvidia", &["nvidia"]);
        let mut dedicated = hardware_class("dedicated", &["nvidia"]);
        dedicated
            .selector
            .as_mut()
            .expect("selector")
            .set_memory_architecture(AcceleratorMemoryArchitecture::Dedicated);
        let mut gpu_a = hardware_class("gpu-a", &["nvidia"]);
        gpu_a.selector.as_mut().expect("selector").device_models = vec!["GPU A".to_owned()];

        assert_eq!(
            errors(vec![
                nvidia(),
                dedicated.clone(),
                hardware_class("apple", &["apple"])
            ]),
            Ok(())
        );
        assert_eq!(
            errors(vec![nvidia(), hardware_class("nvidia-copy", &["nvidia"])]),
            outside("nvidia-copy", "nvidia", "nvidia-copy")
        );
        assert_eq!(
            errors(vec![dedicated, gpu_a]),
            outside("gpu-a", "dedicated", "gpu-a")
        );
    }

    fn hardware_class(id: &str, accelerators: &[&str]) -> HardwareClass {
        HardwareClass {
            hardware_class_id: id.to_owned(),
            display_name: id.to_uppercase(),
            description: String::new(),
            selector: Some(Selector {
                platform: None,
                accelerators: accelerators
                    .iter()
                    .map(|&vendor| vendor.to_owned())
                    .collect(),
                minimum_nvidia_driver_major_version: 0,
                ..Default::default()
            }),
        }
    }

    fn errors(hardware_class: &HardwareClass) -> Vec<String> {
        validate_hardware_class(hardware_class)
            .iter()
            .map(ToString::to_string)
            .collect()
    }
}
