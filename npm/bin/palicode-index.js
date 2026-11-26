#!/usr/bin/env node
"use strict";

const { spawnSync } = require("child_process");
const path = require("path");

const binary = path.join(
  __dirname,
  process.platform === "win32" ? "palicode-index.exe" : "palicode-index",
);
const result = spawnSync(binary, process.argv.slice(2), { stdio: "inherit" });

if (result.error) {
  if (result.error.code === "ENOENT") {
    console.error("palicode-index binary is missing; reinstall the npm package");
  } else {
    console.error(`palicode-index failed to start: ${result.error.message}`);
  }
  process.exit(1);
}
process.exit(result.status === null ? 1 : result.status);
