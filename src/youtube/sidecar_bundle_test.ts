// The committed bundle, its import map and its lockfile match sidecar.ts.
import { assertEquals } from "jsr:@std/assert@1";
import { fromFileUrl } from "jsr:@std/path@1";

const BUILD = fromFileUrl(new URL("../../scripts/bundle-sidecar.ts", import.meta.url));

Deno.test("the shipped bundle is built from the current sidecar.ts", async () => {
  const out = await new Deno.Command(Deno.execPath(), {
    args: ["run", "-A", BUILD, "--check"],
    stdout: "piped",
    stderr: "piped",
  }).output();
  assertEquals(out.code, 0, new TextDecoder().decode(out.stderr));
});
