// Arguments: a video id, then optionally a cookies file. Prints one JSON line to
// stdout, diagnostics to stderr:
//   {"client":"VISIONOS","url":"https://...","contentLength":4175364,"signedIn":false}
// Exit 0 found, 1 failed, 2 usage.
import { Innertube, Platform, UniversalCache } from "youtubei.js";
// Types only; bgutils-js is loaded at runtime only when a token is needed.
import type { BG as BGTypes } from "bgutils-js";

// Required: without an evaluator every ciphered client fails.
// deno-lint-ignore require-await
(Platform as unknown as { shim: { eval: unknown } }).shim.eval = async (
  data: { output: string },
) => new Function(data.output)();

// youtubei.js logs to stdout, which must carry only the answer.
console.log = console.info = console.debug = console.error;

type TokenKind = "none" | "session" | "content";

type ClientName = NonNullable<NonNullable<Parameters<Innertube["getBasicInfo"]>[1]>["client"]>;

// Each client works only with this token kind; order measured.
const PLAN: Record<string, TokenKind> = {
  VISIONOS: "none",
  TV_SIMPLY: "session",
  YTMUSIC: "content",
};
const DEFAULT_ORDER = ["VISIONOS", "TV_SIMPLY", "YTMUSIC"];

// Test-only: reliably refused past the first megabyte.
const TEST_ONLY: Record<string, TokenKind> = { IOS: "none" };

// With a cookies file, tried signed in once every client above is refused.
// Order measured; TV, TV_SIMPLY, WEB and the embedded clients all fail signed in.
const SIGNED_IN_PLAN: Record<string, TokenKind> = {
  MWEB: "content",
  WEB_CREATOR: "content",
  YTMUSIC: "content",
};
const SIGNED_IN_ORDER = ["MWEB", "WEB_CREATOR", "YTMUSIC"];

/** Overrides the client order; "-" skips them. For tests; unset in production. */
const CLIENTS_ENV = "TTSPOTIFY_SIDECAR_CLIENTS";
const SIGNED_IN_CLIENTS_ENV = "TTSPOTIFY_SIDECAR_SIGNED_IN_CLIENTS";
/** The client that answered last time, tried first: "VISIONOS" or "WEB_CREATOR:signed". */
const HINT_ENV = "TTSPOTIFY_SIDECAR_HINT";
/** Set by the bot when the host has IPv4. */
const IPV4_ENV = "TTSPOTIFY_SIDECAR_IPV4";

// Login cookies; the rest of a browser export is not needed.
const WANTED_COOKIES = new Set([
  "SID",
  "HSID",
  "SSID",
  "APISID",
  "SAPISID",
  "__Secure-1PSID",
  "__Secure-3PSID",
  "__Secure-1PAPISID",
  "__Secure-3PAPISID",
  "__Secure-1PSIDTS",
  "__Secure-3PSIDTS",
  "__Secure-1PSIDCC",
  "__Secure-3PSIDCC",
  "LOGIN_INFO",
  "PREF",
  "VISITOR_INFO1_LIVE",
  "VISITOR_PRIVACY_METADATA",
  "SIDCC",
  "YSC",
]);

// Refused clients serve the start of a file, so probe its tail.
const PROBE_BYTES = 1024;

const PROBE_TIMEOUT_MS = 30_000;

const PROBE_ATTEMPTS = 3;
const RETRY_DELAY_MS = 500;

const STREAM_HEADERS = {
  accept: "*/*",
  origin: "https://www.youtube.com",
  referer: "https://www.youtube.com",
};

const REQUEST_KEY = "O43z0dpjhgX20SCx4KAo";

/**
 * Every request goes out over IPv4 when the bot says the host has it.
 * YouTube places some hosts' IPv6 ranges in a region it does not serve, and
 * the bot downloads the stream over IPv4 too, which only works from the
 * address the URL was issued to.
 */
function makeFetch(): typeof fetch {
  if (Deno.env.get(IPV4_ENV) !== "1") return fetch;
  try {
    const client = Deno.createHttpClient({ localAddress: "0.0.0.0" });
    return (input, init) => fetch(input, { ...init, client });
  } catch (err) {
    log(`IPv4 client unavailable: ${message(err)}`);
    return fetch;
  }
}

const netFetch = makeFetch();

function log(msg: string): void {
  console.error(`[sidecar] ${msg}`);
}

