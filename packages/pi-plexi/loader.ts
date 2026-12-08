// Plexi-managed Pi loader. Installed by `plexi agent hook install --pi`.
// Outside a Plexi pane this does nothing. Inside one it loads the pi-plexi
// package the pane's own channel provisioned, so channels never share tool code.
import { readFile } from "node:fs/promises";
import { join } from "node:path";

export default async function loadPiPlexi(pi: any): Promise<void> {
  const { PLEXI_SOCKET, PLEXI_PANE_ID, PLEXI_PI_PACKAGE: pkg } = process.env;
  if (!PLEXI_SOCKET || !PLEXI_PANE_ID || !pkg) return;
  // The same manifest section `pi -e <package>` reads.
  let manifest: { extensions: string[]; skills: string[]; prompts: string[] };
  const extensions: { default: (pi: any) => unknown }[] = [];
  try {
    manifest = JSON.parse(await readFile(join(pkg, "package.json"), "utf8")).pi;
    for (const dir of manifest.extensions) extensions.push(await import(join(pkg, dir, "index.ts")));
  } catch (error) {
    throw new Error(
      `[pi-plexi] could not load the Plexi package at ${pkg}: ${error}. ` +
        "The host provisions it at start; see host_startup in the channel's plexi.log.",
    );
  }
  for (const extension of extensions) extension.default(pi);
  pi.on("resources_discover", () => ({
    skillPaths: manifest.skills.map((dir) => join(pkg, dir)),
    promptPaths: manifest.prompts.map((dir) => join(pkg, dir)),
  }));
}
