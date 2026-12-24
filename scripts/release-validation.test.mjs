import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { mkdtemp, readdir, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { validateReleaseAssets } from "./validate-release-assets.mjs";

test("draft publication checks the uploaded bytes, platform packages and signatures", async t => {
  const directory = await mkdtemp(join(tmpdir(), "aipass-release-metadata-"));
  t.after(() => rm(directory, { recursive: true, force: true }));
  const context = { repository: "backrunner/aipass", tag: "v1.2.3", version: "1.2.3" };
  const manifest = { version: context.version, platforms: {} };
  const write = (name, text) => writeFile(join(directory, name), text);
  for (const name of ["AIPass-macOS-1.2.3.dmg", "aipass-cli-linux.tar.gz", "aipass-cli-macos.tar.gz", "aipass-cli-windows.zip", "aipass-edge-extension.zip"]) {
    await write(name, name);
  }
  async function addPlatform(platform, name) {
    const signature = `signature for ${name}`;
    await write(name, name);
    await write(`${name}.sig`, signature + "\n");
    manifest.platforms[platform] = { signature, url: `https://github.com/backrunner/aipass/releases/download/v1.2.3/${name}` };
  }
  for (const arch of ["aarch64", "x86_64"]) {
    await addPlatform(`darwin-${arch}`, "AIPass.app.tar.gz");
    await addPlatform(`darwin-${arch}-app`, "AIPass.app.tar.gz");
    await addPlatform(`darwin-native-${arch}`, "AIPass.app.tar.gz");
    for (const ext of ["AppImage", "deb", "rpm"]) {
      const file = `AIPass-Linux-${arch}-1.2.3.${ext}`;
      await addPlatform(`linux-${arch}-${ext.toLowerCase()}`, file);
      await addPlatform(`linux-native-${arch}-${ext.toLowerCase()}`, file);
    }
  }
  async function stagedAssets() {
    await write("latest.json", JSON.stringify(manifest));
    execFileSync(process.execPath, ["scripts/release-metadata.mjs", directory]);
    return Promise.all((await readdir(directory)).map(async name => {
      const digest = createHash("sha256").update(await readFile(join(directory, name))).digest("hex");
      return { name, digest: `sha256:${digest}` };
    }));
  }
  const assets = await stagedAssets();
  await validateReleaseAssets(directory, assets, context);
  const changed = assets.map(asset => asset.name === "aipass-sbom.cdx.json" ? { ...asset, digest: "changed" } : asset);
  await assert.rejects(validateReleaseAssets(directory, changed, context), /digest differs.*sbom/);
  await assert.rejects(validateReleaseAssets(directory, [...assets, { name: "old-installer" }], context), /missing from SHA256SUMS/);
  await write("latest.json", "{}");
  await assert.rejects(validateReleaseAssets(directory, assets, context), /latest.json differs/);
  manifest.platforms["linux-x86_64-rpm"] = manifest.platforms["linux-aarch64-rpm"];
  await assert.rejects(validateReleaseAssets(directory, await stagedAssets(), context), /Wrong package URL/);
  delete manifest.platforms["darwin-aarch64-app"];
  await assert.rejects(validateReleaseAssets(directory, await stagedAssets(), context), /Missing updater platform/);
});
