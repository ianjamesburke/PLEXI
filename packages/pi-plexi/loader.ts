// Plexi-managed Pi loader. Installed by `plexi agent hook install --pi`.
// Outside a Plexi pane this does nothing. Inside one it loads the pi-plexi
// package the pane's own channel provisioned, so channels never share tool code.
import { join } from "node:path";

export default async function loadPiPlexi(pi: any): Promise<void> {
  const { PLEXI_SOCKET, PLEXI_PANE_ID, PLEXI_PI_PACKAGE: pkg } = process.env;
  if (!PLEXI_SOCKET || !PLEXI_PANE_ID || !pkg) return;
  const entry = join(pkg, "extensions", "index.ts");
  let extension: { default: (pi: any) => unknown };
  try {
    extension = await import(entry);
  } catch (error) {
    throw new Error(`[pi-plexi] could not load the Plexi package at ${entry}: ${error}`);
  }
  extension.default(pi);
  // `-e <package>` reads these from the manifest; a loaded module has to name them.
  pi.on("resources_discover", () => ({
    skillPaths: [join(pkg, "skills")],
    promptPaths: [join(pkg, "prompts")],
  }));
}
