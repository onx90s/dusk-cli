#!/usr/bin/env node
import { createHash } from "node:crypto";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const pkgRoot = path.resolve(__dirname, "..");
const vendorDir = path.join(__dirname, "vendor");
const isWindows = process.platform === "win32";
const binName = isWindows ? "dusk.exe" : "dusk";
const destBin = path.join(vendorDir, binName);

const REPO_URL = "https://github.com/onx90s/dusk-cli";
const RELEASES_BASE = (process.env.DUSK_RELEASES_URL || `${REPO_URL}/releases`).replace(/\/+$/, "");

if (process.env.DUSK_SKIP_DOWNLOAD === "1") {
  console.log("[dusk] DUSK_SKIP_DOWNLOAD=1 set; skipping binary download.");
  process.exit(0);
}

function candidateTargets() {
  const { platform, arch } = process;
  if (platform === "linux") {
    if (arch === "x64") return ["x86_64-unknown-linux-musl", "x86_64-unknown-linux-gnu"];
    if (arch === "arm64") return ["aarch64-unknown-linux-musl", "aarch64-unknown-linux-gnu"];
    if (arch === "arm") return ["armv7-unknown-linux-musleabihf"];
  } else if (platform === "darwin") {
    if (arch === "arm64") return ["aarch64-apple-darwin"];
    if (arch === "x64") return ["x86_64-apple-darwin"];
  } else if (platform === "win32") {
    if (arch === "x64") return ["x86_64-pc-windows-msvc"];
    if (arch === "arm64") return ["aarch64-pc-windows-msvc"];
  }
  return [];
}

function parseSha256Sums(text) {
  const map = new Map();
  for (const rawLine of text.split(/\r?\n/)) {
    const match = rawLine.trim().match(/^([0-9a-fA-F]{64})\s+\*?(\S+)$/);
    if (match) {
      map.set(match[2], match[1].toLowerCase());
    }
  }
  return map;
}

async function fetchBuffer(url) {
  const res = await fetch(url, {
    redirect: "follow",
    headers: { "user-agent": "@onx90s/dusk-cli-installer" },
  });
  if (!res.ok) {
    throw new Error(`HTTP ${res.status} for ${url}`);
  }
  return Buffer.from(await res.arrayBuffer());
}

function sha256Hex(buffer) {
  return createHash("sha256").update(buffer).digest("hex").toLowerCase();
}

function extractArchive(archivePath, outDir) {
  fs.mkdirSync(outDir, { recursive: true });
  if (archivePath.endsWith(".zip")) {
    const res = isWindows
      ? spawnSync(
          "powershell",
          [
            "-NoProfile",
            "-Command",
            `Expand-Archive -LiteralPath '${archivePath.replace(/'/g, "''")}' -DestinationPath '${outDir.replace(/'/g, "''")}' -Force`,
          ],
          { stdio: "inherit" }
        )
      : spawnSync("unzip", ["-oq", archivePath, "-d", outDir], { stdio: "inherit" });
    if (res.status !== 0) {
      throw new Error(`Failed to extract ${archivePath}`);
    }
    return;
  }
  const res = spawnSync("tar", ["-xzf", archivePath, "-C", outDir], { stdio: "inherit" });
  if (res.status !== 0) {
    throw new Error(`Failed to extract ${archivePath} with tar`);
  }
}

function findFileRecursive(dir, filename) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      const found = findFileRecursive(full, filename);
      if (found) return found;
    } else if (entry.isFile() && entry.name === filename) {
      return full;
    }
  }
  return null;
}