function message(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

function domainIs(domain: string, site: string): boolean {
  return domain === site || domain.endsWith(`.${site}`);
}

/** A Netscape cookies file as one Cookie header; YouTube's copy beats Google's. */
export function parseCookieFile(text: string): string {
  const jar = new Map<string, { value: string; youtube: boolean }>();
  for (const raw of text.split(/\r?\n/)) {
    let line = raw.trim();
    if (line.startsWith("#HttpOnly_")) line = line.slice("#HttpOnly_".length);
    else if (!line || line.startsWith("#")) continue;
    const parts = line.split("\t");
    if (parts.length < 7) continue;
    const domain = parts[0].replace(/^\./, "").toLowerCase();
    const [name, value] = [parts[5], parts[6]];
    const youtube = domainIs(domain, "youtube.com");
    if (!name || !value || !WANTED_COOKIES.has(name)) continue;
    if (!youtube && !domainIs(domain, "google.com")) continue;
    const existing = jar.get(name);
    if (!existing || (youtube && !existing.youtube)) jar.set(name, { value, youtube });
  }
  // youtubei.js signs with SAPISID; some exports carry only the secure copy.
  const secure = jar.get("__Secure-3PAPISID");
  if (!jar.has("SAPISID") && secure) jar.set("SAPISID", secure);
  return [...jar].map(([name, { value }]) => `${name}=${value}`).join("; ");
}

export function isSignedIn(header: string): boolean {
  return /(^|;\s*)SAPISID=/.test(header);
}

type AudioFormat = {
  itag: number;
  mime_type?: string;
  bitrate?: number;
  is_original?: boolean;
  audio_track?: { audio_is_default?: boolean };
};

/**
 * The m4a format to play, from the original audio track. Dubbed tracks share
 * itag 140 and are often listed before the original.
 */
export function pickAudioFormat<F extends AudioFormat>(audio: F[]): F | undefined {
  const m4a = audio.filter((f) => f.itag === 140 || f.mime_type?.includes("audio/mp4"));
  const original = m4a.filter((f) => f.is_original);
  const byDefault = m4a.filter((f) => f.audio_track?.audio_is_default);
  const pool = original.length ? original : byDefault.length ? byDefault : m4a;
  // itag 140: m4a 44.1kHz stereo, what the decoder expects.
  return pool.find((f) => f.itag === 140) ??
    pool.toSorted((a, b) => (b.bitrate ?? 0) - (a.bitrate ?? 0))[0];
}

/** The file's login cookies, or "" with the reason logged. */
async function loadCookies(path: string): Promise<string> {
  let text: string;
  try {
    text = await Deno.readTextFile(path);
  } catch (err) {
    log(`cookies file unreadable: ${message(err)}`);
    return "";
  }
  const header = parseCookieFile(text);
  if (!isSignedIn(header)) {
    log("cookies file has no YouTube sign-in; export it while signed in");
    return "";
  }
  return header;
}

/** Whether YouTube still accepts the session's sign-in. */
async function accountAnswers(yt: Innertube): Promise<boolean> {
  try {
    await yt.account.getInfo();
    return true;
  } catch {
    return false;
  }
}

/** A 4xx: retrying will not change it. */
class RefusedError extends Error {}

type Minter = { mintAsWebsafeString(identifier: string): Promise<string> };
type SignalOutput = NonNullable<Parameters<typeof BGTypes.WebPoMinter.create>[1]>;

let minter: Promise<Minter> | null = null;

/** One BotGuard attestation, made only when a client needs a token. */
function getMinter(visitorData: string): Promise<Minter> {
  minter ??= createMinter(visitorData);
  return minter;
}

async function createMinter(visitorData: string): Promise<Minter> {
  const { BG, USER_AGENT, buildURL, getHeaders } = await import("bgutils-js");
  const { JSDOM } = await import("jsdom");

  // BotGuard rejects a hand-rolled DOM stub; jsdom is required.
  const dom = new JSDOM("<!DOCTYPE html><html><body></body></html>", {
    url: "https://www.youtube.com/",
    referrer: "https://www.youtube.com/",
    userAgent: USER_AGENT,
    pretendToBeVisual: true,
  });
  Object.assign(globalThis, {
    window: dom.window,
    document: dom.window.document,
    location: dom.window.location,
    origin: dom.window.origin,
  });
  if (!Reflect.has(globalThis, "navigator")) {
    Object.defineProperty(globalThis, "navigator", { value: dom.window.navigator });
  }

  const bgConfig = {
    fetch: (input: RequestInfo | URL, init?: RequestInit) => netFetch(input, init),
    globalObj: globalThis,
    requestKey: REQUEST_KEY,
    identifier: visitorData,
  };

  // deno-lint-ignore no-explicit-any
  const challenge = await BG.Challenge.create(bgConfig as any);
  if (!challenge) throw new Error("BotGuard returned no challenge");

  const interpreter = challenge.interpreterJavascript
    ?.privateDoNotAccessOrElseSafeScriptWrappedValue;
  if (!interpreter) throw new Error("BotGuard returned no interpreter");
  new Function(interpreter)();

  // Not BG.PoToken.generate: it discards the minter after one token.
  const botguard = await BG.BotGuardClient.create({
    program: challenge.program,
    globalName: challenge.globalName,
    globalObj: globalThis,
  });
  const webPoSignalOutput: SignalOutput = [];
  const botguardResponse = await botguard.snapshot({ webPoSignalOutput });
  const res = await netFetch(buildURL("GenerateIT", false), {
    method: "POST",
    headers: getHeaders(),
    body: JSON.stringify([REQUEST_KEY, botguardResponse]),
  });
  if (!res.ok) throw new Error(`integrity token request answered ${res.status}`);
  const [integrityToken, estimatedTtlSecs, mintRefreshThreshold, websafeFallbackToken] =
    await res.json();
  if (!integrityToken) throw new Error("BotGuard attestation was rejected");
  return await BG.WebPoMinter.create(
    { integrityToken, estimatedTtlSecs, mintRefreshThreshold, websafeFallbackToken },
    webPoSignalOutput,
  );
}

async function tokenFor(
  kind: TokenKind,
  client: string,
  videoId: string,
  visitorData: string,
): Promise<string | undefined> {
  if (kind === "none") return undefined;
  let m: Minter;
  try {
    m = await getMinter(visitorData);
  } catch (err) {
    throw new Error(`po-token mint failed: ${message(err)}`);
  }
  const token = await m.mintAsWebsafeString(kind === "session" ? visitorData : videoId);
  log(`${client}: token minted (${kind})`);
  return token;
}

/** Check one byte range is served exactly, retrying 5xx and network errors. */
async function probeRange(url: string, start: number, end: number): Promise<void> {
  let last: unknown;
  for (let attempt = 0; attempt < PROBE_ATTEMPTS; attempt++) {
    if (attempt > 0) {
      await new Promise((r) => setTimeout(r, RETRY_DELAY_MS * attempt));
    }
    try {
      const res = await netFetch(url, {
        headers: { ...STREAM_HEADERS, range: `bytes=${start}-${end}` },
        signal: AbortSignal.timeout(PROBE_TIMEOUT_MS),
      });
      const body = new Uint8Array(await res.arrayBuffer());
      const detail = `HTTP ${res.status} at byte ${start}`;
      if (res.status >= 500) throw new Error(detail);
      if (!res.ok) throw new RefusedError(detail);
      if (res.status !== 206 || body.length !== end - start + 1) {
        throw new RefusedError(`range not honoured at byte ${start} (HTTP ${res.status}, ${body.length} bytes)`);
      }
      return;
    } catch (err) {
      if (err instanceof RefusedError) throw err;
      last = err;
    }
  }
  throw last;
}

type StreamInfo = { client: string; url: string; contentLength: number };

async function findStream(
  yt: Innertube,
  videoId: string,
  client: ClientName,
  kind: TokenKind,
  visitorData: string,
): Promise<StreamInfo> {
  const poToken = await tokenFor(kind, client, videoId, visitorData);

  // Options object required: a bare string silently falls back to WEB.
  const info = await yt.getBasicInfo(videoId, { client, po_token: poToken });

  const status = info.playability_status?.status;
  if (status && status !== "OK") {
    const reason = info.playability_status?.reason;
    throw new Error(reason ? `playability ${status}: ${reason}` : `playability ${status}`);
  }

  const fmt = pickAudioFormat(
    (info.streaming_data?.adaptive_formats ?? []).filter((f) => f.has_audio && !f.has_video),
  );
  if (!fmt) throw new Error("no m4a audio format");

  // The session has no token, so decipher adds no pot; set this client's own.
  const url = new URL(await fmt.decipher(yt.session.player));
  if (poToken) url.searchParams.set("pot", poToken);
  const contentLength = Number(fmt.content_length ?? 0);
  if (!contentLength) throw new Error("format has no content_length");

  const probeStart = Math.max(0, contentLength - PROBE_BYTES);
  await probeRange(url.toString(), probeStart, contentLength - 1);

  return { client, url: url.toString(), contentLength };
}

/** A pipe may take a write in parts. */
async function writeAnswer(stream: StreamInfo & { signedIn: boolean }): Promise<void> {
  const bytes = new TextEncoder().encode(`${JSON.stringify(stream)}\n`);
  let written = 0;
  while (written < bytes.length) {
    written += await Deno.stdout.write(bytes.subarray(written));
  }
}

function clientOrder(
  env: string,
  defaults: string[],
  plan: Record<string, TokenKind>,
): [ClientName, TokenKind][] {
  const override = Deno.env.get(env)?.trim();
  if (override === "-") return [];
  const names = override ? override.split(",").map((s) => s.trim()).filter(Boolean) : defaults;
  return names.map((name) => {
    const kind = plan[name] ?? TEST_ONLY[name];
    if (!kind) throw new Error(`${env} names an unknown client: ${name}`);
    return [name as ClientName, kind];
  });
}

export type Hint = { client: string; signedIn: boolean };

/** Reads the hint the bot passes; anything malformed is no hint. */
export function parseHint(raw: string | undefined): Hint | null {
  const text = raw?.trim();
  if (!text) return null;
  const [client, flag, ...rest] = text.split(":");
  if (!client || rest.length || (flag !== undefined && flag !== "signed")) return null;
  return { client, signedIn: flag === "signed" };
}

/**
 * Puts the hinted client first. An anonymous one moves to the front of its
 * list; a signed-in one comes out of its list to be tried before every
 * anonymous client, since a host that needed it last time is refused by them.
 */
export function applyHint<T extends [string, unknown]>(
  hint: Hint | null,
  order: T[],
  signedInOrder: T[],
): { order: T[]; signedFirst: T | null; signedInOrder: T[] } {
  const pick = (list: T[]) => list.findIndex(([name]) => name === hint?.client);
  if (hint && !hint.signedIn) {
    const i = pick(order);
    if (i > 0) return { order: [order[i], ...order.filter((_, j) => j !== i)], signedFirst: null, signedInOrder };
  }
  if (hint?.signedIn) {
    const i = pick(signedInOrder);
    if (i >= 0) {
      return { order, signedFirst: signedInOrder[i], signedInOrder: signedInOrder.filter((_, j) => j !== i) };
    }
  }
  return { order, signedFirst: null, signedInOrder };
}

async function main(): Promise<number> {
  const [videoId, cookiesPath] = Deno.args;
  if (!videoId) {
    log("usage: sidecar <video_id> [cookies_file]");
    return 2;
  }

  let order: [ClientName, TokenKind][];
  let signedInOrder: [ClientName, TokenKind][];
  try {
    order = clientOrder(CLIENTS_ENV, DEFAULT_ORDER, PLAN);
    signedInOrder = clientOrder(SIGNED_IN_CLIENTS_ENV, SIGNED_IN_ORDER, SIGNED_IN_PLAN);
  } catch (err) {
    log(message(err));
    return 2;
  }
  const hinted = applyHint(parseHint(Deno.env.get(HINT_ENV)), order, signedInOrder);
  order = hinted.order;
  signedInOrder = hinted.signedInOrder;

  let yt: Innertube;
  try {
    yt = await Innertube.create({ fetch: netFetch, cache: new UniversalCache(false) });
  } catch (err) {
    log(`session setup failed: ${message(err)}`);
    return 1;
  }
  const visitorData: string = yt.session.context.client.visitorData ?? "";

  let last = "";
  // Read only once a signed-in client is about to be tried.
  let cookie: string | undefined;
  const loadCookie = async () => cookie ??= cookiesPath ? await loadCookies(cookiesPath) : "";
  let signedIn: Innertube | undefined;
  const signedInSession = async () =>
    signedIn ??= await Innertube.create({ fetch: netFetch, cache: new UniversalCache(false), cookie: await loadCookie() });

  if (hinted.signedFirst && await loadCookie()) {
    const [client, kind] = hinted.signedFirst;
    try {
      const stream = await findStream(await signedInSession(), videoId, client, kind, visitorData);
      log(`client=${client} signed in (hint), contentLength=${stream.contentLength}`);
      await writeAnswer({ ...stream, signedIn: true });
      return 0;
    } catch (err) {
      last = `${client} signed in (hint): ${message(err)}`;
      log(last);
    }
  }

  for (const [client, kind] of order) {
    try {
      const stream = await findStream(yt, videoId, client, kind, visitorData);
      log(`client=${client} contentLength=${stream.contentLength}`);
      await writeAnswer({ ...stream, signedIn: false });
      return 0;
    } catch (err) {
      last = `${client}: ${message(err)}`;
      log(last);
    }
  }

  if (await loadCookie()) {
    try {
      const session = await signedInSession();
      for (const [client, kind] of signedInOrder) {
        try {
          const stream = await findStream(session, videoId, client, kind, visitorData);
          log(`client=${client} signed in, contentLength=${stream.contentLength}`);
          await writeAnswer({ ...stream, signedIn: true });
          return 0;
        } catch (err) {
          last = `${client} signed in: ${message(err)}`;
          log(last);
        }
      }
      // Expired cookies look like every client refusing; the account page tells them apart.
      if (!(await accountAnswers(session))) {
        last = "the cookies file's sign-in was not accepted; export it again";
        log(last);
      }
    } catch (err) {
      last = `signed-in session setup failed: ${message(err)}`;
      log(last);
    }
  }

  log(`all clients failed; last: ${last}`);
  return 1;
}

if (import.meta.main) Deno.exit(await main());
