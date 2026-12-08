import fs from "node:fs";
import path from "node:path";
import { afterEach, describe, expect, it } from "vitest";

const SCRIPT_PATH = path.resolve(
  __dirname,
  "../../../../crates/keeper-core/page-scripts/chatgpt-chat.js"
);
const scriptSource = fs.readFileSync(SCRIPT_PATH, "utf8");
const runChatScript = new Function(`return (${scriptSource});`)() as (
  opts: Record<string, unknown>
) => Record<string, unknown>;

function markVisible(el: Element, rect = { left: 10, top: 20, width: 200, height: 40 }) {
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

function markEmptyBox(el: Element) {
  Object.defineProperty(el, "getBoundingClientRect", {
    configurable: true,
    value: () => ({ left: 0, top: 0, width: 0, height: 0, right: 0, bottom: 0, x: 0, y: 0 }),
  });
  Object.defineProperty(el, "getClientRects", {
    configurable: true,
    value: () => [],
  });
}

afterEach(() => {
  document.body.innerHTML = "";
});

describe("page-scripts/chatgpt-chat.js", () => {
  it("deduplicates nested fallback article + role nodes and respects display:contents wrappers", () => {
    document.body.innerHTML = `
      <article data-testid="conversation-turn-1" data-turn="user">
        <div data-message-author-role="user" data-message-id="u1">你好</div>
      </article>
      <article data-testid="conversation-turn-2" data-turn="assistant" style="display: contents">
        <div data-message-author-role="assistant" data-message-id="a1" style="display: contents">
          <div class="markdown"><p>这是来自无盒包装器的回复</p></div>
        </div>
      </article>
      <textarea id="prompt-textarea">未发送草稿</textarea>
    `;
    const userArticle = document.querySelector("[data-turn='user']")!;
    const userInner = document.querySelector("[data-message-author-role='user']")!;
    const asstArticle = document.querySelector("[data-turn='assistant']")!;
    const asstInner = document.querySelector("[data-message-author-role='assistant']")!;
    const markdown = document.querySelector(".markdown")!;
    const composer = document.querySelector("#prompt-textarea")!;

    markVisible(userArticle);
    markVisible(userInner);
    markEmptyBox(asstArticle);
    markEmptyBox(asstInner);
    markVisible(markdown);
    markVisible(composer);

    const snap = runChatScript({
      action: "snapshot",
      selectors: {
        composer: ["#prompt-textarea"],
        stopButton: ["button[data-testid='stop-button']"],
        assistantMessage: ["[data-message-author-role='assistant']", "article[data-turn='assistant']"],
        userMessage: ["[data-message-author-role='user']", "article[data-turn='user']"],
      },
    }) as {
      assistantCount: number;
      userCount: number;
      replies: Array<{ id: string | null; text: string; afterUser: boolean; streaming: boolean }>;
      users: Array<{ id: string | null; text: string }>;
      composerText: string | null;
      generating: boolean;
      dom: { layoutlessAssistantCount: number };
    };

    expect(snap.userCount).toBe(1);
    expect(snap.assistantCount).toBe(1);
    expect(snap.users[0]).toEqual({ id: "u1", text: "你好" });
    expect(snap.replies[0]).toMatchObject({
      id: "a1",
      text: "这是来自无盒包装器的回复",
      afterUser: true,
      streaming: false,
    });
    expect(snap.composerText).toBe("未发送草稿");
    expect(snap.generating).toBe(false);
    expect(snap.dom.layoutlessAssistantCount).toBeGreaterThanOrEqual(1);
  });

  it("ignores non-markdown headings inside grouped search-unit turns and surfaces error alerts", () => {
    document.body.innerHTML = `
      <div data-content-search-unit-key="turn-9:assistant">
        <h5>ChatGPT said:</h5>
        <div data-message-author-role="assistant">Thinking...</div>
      </div>
      <div role="alert">Too many requests, please slow down</div>
    `;
    const asst = document.querySelector("[data-message-author-role='assistant']")!;
    const alert = document.querySelector("[role='alert']")!;
    markVisible(asst);
    markVisible(alert);

    const snap = runChatScript({
      action: "snapshot",
      selectors: {
        composer: ["#prompt-textarea"],
        stopButton: ["button[data-testid='stop-button']"],
        assistantMessage: ["[data-message-author-role='assistant']"],
        userMessage: ["[data-message-author-role='user']"],
      },
    }) as { replies: Array<{ text: string }>; error: string | null };

    expect(snap.replies[0]?.text).toBe("");
    expect(snap.error).toContain("Too many requests");
  });

  it("finds visible enabled controls and detects overlays", () => {
    document.body.innerHTML = `
      <div id="modal-m3m-nux">Memory NUX</div>
      <button data-testid="send-button" disabled>Send</button>
      <button aria-label="Send prompt">Send 2</button>
    `;
    const modal = document.querySelector("#modal-m3m-nux")!;
    const disabledBtn = document.querySelector("[data-testid='send-button']")!;
    const enabledBtn = document.querySelector("[aria-label='Send prompt']")!;
    markVisible(modal);
    markVisible(disabledBtn, { left: 0, top: 0, width: 40, height: 30 });
    markVisible(enabledBtn, { left: 100, top: 200, width: 60, height: 30 });

    const overlays = runChatScript({ action: "detectOverlays" }) as {
      memoryNux: boolean;
      loginModal: boolean;
    };
    expect(overlays).toEqual({ memoryNux: true, loginModal: false });

    const found = runChatScript({
      action: "findVisible",
      selectors: ["button[data-testid='send-button']", "button[aria-label='Send prompt']"],
      requireEnabled: true,
    }) as { found: boolean; matched: string; matchedIndex: number; x: number; y: number };
    expect(found).toMatchObject({
      found: true,
      matched: "button[aria-label='Send prompt']",
      matchedIndex: 1,
      x: 130,
      y: 215,
    });
  });

  it("distinguishes streaming state from visible stopButton selector and reports fallback index", () => {
    document.body.innerHTML = `
      <div data-message-author-role="assistant" data-message-id="a1" data-is-streaming="true">
        <div class="markdown">生成中</div>
      </div>
      <button data-testid="stop-button" style="display:none">Stop 0</button>
      <button aria-label="Stop streaming" style="display:none">Stop 1</button>
    `;
    markVisible(document.querySelector("[data-message-author-role='assistant']")!);
    markVisible(document.querySelector(".markdown")!);

    const withoutStop = runChatScript({
      action: "snapshot",
      selectors: {
        composer: ["#prompt-textarea"],
        stopButton: ["button[data-testid='stop-button']", "button[aria-label='Stop streaming']"],
        assistantMessage: ["[data-message-author-role='assistant']"],
      },
    }) as { generating: boolean; stopButtonMatched: string | null; stopButtonMatchedIndex: number | null };
    expect(withoutStop.generating).toBe(true);
    expect(withoutStop.stopButtonMatched).toBeNull();
    expect(withoutStop.stopButtonMatchedIndex).toBeNull();

    const fallbackStop = document.querySelector("button[aria-label='Stop streaming']") as HTMLElement;
    fallbackStop.style.display = "inline-block";
    markVisible(fallbackStop);
    const withFallback = runChatScript({
      action: "snapshot",
      selectors: {
        composer: ["#prompt-textarea"],
        stopButton: ["button[data-testid='stop-button']", "button[aria-label='Stop streaming']"],
        assistantMessage: ["[data-message-author-role='assistant']"],
      },
    }) as { generating: boolean; stopButtonMatched: string | null; stopButtonMatchedIndex: number | null };
    expect(withFallback.generating).toBe(true);
    expect(withFallback.stopButtonMatched).toBe("button[aria-label='Stop streaming']");
    expect(withFallback.stopButtonMatchedIndex).toBe(1);
  });

  it("reports per-selector visibleCounts in countSelectors for baseline delta detection", () => {
    document.body.innerHTML = `
      <div data-message-author-role="assistant">旧回复</div>
      <div data-message-author-role="assistant" style="display:none">隐藏旧回复</div>
      <article data-turn="assistant">新回复</article>
    `;
    const visibleOld = document.querySelectorAll("[data-message-author-role='assistant']")[0]!;
    const hiddenOld = document.querySelectorAll("[data-message-author-role='assistant']")[1]!;
    const visibleNew = document.querySelector("[data-turn='assistant']")!;
    markVisible(visibleOld);
    markEmptyBox(hiddenOld);
    markVisible(visibleNew);

    const counted = runChatScript({
      action: "countSelectors",
      selectors: ["[data-message-author-role='assistant']", "[data-turn='assistant']"],
    }) as { counts: number[]; visibleCounts: number[]; totalCount: number; visibleCount: number };

    expect(counted.counts).toEqual([2, 1]);
    expect(counted.visibleCounts).toEqual([1, 1]);
    expect(counted.totalCount).toBe(3);
    expect(counted.visibleCount).toBe(2);
  });
});
