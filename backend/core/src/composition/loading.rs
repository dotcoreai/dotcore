//! The one place every caller gets the site rules, the catalog validator and its catalog and site.
//!
//! The server and the offline site tools load the immutable catalog and the desired site through
//! these functions, so no path can check a site under weaker rules than another. Each caller
//! still chooses the catalog image policy it loads under; the public loaders are quiet, and the
//! server's own loads add its log events.

use std::path::Path;

use dotcore_catalog::{Catalog, CatalogError, EngineDeclarationValidator, OciArtifactPolicy};
use dotcore_domain::SitePaths;
use dotcore_site::{
    SITE_FILE,
    initial::validation::SiteInputBundleValidator,
    repository::{SiteRepository, SiteRepositoryError},
    validation::SiteDeclarationRules,
};
use tracing::{error, info};

use super::CompositionError;

/// Returns the owners' rules every declaration in the desired site must satisfy.
pub fn site_rules() -> SiteDeclarationRules {
    SiteDeclarationRules {
        validate_local_model_declaration: crate::model::validate_node_resolved_declaration,
        validate_application_credentials: |app, private| {
            crate::application::repository::validate_secret_attachments(
                app,
                &private.parameters,
                &private.attachments,
            )
            .is_ok()
        },
    }
}

/// Returns the engine rules every catalog declaration must satisfy.
pub fn catalog_validator() -> &'static dyn EngineDeclarationValidator {
    crate::model::engine::declaration_validator()
}

/// Returns the validator for a site's input files, checking its site-local catalog under `policy`.
pub fn site_input_validator(policy: OciArtifactPolicy) -> SiteInputBundleValidator {
    SiteInputBundleValidator::new(catalog_validator(), site_rules())
        .with_oci_artifact_policy(policy)
}

/// Loads the master catalog, layered with a site or development catalog when one is given, under
/// the caller's image policy.
pub fn load_catalog(
    master_root: &Path,
    layer_root: Option<&Path>,
    policy: OciArtifactPolicy,
) -> Result<Catalog, CatalogError> {
    match layer_root {
        Some(layer_root) => {
            Catalog::load_sources_with_policy(master_root, layer_root, policy, catalog_validator())
        }
        None => Catalog::load_with_policy(master_root, policy, catalog_validator()),
    }
}

/// Loads the desired site stored under `site_root`, checked against the site rules.
pub fn load_site(site_root: &Path) -> Result<SiteRepository, SiteRepositoryError> {
    SiteRepository::load(&site_root.join(SITE_FILE), site_rules())
}

/// Loads the catalog one backend composition serves: the master catalog layered with the site's
/// own and stamped with the revision of the master catalog build when known, logging the outcome.
pub(super) fn load_backend_catalog(
    configuration: &SitePaths,
    revision: Option<String>,
) -> Result<Catalog, CompositionError> {
    #[cfg(test)]
    {
        let mut counts = super::CATALOG_LOAD_COUNTS
            .lock()
            .expect("Catalog load count lock");
        *counts.entry(configuration.root.clone()).or_default() += 1;
    }
    let master_catalog_root = configuration
        .master_catalog_root
        .as_deref()
        .ok_or_else(|| {
            CompositionError::composition(format!("{} is not set", dotcore_domain::CATALOG_DIR))
        })?;
    let result = load_catalog(
        master_catalog_root,
        Some(&configuration.root.join("catalog")),
        OciArtifactPolicy::Development,
    )
    .map(|catalog| catalog.with_revision(revision));
    match &result {
        Ok(catalog) => info!(
            event_kind = "catalog_loaded",
            model_count = catalog.list_model_releases().len(),
            application_count = catalog.list_application_releases().len(),
            "Catalog loaded"
        ),
        Err(error) => error!(
            event_kind = "catalog_load_failed",
            error_kind = "catalog",
            error = %error,
            "Catalog loading failed"
        ),
    }
    Ok(result?)
}

/// Loads the desired site one backend composition serves, logging the outcome.
pub(super) fn load_backend_site(
    configuration: &SitePaths,
) -> Result<SiteRepository, CompositionError> {
    #[cfg(test)]
    {
        let mut counts = super::SITE_LOAD_COUNTS
            .lock()
            .expect("Site load count lock");
        *counts.entry(configuration.root.clone()).or_default() += 1;
    }
    let result = load_site(&configuration.root);
    match &result {
        Ok(site) => {
            let snapshot = site.snapshot();
            info!(
                event_kind = "site_configuration_loaded",
                site_root = %configuration.root.display(),
                site_id = snapshot.as_ref().map(|site| site.site_id.as_str()).unwrap_or("unknown"),
                "Site configuration loaded"
            );
        }
        Err(error) => error!(
            event_kind = "site_configuration_load_failed",
            error_kind = "site",
            error = %error,
            "Site configuration loading failed"
        ),
    }
    Ok(result?)
}
