import fs from "node:fs";
import path from "node:path";
import { afterEach, describe, expect, it } from "vitest";

const SCRIPT_PATH = path.resolve(
  __dirname,
  "../../../../crates/keeper-core/page-scripts/icloud-hme.js"
);
const scriptSource = fs.readFileSync(SCRIPT_PATH, "utf8");
const runIcloudScript = new Function(`return (${scriptSource});`)() as (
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

describe("page-scripts/icloud-hme.js", () => {
  it("locates management dialog button inside named article and reads candidate & form fields", () => {
    document.body.innerHTML = `
      <article aria-label="隐藏邮件地址">
        <h2>隐藏邮件地址</h2>
        <button aria-haspopup="dialog" aria-label="Show more options"></button>
      </article>
      <div class="AddEmailPage">
        <p class="GeneratedEmail-hme">fresh.alias@icloud.com</p>
        <input id="label" placeholder="Label your email address (for example, Shopping)" value="固定标签" />
        <textarea id="note">固定备注</textarea>
        <button>Create email address</button>
      </div>
    `;
    document.querySelectorAll("article, button, p, input, textarea").forEach((el) => markVisible(el));

    const entry = runIcloudScript({ action: "findManagementEntry" }) as {
      count: number;
      visible: boolean;
    };
    expect(entry).toMatchObject({ count: 1, visible: true });

    const candidate = runIcloudScript({ action: "readCandidate" }) as {
      count: number;
      visible: boolean;
      email: string;
    };
    expect(candidate).toEqual({ count: 1, visible: true, email: "fresh.alias@icloud.com" });

    const values = runIcloudScript({ action: "readFormValues" }) as {
      labelFound: boolean;
      labelValue: string;
      noteFound: boolean;
      noteValue: string;
    };
    expect(values).toEqual({
      labelFound: true,
      labelValue: "固定标签",
      noteFound: true,
      noteValue: "固定备注",
    });
  });

  it("matches email rows strictly by .searchable-card-subtitle and never by labels or notes", () => {
    document.body.innerHTML = `
      <button id="decoy">
        <span class="label">target@icloud.com</span>
        <span class="searchable-card-subtitle">other@icloud.com</span>
      </button>
      <div class="HomePage-inactiveEmailList">
        <button id="real-inactive">
          <span class="label">购物</span>
          <span class="searchable-card-subtitle">TARGET@icloud.com</span>
        </button>
      </div>
      <div class="EmailDetail-hmeField">
        <span class="LabeledField-value">target@icloud.com</span>
      </div>
      <div role="dialog">
        <div id="alert-panel">
          <h2>是否要删除此电子邮件地址？</h2>
          <button>取消</button>
          <button>删除</button>
        </div>
      </div>
    `;
    document.querySelectorAll("button, span, div, h2").forEach((el) => markVisible(el));

    const inactive = runIcloudScript({
      action: "findEmailRow",
      email: "target@icloud.com",
      inactiveOnly: true,
    }) as { count: number; visible: boolean };
    expect(inactive).toMatchObject({ count: 1, visible: true });

    const detail = runIcloudScript({ action: "readDetailEmail" }) as {
      count: number;
      visible: boolean;
      email: string;
    };
    expect(detail).toEqual({ count: 1, visible: true, email: "target@icloud.com" });

    const confirm = runIcloudScript({
      action: "findConfirmDialog",
      detailAction: "delete",
    }) as { alertCount: number; alertVisible: boolean; promptCount: number; buttonFound: boolean };
    expect(confirm).toMatchObject({
      alertCount: 1,
      alertVisible: true,
      promptCount: 1,
      buttonFound: true,
    });
  });
});
