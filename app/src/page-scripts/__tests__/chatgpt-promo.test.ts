import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { afterEach, describe, expect, it } from "vitest";

type PromoProbeFn = (options?: {
  fetchTimeoutMs?: number;
  tokenReadyAttempts?: number;
  tokenReadyDelayMs?: number;
  tokenReadyBudgetMs?: number;
  campaigns?: Array<{ coupon: string }>;
  accountsCheckPath?: string;
}) => Promise<Record<string, unknown>>;

const SCRIPT_PATH = path.resolve(
  path.dirname(fileURLToPath(import.meta.url)),
  "../../../../crates/keeper-core/page-scripts/chatgpt-promo.js"
);
const scriptSource = fs.readFileSync(SCRIPT_PATH, "utf8");
const runPromoProbe = new Function(`return (${scriptSource});`)() as PromoProbeFn;

const ACCOUNTS_CHECK_PATH = "/backend-api/accounts/check/v4-2023-04-27";
const ALL_CAMPAIGNS = [
  { coupon: "plus-1-month-free" },
  { coupon: "plus-1-month-50-pct-off" },
  { coupon: "plus-2-months-50-pct-off" },
  { coupon: "plus-3-months-50-pct-off" },
];

const FAST_BASE = {
  fetchTimeoutMs: 200,
  tokenReadyAttempts: 4,
  tokenReadyDelayMs: 0,
  tokenReadyBudgetMs: 2000,
  campaigns: ALL_CAMPAIGNS,
  accountsCheckPath: ACCOUNTS_CHECK_PATH,
};

