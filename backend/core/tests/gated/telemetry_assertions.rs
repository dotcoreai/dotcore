//! Telemetry checks shared by real-hardware qualification tests.
//!
//! These read the records the backend wrote for a specific engine start. Memory comparisons
//! distinguish one synchronized reading from the independent peaks seen over a window.

use std::{
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::Context as _;
use dotcore::telemetry::{RecordLines, resolve_directory};
use dotcore_proto::dotcore::telemetry::record::v1::{
    AttributedScope, HostMemoryMethod, LaunchKey, LaunchLine, MemoryReading, StartupOutcome,
    record_line::Line,
};

pub(super) async fn wait_for_ready_launch(
    site_root: &Path,
    deployment_id: &str,
    started_after: SystemTime,
) -> anyhow::Result<(LaunchKey, LaunchLine)> {
    let directory = resolve_directory(None, Some(site_root)).expect("site telemetry directory");
    let started_after_ms = started_after
        .duration_since(UNIX_EPOCH)
        .context("engine start bound precedes the Unix epoch")?
        .as_millis();
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if directory.is_dir() {
                let records =
                    RecordLines::read_launches_and_memory(std::slice::from_ref(&directory))
                        .context("read deployment telemetry")?;
                if let Some(ready) = records.lines.into_iter().find_map(|recorded| {
                    let key = recorded.line.key?;
                    let Some(Line::Launch(launch)) = recorded.line.line else {
                        return None;
                    };
                    (key.deployment_id == deployment_id
                        && launch
                            .started_at_unix_ms
                            .is_some_and(|at| u128::from(at) >= started_after_ms)
                        && launch
                            .startup
                            .as_ref()
                            .is_some_and(|startup| startup.outcome() == StartupOutcome::Ready))
                    .then_some((key, launch))
                }) {
                    return Ok(ready);
                }
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .with_context(|| format!("deployment {deployment_id} produced no ready launch line"))?
}

pub(super) fn assert_docker_memory(launch: &LaunchLine) -> anyhow::Result<&MemoryReading> {
    let method = launch.memory_method.as_ref().context("no memory method")?;
    anyhow::ensure!(
        method.host() == HostMemoryMethod::CgroupChargedLessPageCache
            && method.gpu_scope() == AttributedScope::Accelerator,
        "Docker launch must measure held host bytes and GPU allocations separately: {method:?}"
    );
    let startup = launch.startup.as_ref().context("no startup record")?;
    let ready = startup.ready.as_ref().context("no ready memory reading")?;
    let [gpu] = ready.gpus.as_slice() else {
        anyhow::bail!("expected one attributed GPU in the ready reading: {ready:?}");
    };
    let host = ready.host_bytes.context("no ready cgroup memory")?;
    anyhow::ensure!(
        gpu.bytes > 0
            && host > 0
            && gpu.others_bytes.is_some()
            && ready.others_host_bytes.is_some(),
        "ready reading must separate workload and other use: {ready:?}"
    );
    let total = gpu
        .bytes
        .checked_add(host)
        .context("ready memory overflow")?;
    anyhow::ensure!(
        ready.total_bytes == Some(total),
        "ready total must count only the workload's GPU and host bytes once: {ready:?}"
    );

    let peak = startup
        .start_peak
        .as_ref()
        .and_then(|peak| peak.highest.as_ref())
        .context("no startup memory peak")?;
    let highest_total = peak.total_bytes.context("no total startup peak")?;
    let highest_gpu = peak.gpus.first().context("no GPU startup peak")?.bytes;
    let highest_host = peak.host_bytes.context("no host startup peak")?;
    anyhow::ensure!(
        highest_total >= total && highest_total <= highest_gpu.saturating_add(highest_host),
        "synchronized startup total {highest_total} B must include ready total {total} B \
         and cannot exceed the sum of independent peaks: {peak:?}"
    );
    Ok(ready)
}
