import { execFileSync } from "node:child_process";
import { accessSync, constants, lstatSync, readFileSync, statfsSync, statSync } from "node:fs";
import { dirname, isAbsolute, resolve } from "node:path";
import { isDeepStrictEqual } from "node:util";
import { bounded } from "./evidence.mjs";

/** Checks the external owner's current authorization and independently samples capacity.
 * The launch owner still checks resolved settings and memory immediately before creation.
 */
export function preflight({ root, subset, permit }, { limits, expected }) {
  const platform = process.platform + "/" + (process.arch === "x64" ? "amd64" : process.arch);
  if (expected.platform !== platform) return { reason: "settings_mismatch" };
  let approval;
  try {
    approval = JSON.parse(bounded(permit, 65536));
  } catch {
    return { reason: "unauthorized" };
  }
  const { exclusive, weightsReady, expiresAtMs, ...approved } = approval;
  if (!isDeepStrictEqual(approved, subset) || !Number.isSafeInteger(expiresAtMs) || expiresAtMs <= Date.now())
    return { reason: "unauthorized" };
  if (exclusive !== true) return { reason: "interference" };
  if (weightsReady !== true) return { reason: "missing_weights" };

  const start = performance.now();
  try {
    const reading = process.platform === "darwin" ? apple() : linux(limits);
    const volumes = [root, siteVolume(process.env.DOTCORE_SITE_DIR), process.env.DOTCORE_CACHE_DIR];
    const available = volumes.map((path) => {
      if (!isAbsolute(path) || !statSync(path).isDirectory()) throw Error("Invalid disk path");
      accessSync(path, constants.W_OK | constants.X_OK);
      const stat = statfsSync(path, { bigint: true });
      return stat.bavail * stat.bsize;
    });
    reading.diskFreeBytes = String(available.reduce((a, b) => a < b ? a : b));
    reading.ageMs = Math.ceil(performance.now() - start);
    if (Date.now() >= expiresAtMs) return { reading, reason: "unauthorized" };
    if (reading.ageMs > limits.maxAgeMs) return { reading, reason: "reading_stale" };
    if (limits.requireNormalPressure && !reading.pressure) return { reading, reason: "reading_missing" };
    if (reading.pressure && reading.pressure !== "normal") return { reading, reason: "pressure" };
    for (const [key, min] of [
      ["hostAvailableBytes", limits.minHostAvailableBytes], ["strictFreeBytes", limits.minStrictFreeBytes],
      ["deviceFreeBytes", limits.minDeviceFreeBytes], ["diskFreeBytes", limits.minDiskFreeBytes],
    ]) {
      if (min === undefined) continue;
      if (reading[key] === undefined) return { reading, reason: "reading_missing" };
      if (BigInt(reading[key]) < BigInt(min)) return { reading, reason: key === "diskFreeBytes" ? "disk" : "reserve" };
    }
    return { reading };
  } catch (error) {
    return { reason: error.message === "interference" ? "interference" : "reading_missing" };
  }
}

// Before the first recording, only the site may not exist. Stop at a symlink
// so a dangling target fails the directory check rather than selecting its parent.
function siteVolume(site) {
  if (!isAbsolute(site) || site.split("/").includes("..")) throw Error("Invalid site path");
  let path = resolve(site);
  for (;;) {
    try {
      lstatSync(path);
      return path;
    } catch (error) {
      if (error.code !== "ENOENT" || path === "/") throw error;
      path = dirname(path);
    }
  }
}

function linux(limits) {
  const query = (field) => command("nvidia-smi", ["--id=0", "--format=csv,noheader,nounits", "--query-" + field]);
  if (query("compute-apps=pid")) throw Error("interference");
  const meminfo = readFileSync("/proc/meminfo", "utf8");
  const reading = {
    hostAvailableBytes: String(BigInt(/^MemAvailable:\s+(\d+) kB$/m.exec(meminfo)[1]) * 1024n),
    strictFreeBytes: String(BigInt(/^MemFree:\s+(\d+) kB$/m.exec(meminfo)[1]) * 1024n),
  };
  if (limits.minDeviceFreeBytes !== undefined) {
    const mib = query("gpu=memory.free");
    if (!/^\d+$/.test(mib)) throw Error("Invalid free memory");
    reading.deviceFreeBytes = String(BigInt(mib) * 1048576n);
  }
  return reading;
}

function apple() {
  const pressure = { 1: "normal", 2: "warning", 4: "critical" }[command("sysctl", ["-n", "kern.memorystatus_vm_pressure_level"])];
  return { pressure, ...appleMemory(command("vm_stat", [])) };
}

/** Reads byte counts from vm_stat. Its free count already excludes speculative pages. */
export function appleMemory(stats) {
  const pageSize = BigInt(/page size of (\d+) bytes/.exec(stats)?.[1] ?? 0);
  if (pageSize <= 0n) throw Error("Invalid page size");
  const free = BigInt(/Pages free:\s+(\d+)/.exec(stats)[1]);
  const inactive = BigInt(/Pages inactive:\s+(\d+)/.exec(stats)[1]);
  return {
    strictFreeBytes: String(free * pageSize),
    hostAvailableBytes: String((free + inactive) * pageSize),
  };
}

function command(name, args) {
  return execFileSync(name, args, {
    timeout: 5000, killSignal: "SIGKILL", maxBuffer: 65536, encoding: "utf8", stdio: ["ignore", "pipe", "ignore"],
  }).trim();
}
