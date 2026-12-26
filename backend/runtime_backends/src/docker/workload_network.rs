//! The network the individual workloads of one site and execution target share.
//!
//! The network gives each workload its published loopback port and outbound access, but lets no
//! container reach a workload: containers on other networks are kept out by Docker, and traffic
//! between its own containers is off. It is created by the first workload that needs it, and a
//! workload found on any other network is never started or served.

use std::collections::BTreeMap;

use dotcore_runtime::RuntimeBackendError;

use super::{
    adapter::DockerAdapter,
    client::{ContainerInspection, DockerClient, DockerNetwork},
    ownership::{
        LABEL_EXECUTION_TARGET, LABEL_MANAGED, LABEL_SCHEMA, LABEL_SITE, OWNERSHIP_SCHEMA,
    },
    request::DockerNetworkRequest,
};

const LABEL_WORKLOAD_NETWORK: &str = "com.dotcore.runtime.workload-network";

impl<C: DockerClient> DockerAdapter<C> {
    /// Makes sure the workload network exists, failing when its name is taken by a network with
    /// other settings or ownership. A creation that lost to another process uses its network.
    pub(super) async fn ensure_workload_network(&self) -> Result<(), RuntimeBackendError> {
        let _creating = self.network_creation.lock().await;
        if self.workload_network().await?.is_some() {
            return Ok(());
        }
        match self
            .client
            .create_network(&self.workload_network_request())
            .await
        {
            Ok(_) => Ok(()),
            Err(error) => match self.workload_network().await? {
                Some(_) => Ok(()),
                None => Err(RuntimeBackendError::docker_with_source(
                    "Docker workload network creation failed",
                    error,
                )),
            },
        }
    }

    /// The ID of the workload network, or `None` when it doesn't exist or isn't as expected, so no
    /// workload may run on it.
    pub(super) async fn usable_workload_network_id(
        &self,
    ) -> Result<Option<String>, RuntimeBackendError> {
        let requested = self.workload_network_request();
        Ok(match self.named_workload_networks().await?.as_slice() {
            [network] if network.matches_request(&requested) => Some(network.id.clone()),
            _ => None,
        })
    }

    /// Removes the workload network if it exists. Docker refuses while a container runs on it.
    pub(super) async fn remove_workload_network(&self) -> Result<(), RuntimeBackendError> {
        let Some(network) = self.workload_network().await? else {
            return Ok(());
        };
        match self.client.remove_network(&network.id).await {
            Err(error) if !error.is_not_found() => Err(RuntimeBackendError::docker_with_source(
                "Docker workload network removal failed",
                error,
            )),
            _ => Ok(()),
        }
    }

    pub(super) fn workload_network_request(&self) -> DockerNetworkRequest {
        workload_network_request(&self.config.site_id, &self.config.execution_target_id)
    }

    /// The workload network, or `None` when nothing has its name.
    async fn workload_network(&self) -> Result<Option<DockerNetwork>, RuntimeBackendError> {
        let requested = self.workload_network_request();
        let mut networks = self.named_workload_networks().await?;
        match networks.as_slice() {
            [] => Ok(None),
            [network] if network.matches_request(&requested) => Ok(networks.pop()),
            _ => Err(RuntimeBackendError::invalid_launch(format!(
                "Docker network {} exists with other settings or ownership; remove it so workloads can start",
                requested.name
            ))),
        }
    }

    async fn named_workload_networks(&self) -> Result<Vec<DockerNetwork>, RuntimeBackendError> {
        self.client
            .list_networks_named(&self.workload_network_request().name)
            .await
            .map_err(|error| {
                RuntimeBackendError::docker_with_source(
                    "Docker workload network discovery failed",
                    error,
                )
            })
    }
}

