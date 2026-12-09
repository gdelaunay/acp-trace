// CI (release.yml): package the built binary for one target and attach it to
// the tag release, on the current forge — Forgejo (Gitea API) or GitHub
// (REST + uploads). Both provide the same context (GITHUB_SERVER_URL,
// GITHUB_REPOSITORY, GITHUB_REF_NAME, GITHUB_TOKEN); server_url tells them
// apart.
//
//   node scripts/release.mjs --target x86_64-unknown-linux-musl
//
// Archive: dist/acp-trace-<version>-<target>.zip, with the binary, the
// manifest, the READMEs and the license. Idempotent: the release is created
// if absent (a race between matrix jobs is resolved by re-reading), and an
// asset with the same name is replaced (a tag re-run).

import { spawnSync } from "node:child_process";
import { cpSync, existsSync, mkdirSync, readFileSync, rmSync } from "node:fs";
import { basename, dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const FILES = ["acp-extension.json", "README.md", "README.fr.md", "LICENSE"];

const arg = (name) => {
  const i = process.argv.indexOf(name);
  return i > -1 ? process.argv[i + 1] : null;
};
const target = arg("--target");
const server = process.env.GITHUB_SERVER_URL || "https://github.com";
const repo = process.env.GITHUB_REPOSITORY;
const tag = process.env.GITHUB_REF_NAME;
const token = process.env.GITHUB_TOKEN;
if (!target || !repo || !tag || !token) {
  console.error("Missing context (--target, GITHUB_REPOSITORY, GITHUB_REF_NAME, GITHUB_TOKEN).");
  process.exit(1);
}

const version = /^version = "([^"]+)"/m.exec(readFileSync(join(ROOT, "Cargo.toml"), "utf8"))?.[1];
if (!version) throw new Error("Version not found in Cargo.toml.");

const exe = target.includes("windows") ? ".exe" : "";
const binary = join(ROOT, "target", target, "release", `acp-trace${exe}`);
if (!existsSync(binary)) {
  throw new Error(`Missing binary: ${binary} (cargo build --release --target ${target}).`);
}

const stage = `acp-trace-${version}-${target}`;
const dir = join(ROOT, "dist", stage);
const archive = `${stage}.zip`;
const zip = join(ROOT, "dist", archive);
rmSync(dir, { recursive: true, force: true });
mkdirSync(dir, { recursive: true });
cpSync(binary, join(dir, `acp-trace${exe}`));
for (const file of FILES) cpSync(join(ROOT, file), join(dir, file));
zipDir(dir, zip);

const github = server.includes("github.com");
const base = github ? "https://api.github.com" : `${server}/api/v1`;
const headers = {
  authorization: `token ${token}`,
  accept: "application/json",
};
const api = (path, options = {}) =>
  fetch(`${base}${path}`, { ...options, headers: { ...headers, ...options.headers } });

// Release for the tag: create it if absent. Two matrix jobs may create it at
// the same time — a creation conflict is resolved by re-reading.
let release;
const found = await api(`/repos/${repo}/releases/tags/${encodeURIComponent(tag)}`);
if (found.ok) {
  release = await found.json();
} else {
  const created = await api(`/repos/${repo}/releases`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ tag_name: tag, name: tag }),
  });
  if (created.ok) {
    release = await created.json();
  } else {
    const retry = await api(`/repos/${repo}/releases/tags/${encodeURIComponent(tag)}`);
    if (!retry.ok) throw new Error(`Cannot create release: ${created.status} ${await created.text()}`);
    release = await retry.json();
  }
}
console.log(`Release ${tag}: id ${release.id} (${github ? "GitHub" : "Forgejo"}).`);

// Asset with the same name (tag re-run): delete before uploading again.
const listed = await api(`/repos/${repo}/releases/${release.id}/assets?per_page=100`);
const assets = await listed.json();
for (const asset of Array.isArray(assets) ? assets : []) {
  if (asset.name !== archive) continue;
  const path = github
    ? `/repos/${repo}/releases/assets/${asset.id}`
    : `/repos/${repo}/releases/${release.id}/assets/${asset.id}`;
  const deleted = await api(path, { method: "DELETE" });
  if (!deleted.ok) throw new Error(`Cannot delete ${archive}: ${deleted.status} ${await deleted.text()}`);
  console.log(`Replaced existing ${archive}.`);
}

const bytes = readFileSync(zip);
let uploaded;
if (github) {
  uploaded = await fetch(
    `https://uploads.github.com/repos/${repo}/releases/${release.id}/assets?name=${encodeURIComponent(archive)}`,
    {
      method: "POST",
      headers: { ...headers, "content-type": "application/octet-stream" },
      body: bytes,
    },
  );
} else {
  // Gitea API: multipart, field "attachment".
  const form = new FormData();
  form.append("attachment", new Blob([bytes]), archive);
  uploaded = await api(`/repos/${repo}/releases/${release.id}/assets`, { method: "POST", body: form });
}
if (!uploaded.ok) throw new Error(`Cannot upload ${archive}: ${uploaded.status} ${await uploaded.text()}`);
console.log(`Attached ${archive} (${bytes.length} bytes) to ${tag}.`);

function zipDir(dir, zip) {
  rmSync(zip, { force: true });
  if (process.platform === "win32") {
    const q = (s) => `'${s.replace(/'/g, "''")}'`;
    const r = spawnSync(
      "powershell.exe",
      ["-NoProfile", "-NonInteractive", "-Command", `Compress-Archive -LiteralPath ${q(dir)} -DestinationPath ${q(zip)} -Force`],
      { encoding: "utf8" },
    );
    if (r.status !== 0) throw new Error(`Compress-Archive: ${r.stderr || r.stdout}`);
  } else {
    const r = spawnSync("zip", ["-r", "-q", zip, basename(dir)], { cwd: dirname(dir), encoding: "utf8" });
    if (r.status !== 0) throw new Error(`zip: ${r.stderr || r.stdout} (zip installed?)`);
  }
}
