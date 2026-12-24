import { createHash } from "node:crypto";
import { existsSync, readFileSync, readdirSync, writeFileSync } from "node:fs";

function files(dir) {
  if (!existsSync(dir)) return [];
  return readdirSync(dir, { withFileTypes: true }).flatMap((entry) =>
    entry.isDirectory()
      ? files(`${dir}/${entry.name}`)
      : [`${dir}/${entry.name}`],
  );
}
const sources = [
  ...files("src"),
  ...files("scripts"),
  "package.json",
  "tsconfig.json",
  "vite.config.ts",
  "vitest.config.ts",
  "index.html",
  ...files("../../patches"),
  ...files("../../packages/ui/src"),
  "../../packages/ui/package.json",
  ...files("../../packages/schemas/src"),
  "../../packages/schemas/package.json",
  "../desktop-native/assets/aipass-logo.png",
].sort();
writeFileSync(
  "embedded/source.sha256",
  sources
    .map(
      (path) =>
        `${createHash("sha256").update(readFileSync(path)).digest("hex")} ${path}\n`,
    )
    .join(""),
);
