// Usage: npm run updater:endpoint -- <owner/repo>
// Rewrites src-tauri/tauri.conf.json plugins.updater.endpoints to the stable
// GitHub Releases latest.json URL. Keeps the signed pubkey untouched.
import { readFileSync, writeFileSync } from "node:fs";
import { resolve, dirname } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const confPath = resolve(here, "../src-tauri/tauri.conf.json");

const repo = process.argv[2];
const validRepo =
  typeof repo === "string" &&
  /^[\w.-]+\/[\w.-]+$/.test(repo) &&
  !repo.split("/").some((part) => part === "." || part === "..");
if (!validRepo) {
  console.error("Usage: npm run updater:endpoint -- <owner/repo>");
  process.exit(1);
}

const raw = readFileSync(confPath, "utf-8");
const conf = JSON.parse(raw);
conf.plugins ??= {};
conf.plugins.updater ??= { active: true };
conf.plugins.updater.endpoints = [
  `https://github.com/${repo}/releases/latest/download/latest.json`,
];
// Tauri v2 updater config only recognizes pubkey/endpoints/windows.installMode
// (the old v1 dialog/stableOnly keys are gone; updates are notify-only in the UI).
writeFileSync(confPath, JSON.stringify(conf, null, 2) + "\n");
console.log(`updater endpoint → ${conf.plugins.updater.endpoints[0]}`);
