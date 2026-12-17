---
name: hardware-runs
description: Plan, dispatch and collect hardware work across every host in parallel, without interference - model launches, smoke tests, memory measurements and hardware test suites. Use before any workflow that runs models on real hardware, local or remote, such as engine bumps and promotions, model sizing and adding a model.
---

# Hardware runs

## Context

Hardware work is the slowest part of engine and model work: downloads, engine starts, measurements and suites take minutes each, and a workflow runs dozens. Run one host at a time, with fixed waits, and a promotion or a sizing pass costs hours. Hosts are independent, so the work runs on all of them at once.

The workflow's own skill (`bump-engines`, `model-sizing`, `add-model`) says what to run and how to judge it; this skill says how to run it. [`dev/AGENTS.md`](../../../dev/AGENTS.md) owns the remote host commands, memory safety on real hardware and host disk. `dotc dev workload --help` owns the launch and measurement flags.

## Instructions

### Scope

* Run the smallest test that answers the question: the fewest rows, the shortest load and the smallest context that show the behavior or memory term in question. A full-context load of every parallel request takes many minutes of prompt processing per row; use it only where memory grows with the prompts, not where the engine allocates its context at start.
* Unified memory machines (GB10, Apple) process prompts and decode slowly: a few hundred prompt tokens a second at long context on a GB10, so one 200K-token prompt takes about 15 minutes. Estimate each request from the host's prompt and decode speed (the engine log prints both), keep prompts and outputs short there, and send a long one only when the question needs it.
* Give every row a time estimate, and the workflow a total. Before adding a round or a costly row (a full-context load, a large download), weigh what it would change against its time; when the user asked for something quick, ask before going past it.

### Watch

* The main agent watches the run, not only the reports: check each host's progress when a row's estimate ends.
* A row past one and a half times its estimate is a finding: stop queuing behind it, find the cause, and re-plan the queue or the test before continuing.

### Plan

* Before the first launch, list every row the workflow needs: one configuration on one hardware class at one set of launch values, or one hardware suite. Assign each row to a host of its class.
* Use every usable host (`just dev::remote::list`, plus the local machine). Hosts of one class split that class's rows; rows that share weights stay on one host, so they download once.
* Balance the queues: the run takes as long as the longest one. Estimate each row from the last run's time report, and say the expected wall time with the plan.
* Write the plan to a file the sub-agents read: rows, hosts, launch values, recording lengths, where results go.

### Pre-flight

* Prepare every host at once, before any measurement: check free memory, free disk per `dev/AGENTS.md`, and load every engine image the queue needs. A launch downloads its weights before it starts the engine, so a host's first launch of each model fetches them; never let one download while another row on that host measures.
* Run the work that needs no GPU (image builds and tests, catalog checks, unit tests) at the same time, locally or on hosts not yet measuring.
* Hardware suites run a debug build, which verifies downloads slowly: have a release-build launch cache their weights first.

### Dispatch

* Give each host one sub-agent for the whole run. It owns that host's launches, measurements, teardown and cleanup, and writes one result file per row: commands, outcome, record ids, timings and the evidence its workflow asks for.
* A local workspace has one remote workspace per host, and a remote `run` holds it until it ends; one owner per host keeps a second `run` from failing on its lock.
* Run long commands in the background and wait for them to end (`just dev::remote::run <host> --detach <recipe>`, then `wait`, or your harness's background jobs). Poll only what has no end to wait on, such as an engine reaching Ready: a short delay, up to a deadline.
* Sub-agents don't edit the working copy. Every remote `run` and `sync`, and every local launch, reads the working copy as it is at that moment: edit files that queued rows read (catalog, engines, backend) only between rounds, and anything else at any time.

### Interference

* A measuring host runs only the measured workload on its device. On a dedicated GPU, work that takes no GPU memory (builds, catalog checks, unit tests) may run beside a memory measurement, but not beside a speed check. On unified memory (GB10, Apple) the page cache and every process count against the one pool, so nothing else runs there: no downloads, image loads, builds or other workloads.
* Workloads side by side on one host (a multi-GPU host, or a smoke test beside an engine whose allocation doesn't follow free memory) each need their own `--runtime-scope` and `--handle`: a runtime scope holds one workload.
* Hosts are shared with other sites. A device another site holds is busy: move its rows to another host of the class, and tell the user only when no host of the class is free.

### Measurements

* Write the measuring procedure once per workflow, and have every sub-agent run that same procedure. Try it on one short row before the queues start: a bug that every runner hits at once costs a rerun on every host.
* When a runner fixes the procedure, pass the fix to the other runners before their next row.
* `dotc dev workload vram` records for a fixed duration, and an interrupt discards the recording. Size each recording from the row's expected time: launch to Ready from the last run of that model on that class, plus the load, plus a short tail. With no earlier time, the model's first row records generously and its other rows use the time it measured. A generous default holds the host for nothing, and minutes per row add up to hours over a workflow.
* While `vram` records, it holds the workload's runtime scope, so `inspect` and `logs` wait for it: detect Ready and send the load through the engine's endpoint, and read the started context and logs after the recording.
* On a remote host, record with `just dev::workload-vram` through `run <host> --detach`, so the recording runs in the background like any other long command.
* Copy each host's telemetry directory back as soon as its queue ends.

### Collect

* Wait for the sub-agents to finish, read every row's result file, and decide by the workflow's rules.
* A row that failed for host reasons (busy device, full disk, lost connection) moves to another host of its class. A row that failed on its own merits is a result, not a retry.
* Run hardware suites one per host, at the same time on every platform, narrowed to the engines in scope.

### Time report

* End every hardware workflow with a time report: for each row, launch to Ready, load, recording and idle time; for each host, busy time; the wall time against the longest queue. Keep the row times with the workflow's notes (the project's plan, else the change description): the next run sizes its recordings from them.
* Name each avoidable wait and fix it: a small fix (a skill line, a recipe default) in the same session, a larger one as planned work in the project's plan or a ticket, before reporting the workflow done.
