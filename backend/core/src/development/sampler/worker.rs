//! Scheduled memory reads for one controlled launch.
//!
//! The worker keeps independent readings when another source stalls. A timed-out operation
//! keeps its reader busy until it exits, but cannot publish into a later pass or launch.

use std::ops::Range;

use dotcore_runtime::ProcessMemoryObservation;

use super::*;

pub(super) struct Worker {
    pub(super) runtime: Arc<dyn DevelopmentRuntime>,
    pub(super) hardware: Arc<dyn HardwareSnapshotSource + Send + Sync>,
    pub(super) readers: Arc<Readers>,
    pub(super) correlation: WorkloadCorrelation,
    pub(super) fingerprint: String,
    pub(super) host_used_before_start: Option<u64>,
    pub(super) state: Arc<Sampling>,
}

impl Worker {
    pub(super) async fn run(self) {
        let state = &self.state;
        let mut next = 0;
        let mut opening = None;
        let mut known = false;
        loop {
            let due = state.epoch + Duration::from_millis(next);
            let scheduled = tokio::select! {
                biased;
                () = state.stop.cancelled() => break,
                () = state.clock.sleep_until(due) => next,
                () = state.identity_available.notified(), if !known => {
                    let windows = state.windows();
                    // Registration is a hint, not an identity. A regular native pass may
                    // already have verified it; a failed probe must still allow the later
                    // running-process notification to wake the reader.
                    if windows.startup.is_none() || windows.pending_host.is_some()
                        || (windows.workload.is_none() && windows.lifetime.is_some())
                    {
                        continue;
                    }
                    millis(state.elapsed()) / state.interval * state.interval
                }
            };
            if let Some((pass, workload)) = state.start_pass(scheduled) {
                known |= workload.is_some();
                let attempt = Attempt {
                    worker: &self,
                    identity_wake: pass.slot < next,
                    pass,
                    deadline: Instant::now()
                        + Duration::from_millis(pass.slot + state.interval)
                            .saturating_sub(pass.started),
                };
                let result = tokio::select! {
                    biased;
                    () = state.stop.cancelled() => break,
                    value = attempt.read(workload.as_ref(), &mut opening) => value,
                };
                // A late counter consumes the slot it landed in. A slow process read
                // cannot claim another slot or carry an attribution into the next pass.
                next = pass.slot + state.interval;
                if pass.ready.is_none()
                    && let Some((at, _)) = &state.windows().pending_hardware
                {
                    next = (millis(*at) / state.interval + 1) * state.interval;
                }
                match result {
                    Some((captured, reading)) => state.publish(pass, captured, Some(reading)),
                    None => state.publish(pass, state.elapsed(), None),
                }
                #[cfg(test)]
                // Registration may trigger a second, process-only pass in the same slot.
                // Drivers advancing the grid need exactly one acknowledgement per tick.
                if pass.ready.is_none() && !attempt.identity_wake {
                    self.readers.startup_published.notify_one();
                }
            } else {
                next = (millis(state.elapsed()) / state.interval + 1) * state.interval;
            }
        }
    }
}

struct Attempt<'a> {
    worker: &'a Worker,
    identity_wake: bool,
    pass: Pass,
    deadline: Instant,
}

