//! A real site manager started with `dotc server start` on a disposable one-node site whose
//! application and model execution targets use the simulated runtime, so `dotc` contract tests can
//! manage real deployments without Docker or a GPU.
//!
//! The site carries two synthetic catalog applications, one with settings, and the simulated-site
//! fixture model, run on
//! the fixture's declared machine. A test creates deployments through the management API or `dotc`,
//! runs `dotc` against the printed management address, and reads the manager's view back to check
//! every transition. The server is stopped and the site removed when dropped.

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};

use dotcore_proto::dotcore::{
    application::v1::{
        ApplicationDeployment, CreateApplicationDeploymentRequest,
        ListApplicationDeploymentsRequest,
        application_deployment_service_client::ApplicationDeploymentServiceClient,
    },
    deployment::v1::ExactPlacement,
    model::v1::{
        ListModelDeploymentsRequest, ModelDeployment,
        model_deployment_service_client::ModelDeploymentServiceClient,
    },
};

use dotcore::testing::Timing;

use super::manager_server::{ManagerServer, dotc_with_certificates};

/// Display name of the site's only node, as `dotc` shows it.
pub const NODE_NAME: &str = "CLI test node";

/// Execution target that created application deployments are placed on.
pub const APPLICATION_TARGET_ID: &str = "cli-app-target";

/// Display name of the synthetic catalog application.
pub const APPLICATION_NAME: &str = "Round trip fixture";

/// Catalog ID of the synthetic application with settings: a login switch enabling an email and a
/// secret password, and a title.
pub const SETTINGS_APPLICATION_ID: &str = "settings-fixture";

/// Execution target that model deployments are placed on.
pub const MODEL_TARGET_ID: &str = "cli-model-target";

/// How long an expected deployment state may take to appear before the test fails.
const STATE_DEADLINE: Duration = Duration::from_secs(30);

/// Delay between two reads while waiting for a deployment state.
const POLL_INTERVAL: Duration = Duration::from_millis(25);

const SITE_ID: &str = "cli-app-site";
const NODE_ID: &str = "cli-app-node";
const APPLICATION_ID: &str = "round-trip-fixture";

/// The simulated-site fixture: its declared machine and its catalog model, engine line, engine and
/// hardware class.
const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/simulated-site");
const FIXTURE_NODE_ID: &str = "fixture-node";
const FIXTURE_CATALOG_FILES: [&str; 4] = [
    "models/fixture-model.yaml",
    "engine-lines/fixture-engine.yaml",
    "engines/fixture.yaml",
    "hardware-classes/fixture-nvidia.yaml",
];
const FIXTURE_GPU_ID: &str = "GPU-00000000-0000-0000-0000-000000005090";

/// A running site manager on the test timing policy, stopped and removed when dropped.
pub struct SimulatedManager {
    root: PathBuf,
    server: Option<ManagerServer>,
    runtime: tokio::runtime::Runtime,
}

impl SimulatedManager {
    /// Initializes a fresh site and starts its manager on free loopback ports.
    pub fn start() -> Self {
        Self::start_with_authentication(true)
    }

