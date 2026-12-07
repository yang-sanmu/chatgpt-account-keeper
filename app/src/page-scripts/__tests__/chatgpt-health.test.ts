import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

type HealthProbeFn = (options?: {
  captureAccessToken?: boolean;
  fetchTimeoutMs?: number;
  retryDelayMs?: number;
  attempts?: number;
}) => Promise<Record<string, unknown>>;

const SCRIPT_PATH = path.resolve(
  path.dirname(fileURLToPath(import.meta.url)),
  "../../../../crates/keeper-core/page-scripts/chatgpt-health.js"
);
const scriptSource = fs.readFileSync(SCRIPT_PATH, "utf8");
const runHealthProbe = new Function(`return (${scriptSource});`)() as HealthProbeFn;

const HEALTHY_SESSION = JSON.stringify({
  user: { email: "person@example.com", name: "Person" },
  accessToken: "test-access-token",
});

const FAST_OPTS = { fetchTimeoutMs: 200, retryDelayMs: 0, attempts: 3 };

describe("page-scripts/chatgpt-health.js", () => {
  const originalFetch = globalThis.fetch;

  beforeEach(() => {
    document.title = "ChatGPT";
    document.body.innerHTML = "";
  });

  afterEach(() => {
    globalThis.fetch = originalFetch;
    document.title = "";
    document.body.innerHTML = "";
  });

  it("is a pure browser-side function expression with no Node/ESM syntax", () => {
    expect(scriptSource.trim().startsWith("(async function")).toBe(true);
    expect(scriptSource).not.toMatch(/\b(import|export|require)\b/);
  });

  it("verifies healthy session + /backend-api/me and only captures accessToken when requested", async () => {
    let seenAuth = "";
    globalThis.fetch = (async (url: RequestInfo | URL, init?: RequestInit) => {
      if (url === "/api/auth/session") {
        return new Response(HEALTHY_SESSION, { status: 200 });
      }
      if (url === "/backend-api/me") {
        const headers = init?.headers as Record<string, string>;
        seenAuth = headers?.authorization ?? "";
        return new Response(
          JSON.stringify({ id: "user-1", email: "PERSON@example.com" }),
          { status: 200 }
        );
      }
      throw new Error(`unexpected URL ${String(url)}`);
    }) as typeof fetch;

    const withoutToken = await runHealthProbe(FAST_OPTS);
    expect(seenAuth).toBe("Bearer test-access-token");
    expect(withoutToken.email).toBe("person@example.com");
    expect(withoutToken.name).toBe("Person");
    expect(withoutToken.meStatus).toBe(200);
    expect(withoutToken.meValidUser).toBe(true);
    expect(withoutToken.accessToken).toBeUndefined();

    const withToken = await runHealthProbe({ ...FAST_OPTS, captureAccessToken: true });
    expect(withToken.meValidUser).toBe(true);
    expect(withToken.accessToken).toBe("test-access-token");
  });

  it("refuses meValidUser and accessToken when /backend-api/me email mismatches or lacks id", async () => {
    for (const body of [
      "<!doctype html><title>Just a moment</title>",
      "{}",
      JSON.stringify({ id: "user-1", email: "other@example.com" }),
      JSON.stringify({ email: "person@example.com" }),
      JSON.stringify({ user: { id: "user-1", email: "person@example.com" } }),
    ]) {
      globalThis.fetch = (async (url: RequestInfo | URL) => {
        if (url === "/api/auth/session") return new Response(HEALTHY_SESSION, { status: 200 });
        if (url === "/backend-api/me") return new Response(body, { status: 200 });
        throw new Error(`unexpected URL ${String(url)}`);
      }) as typeof fetch;

      const out = await runHealthProbe({ ...FAST_OPTS, captureAccessToken: true });
      expect(out.meValidUser).toBe(false);
      expect(out.accessToken).toBeUndefined();
    }
  });

  it("marks meTokenInvalid only on 401 with exact token-invalidated message (never 403 WAF)", async () => {
    const invalidText =
      "Your authentication token has been invalidated. Please try signing in again.";

    globalThis.fetch = (async (url: RequestInfo | URL) => {
      if (url === "/api/auth/session") return new Response(HEALTHY_SESSION, { status: 200 });
      return new Response(invalidText, { status: 401 });
    }) as typeof fetch;
    const invalidated = await runHealthProbe(FAST_OPTS);
    expect(invalidated.meStatus).toBe(401);
    expect(invalidated.meTokenInvalid).toBe(true);

    globalThis.fetch = (async (url: RequestInfo | URL) => {
      if (url === "/api/auth/session") return new Response(HEALTHY_SESSION, { status: 200 });
      return new Response(invalidText, { status: 403 });
    }) as typeof fetch;
    const wafBlocked = await runHealthProbe(FAST_OPTS);
    expect(wafBlocked.meStatus).toBe(403);
    expect(wafBlocked.meTokenInvalid).toBe(false);
  });

  it("distinguishes explicit empty session vs invalid JSON error payloads vs incomplete sessions", async () => {
    for (const body of ["{}", '{"user":null}', '{"accessToken":null}']) {
      globalThis.fetch = (async () => new Response(body, { status: 200 })) as typeof fetch;
      const out = await runHealthProbe(FAST_OPTS);
      expect(out.sessionAttempts).toBe(3);
      expect(out.sessionEmptyCount).toBe(3);
      expect(out.email).toBeNull();
    }

    for (const body of [
      "null",
      "[]",
      '{"error":"temporarily unavailable"}',
      '{"message":"Just a moment"}',
      '{"user":[]}',
    ]) {
      globalThis.fetch = (async () => new Response(body, { status: 200 })) as typeof fetch;
      const out = await runHealthProbe(FAST_OPTS);
      expect(out.sessionEmptyCount).toBe(0);
      expect(typeof out.invalidSessionJson).toBe("string");
    }

    for (const body of ['{"accessToken":"tok"}', '{"user":{"name":"Alice"}}']) {
      globalThis.fetch = (async () => new Response(body, { status: 200 })) as typeof fetch;
      const out = await runHealthProbe(FAST_OPTS);
      expect(out.sessionEmptyCount).toBe(0);
      expect(out.sessionIncomplete).toBe(true);
    }
  });

  it("detects visible logged-out button and late-appearing Cloudflare challenge page", async () => {
    document.body.innerHTML = `<button data-testid="login-button">Log in</button>`;
    globalThis.fetch = (async () => new Response("{}", { status: 200 })) as typeof fetch;
    const loggedOut = await runHealthProbe(FAST_OPTS);
    expect(loggedOut.loggedOutPage).toBe(true);
    expect(loggedOut.challengePage).toBe(false);

    // 挑战页在最后一次重试时出现
    document.body.innerHTML = "";
    let attempts = 0;
    globalThis.fetch = (async () => {
      attempts += 1;
      if (attempts === 3) {
        document.title = "Just a moment...";
      }
      return new Response("{}", { status: 200 });
    }) as typeof fetch;
    const challenged = await runHealthProbe(FAST_OPTS);
    expect(challenged.challengePage).toBe(true);
  });
});