describe("page-scripts/chatgpt-promo.js", () => {
  const originalFetch = globalThis.fetch;

  afterEach(() => {
    globalThis.fetch = originalFetch;
  });

  it("is a pure browser-side function expression with no Node/ESM syntax", () => {
    expect(scriptSource.trim().startsWith("(async function")).toBe(true);
    expect(scriptSource).not.toMatch(/\b(import|export|require)\b/);
  });

  it("verifies token readiness on /backend-api/me before issuing coupon requests and returns offers + email", async () => {
    const meStatuses = [401, 401, 200];
    let meCalls = 0;
    let couponCalls = 0;

    globalThis.fetch = (async (url: RequestInfo | URL, init?: RequestInit) => {
      const target = String(url);
      const headers = (init?.headers ?? {}) as Record<string, string>;
      if (target === "/api/auth/session") {
        return new Response(
          JSON.stringify({
            accessToken: "promo-token",
            user: { email: "buyer@example.com" },
            account: { id: "acct-personal" },
          }),
          { status: 200 }
        );
      }
      if (target === "/backend-api/me") {
        meCalls += 1;
        expect(headers.authorization).toBe("Bearer promo-token");
        const status = meStatuses[Math.min(meCalls - 1, meStatuses.length - 1)];
        return new Response(status === 200 ? '{"id":"u1","email":"buyer@example.com"}' : "unauth", {
          status,
        });
      }
      const parsed = new URL(target, "https://chatgpt.com");
      if (parsed.pathname === ACCOUNTS_CHECK_PATH) {
        expect(headers["chatgpt-account-id"]).toBe("acct-personal");
        expect(headers["x-openai-target-path"]).toBe(ACCOUNTS_CHECK_PATH);
        return new Response(
          JSON.stringify({
            accounts: {
              "acct-personal": {
                account: { account_id: "acct-personal", plan_type: "free" },
              },
            },
          }),
          { status: 200 }
        );
      }
      couponCalls += 1;
      expect(parsed.pathname).toBe("/backend-api/promo_campaign/check_coupon");
      expect(parsed.searchParams.get("is_coupon_from_query_param")).toBe("true");
      expect(headers.authorization).toBe("Bearer promo-token");
      const coupon = parsed.searchParams.get("coupon") ?? "";
      return new Response(
        JSON.stringify({
          coupon,
          state: coupon === "plus-2-months-50-pct-off" ? "eligible" : "not_eligible",
        }),
        { status: 200 }
      );
    }) as typeof fetch;

    const result = await runPromoProbe(FAST_BASE);
    expect(result.ok).toBe(true);
    expect(meCalls).toBe(3);
    expect(couponCalls).toBe(4);
    expect(result.accountId).toBe("acct-personal");
    expect(result.email).toBe("buyer@example.com");
    expect(result.offers).toBeTruthy();

    const campaigns = result.campaigns as Record<string, { ok: boolean; eligible?: boolean }>;
    expect(campaigns["plus-1-month-free"]).toEqual({ ok: true, eligible: false });
    expect(campaigns["plus-2-months-50-pct-off"]).toEqual({ ok: true, eligible: true });
  });

  it("never calls coupon endpoints when token never becomes ready and respects tokenReadyBudgetMs", async () => {
    let meCalls = 0;
    let couponCalls = 0;
    globalThis.fetch = (async (url: RequestInfo | URL) => {
      if (url === "/api/auth/session") {
        return new Response(JSON.stringify({ accessToken: "stale-token" }), { status: 200 });
      }
      if (url === "/backend-api/me") {
        meCalls += 1;
        return new Response("unauthorized", { status: 401 });
      }
      couponCalls += 1;
      return new Response("{}", { status: 200 });
    }) as typeof fetch;

    const result = await runPromoProbe({
      ...FAST_BASE,
      tokenReadyAttempts: 4,
      tokenReadyDelayMs: 60,
      tokenReadyBudgetMs: 90,
    });
    expect(result.ok).toBe(false);
    expect(String(result.detail)).toMatch(/尚未生效|401/);
    expect(couponCalls).toBe(0);
    expect(meCalls).toBeLessThan(4);
  });

  it("rejects mismatched coupon echo, offline responses, and unknown states per campaign", async () => {
    globalThis.fetch = (async (url: RequestInfo | URL) => {
      const target = String(url);
      if (target === "/api/auth/session") {
        return new Response(JSON.stringify({ accessToken: "tok" }), { status: 200 });
      }
      if (target === "/backend-api/me") {
        return new Response('{"id":"u","email":"a@b.c"}', { status: 200 });
      }
      const parsed = new URL(target, "https://chatgpt.com");
      const coupon = parsed.searchParams.get("coupon");
      if (coupon === "plus-1-month-free") {
        return new Response(JSON.stringify({ coupon: "wrong", state: "eligible" }), { status: 200 });
      }
      if (coupon === "plus-1-month-50-pct-off") {
        return new Response(JSON.stringify({ coupon, state: "offline" }), { status: 200 });
      }
      if (coupon === "plus-2-months-50-pct-off") {
        return new Response(JSON.stringify({ coupon, state: "mystery" }), { status: 200 });
      }
      return new Response("down", { status: 503 });
    }) as typeof fetch;

    const result = await runPromoProbe(FAST_BASE);
    expect(result.ok).toBe(true);
    const campaigns = result.campaigns as Record<string, { ok: boolean; detail?: string }>;
    expect(campaigns["plus-1-month-free"]?.ok).toBe(false);
    expect(campaigns["plus-1-month-free"]?.detail).toMatch(/结构不符合预期/);
    expect(campaigns["plus-1-month-50-pct-off"]?.ok).toBe(false);
    expect(campaigns["plus-1-month-50-pct-off"]?.detail).toMatch(/offline|未认证/);
    expect(campaigns["plus-2-months-50-pct-off"]?.ok).toBe(false);
    expect(campaigns["plus-2-months-50-pct-off"]?.detail).toMatch(/未知状态/);
    expect(campaigns["plus-3-months-50-pct-off"]?.ok).toBe(false);
    expect(campaigns["plus-3-months-50-pct-off"]?.detail).toMatch(/503/);
  });

  it("supports plan-backfill-only mode with empty campaigns array without issuing check_coupon calls", async () => {
    let couponCalls = 0;
    let offersCalls = 0;
    globalThis.fetch = (async (url: RequestInfo | URL) => {
      const target = String(url);
      if (target === "/api/auth/session") {
        return new Response(
          JSON.stringify({
            accessToken: "tok",
            user: { email: "plus@example.com" },
            account: { id: "acct-plus" },
          }),
          { status: 200 }
        );
      }
      if (target === "/backend-api/me") {
        return new Response('{"id":"u","email":"plus@example.com"}', { status: 200 });
      }
      const parsed = new URL(target, "https://chatgpt.com");
      if (parsed.pathname === ACCOUNTS_CHECK_PATH) {
        offersCalls += 1;
        return new Response(
          JSON.stringify({
            accounts: {
              "acct-plus": { account: { account_id: "acct-plus", plan_type: "plus" } },
            },
          }),
          { status: 200 }
        );
      }
      couponCalls += 1;
      return new Response("{}", { status: 200 });
    }) as typeof fetch;

    const result = await runPromoProbe({ ...FAST_BASE, campaigns: [] });
    expect(result.ok).toBe(true);
    expect(couponCalls).toBe(0);
    expect(offersCalls).toBe(1);
    expect(result.accountId).toBe("acct-plus");
    expect(result.email).toBe("plus@example.com");
    expect(result.campaigns).toEqual({});
  });
});