    /// Starts a fresh fixture site with the given authentication requirement.
    pub fn start_with_authentication(required: bool) -> Self {
        let root = initialize_site(required);
        let server = ManagerServer::start(
            &root,
            SocketAddr::from(([127, 0, 0, 1], 0)),
            &Timing::test(),
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("management client runtime");

        Self {
            root,
            server: Some(server),
            runtime,
        }
    }

    /// The management address to pass as `--manager` or `DOTCORE_MANAGEMENT_ADDR`.
    pub fn address(&self) -> SocketAddr {
        self.server().address()
    }

    /// The site folder passed to the CLI running as the owner.
    pub fn site_dir(&self) -> PathBuf {
        self.root.join("site")
    }

    /// `dotc <group> <arguments>` against this manager, run as the site's owner on its machine,
    /// so it carries the site's local credential.
    pub fn dotc(&self, group: &str, arguments: &[&str]) -> std::process::Command {
        let mut command = super::command::dotc_at(group, &self.address().to_string(), arguments);
        command.env("DOTCORE_SITE_DIR", self.site_dir());
        command
    }

    /// Wraps `message` as a request carrying the site's local credential.
    fn authorized<T>(&self, message: T) -> tonic::Request<T> {
        let credential = dotcore::LocalCredential::read(&self.root.join("site"))
            .expect("readable local credential")
            .expect("the running site's local credential");
        let mut request = tonic::Request::new(message);
        request.metadata_mut().insert(
            "authorization",
            format!("Bearer {}", credential.credential().expose())
                .parse()
                .expect("header value"),
        );
        request
    }

    /// Creates a deployment of the synthetic application named `name` and returns the manager's
    /// accepted deployment.
    pub fn create_application(&self, name: &str) -> ApplicationDeployment {
        self.runtime.block_on(async {
            self.client()
                .await
                .create_application_deployment(self.authorized(
                    CreateApplicationDeploymentRequest {
                        application_id: APPLICATION_ID.to_owned(),
                        placement: Some(ExactPlacement {
                            site_node_id: NODE_ID.to_owned(),
                            execution_target_id: APPLICATION_TARGET_ID.to_owned(),
                        }),
                        inference_route_id: None,
                        expected_inference_route_generation: 0,
                        application_deployment_name: Some(name.to_owned()),
                        parameter_values: Vec::new(),
                        storage_choices: Vec::new(),
                    },
                ))
                .await
                .unwrap_or_else(|status| {
                    panic!("{}", self.failure(&format!("create rejected: {status:?}")))
                })
                .into_inner()
                .deployment
                .expect("created application deployment")
        })
    }

    /// Returns the manager's current view of deployment `id`, or `None` once it is gone.
    pub fn application(&self, id: &str) -> Option<ApplicationDeployment> {
        self.runtime.block_on(async {
            self.client()
                .await
                .list_application_deployments(self.authorized(ListApplicationDeploymentsRequest {}))
                .await
                .unwrap_or_else(|status| {
                    panic!("{}", self.failure(&format!("list rejected: {status:?}")))
                })
                .into_inner()
                .deployments
                .into_iter()
                .find(|deployment| deployment.application_deployment_id == id)
        })
    }

    /// Reads application deployment `id` until `expected` holds for the manager's view, and
    /// returns that view.
    pub fn wait_for(
        &self,
        id: &str,
        description: &str,
        expected: impl Fn(Option<&ApplicationDeployment>) -> bool,
    ) -> Option<ApplicationDeployment> {
        self.wait_until(id, description, || self.application(id), expected)
    }

    /// Returns the manager's current view of model deployment `id`, or `None` once it is gone.
    pub fn model(&self, id: &str) -> Option<ModelDeployment> {
        self.runtime.block_on(async {
            ModelDeploymentServiceClient::connect(format!("http://{}", self.address()))
                .await
                .expect("manager model API connection")
                .list_model_deployments(self.authorized(ListModelDeploymentsRequest {}))
                .await
                .unwrap_or_else(|status| {
                    panic!("{}", self.failure(&format!("list rejected: {status:?}")))
                })
                .into_inner()
                .deployments
                .into_iter()
                .find(|deployment| deployment.model_deployment_id == id)
        })
    }

    /// Reads model deployment `id` until `expected` holds for the manager's view, and returns
    /// that view.
    pub fn wait_for_model(
        &self,
        id: &str,
        description: &str,
        expected: impl Fn(Option<&ModelDeployment>) -> bool,
    ) -> Option<ModelDeployment> {
        self.wait_until(id, description, || self.model(id), expected)
    }

    /// Reads a deployment with `read` until `expected` holds, failing after the state deadline
    /// with the last view and the server's diagnostics.
    fn wait_until<T: std::fmt::Debug>(
        &self,
        id: &str,
        description: &str,
        read: impl Fn() -> Option<T>,
        expected: impl Fn(Option<&T>) -> bool,
    ) -> Option<T> {
        let deadline = Instant::now() + STATE_DEADLINE;
        loop {
            let deployment = read();
            if expected(deployment.as_ref()) {
                return deployment;
            }
            if Instant::now() >= deadline {
                panic!(
                    "{}",
                    self.failure(&format!(
                        "deployment {id} did not reach {description} within {STATE_DEADLINE:?}; last: {deployment:?}"
                    ))
                );
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    async fn client(&self) -> ApplicationDeploymentServiceClient<tonic::transport::Channel> {
        ApplicationDeploymentServiceClient::connect(format!("http://{}", self.address()))
            .await
            .expect("manager application API connection")
    }

    /// `message` followed by the server's diagnostics, for a failing assertion.
    fn failure(&self, message: &str) -> String {
        self.server().failure(message)
    }

    fn server(&self) -> &ManagerServer {
        self.server.as_ref().expect("running manager")
    }
}

impl Drop for SimulatedManager {
    fn drop(&mut self) {
        // The server stops before its site folder is removed.
        drop(self.server.take());
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Creates the site with `dotc site init`, then replaces its declarations with one node on the
/// fixture's declared machine, one simulated application target and one simulated model target,
/// and the synthetic catalog application and fixture model.
fn initialize_site(authentication_required: bool) -> PathBuf {
    let root = super::canonical_temp_dir().join(format!(
        "dotc-simulated-manager-{}-{}",
        std::process::id(),
        SITE_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let site = root.join("site");
    let initialized = dotc_with_certificates()
        .args(["site", "init", "--no-auth", "--site-dir"])
        .arg(&site)
        .args([
            "--inference",
            "simulated",
            "--applications",
            "simulated",
            "--site-id",
            SITE_ID,
            "--node-id",
            NODE_ID,
            "--host",
            "127.0.0.2",
            "--non-interactive",
        ])
        .output()
        .expect("run dotc site init");
    assert_eq!(
        initialized.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&initialized.stderr)
    );
    if authentication_required {
        dotcore::StoppedSiteAccess::open(&site)
            .expect("open the fixture's access store")
            .set_administrator(
                "fixture-admin",
                &dotcore_domain::deployment::secret::SecretValue::new("fixture password long"),
            )
            .expect("fixture administrator");
    }
    // `site init` leaves its advisory lock file behind; drop it so the server starts unlocked.
    let _ = std::fs::remove_file(format!("{}.lock", site.display()));

    std::fs::write(
        site.join("site.yaml"),
        format!(
            "siteId: {SITE_ID}\nnodes:\n- nodeId: {NODE_ID}\n  host: 127.0.0.2\n  displayName: {NODE_NAME}\n  siteManager: {{}}\nexecutionTargets:\n- executionTargetId: {APPLICATION_TARGET_ID}\n  siteNodeId: {NODE_ID}\n  displayName: {APPLICATION_TARGET_ID}\n  platform: {{ operatingSystem: linux, architecture: amd64 }}\n  applicationRuntime: {{ simulatedRuntime: {{}} }}\n- executionTargetId: {MODEL_TARGET_ID}\n  siteNodeId: {NODE_ID}\n  displayName: {MODEL_TARGET_ID}\n  platform: {{ operatingSystem: linux, architecture: amd64 }}\n  acceleratorDeviceIds: [{FIXTURE_GPU_ID}]\n  modelRuntime: {{ simulatedRuntime: {{ defaultScenario: {{ readyDelayMillis: '0', stopDelayMillis: '0' }} }} }}\nmodelDeployments: []\ndeploymentIdentityAllocator:\n  suffixKey: 6c1a9f0e2b7d4c13\n  nextSequence: '1'\ninferenceRoutes: []\napplicationDeployments: []\n"
        ),
    )
    .expect("desired site");
    let fixture = Path::new(FIXTURE);
    let node = std::fs::read_to_string(fixture.join("node.yaml")).expect("fixture node");
    std::fs::write(
        site.join("node.yaml"),
        node.replace(FIXTURE_NODE_ID, NODE_ID),
    )
    .expect("node file");
    for file in FIXTURE_CATALOG_FILES {
        let destination = root.join("master-catalog").join(file);
        std::fs::create_dir_all(destination.parent().expect("catalog folder"))
            .expect("Catalog directory");
        std::fs::copy(fixture.join("catalog").join(file), destination).expect("Catalog fixture");
    }
    std::fs::create_dir_all(root.join("master-catalog/applications")).expect("Catalog directory");
    std::fs::write(
        root.join("master-catalog/applications/round-trip-fixture.yaml"),
        APPLICATION_CATALOG,
    )
    .expect("Catalog application");
    std::fs::write(
        root.join("master-catalog/applications/settings-fixture.yaml"),
        SETTINGS_APPLICATION_CATALOG,
    )
    .expect("Catalog application with settings");
    root
}

/// Synthetic application: one digest-pinned web service with retained storage and a readiness
/// check, which the simulated runtime realizes without pulling the image.
const APPLICATION_CATALOG: &str = r#"applicationId: "round-trip-fixture"
displayName: "Round trip fixture"
version: "1"
graph:
  services:
    - serviceName: "web"
      artifact:
        oci:
          repository:
            registry: { host: "registry.dotcore.test" }
            name: "round-trip-fixture"
          digest:
            algorithm: "sha256"
            encoded: "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"
        supportedPlatforms:
          - { operatingSystem: "linux", architecture: "amd64" }
          - { operatingSystem: "linux", architecture: "arm64" }
      ports: [{ portName: "http", portNumber: 8080 }]
      storageBindings: [{ bindingName: "data", displayName: "Data", description: "Application files.", mountPath: "/data", kind: "STORAGE_KIND_DATA", placements: ["STORAGE_PLACEMENT_DEPLOYMENT"] }]
      readiness: { httpGet: { portName: "http", path: "/health" } }
  noLogin: {}
  primaryEndpoint:
    serviceName: "web"
    portName: "http"
    protocol: "APPLICATION_ENDPOINT_PROTOCOL_HTTP"
"#;

static SITE_SEQUENCE: AtomicUsize = AtomicUsize::new(0);

/// Synthetic application with settings: the round trip fixture's service, configured by a login
/// switch, an email and a secret password it enables, and a title.
const SETTINGS_APPLICATION_CATALOG: &str = r#"applicationId: "settings-fixture"
displayName: "Settings fixture"
version: "1"
graph:
  parameterGroups:
    - groupId: "login"
      switchParameterId: "require-login"
  parameters:
    - parameterId: "require-login"
      summary: "Ask for a login."
      displayName: "Require login"
      visibility: "PARAMETER_VISIBILITY_BASIC"
      groupId: "login"
      boolean: { defaultValue: false }
    - parameterId: "admin-email"
      summary: "Email of the admin account."
      displayName: "Admin email"
      visibility: "PARAMETER_VISIBILITY_BASIC"
      groupId: "login"
      text: { minimumLength: 3, defaultValue: "admin@example.test" }
    - parameterId: "admin-password"
      summary: "Leave empty to generate one."
      displayName: "Admin password"
      visibility: "PARAMETER_VISIBILITY_BASIC"
      groupId: "login"
      secret: { generatedLength: 24, minimumLength: 1, maximumLength: 72 }
    - parameterId: "title"
      summary: "Title shown on the page."
      displayName: "Title"
      visibility: "PARAMETER_VISIBILITY_ADVANCED"
      text: { minimumLength: 1, defaultValue: "Chat" }
  services:
    - serviceName: "web"
      artifact:
        oci:
          repository:
            registry: { host: "registry.dotcore.test" }
            name: "settings-fixture"
          digest:
            algorithm: "sha256"
            encoded: "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd"
        supportedPlatforms:
          - { operatingSystem: "linux", architecture: "amd64" }
          - { operatingSystem: "linux", architecture: "arm64" }
      ports: [{ portName: "http", portNumber: 8080 }]
      configurationBindings:
        - { bindingName: "auth", environmentVariable: "AUTH", parameterId: "require-login" }
        - { bindingName: "email", environmentVariable: "EMAIL", parameterId: "admin-email" }
        - { bindingName: "title", environmentVariable: "TITLE", parameterId: "title" }
      secretBindings:
        - bindingName: "password"
          environmentVariable: "PASSWORD"
          parameterId: "admin-password"
          form: "APPLICATION_SECRET_FORM_PLAIN"
      readiness: { httpGet: { portName: "http", path: "/health" } }
  loginSwitchParameterId: "require-login"
  primaryEndpoint:
    serviceName: "web"
    portName: "http"
    protocol: "APPLICATION_ENDPOINT_PROTOCOL_HTTP"
"#;
