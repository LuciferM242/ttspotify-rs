// Offline: reading the client hint and the order it gives.
import { assertEquals } from "jsr:@std/assert@1";
import { applyHint, parseHint } from "./sidecar.ts";

type Entry = [string, string];
const ANON: Entry[] = [["VISIONOS", "none"], ["TV_SIMPLY", "session"], ["YTMUSIC", "content"]];
const SIGNED: Entry[] = [["MWEB", "content"], ["WEB_CREATOR", "content"], ["YTMUSIC", "content"]];
const names = (list: Entry[]) => list.map(([name]) => name);

Deno.test("a hint names a client, signed in or not", () => {
  assertEquals(parseHint("TV_SIMPLY"), { client: "TV_SIMPLY", signedIn: false });
  assertEquals(parseHint(" WEB_CREATOR:signed "), { client: "WEB_CREATOR", signedIn: true });
});

Deno.test("a malformed hint is no hint", () => {
  for (const raw of [undefined, "", "  ", ":signed", "MWEB:yes", "MWEB:signed:x"]) {
    assertEquals(parseHint(raw), null, `${raw}`);
  }
});

Deno.test("an anonymous hint moves its client to the front", () => {
  const got = applyHint(parseHint("YTMUSIC"), ANON, SIGNED);
  assertEquals(names(got.order), ["YTMUSIC", "VISIONOS", "TV_SIMPLY"]);
  assertEquals(got.signedFirst, null);
  assertEquals(names(got.signedInOrder), names(SIGNED));
});

Deno.test("a signed-in hint goes before every anonymous client and is not tried twice", () => {
  const got = applyHint(parseHint("WEB_CREATOR:signed"), ANON, SIGNED);
  assertEquals(got.signedFirst, ["WEB_CREATOR", "content"]);
  assertEquals(names(got.order), names(ANON));
  assertEquals(names(got.signedInOrder), ["MWEB", "YTMUSIC"]);
});

Deno.test("a hint for a client not in the list changes nothing", () => {
  for (const hint of ["IOS", "IOS:signed", "TV_SIMPLY:signed", "MWEB"]) {
    const got = applyHint(parseHint(hint), ANON, SIGNED);
    assertEquals(names(got.order), names(ANON), hint);
    assertEquals(got.signedFirst, null, hint);
    assertEquals(names(got.signedInOrder), names(SIGNED), hint);
  }
});

Deno.test("no hint, or the first client already, keeps the order", () => {
  assertEquals(names(applyHint(null, ANON, SIGNED).order), names(ANON));
  assertEquals(names(applyHint(parseHint("VISIONOS"), ANON, SIGNED).order), names(ANON));
});
