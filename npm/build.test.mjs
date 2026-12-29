// Offline packaging checks. The archives contain a tiny stand-in for the CLI.
import assert from "node:assert/strict";
import { execFileSync, spawn, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { once } from "node:events";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("../", import.meta.url));
const tag = "v1.2.3-rc.1";
const targets = [
  "x86_64-unknown-linux-gnu", "x86_64-unknown-linux-musl",
  "aarch64-unknown-linux-gnu", "aarch64-unknown-linux-musl",
  "x86_64-apple-darwin", "aarch64-apple-darwin", "x86_64-pc-windows-msvc",
];

function fixture(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "korg packages "));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const out = path.join(dir, "dist");
  const build = (version = tag, assets = dir) => spawnSync(process.execPath, [
    path.join(root, "npm/build.mjs"), version, "--assets", assets, "--out", out,
  ], { encoding: "utf8" });
  return { dir, out, build };
}

test("missing and incorrect checksums leave the previous build in place", (t) => {
  const { dir, out, build } = fixture(t);
  fs.mkdirSync(out);
  const keep = path.join(out, "previous");
  fs.writeFileSync(keep, "keep");
  assert.match(build().stderr, /refusing to overwrite/);
  fs.writeFileSync(path.join(out, ".korg-npm-dist"), "unrelated");
  assert.match(build().stderr, /refusing to overwrite/);
  fs.writeFileSync(path.join(out, ".korg-npm-dist"), "created by npm/build.mjs; safe to delete and overwrite\n");
  const inputs = path.join(out, "..archives");
  fs.mkdirSync(inputs);
  assert.match(build(tag, inputs).stderr, /--assets must be outside/);
  const first = path.join(dir, `korg-${tag}-${targets[0]}.tar.gz`);
  fs.writeFileSync(first, "bad archive");
  assert.match(build().stderr, /missing checksum/);
  fs.writeFileSync(`${first}.sha256`, "0".repeat(64));
  assert.match(build().stderr, /checksum mismatch/);
  assert.match(build("v1.2.3/extra").stderr, /unexpected argument/);
  assert.equal(fs.readFileSync(keep, "utf8"), "keep");
});

test("the output directory cannot be a symbolic link", { skip: process.platform === "win32" }, (t) => {
  const { dir, out, build } = fixture(t);
  const elsewhere = path.join(dir, "elsewhere");
  fs.mkdirSync(elsewhere);
  fs.symlinkSync(elsewhere, out);
  assert.match(build().stderr, /directory without symlinks/);
  assert.equal(fs.realpathSync(out), fs.realpathSync(elsewhere));
});

test("build all packages, render installer checksums and run the launcher", {
  skip: !["linux", "darwin"].includes(process.platform) || !["x64", "arm64"].includes(process.arch),
  timeout: 30_000,
}, async (t) => {
  const { dir, out, build } = fixture(t);
  fs.writeFileSync(path.join(dir, "korg"), `#!/usr/bin/env node
if (process.argv[2] === "--wait") {
  process.on("SIGTERM", () => process.exit(130));
  setTimeout(() => process.exit(1), 5000);
  console.log("ready");
} else console.log(JSON.stringify(process.argv.slice(2)));
`);
  fs.copyFileSync(path.join(dir, "korg"), path.join(dir, "korg.exe"));
  const sums = new Map();
  for (const target of targets) {
    const windows = target.endsWith("msvc");
    fs.writeFileSync(path.join(dir, "target"), target);
    const asset = `korg-${tag}-${target}.${windows ? "zip" : "tar.gz"}`;
    if (windows) execFileSync("python3", ["-m", "zipfile", "-c", asset, "korg.exe"], { cwd: dir });
    else execFileSync("tar", ["-czf", asset, "korg", "target"], { cwd: dir });
    const archive = path.join(dir, asset);
    const sum = createHash("sha256").update(fs.readFileSync(archive)).digest("hex");
    fs.writeFileSync(`${archive}.sha256`, `${sum}  ${asset}\n`);
    sums.set(target, sum);
  }
  const result = build();
  assert.equal(result.status, 0, result.stderr);
  const read = (file) => JSON.parse(fs.readFileSync(file, "utf8"));
  const launcher = read(path.join(out, "korg/package.json"));
  assert.equal(launcher.version, tag.slice(1));
  assert.equal(Object.keys(launcher.optionalDependencies).length, targets.length);
  const scope = path.join(out, "node_modules/@archhaze24");
  fs.mkdirSync(scope, { recursive: true });
  for (const [name, version] of Object.entries(launcher.optionalDependencies)) {
    const pkg = path.join(out, path.basename(name));
    const metadata = read(path.join(pkg, "package.json"));
    assert.equal(metadata.name, name);
    assert.equal(metadata.version, version);
    const exe = metadata.os[0] === "win32" ? "korg.exe" : "korg";
    fs.accessSync(path.join(pkg, "bin", exe), fs.constants.X_OK);
    fs.symlinkSync(pkg, path.join(scope, path.basename(name)));
  }
  const installers = path.join(dir, "installers");
  execFileSync("bash", [path.join(root, ".github/scripts/render-packaging.sh"), tag, dir, installers]);
  const scoop = read(path.join(installers, "korg.json"));
  assert.equal(scoop.architecture["64bit"].hash, sums.get("x86_64-pc-windows-msvc"));
  const brew = fs.readFileSync(path.join(installers, "korg.rb"), "utf8");
  for (const [target, sum] of sums) {
    if (target.endsWith("musl") || target.endsWith("darwin")) {
      assert.ok(brew.includes(`${target}.tar.gz"\n      sha256 "${sum}"`));
    }
  }
  const bin = path.join(out, "korg/bin/korg.js");
  const args = ["fakes", "-s", "music with spaces"];
  assert.deepEqual(JSON.parse(execFileSync(process.execPath, [bin, ...args])), args);
  const child = spawn(process.execPath, [bin, "--wait"], { stdio: ["ignore", "pipe", "inherit"] });
  const exit = once(child, "exit");
  await once(child.stdout, "data");
  child.kill("SIGTERM");
  assert.deepEqual(await exit, [130, null]);
});
