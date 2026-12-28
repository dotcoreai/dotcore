import { createHash, randomUUID } from "node:crypto";
import {
  closeSync, constants, existsSync, fstatSync, fsyncSync, linkSync, lstatSync, mkdirSync, openSync,
  opendirSync, readSync, unlinkSync, writeFileSync,
} from "node:fs";
import { dirname, join } from "node:path";
import { isDeepStrictEqual } from "node:util";

const id = /^(?!0{32}$)[0-9a-f]{32}$/;
const counter = /^[1-9][0-9]{0,19}$/;
const outcomes = ["finished", "failed", "interrupted"];
const reasons = new Set((
  "finished withheld prior_result missing_weights preparation_failed unsupported provenance_mismatch " +
  "settings_mismatch reading_missing reading_stale pressure reserve disk interference unauthorized " +
  "deadline cancelled engine_exited engine_not_ready runtime_identity_lost input_unavailable input_closed " +
  "output_closed invalid_control invalid_interval invalid_capacity_comparison invalid_begin invalid_end " +
  "invalid_activity_open invalid_activity_close invalid_activity_proof invalid_scenario_work invalid_verdict " +
  "activity_still_open scenario_still_open control_during_close launch_facts_missing endpoint_missing " +
  "engine_binding_failed insufficient_started_context launch_failed cleanup_unconfirmed cleanup_deadline " +
  "recording_unconfirmed copy_failed missing_terminal check_failed usage_failed transport_failed"
).split(" "));

/** Retains only typed terminal fields. Publication identities require an acknowledgement. */
export function terminalReceipt(raw, count) {
  if (!raw || !outcomes.includes(raw.outcome) || !outcomes.includes(raw.session_outcome) ||
      !reasons.has(raw.reason) || typeof raw.cleanup_confirmed !== "boolean" ||
      typeof raw.publication_confirmed !== "boolean") return;
  const terminal = {
    outcome: raw.outcome, sessionOutcome: raw.session_outcome, reason: raw.reason,
    cleanupConfirmed: raw.cleanup_confirmed, publicationConfirmed: raw.publication_confirmed,
    scenarioRecords: [],
  };
  if (terminal.outcome === "finished" && (!terminal.cleanupConfirmed || !terminal.publicationConfirmed ||
      terminal.sessionOutcome !== "finished" || terminal.reason !== "finished")) return;
  if (!terminal.publicationConfirmed) return terminal;
  const key = raw.launch_key;
  if (!/^runner-[a-f0-9]{56}$/.test(key?.deploymentId) ||
      ![key.lifecycleGeneration, key.engineStart].every((n) => typeof n === "string" &&
        counter.test(n) && BigInt(n) <= 0xffffffffffffffffn) ||
      !id.test(raw.launch_record_id) || !Array.isArray(raw.scenario_records) ||
      raw.scenario_records.length > count || raw.scenario_records.length !== raw.scenarios) return;
  const { deploymentId, lifecycleGeneration, engineStart } = key;
  terminal.launchKey = { deploymentId, lifecycleGeneration, engineStart };
  terminal.launchRecordId = raw.launch_record_id;
  const ids = new Set([terminal.launchRecordId]);
  for (const row of raw.scenario_records) {
    if (row?.number !== ids.size || !id.test(row.record_id) || ids.has(row.record_id)) return;
    terminal.scenarioRecords.push({ number: row.number, recordId: row.record_id });
    ids.add(row.record_id);
  }
  return terminal;
}

/** Preserves complete selected lines, including orphans left before a crash.
 * A copy acknowledgement covers exact bytes, not publication or cleanup.
 */
