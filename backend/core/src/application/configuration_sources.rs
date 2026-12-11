//! Values catalog applications resolve by name at deployment creation, shared by the owner that
//! resolves them and the realizer that launches with them.

use std::num::NonZeroU16;

use dotcore_domain::SiteNodeHost;
use dotcore_proto::dotcore::site::v1::Site;

/// Non-secret values that catalog applications resolve by name for the SiteNode hosting a
/// deployment, resolved once when the site manager creates it.
///
/// The inference base URL names the site manager's inference listener by the host the hosting
/// node reaches the manager at: its recorded manager host, else the declared one, for example
/// `http://manager.example.ts.net:6421/v1`. The published endpoint URL names the deployment's
/// own primary endpoint by the host the site manager reaches the hosting node at and the
/// deployment's published host port, for example `http://worker.example.ts.net:31234`.
#[derive(Clone, Debug, Default)]
pub struct ApplicationConfigurationSources {
    manager_host: Option<SiteNodeHost>,
    inference_port: u16,
}

impl ApplicationConfigurationSources {
    /// Builds the sources for the site manager's inference listener on `inference_port` at the
    /// manager's declared host.
    pub fn new(manager_host: SiteNodeHost, inference_port: u16) -> Self {
        Self {
            manager_host: Some(manager_host),
            inference_port,
        }
    }

    /// Reports whether the value of source `name` is a URL naming a site host that the
    /// deployment's containers dial, which the hosting node resolves for them rather than leaving
    /// to their DNS. The published endpoint URL is only advertised, never dialed from inside.
    pub(crate) fn carries_site_host(name: &str) -> bool {
        name == INFERENCE_BASE_URL_SOURCE
    }

    /// Returns the value of `name` for a deployment placed on `site_node_id` in `site` and
    /// published on `published_port`, or `None` when the name is unknown or the SiteNode
    /// is not declared.
    pub(crate) fn resolve(
        &self,
        name: &str,
        site: &Site,
        site_node_id: &str,
        published_port: NonZeroU16,
    ) -> Option<String> {
        let node = site
            .nodes
            .iter()
            .find(|node| node.node_id == site_node_id)?;
        match name {
            INFERENCE_BASE_URL_SOURCE => {
                let declared = self.manager_host.as_ref()?;
                let host = match node.manager_host.as_str() {
                    "" => declared.clone(),
                    manager_host => SiteNodeHost::parse(manager_host).ok()?,
                };
                Some(format!("http://{host}:{}/v1", self.inference_port))
            }
            PUBLISHED_ENDPOINT_URL_SOURCE => {
                let host = SiteNodeHost::parse(&node.host).ok()?;
                Some(format!("http://{host}:{published_port}"))
            }
            _ => None,
        }
    }
}

/// Name catalog applications resolve for the OpenAI-compatible base URL of the site inference
/// listener.
const INFERENCE_BASE_URL_SOURCE: &str = "configured-inference-openai-base-url";

/// Name catalog applications resolve for the URL their own primary endpoint is published at.
const PUBLISHED_ENDPOINT_URL_SOURCE: &str = "published-endpoint-url";
