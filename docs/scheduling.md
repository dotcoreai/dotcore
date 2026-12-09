# Scheduling

Scheduling rules pause models you aren't using and wake them when a request comes in, so their memory goes to the models you are using. There are two kinds: idle rules and swap groups.

A model that a rule wakes stays listed to your tools while it sleeps. A request for it waits while it wakes, then gets its answer as usual.

## Idle rule

Pauses its models after they've had no requests for a while, and wakes them when one arrives.

**Pick it when** a model is used now and then, and its memory is better free in between, for example a large model you reach for a few times a day.

**Settings**

- **Idle time**: how long without a request before the model pauses. The clock starts from the last finished request, or from when the model became ready. A request still running, or waiting for it, keeps it awake.
- **Wake on request**: a request for the paused model wakes it. Turn idle time off to keep only this: you pause the model by hand, and the next request wakes it.

**Good to know**

- After Dotcore restarts, idle time counts from the restart.
- If a model fails to wake, it stays failed until you look at it. Dotcore doesn't retry.

## Swap group

Its models take turns in memory: a request for a paused one pauses others in the group to make room, then wakes it.

**Pick it when** several models don't fit in memory at once and you use one at a time, for example a chat model and a coding model on one GPU.

**How a swap goes**

1. A request comes in for a paused model in the group.
2. Dotcore picks which running members to pause: only those sharing its GPU, least recently used first, just enough for it to fit. Members on other machines are never paused.
3. Those members stop taking new requests, finish the ones they have, then pause.
4. The requested model wakes and answers the request.

**Good to know**

- A member that is waking, or has requests waiting for it, is never picked to pause.
- If pausing every other member still isn't enough, or Dotcore can't tell, they all pause and the model wakes anyway.
- One swap runs per machine at a time. Requests for other paused members wait their turn.
- Swaps only happen on requests. Starting a model by hand, or deploying a new one, doesn't pause anyone.
- Members paused for a model that then fails to start stay paused.

## Using both, and routes

- A model can be in one idle rule and one swap group at the same time. The swap group wakes it on request; the idle rule adds its idle pause.
- A route with fallbacks sends requests to the next ready model while the first one sleeps, and wakes the first one in the background. To wait for the first one instead, turn on **When an earlier model is sleeping** in the route editor ([routes](usage.md#use-it-from-your-tools)). If it fails to wake in time, the fallback answers, unless it's in the same swap group and waking the first one paused it.

## Manage rules

- Open **Scheduling** under **Models** and use **New rule**, or run `dotc scheduler create`. Pick the kind, then the models.
- The **Scheduling** page shows each model's state: **Draining** (finishing its requests before a swap pauses it), **Sleeping** or **Waking**. `dotc scheduler list` and `dotc scheduler show` show the same.
- A rule never changes its models' settings. Removing a rule leaves its models as they are; removing a model takes it out of every rule.
- `dotc scheduler <command> --help` lists the options.

---

Next: [Apps](apps.md).
