import fs from "node:fs";
import path from "node:path";
import { afterEach, describe, expect, it } from "vitest";

const SCRIPT_PATH = path.resolve(
  __dirname,
  "../../../../crates/keeper-core/page-scripts/chatgpt-relogin.js"
);
const scriptSource = fs.readFileSync(SCRIPT_PATH, "utf8");
const runReloginScript = new Function(`return (${scriptSource});`)() as (
  opts: Record<string, unknown>
) => Record<string, unknown>;

function markVisible(el: Element, rect = { left: 10, top: 10, width: 120, height: 32 }) {
  const domRect = {
    ...rect,
    right: rect.left + rect.width,
    bottom: rect.top + rect.height,
    x: rect.left,
    y: rect.top,
    toJSON: () => rect,
  };
  Object.defineProperty(el, "getBoundingClientRect", {
    configurable: true,
    value: () => domRect,
  });
  Object.defineProperty(el, "getClientRects", {
    configurable: true,
    value: () => [domRect],
  });
}

afterEach(() => {
  document.body.innerHTML = "";
});

describe("page-scripts/chatgpt-relogin.js", () => {
  it("collects auth signals including Cloudflare challenge iframe detection", () => {
    document.body.innerHTML = `
      <input type="email" name="email" autocomplete="username" />
      <button type="submit">Continue</button>
      <iframe src="https://challenges.cloudflare.com/cdn-cgi/challenge-platform/foo"></iframe>
    `;
    const iframe = document.querySelector("iframe")!;
    markVisible(iframe, { left: 0, top: 0, width: 300, height: 80 });

    const signals = runReloginScript({ action: "signals" }) as {
      hasAuthInput: boolean;
      hasChallengeUi: boolean;
      inputsSummary: Array<{ type: string; name: string }>;
    };
    expect(signals.hasAuthInput).toBe(true);
    expect(signals.hasChallengeUi).toBe(true);
    expect(signals.inputsSummary[0]).toMatchObject({ type: "email", name: "email" });
  });

  it("matches Continue button while excluding Google/Apple OAuth buttons", () => {
    document.body.innerHTML = `
      <button>Continue with Google</button>
      <button>Continue with Apple</button>
      <button>Continue</button>
    `;
    const buttons = document.querySelectorAll("button");
    markVisible(buttons[0]!, { left: 0, top: 0, width: 100, height: 30 });
    markVisible(buttons[1]!, { left: 0, top: 40, width: 100, height: 30 });
    markVisible(buttons[2]!, { left: 0, top: 80, width: 100, height: 30 });

    const found = runReloginScript({ action: "findControl", kind: "continueButton" }) as {
      found: boolean;
      text: string;
      y: number;
    };
    expect(found).toMatchObject({ found: true, text: "Continue", y: 95 });
  });

  it("locates one-time code switch, 6-box OTP inputs, and workspace buttons while skipping sign-out", () => {
    document.body.innerHTML = `
      <button>Log out</button>
      <button>Personal Workspace</button>
      <button data-dd-action-name="Continue with one-time code">Continue with one-time code</button>
      <div>
        <input maxlength="1" /><input maxlength="1" /><input maxlength="1" />
        <input maxlength="1" /><input maxlength="1" /><input maxlength="1" />
      </div>
    `;
    document.querySelectorAll("button, input").forEach((el, idx) => {
      markVisible(el, { left: idx * 30, top: 10, width: 28, height: 28 });
    });

    const otpSwitch = runReloginScript({
      action: "findControl",
      kind: "oneTimeCodeButton",
    }) as { found: boolean; text: string };
    expect(otpSwitch.found).toBe(true);

    const otpBoxes = runReloginScript({
      action: "findControl",
      kind: "otpBoxes",
    }) as { found: boolean; count: number; boxes: Array<{ x: number; y: number }> };
    expect(otpBoxes.found).toBe(true);
    expect(otpBoxes.count).toBe(6);

    const ws = runReloginScript({
      action: "findControl",
      kind: "workspaceButton",
    }) as { found: boolean; text: string };
    expect(ws).toMatchObject({ found: true, text: "Personal Workspace" });
  });
});
