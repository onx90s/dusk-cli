#!/usr/bin/env node
"use strict";

const { spawn } = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");

const binName = process.platform === "win32" ? "dusk.exe" : "dusk";
const binPath = path.resolve(__dirname, "..", "vendor", binName);

if (!fs.existsSync(binPath)) {
  const installer = path.resolve(__dirname, "..", "install.mjs");
  console.error(
    `[dusk] Native binary not found at ${binPath}.\n` +
      `Run: node "${installer}"\n` +
      `Or reinstall without --ignore-scripts: npm install -g https://github.com/onx90s/dusk-cli/releases/latest/download/dusk-cli.tgz`
  );
  process.exit(1);
}

const child = spawn(binPath, process.argv.slice(2), { stdio: "inherit" });

// Let the interactive TUI handle Ctrl+C directly; forward termination signals.
process.on("SIGINT", () => {});
process.on("SIGTERM", () => {
  try {
    child.kill("SIGTERM");
  } catch {}
});
process.on("SIGHUP", () => {
  try {
    child.kill("SIGHUP");
  } catch {}
});

child.on("error", (err) => {
  console.error(`[dusk] Failed to execute ${binPath}: ${err.message}`);
  process.exit(1);
});

child.on("exit", (code, signal) => {
  if (signal) {
    process.kill(process.pid, signal);
  } else {
    process.exit(code ?? 0);
  }
});
