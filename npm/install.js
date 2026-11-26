#!/usr/bin/env node
"use strict";

const crypto = require("crypto");
const fs = require("fs");
const path = require("path");

const pkg = require("./package.json");
const VERSION = pkg.version;
const BASE =
  process.env.PALICODE_RELEASE_BASE ||
  `https://github.com/PakshalGada/palicode/releases/download/v${VERSION}`;

function targetName() {
  const platform = process.platform;
  const arch = process.arch;
  const targets = {
    "linux-x64": "x86_64-unknown-linux-gnu",
    "linux-arm64": "aarch64-unknown-linux-gnu",
    "darwin-x64": "x86_64-apple-darwin",
    "darwin-arm64": "aarch64-apple-darwin",
    "win32-x64": "x86_64-pc-windows-msvc",
    "win32-arm64": "aarch64-pc-windows-msvc",
  };
  const target = targets[`${platform}-${arch}`];
  if (!target) {
    throw new Error(`no prebuilt palicode binary for ${platform}/${arch}`);
  }
  return process.platform === "win32" ? `palicode-${target}.exe` : `palicode-${target}`;
}

function indexAssetName(asset) {
  return asset.replace(/^palicode-/, "palicode-index-");
}

async function download(url) {
  const response = await fetch(url, {
    headers: { "user-agent": `palicode-npm/${VERSION}` },
    redirect: "follow",
  });
  if (!response.ok) {
    throw new Error(`download failed ${response.status}: ${url}`);
  }
  return Buffer.from(await response.arrayBuffer());
}

async function installAsset(asset, dest) {
  console.log(`palicode: downloading ${asset}`);
  const [binary, checksumText] = await Promise.all([
    download(`${BASE}/${asset}`),
    download(`${BASE}/${asset}.sha256`).then((buffer) => buffer.toString("utf8")),
  ]);
  const expected = checksumText.trim().split(/\s+/)[0].toLowerCase();
  const actual = crypto.createHash("sha256").update(binary).digest("hex");
  if (!/^[0-9a-f]{64}$/.test(expected) || expected !== actual) {
    throw new Error(`checksum mismatch for ${asset}: expected ${expected}, got ${actual}`);
  }
  fs.writeFileSync(dest, binary);
  if (process.platform !== "win32") fs.chmodSync(dest, 0o755);
  console.log(`palicode: installed ${dest}`);
}

async function main() {
  const binDir = path.join(__dirname, "bin");
  const asset = targetName();
  const exe = process.platform === "win32" ? ".exe" : "";
  const dest = path.join(binDir, `palicode${exe}`);
  const indexDest = path.join(binDir, `palicode-index${exe}`);

  if (process.env.PALICODE_SKIP_DOWNLOAD === "1") {
    console.log("palicode: download skipped by PALICODE_SKIP_DOWNLOAD");
    return;
  }
  if (process.env.PALICODE_NPM_BINARY) {
    fs.mkdirSync(binDir, { recursive: true });
    fs.copyFileSync(process.env.PALICODE_NPM_BINARY, dest);
    if (process.platform !== "win32") fs.chmodSync(dest, 0o755);
    console.log(`palicode: installed local binary from ${process.env.PALICODE_NPM_BINARY}`);
    if (process.env.PALICODE_NPM_INDEX_BINARY) {
      fs.copyFileSync(process.env.PALICODE_NPM_INDEX_BINARY, indexDest);
      if (process.platform !== "win32") fs.chmodSync(indexDest, 0o755);
      console.log(
        `palicode: installed local index binary from ${process.env.PALICODE_NPM_INDEX_BINARY}`,
      );
    }
    return;
  }

  fs.mkdirSync(binDir, { recursive: true });
  await installAsset(asset, dest);
  try {
    await installAsset(indexAssetName(asset), indexDest);
  } catch (error) {
    console.warn(
      `palicode: palicode-index was not installed (${error.message}); repo map commands are disabled`,
    );
  }
}

main().catch((error) => {
  console.error(`palicode install failed: ${error.message}`);
  process.exit(1);
});