/// The network the individual workloads of `site_id` on `execution_target_id` run on.
pub(super) fn workload_network_request(
    site_id: &str,
    execution_target_id: &str,
) -> DockerNetworkRequest {
    DockerNetworkRequest {
        name: workload_network_name(site_id, execution_target_id),
        labels: BTreeMap::from([
            (LABEL_MANAGED.to_owned(), "true".to_owned()),
            (LABEL_SITE.to_owned(), site_id.to_owned()),
            (
                LABEL_EXECUTION_TARGET.to_owned(),
                execution_target_id.to_owned(),
            ),
            (LABEL_SCHEMA.to_owned(), OWNERSHIP_SCHEMA.to_owned()),
            (LABEL_WORKLOAD_NETWORK.to_owned(), "true".to_owned()),
        ]),
        container_traffic: false,
    }
}

pub(super) fn workload_network_name(site_id: &str, execution_target_id: &str) -> String {
    format!("dotcore_{site_id}_workloads_{execution_target_id}")
}

/// Whether a container is attached to the network `name` alone, and to the one that has that name
/// now: a container keeps the ID of a network removed since, and can't start on its successor.
pub(super) fn runs_on_network(
    inspection: &ContainerInspection,
    name: &str,
    network_id: Option<&str>,
) -> bool {
    let Some(network_id) = network_id else {
        return false;
    };
    inspection.networks.len() == 1
        && inspection
            .networks
            .get(name)
            .is_some_and(|attached| attached.as_deref().is_none_or(|id| id == network_id))
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        io::{Read as _, Write as _},
        net::{Ipv4Addr, SocketAddrV4, TcpStream},
        time::{Duration, Instant},
    };

    use dotcore_domain::{ExecutionPlatform, SiteNodeId};
    use dotcore_runtime::{
        ExecutionTarget, ObservedWorkload, RuntimeBackend as _, WorkloadCorrelation,
        WorkloadExecutable, WorkloadExecutableArtifact, WorkloadId, WorkloadIpcMode,
        WorkloadLaunch, WorkloadObservation, WorkloadPort, WorkloadSpec, WorkloadValue,
    };

    use super::super::{
        DockerAcceleratorTransport, DockerRuntimeConfig, SITE_DATA_CLEANUP_IMAGE,
        client::{DockerClient as _, LocalDockerClient},
        configuration::DockerLogSourcePermits,
    };

    use crate::docker::adapter::DockerAdapter;

    const PORT: u16 = 8080;
    const DEADLINE: Duration = Duration::from_secs(30);

    #[tokio::test]
    #[ignore = "hardware: just backend::test-docker"]
    async fn hw_docker_a_workload_answers_its_host_but_no_other_container() {
        let site = DockerSite::new("isolation").await;
        let adapter = site.adapter().await;
        let called = running(
            adapter
                .create_workload(&site.serving("called"))
                .await
                .expect("called workload"),
        );
        let caller = running(
            adapter
                .create_workload(&site.serving("caller"))
                .await
                .expect("calling workload"),
        );
        let outsider = site.outsider();
        let called_address = container_address(&called.workload_id.0);
        let host_port = called.loopback_endpoints[0].host_port;

        // Each server answers where it may, so a refusal below isn't a server still starting.
        assert_eq!(get_from_host(host_port), "ready\n");
        assert_eq!(
            get_from_container(&called.workload_id.0, &called_address, PORT),
            Some("ready\n".to_owned())
        );
        // Containers of the default network do reach each other, so the probe itself works.
        assert_eq!(
            get_from_container(&site.outsider(), &container_address(&outsider), PORT),
            Some("ready\n".to_owned())
        );

        for container in [&outsider, &caller.workload_id.0] {
            assert_eq!(
                get_from_container(container, &called_address, PORT),
                None,
                "{container} reached the workload at its own address"
            );
            assert_eq!(
                get_from_container(container, &container_gateway(container), host_port),
                None,
                "{container} reached the workload through its published port"
            );
        }
    }

    #[tokio::test]
    #[ignore = "hardware: just backend::test-docker"]
    async fn hw_docker_concurrent_first_launches_of_two_processes_share_one_network() {
        let site = DockerSite::new("concurrent").await;
        let (one, other) = (site.adapter().await, site.adapter().await);
        let launches = ["one", "two", "three"].map(|owner| site.serving(owner));

        let (first, second, third) = tokio::join!(
            one.create_workload(&launches[0]),
            one.create_workload(&launches[1]),
            other.create_workload(&launches[2]),
        );

        for launched in [first, second, third] {
            let workload = running(launched.expect("concurrent launch"));
            assert_eq!(
                get_from_host(workload.loopback_endpoints[0].host_port),
                "ready\n"
            );
        }
        assert_eq!(site.networks().len(), 1);
    }

    #[tokio::test]
    #[ignore = "hardware: just backend::test-docker"]
    async fn hw_docker_a_failed_start_leaves_no_container() {
        let site = DockerSite::new("failed-start").await;
        let adapter = site.adapter().await;
        let mut launch = site.serving("broken");
        launch.spec.executable.path = "/bin/missing".to_owned();

        let error = adapter
            .create_workload(&launch)
            .await
            .expect_err("a missing executable can't start");

        assert!(
            error.to_string().contains("Docker container start failed"),
            "{error}"
        );
        assert_eq!(site.containers(), Vec::<String>::new());
        running(
            adapter
                .create_workload(&site.serving("broken"))
                .await
                .expect("the same workload starts once it is fixed"),
        );
    }

    #[tokio::test]
    #[ignore = "hardware: just backend::test-docker"]
    async fn hw_docker_recovery_replaces_a_workload_on_another_or_a_removed_network() {
        let site = DockerSite::new("recovery").await;
        let launch = site.serving("engine");
        let created = running(
            site.adapter()
                .await
                .create_workload(&launch)
                .await
                .expect("workload"),
        );
        let container = &created.workload_id.0;

        docker_line(&["network", "connect", "bridge", container]);
        let recovered = site.adapter().await;
        assert_unusable(&recovered, true).await;
        replace(&recovered, &launch, &created.workload_id).await;
        assert_eq!(site.attached_networks(container), site.networks());

        // A stopped workload can't start again once its network was removed.
        recovered
            .stop_workload(&created.workload_id)
            .await
            .expect("stop");
        docker_line(&["network", "rm", &site.networks()[0]]);
        let recovered = site.adapter().await;
        assert_unusable(&recovered, false).await;
        replace(&recovered, &launch, &created.workload_id).await;
        assert_eq!(site.attached_networks(container), site.networks());

        recovered
            .remove_workload_network()
            .await
            .expect_err("a network in use is kept");
        recovered
            .stop_workload(&created.workload_id)
            .await
            .expect("stop");
        recovered
            .remove_workload(&created.workload_id)
            .await
            .expect("remove");
        recovered
            .remove_workload_network()
            .await
            .expect("remove the unused network");
        assert_eq!(site.networks(), Vec::<String>::new());
    }

    async fn assert_unusable(adapter: &DockerAdapter<LocalDockerClient>, expected_running: bool) {
        let observations = adapter.discover_workloads().await.expect("discovery");
        assert!(
            matches!(
                observations.as_slice(),
                [WorkloadObservation::Unusable { exit, .. }] if exit.is_none() == expected_running
            ),
            "{observations:?}"
        );
    }

    /// Replaces a discovered workload as its owner does.
    async fn replace(
        adapter: &DockerAdapter<LocalDockerClient>,
        launch: &WorkloadLaunch,
        workload_id: &WorkloadId,
    ) {
        adapter.stop_workload(workload_id).await.expect("stop");
        adapter.remove_workload(workload_id).await.expect("remove");
        let replaced = running(adapter.create_workload(launch).await.expect("create"));
        assert_eq!(
            get_from_host(replaced.loopback_endpoints[0].host_port),
            "ready\n"
        );
    }

    fn running(observation: WorkloadObservation) -> ObservedWorkload {
        let WorkloadObservation::Running(workload) = observation else {
            panic!("workload is not running: {observation:?}");
        };
        workload
    }

    /// Requests the served page through a loopback port, as the host's router does, until the
    /// server answers.
    fn get_from_host(port: u16) -> String {
        let deadline = Instant::now() + DEADLINE;
        loop {
            let last = match request_from_host(port) {
                Ok(response) if response.starts_with("HTTP/1.1 200") => {
                    let (_, body) = response.split_once("\r\n\r\n").expect("response body");
                    return body.to_owned();
                }
                other => other,
            };
            assert!(
                Instant::now() < deadline,
                "port {port} never answered: {last:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn request_from_host(port: u16) -> std::io::Result<String> {
        let mut stream = TcpStream::connect(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.write_all(b"GET / HTTP/1.0\r\n\r\n")?;
        let mut response = String::new();
        stream.read_to_string(&mut response)?;
        Ok(response)
    }

    /// The page `container` gets from `address`, or `None` when it can't reach it.
    fn get_from_container(container: &str, address: &str, port: u16) -> Option<String> {
        let output = docker(&[
            "exec",
            container,
            "wget",
            "-q",
            "-T",
            "3",
            "-O",
            "-",
            &format!("http://{address}:{port}/"),
        ]);
        output
            .status
            .success()
            .then(|| String::from_utf8(output.stdout).expect("page"))
    }

    fn container_address(container: &str) -> String {
        network_field(container, "IPAddress")
    }

    fn container_gateway(container: &str) -> String {
        network_field(container, "Gateway")
    }

    fn network_field(container: &str, field: &str) -> String {
        docker_line(&[
            "container",
            "inspect",
            "--format",
            &format!("{{{{range .NetworkSettings.Networks}}}}{{{{.{field}}}}}{{{{end}}}}"),
            container,
        ])
    }

    /// A site of its own on the real daemon. Its labelled containers and networks are removed on
    /// drop, so a failing test leaves nothing behind.
    struct DockerSite {
        site_id: String,
        platform: ExecutionPlatform,
        outsiders: std::cell::Cell<usize>,
    }

    impl DockerSite {
        async fn new(name: &str) -> Self {
            let image = SITE_DATA_CLEANUP_IMAGE;
            assert!(docker(&["pull", image]).status.success(), "pull {image}");
            Self {
                site_id: format!("{name}-{}", dotcore_domain::test_support::unique_suffix()),
                platform: connect()
                    .await
                    .execution_platform()
                    .await
                    .expect("platform"),
                outsiders: std::cell::Cell::new(0),
            }
        }

        /// A backend of the site, as each process running the site's target has its own.
        async fn adapter(&self) -> DockerAdapter<LocalDockerClient> {
            let root = dotcore_domain::test_support::canonical_temp_dir();
            DockerAdapter::new(
                connect().await,
                DockerRuntimeConfig {
                    site_id: self.site_id.clone(),
                    execution_target_id: "engines".to_owned(),
                    approved_mount_root: root.clone(),
                    application_data_root: root.clone(),
                    workload_cache_root: root,
                    accelerator_transport: DockerAcceleratorTransport::LegacyNvidia,
                    source_stream_permits: DockerLogSourcePermits::new(),
                },
            )
        }

        /// A workload that serves one page on its declared port.
        fn serving(&self, owner_id: &str) -> WorkloadLaunch {
            WorkloadLaunch {
                correlation: WorkloadCorrelation {
                    owner_id: owner_id.to_owned(),
                    reconcile_generation: 1,
                },
                execution_target: ExecutionTarget {
                    managed_node_id: SiteNodeId::for_test("node-one"),
                    accelerator_device_ids: Vec::new(),
                },
                spec: WorkloadSpec {
                    executable: WorkloadExecutable {
                        artifact: WorkloadExecutableArtifact::OciImage(
                            SITE_DATA_CLEANUP_IMAGE.to_owned(),
                        ),
                        path: "sh".to_owned(),
                    },
                    required_platform: self.platform.clone(),
                    arguments: vec![
                        WorkloadValue::literal("-c"),
                        WorkloadValue::literal(server_script()),
                    ],
                    environment: BTreeMap::new(),
                    artifacts: Vec::new(),
                    storage: Vec::new(),
                    ports: vec![WorkloadPort {
                        name: "http".to_owned(),
                        container_port: PORT,
                    }],
                    accelerator_device_ids: Vec::new(),
                    required_accelerator_device_count: 0,
                    ipc_mode: WorkloadIpcMode::Isolated,
                    expected_memory: Default::default(),
                },
            }
        }

        /// Starts a container on Docker's default network that serves the same page, and returns
        /// its name once it answers.
        fn outsider(&self) -> String {
            let index = self.outsiders.replace(self.outsiders.get() + 1);
            let name = format!("{}-outsider-{index}", self.site_id);
            docker_line(&[
                "run",
                "--detach",
                "--name",
                &name,
                "--label",
                &format!("com.dotcore.site={}", self.site_id),
                SITE_DATA_CLEANUP_IMAGE,
                "sh",
                "-c",
                &server_script(),
            ]);
            let deadline = Instant::now() + DEADLINE;
            while get_from_container(&name, "127.0.0.1", PORT).is_none() {
                assert!(Instant::now() < deadline, "{name} never answered");
                std::thread::sleep(Duration::from_millis(20));
            }
            name
        }

        fn containers(&self) -> Vec<String> {
            self.owned(&["ps", "-a", "--format", "{{.Names}}"])
        }

        fn networks(&self) -> Vec<String> {
            self.owned(&["network", "ls", "--format", "{{.Name}}"])
        }

        fn owned(&self, list: &[&str]) -> Vec<String> {
            let label = format!("label=com.dotcore.site={}", self.site_id);
            docker_line(&[list, &["--filter", &label]].concat())
                .lines()
                .map(str::to_owned)
                .collect()
        }

        fn attached_networks(&self, container: &str) -> Vec<String> {
            docker_line(&[
                "container",
                "inspect",
                "--format",
                "{{range $name, $_ := .NetworkSettings.Networks}}{{$name}} {{end}}",
                container,
            ])
            .split_whitespace()
            .map(str::to_owned)
            .collect()
        }
    }

    impl Drop for DockerSite {
        fn drop(&mut self) {
            let label = format!("label=com.dotcore.site={}", self.site_id);
            let containers: (&[&str], &[&str]) = (&["ps", "-aq", "--filter"], &["rm", "-f"]);
            let networks: (&[&str], &[&str]) =
                (&["network", "ls", "-q", "--filter"], &["network", "rm"]);
            // Containers go first, since a network is removable only once nothing is attached.
            for (list, remove) in [containers, networks] {
                let listed = docker(&[list, &[label.as_str()]].concat()).stdout;
                for id in String::from_utf8_lossy(&listed).split_whitespace() {
                    let _ = docker(&[remove, &[id]].concat());
                }
            }
        }
    }

    /// A shell PID 1 that traps SIGTERM stops at once; bare `httpd` ignores it until the stop
    /// grace ends.
    fn server_script() -> String {
        format!(
            "echo ready > /tmp/index.html; trap 'exit 0' TERM; httpd -f -p {PORT} -h /tmp & wait $!"
        )
    }

    async fn connect() -> LocalDockerClient {
        LocalDockerClient::connect()
            .expect("Docker client")
            .negotiate_version()
            .await
            .expect("Docker API version")
    }

    /// Runs a `docker` command that must succeed and returns its trimmed output.
    fn docker_line(arguments: &[&str]) -> String {
        let output = docker(arguments);
        assert!(
            output.status.success(),
            "docker {arguments:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .expect("docker output")
            .trim()
            .to_owned()
    }

    fn docker(arguments: &[&str]) -> std::process::Output {
        std::process::Command::new("docker")
            .args(arguments)
            .output()
            .expect("docker command")
    }
}