export function collect(root, receipt, count, since) {
  const { attemptId, terminal, campaignId, planDigest } = receipt;
  const expected = new Map(terminal?.scenarioRecords.map((s) => [s.recordId, s.number]));
  if (terminal?.launchRecordId) expected.set(terminal.launchRecordId, 0);
  const selected = new Map();
  const positions = new Set();
  const identity = { suite: "WORKLOAD_SUITE_WORKLOAD_V1", campaignId, planDigest, attemptId };
  let key = terminal?.launchKey;
  let valid = true, bytes = 0;
  try {
    for (const raw of originals(since)) {
      const line = JSON.parse(raw);
      const scenario = line.memory?.scenario;
      const binding = (scenario ?? line.launch?.development?.controlled)?.workload?.identity;
      const number = scenario?.number ?? (line.launch ? 0 : undefined);
      const record = line.recordId;
      if (binding?.attemptId !== attemptId && !expected.has(record) && !selected.has(record) &&
          !(key && isDeepStrictEqual(line.key, key))) continue;
      key ??= line.key;
      if (!key || !isDeepStrictEqual(key, line.key) || !isDeepStrictEqual(binding, identity) ||
          !id.test(record) || !Number.isInteger(number) || number < 0 || number > count ||
          (scenario && !number)) {
        valid = false;
        continue;
      }
      if (expected.size && expected.get(record) !== number) valid = false;
      if (selected.has(record)) {
        if (!selected.get(record).equals(raw)) valid = false;
        continue;
      }
      if (positions.has(number) || (bytes += raw.length) > 16 * 1024 * 1024) {
        valid = false;
        continue;
      }
      positions.add(number);
      selected.set(record, raw);
    }
  } catch {
    valid = false;
  }

  if (!selected.size) return { copyVerified: false };
  const target = join(root, "records", attemptId + ".jsonl");
  const data = Buffer.concat([...selected.values()]);
  if (!existsSync(target)) publish(target, data);
  if (!bounded(target, 16 * 1024 * 1024).equals(data)) return { copyVerified: false };
  const records = [...selected].map(([recordId, raw]) => ({ recordId, sha256: digest(raw) }));
  return { records, copyVerified: valid && (!expected.size || selected.size === expected.size) };
}

export function digest(bytes) {
  return createHash("sha256").update(bytes).digest("hex");
}

export function bounded(file, cap = 1024 * 1024) {
  const fd = openSync(file, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
  try {
    const stat = fstatSync(fd);
    if (!stat.isFile() || stat.size > cap) throw Error("Invalid file");
    const bytes = Buffer.alloc(stat.size);
    let offset = 0;
    while (offset < stat.size) {
      const n = readSync(fd, bytes, offset, stat.size - offset);
      if (!n) throw Error("Short read");
      offset += n;
    }
    if (fstatSync(fd).size !== stat.size) throw Error("File changed");
    return bytes;
  } finally {
    closeSync(fd);
  }
}

export function privateDirectory(path, exclusive = false) {
  if (exclusive || !existsSync(path)) {
    mkdirSync(path, { mode: 0o700 });
    sync(dirname(path));
  }
  const stat = lstatSync(path);
  if (!stat.isDirectory() || stat.uid !== process.getuid() || (stat.mode & 0o077))
    throw Error("Expected a private directory");
}

// A durable link publishes a complete file without ever replacing an existing name.
export function publish(target, bytes) {
  const parent = dirname(target);
  const temporary = join(dirname(parent), "local", randomUUID());
  writeFileSync(temporary, bytes, { mode: 0o600, flag: "wx", flush: true });
  linkSync(temporary, target);
  sync(parent);
  unlinkSync(temporary);
}

export function sync(directory) {
  const fd = openSync(directory, constants.O_RDONLY | constants.O_DIRECTORY | constants.O_NOFOLLOW);
  try {
    fsyncSync(fd);
  } finally {
    closeSync(fd);
  }
}

function* originals(since) {
  const site = process.env.DOTCORE_TELEMETRY_DIR || join(process.env.DOTCORE_SITE_DIR, "telemetry");
  const records = join(site, "records");
  const dir = opendirSync(records);
  let remaining = 64 * 1024 * 1024, files = 0, lines = 0;
  try {
    for (let file; (file = dir.readSync());) {
      if (++files > 512) throw Error("Too many files");
      if (!/^\d{4}-\d{2}-\d{2}\.jsonl$/.test(file.name)) continue;
      const path = join(records, file.name);
      if (lstatSync(path).mtimeMs + 1000 < since) continue;
      const data = bounded(path, remaining);
      remaining -= data.length;
      let offset = 0;
      while (offset < data.length) {
        const end = data.indexOf(10, offset) + 1;
        if (!end || end - offset > 256 * 1024 || ++lines > 8192) throw Error("Invalid record boundary");
        yield data.subarray(offset, end);
        offset = end;
      }
    }
  } finally {
    dir.closeSync();
  }
}
