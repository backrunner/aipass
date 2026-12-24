import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { readFile } from "node:fs/promises";
import { join } from "node:path";

/** Check the staged files against GitHub's digests before opening a draft to users. */
export async function validateReleaseAssets(directory, assets, { repository, tag, version }) {
  const uploaded = new Map(assets.map(asset => [asset.name, asset.digest]));
  assert.equal(uploaded.size, assets.length, "Duplicate uploaded asset name");
  const checksums = await readFile(join(directory, "SHA256SUMS"), "utf8");
  const sha256 = bytes => createHash("sha256").update(bytes).digest("hex");
  assert.equal(uploaded.get("SHA256SUMS"), `sha256:${sha256(checksums)}`, "Uploaded SHA256SUMS differs");
  const checked = new Set(["SHA256SUMS"]);
  for (const line of checksums.trimEnd().split("\n")) {
    const match = /^([a-f0-9]{64})  ([^/\\\r\n]+)$/.exec(line);
    assert.ok(match, "Invalid SHA256SUMS line");
    const [, digest, name] = match;
    assert.ok(!checked.has(name), `Duplicate checksum for ${name}`);
    assert.equal(uploaded.get(name), `sha256:${digest}`, `Uploaded digest differs for ${name}`);
    checked.add(name);
  }
  assert.equal(checked.size, uploaded.size, "An uploaded asset is missing from SHA256SUMS");
  for (const name of [
    "aipass-sbom.cdx.json", "aipass-edge-extension.zip", "aipass-cli-linux.tar.gz",
    "aipass-cli-macos.tar.gz", "aipass-cli-windows.zip", `AIPass-macOS-${version}.dmg`,
  ]) assert.ok(checked.has(name), `Missing release asset ${name}`);

  const manifestBytes = await readFile(join(directory, "latest.json"));
  assert.equal(uploaded.get("latest.json"), `sha256:${sha256(manifestBytes)}`, "Uploaded latest.json differs");
  const manifest = JSON.parse(manifestBytes);
  assert.equal(manifest.version, version, "Updater version differs");
  const packages = new Map();
  for (const arch of ["aarch64", "x86_64"]) {
    packages.set(`darwin-${arch}`, "AIPass.app.tar.gz");
    packages.set(`darwin-${arch}-app`, "AIPass.app.tar.gz");
    packages.set(`darwin-native-${arch}`, "AIPass.app.tar.gz");
    for (const extension of ["AppImage", "deb", "rpm"]) {
      const file = `AIPass-Linux-${arch}-${version}.${extension}`;
      packages.set(`linux-${arch}-${extension.toLowerCase()}`, file);
      packages.set(`linux-native-${arch}-${extension.toLowerCase()}`, file);
    }
  }
  for (const platform of packages.keys()) assert.ok(manifest.platforms?.[platform], `Missing updater platform ${platform}`);
  for (const [platform, entry] of Object.entries(manifest.platforms)) {
    const name = packages.get(platform) ?? decodeURIComponent(new URL(entry.url).pathname.split("/").pop());
    assert.equal(entry.url, `https://github.com/${repository}/releases/download/${encodeURIComponent(tag)}/${encodeURIComponent(name)}`, `Wrong package URL for ${platform}`);
    assert.ok(checked.has(name) && checked.has(`${name}.sig`), `Missing updater package or signature for ${platform}`);
    const signature = await readFile(join(directory, `${name}.sig`));
    assert.equal(uploaded.get(`${name}.sig`), `sha256:${sha256(signature)}`, `Uploaded signature differs for ${platform}`);
    assert.ok(entry.signature && entry.signature === signature.toString("utf8").trim(), `Wrong updater signature for ${platform}`);
  }
}