impl Attempt<'_> {
    async fn read(
        &self,
        workload: Option<&(WorkloadId, String)>,
        opening: &mut Option<StartupCharge>,
    ) -> Option<(Duration, Capture)> {
        let worker = self.worker;
        let state = &worker.state;
        let ready = self.pass.ready;
        let native = worker.runtime.starts_on_create();
        let (process, sample) = if !native && workload.is_none() {
            // A blocked pre-create snapshot must not postpone the first process read. Its
            // rows cannot be attributed: this pass started without a verified container.
            let hardware = self.hardware();
            tokio::pin!(hardware);
            tokio::select! {
                sample = &mut hardware => (self.process(None).await, sample),
                () = state.identity_available.notified() => {
                    let running = state.windows().workload.clone();
                    tokio::join!(self.process(running.as_ref()), hardware)
                }
            }
        } else {
            tokio::join!(self.process(workload), self.hardware())
        };
        let hardware = sample.as_ref().map(|(span, _)| span.end);
        let mut hardware_span = sample.as_ref().map(|(span, _)| span.clone());
        let mut sample = sample.map_or_else(unavailable_memory_sample, |(_, sample)| sample);
        let mut identities = BTreeSet::new();
        let mut bound = None;
        let mut captured = hardware.unwrap_or(self.pass.started);
        let ownership = process.as_ref().map(|_| ()).map_err(|reason| *reason);
        let observation = process.as_ref().ok().map(|(span, observation)| {
            captured = captured.max(span.end);
            observation
        });
        let expires = Duration::from_millis(self.pass.slot + state.interval);
        if ready.is_none() && hardware.is_some() && state.elapsed() >= expires {
            return None;
        }
        if let Some(observation) = observation {
            let root = observation.process.as_ref().expect("verified process");
            let list = self.dedicated_startup() && hardware.is_some();
            let container = workload.filter(|_| !native).map(|(_, id)| id.clone());
            if list
                || (container.is_some()
                    && matches!(
                        sample.accelerator_processes,
                        AcceleratorProcessObservation::Observed(_)
                    ))
            {
                // Listing can stall in the driver. Keep it off the counter reader and
                // verify membership against only the rows from this same acquisition.
                let listing = if list {
                    Some(self.listing_permit(StartupReadSource::OwnershipVerification)?)
                } else {
                    None
                };
                let collector = worker.hardware.clone();
                let runtime = worker.runtime.clone();
                let root = root.clone();
                let result = self
                    .operation(
                        StartupReadSource::OwnershipVerification,
                        &worker.readers.membership,
                        async move {
                            if let Some(_permit) = listing {
                                collector.complete_device_memory(&mut sample);
                            }
                            let members = container.and_then(|id| {
                                runtime.measurement_processes(
                                    &id,
                                    root,
                                    &mut sample.accelerator_processes,
                                )
                            });
                            (sample, members)
                        },
                    )
                    .await;
                if let Some((span, (completed, members))) = result {
                    sample = completed;
                    identities = members.unwrap_or_default();
                    captured = captured.max(span.end);
                    if list && let Some(hw) = &mut hardware_span {
                        hw.end = span.end;
                    }
                } else if ready.is_none() {
                    // Publish the independently staged parts, not an unverified sum.
                    return None;
                } else {
                    sample = unavailable_memory_sample();
                    hardware_span = None;
                }
            }
            if native {
                identities.insert(root.clone());
            }
        }
        let skew = process
            .as_ref()
            .ok()
            .zip(hardware_span)
            .and_then(|((span, _), hw)| physical_skew(span.clone(), hw));
        if ready.is_none() && hardware.is_some() && state.elapsed() >= expires {
            return None;
        }
        let reading = self.capture(observation, &sample, &identities, ownership, skew);
        if let Some(observation) = observation
            && ready.is_some() == opening.is_some()
            && matches!(observation.host, HostMemory::LocalControlGroup { .. })
        {
            // Closing the high-water scope is independent of the instantaneous reading.
            // A readiness transition during that I/O must not erase a verified pass.
            if ready.is_none() && reading.reading.total_bytes.is_some() {
                let mut windows = state.windows();
                if windows.startup.is_some() && windows.generation == self.pass.generation {
                    windows.pending_total = Some((captured, reading.clone(), hardware));
                }
            }
            let observation = observation.clone();
            let root = observation.process.clone().expect("verified process");
            let clock = state.clock.clone();
            if let Some((_, Some(charge))) = self
                .operation(
                    StartupReadSource::HostChargePeak,
                    &worker.readers.charge,
                    async move { StartupCharge::read(&observation, &root, clock).await },
                )
                .await
            {
                if let (Some(ready), Some(first)) = (ready, opening.as_ref()) {
                    bound = charge.bound_since(first, state.epoch, state.epoch + ready);
                    if bound.is_some() {
                        *opening = None;
                    }
                } else {
                    *opening = Some(charge);
                }
            }
        }
        Some((
            captured,
            Capture {
                reading,
                hardware,
                bound,
            },
        ))
    }

    async fn process(
        &self,
        workload: Option<&(WorkloadId, String)>,
    ) -> Result<(Range<Duration>, Arc<ProcessMemoryObservation>), ReadGapReason> {
        let worker = self.worker;
        let state = &worker.state;
        let native = worker.runtime.starts_on_create();
        let source = StartupReadSource::RuntimeProcess;
        if !native && workload.is_none() {
            let created = state.windows().evidence.created_since_launch_ms.is_some();
            self.skipped(
                source,
                if created {
                    StartupGapReason::IdentityPending
                } else {
                    StartupGapReason::PreCreate
                },
            );
            return Err(if created {
                ReadGapReason::IdentityPending
            } else {
                ReadGapReason::PreCreate
            });
        }
        let runtime = worker.runtime.clone();
        let correlation = worker.correlation.clone();
        let fingerprint = worker.fingerprint.clone();
        let workload = workload.cloned();
        let result = self
            .operation(source, &worker.readers.process, async move {
                if native {
                    return Ok(runtime
                        .observe_creating_memory(&correlation, &fingerprint)
                        .await);
                }
                let (id, runtime_id) = workload.expect("running container");
                let Ok(observation) = runtime.observe_process_memory(&id).await else {
                    return Ok(None);
                };
                if let Some(root) = &observation.process {
                    let verified = match &observation.host {
                        HostMemory::LocalControlGroup { container_id, .. } => {
                            container_id == &runtime_id
                        }
                        _ => runtime.inspect_process(&id).await.is_ok_and(|facts| {
                            facts.runtime_process_id == runtime_id
                                && facts.launch_fingerprint == fingerprint
                                && facts.process_id == Some(root.process_id)
                        }),
                    };
                    if !verified {
                        return Err(ReadGapReason::OwnershipLost);
                    }
                }
                Ok(Some(observation))
            })
            .await;
        let Some((span, result)) = result else {
            return Err(ReadGapReason::BytesUnavailable);
        };
        let observation = result?;
        let mut windows = state.windows();
        let Some(root) = observation.as_ref().and_then(|o| o.process.as_ref()) else {
            return Err(if windows.lifetime.is_some() {
                ReadGapReason::OwnershipLost
            } else {
                ReadGapReason::IdentityPending
            });
        };
        if windows.generation != self.pass.generation || !windows.verify(root, span.end) {
            return Err(ReadGapReason::OwnershipLost);
        }
        let observation = Arc::new(observation.unwrap());
        if windows.startup.is_some() {
            if native {
                windows
                    .evidence
                    .created_since_launch_ms
                    .get_or_insert(millis(span.end));
            }
            let partial = self.capture(
                Some(&observation),
                &unavailable_memory_sample(),
                &BTreeSet::from([observation.process.clone().unwrap()]),
                Ok(()),
                None,
            );
            if partial.reading.host_bytes.is_some() || partial.reading.total_bytes.is_some() {
                windows.pending_host = Some((span.end, partial));
            }
        }
        Ok((span, observation))
    }

    // A full snapshot and the second half of a dedicated read use the same process
    // listing. Neither may queue behind one left running by an earlier launch.
    fn listing_permit(
        &self,
        source: StartupReadSource,
    ) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        let permit = self.worker.readers.listing.clone().try_lock_owned().ok();
        if permit.is_none() {
            self.skipped(source, StartupGapReason::ReaderBusy);
        }
        permit
    }

    fn dedicated_startup(&self) -> bool {
        let gpus = &self.worker.state.gpus;
        self.pass.ready.is_none() && !gpus.is_empty() && gpus.iter().all(|gpu| !gpu.unified)
    }

    async fn hardware(&self) -> Option<(Range<Duration>, MemorySample)> {
        let worker = self.worker;
        let state = &worker.state;
        // The device observation already belongs to this slot. It cannot be a component
        // of a new synchronized total when identity becomes available mid-slot.
        if self.identity_wake || state.host_scope == HostScope::WithinGpu {
            return None;
        }
        let hardware = worker.hardware.clone();
        let dedicated = self.dedicated_startup();
        let listing = if dedicated {
            None
        } else {
            Some(self.listing_permit(StartupReadSource::HardwareSnapshot)?)
        };
        let (span, sample) = self
            .operation(
                StartupReadSource::HardwareSnapshot,
                &worker.readers.hardware,
                async move {
                    let _listing = listing;
                    if dedicated {
                        hardware.sample_device_memory()
                    } else {
                        hardware.sample_memory()
                    }
                },
            )
            .await?;
        if self.pass.ready.is_none() {
            let baseline = (!worker.runtime.starts_on_create())
                .then_some(worker.host_used_before_start)
                .flatten();
            state.stage_hardware(span.end, &sample, baseline);
        }
        Some((span, sample))
    }

    fn capture(
        &self,
        observation: Option<&Arc<ProcessMemoryObservation>>,
        sample: &MemorySample,
        identities: &BTreeSet<HostProcessIdentity>,
        ownership: Result<(), ReadGapReason>,
        skew: Option<Duration>,
    ) -> Acquisition {
        let worker = self.worker;
        let state = &worker.state;
        let native = worker.runtime.starts_on_create();
        Acquisition::capture(
            &ReadingPass {
                source: if native {
                    AttributionSource::RuntimeReported
                } else {
                    AttributionSource::ProcessObservations
                },
                gpus: &state.gpus,
                identities,
                sample,
                process: observation.map_or(&ProcessMemory::NotReported, |o| &o.memory),
                host: observation.map_or(&HostMemory::NotMeasured, |o| &o.host),
                host_scope: state.host_scope,
                host_used_before_start: (!native)
                    .then_some(worker.host_used_before_start)
                    .flatten(),
            },
            ownership,
            skew,
            state.skew_limit(),
        )
    }

    // A timed-out physical read can outlive this pass and the entire launch. Only its waiter
    // can publish a value. The detached job retains the gate until the actual operation exits.
    async fn operation<T: Send + 'static>(
        &self,
        kind: StartupReadSource,
        gate: &Arc<tokio::sync::Mutex<()>>,
        work: impl Future<Output = T> + Send + 'static,
    ) -> Option<(Range<Duration>, T)> {
        let Ok(permit) = gate.clone().try_lock_owned() else {
            self.skipped(kind, StartupGapReason::ReaderBusy);
            return None;
        };
        let state = self.worker.state.clone();
        let pass = self.pass;
        let deadline = self.deadline;
        let job = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let started = {
                let mut windows = state.windows();
                if windows.generation != pass.generation
                    || windows.outstanding != Some(pass)
                    || state.stop.is_cancelled()
                    || Instant::now() >= deadline
                {
                    return None;
                }
                let started = state.elapsed();
                if windows.startup.is_some() {
                    let source = windows.source(kind);
                    source.started = Some(started);
                    source.completed = None;
                    source.reason = None;
                }
                started
            };
            let executor = tokio::runtime::Handle::current();
            let value = if kind == StartupReadSource::RuntimeProcess {
                executor.block_on(state.stop.run_until_cancelled(work))?
            } else {
                executor.block_on(work)
            };
            Some((started..state.elapsed(), value))
        });
        let result = real_time::bound_until(deadline, job)
            .await
            .ok()
            .and_then(Result::ok)
            .flatten();
        // The snapshot waiter commits the device counter and completion under one lock.
        if kind == StartupReadSource::HardwareSnapshot && result.is_some() {
            return result;
        }
        let mut windows = self.worker.state.windows();
        if windows.startup.is_some() {
            let source = windows.source(kind);
            if let Some((span, _)) = &result {
                source.completed = Some(span.end);
            } else {
                source.reason = Some(StartupGapReason::Timeout);
            }
        }
        result
    }

    fn skipped(&self, kind: StartupReadSource, reason: StartupGapReason) {
        let mut windows = self.worker.state.windows();
        if windows.startup.is_some() {
            windows.source(kind).reason = Some(reason);
        }
    }
}