async function tryDownloadPrebuilt() {
  const targets = candidateTargets();
  if (targets.length === 0) {
    console.warn(`[dusk] No prebuilt release target for ${process.platform}/${process.arch}.`);
    return false;
  }

  const pinnedVersion = process.env.DUSK_VERSION?.trim();
  const sumsUrls = pinnedVersion
    ? [`${RELEASES_BASE}/download/v${pinnedVersion.replace(/^v/, "")}/SHA256SUMS`]
    : [`${RELEASES_BASE}/latest/download/SHA256SUMS`];

  let sumsText = null;
  let usedSumsUrl = null;
  for (const url of sumsUrls) {
    try {
      sumsText = (await fetchBuffer(url)).toString("utf8");
      usedSumsUrl = url;
      break;
    } catch {
      // Try next URL or fall back to cargo build.
    }
  }

  if (!sumsText) {
    console.warn(`[dusk] No GitHub release SHA256SUMS found at ${sumsUrls[0]}.`);
    return false;
  }

  const sums = parseSha256Sums(sumsText);
  const ext = isWindows ? ".zip" : ".tar.gz";

  let chosenArchive = null;
  let chosenTarget = null;
  for (const target of targets) {
    const suffix = `-${target}${ext}`;
    for (const name of sums.keys()) {
      if (name.startsWith("dusk-v") && name.endsWith(suffix)) {
        chosenArchive = name;
        chosenTarget = target;
        break;
      }
    }
    if (chosenArchive) break;
  }

  if (!chosenArchive || !chosenTarget) {
    console.warn(`[dusk] Release at ${usedSumsUrl} has no archive for ${targets.join(", ")}.`);
    return false;
  }

  const tag = chosenArchive.slice("dusk-".length, chosenArchive.length - `-${chosenTarget}${ext}`.length);
  const archiveUrl = `${RELEASES_BASE}/download/${tag}/${chosenArchive}`;
  console.log(`[dusk] Downloading ${chosenArchive} from ${archiveUrl} ...`);

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "dusk-npm-install-"));
  try {
    const archiveBuf = await fetchBuffer(archiveUrl);
    const actualHash = sha256Hex(archiveBuf);
    const expectedHash = sums.get(chosenArchive);
    if (actualHash !== expectedHash) {
      throw new Error(`Checksum mismatch for ${chosenArchive}: expected ${expectedHash}, got ${actualHash}`);
    }

    const archivePath = path.join(tmpDir, chosenArchive);
    fs.writeFileSync(archivePath, archiveBuf);
    const unpackDir = path.join(tmpDir, "unpacked");
    extractArchive(archivePath, unpackDir);

    const extractedBin = findFileRecursive(unpackDir, binName);
    if (!extractedBin) {
      throw new Error(`Archive ${chosenArchive} did not contain ${binName}`);
    }

    fs.mkdirSync(vendorDir, { recursive: true });
    fs.copyFileSync(extractedBin, destBin);
    if (!isWindows) {
      fs.chmodSync(destBin, 0o755);
    }
    console.log(`[dusk] Installed dusk ${tag} (${chosenTarget}) to ${destBin}`);
    return true;
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

function tryCargoFallback() {
  const cargoCheck = spawnSync("cargo", ["--version"], { stdio: "ignore" });
  if (cargoCheck.status !== 0) {
    return false;
  }

  console.log("[dusk] Falling back to building from source with cargo (onx-native)...");
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "dusk-cargo-install-"));
  try {
    const hasLocalCargo = fs.existsSync(path.join(pkgRoot, "Cargo.toml"));
    let builtBin = null;

    if (hasLocalCargo) {
      const targetDir = path.join(tmpDir, "target");
      const res = spawnSync(
        "cargo",
        [
          "build",
          "--locked",
          "--release",
          "-p",
          "pi-coding-agent",
          "--bin",
          "dusk",
          "--features",
          "onx-native",
          "--target-dir",
          targetDir,
        ],
        { cwd: pkgRoot, stdio: "inherit" }
      );
      if (res.status !== 0) return false;
      builtBin = path.join(targetDir, "release", binName);
    } else {
      const res = spawnSync(
        "cargo",
        [
          "install",
          "--locked",
          "--git",
          REPO_URL,
          "--bin",
          "dusk",
          "--features",
          "onx-native",
          "--root",
          tmpDir,
          "pi-coding-agent",
        ],
        { stdio: "inherit" }
      );
      if (res.status !== 0) return false;
      builtBin = path.join(tmpDir, "bin", binName);
    }

    if (!builtBin || !fs.existsSync(builtBin)) {
      return false;
    }

    fs.mkdirSync(vendorDir, { recursive: true });
    fs.copyFileSync(builtBin, destBin);
    if (!isWindows) {
      fs.chmodSync(destBin, 0o755);
    }
    console.log(`[dusk] Built and installed dusk to ${destBin}`);
    return true;
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

async function main() {
  if (await tryDownloadPrebuilt()) {
    return;
  }
  if (process.env.DUSK_BUILD_FROM_SOURCE === "1" && tryCargoFallback()) {
    return;
  }
  console.error(
    `[dusk] Could not download a prebuilt binary for ${process.platform}/${process.arch} from ${RELEASES_BASE}.\n` +
      `Supported prebuilt targets: Linux (x64, arm64, armv7), macOS (arm64, x64), Windows (x64, arm64).\n` +
      `Check available releases at: ${REPO_URL}/releases\n` +
      `(To opt into compiling from source locally with Rust, rerun with DUSK_BUILD_FROM_SOURCE=1.)`
  );
  process.exit(1);
}

main().catch((err) => {
  console.error(`[dusk] Installation failed: ${err.message}`);
  process.exit(1);
});
