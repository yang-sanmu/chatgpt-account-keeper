((options) => {
  const opts = options && typeof options === "object" ? options : {};
  const action = String(opts.action || "signals");

  function hasVisibleBox(el) {
    if (!el || !el.isConnected) return false;
    const style = window.getComputedStyle(el);
    if (!style || style.display === "none" || style.visibility === "hidden" || style.opacity === "0") {
      return false;
    }
    if (typeof el.getBoundingClientRect === "function") {
      const rect = el.getBoundingClientRect();
      if (rect.width > 0 && rect.height > 0) return true;
    }
    if (typeof el.getClientRects === "function") {
      const rects = el.getClientRects();
      for (let i = 0; i < rects.length; i++) {
        if (rects[i].width > 0 && rects[i].height > 0) return true;
      }
    }
    return false;
  }

  function isEnabled(el) {
    if (!el) return false;
    if (el.disabled === true) return false;
    if (el.getAttribute && el.getAttribute("aria-disabled") === "true") return false;
    return true;
  }

  function textOf(el) {
    if (!el) return "";
    if (typeof el.innerText === "string" && el.innerText.length > 0) return el.innerText.trim();
    return String(el.textContent || "").trim();
  }

  function querySafe(sel) {
    try {
      return Array.from(document.querySelectorAll(sel));
    } catch (_) {
      return [];
    }
  }

  function centerOf(el, scroll) {
    if (scroll && typeof el.scrollIntoView === "function") {
      try {
        el.scrollIntoView({ block: "center", inline: "center" });
      } catch (_) {}
    }
    const rect = el.getBoundingClientRect();
    return {
      x: rect.left + rect.width / 2,
      y: rect.top + rect.height / 2,
      width: rect.width,
      height: rect.height,
    };
  }

  function matchByCss(selectors, requireEnabled) {
    for (const sel of selectors) {
      for (const el of querySafe(sel)) {
        if (!hasVisibleBox(el)) continue;
        if (requireEnabled && !isEnabled(el)) continue;
        return el;
      }
    }
    return null;
  }

  function matchButtonsByText(tagSelector, matchers, requireEnabled) {
    const els = querySafe(tagSelector).filter((el) => hasVisibleBox(el) && (!requireEnabled || isEnabled(el)));
    for (const matcher of matchers) {
      for (const el of els) {
        const txt = textOf(el);
        const low = txt.toLowerCase();
        if (matcher.exact) {
          if (txt === matcher.exact || low === matcher.exact.toLowerCase()) return el;
        } else if (matcher.includes) {
          if (!low.includes(matcher.includes.toLowerCase())) continue;
          if (
            Array.isArray(matcher.excludes) &&
            matcher.excludes.some((ex) => low.includes(ex.toLowerCase()))
          ) {
            continue;
          }
          return el;
        }
      }
    }
    return null;
  }

  if (action === "signals") {
    const title = String(document.title || "");
    const bodyText = String(
      (document.body && (typeof document.body.innerText === "string" ? document.body.innerText : document.body.textContent)) || ""
    ).slice(0, 4000);
    const visibleInputs = querySafe("input").filter((el) => {
      const style = window.getComputedStyle(el);
      return style.display !== "none" && style.visibility !== "hidden" && !el.disabled;
    });
    const hasAuthInput = visibleInputs.some((el) => {
      const t = (el.type || "").toLowerCase();
      return t === "email" || t === "password" || t === "text" || t === "tel" || t === "number";
    });
    const inputsSummary = visibleInputs.slice(0, 6).map((el) => ({
      type: el.type || "",
      name: el.name || "",
      id: el.id || "",
      ac: el.autocomplete || "",
    }));
    const buttonsSummary = querySafe("button, a[role='button'], [data-testid]")
      .filter((el) => {
        const style = window.getComputedStyle(el);
        return style.display !== "none" && style.visibility !== "hidden";
      })
      .slice(0, 8)
      .map((el) => {
        const label = String(
          textOf(el) || el.getAttribute("aria-label") || el.getAttribute("data-testid") || ""
        )
          .trim()
          .slice(0, 32);
        const dd = el.getAttribute("data-dd-action-name") || el.getAttribute("value") || "";
        return dd ? `${label}[${dd}]` : label;
      })
      .filter(Boolean);
    const hasChallengeUi = Boolean(
      document.querySelector("#challenge-running, #challenge-form, #cf-challenge-running") ||
        querySafe("iframe").some((frame) => {
          const src = String(frame.src || "");
          if (!/challenges\.cloudflare\.com|arkoselabs|funcaptcha|hcaptcha|recaptcha/i.test(src)) {
            return false;
          }
          const rect = frame.getBoundingClientRect();
          return rect.width > 10 && rect.height > 10;
        })
    );
    const hasConnectingState = querySafe("button").some((el) =>
      /connecting|conectando|carregando|wird verbunden|正在连接|読み込み|接続中/i.test(textOf(el))
    );
    return {
      url: String((window.location && window.location.href) || ""),
      title,
      text: bodyText,
      hasAuthInput,
      hasChallengeUi,
      hasConnectingState,
      inputsSummary,
      buttonsSummary,
    };
  }

  if (action === "findControl") {
    const kind = String(opts.kind || "");
    const requireEnabled = opts.requireEnabled !== false;
    const scroll = opts.scroll !== false;

    if (kind === "otpBoxes") {
      const boxes = querySafe('input[maxlength="1"]').filter(
        (el) => hasVisibleBox(el) && (!requireEnabled || isEnabled(el))
      );
      if (boxes.length >= 4) {
        return {
          found: true,
          count: boxes.length,
          boxes: boxes.map((el) => {
            const pos = centerOf(el, scroll);
            return { x: pos.x, y: pos.y, value: String(el.value || "") };
          }),
        };
      }
      return { found: false, count: boxes.length, boxes: [] };
    }

    let foundEl = null;

    if (kind === "emailInput") {
      foundEl = matchByCss(
        [
          'input[type="email"]',
          'input[name="email"]',
          'input[name="username"]',
          'input[autocomplete="username"]',
          'input[id*="email" i]',
          'input[placeholder*="Email" i]',
          'input[placeholder*="邮箱"]',
        ],
        requireEnabled
      );
    } else if (kind === "passwordInput") {
      foundEl = matchByCss(
        [
          'input[type="password"]',
          'input[name="password"]',
          'input[autocomplete="current-password"]',
        ],
        requireEnabled
      );
    } else if (kind === "otpSingleInput") {
      foundEl = matchByCss(
        [
          'input[name="code"]',
          'input[autocomplete="one-time-code"]',
          'input[id*="code" i]',
          'input[inputmode="numeric"]',
          'input[placeholder*="code" i]',
          'input[placeholder*="验证码"]',
        ],
        requireEnabled
      );
    } else if (kind === "continueButton") {
      foundEl =
        matchByCss(
          [
            '[role="dialog"] button[data-dd-action-name="Continue"]',
            'button[data-dd-action-name="Continue"]',
            '[role="dialog"] button[type="submit"]:not([value="resend"]):not([name*="resend" i])',
          ],
          requireEnabled
        ) ||
        matchButtonsByText(
          "button",
          [
            { exact: "Continue" },
            { exact: "继续" },
            { exact: "続ける" },
            { exact: "続行" },
            { exact: "確認コードを送信" },
            { exact: "계속" },
            { exact: "Continuar" },
            { exact: "Continuer" },
            { exact: "Weiter" },
            { exact: "Verify" },
            { exact: "验证" },
            { includes: "Continue", excludes: ["Google", "Apple", "phone"] },
          ],
          requireEnabled
        ) ||
        matchByCss(
          ['button[type="submit"]:not([value="resend"]):not([name*="resend" i])'],
          requireEnabled
        );
    } else if (kind === "oneTimeCodeButton") {
      foundEl =
        matchByCss(
          [
            'button[data-dd-action-name="Continue with one-time code"]',
            'button[value="passwordless_login_send_otp"]',
          ],
          requireEnabled
        ) ||
        matchButtonsByText(
          "button, a",
          [
            { includes: "Continue with one-time code" },
            { includes: "Log in with a one-time code" },
            { includes: "one-time code" },
            { includes: "ワンタイムコード" },
            { includes: "일회용 코드" },
            { includes: "一次性代码" },
            { includes: "一次性验证码" },
            { includes: "邮箱验证码" },
            { includes: "código de uso único" },
            { includes: "código único" },
            { includes: "Einmalcode" },
          ],
          requireEnabled
        );
    } else if (kind === "resendButton") {
      foundEl =
        matchByCss(['button[value="resend"]'], requireEnabled) ||
        matchButtonsByText(
          "button",
          [
            { includes: "Resend email" },
            { includes: "Resend code" },
            { includes: "Send a new code" },
            { includes: "Resend" },
            { includes: "重新发送" },
            { includes: "メールを再送信" },
            { includes: "Reenviar" },
            { includes: "Erneut senden" },
            { includes: "다시 보내기" },
          ],
          requireEnabled
        );
    } else if (kind === "landingLoginButton") {
      foundEl =
        matchByCss(['[data-testid="login-button"]'], requireEnabled) ||
        matchButtonsByText(
          "button, a",
          [
            { includes: "Log in" },
            { includes: "登录" },
            { includes: "ログイン" },
            { includes: "로그인" },
          ],
          requireEnabled
        );
    } else if (kind === "workspaceButton") {
      const candidates = querySafe("button, [role='button']").filter((el) => {
        if (!hasVisibleBox(el) || (requireEnabled && !isEnabled(el))) return false;
        const txt = textOf(el);
        if (!txt) return false;
        if (/log out|sign out|退出|注销|cancel|取消|back|返回|help|帮助/i.test(txt)) return false;
        return true;
      });
      if (candidates.length >= 1 && candidates.length <= 6) {
        foundEl = candidates[0];
      }
    } else if (kind === "cookieBanner") {
      foundEl = matchButtonsByText(
        "button",
        [{ includes: "Reject non-essential" }, { includes: "Accept all" }, { includes: "Accept" }],
        requireEnabled
      );
    }

    if (!foundEl) return { found: false };
    const pos = centerOf(foundEl, scroll);
    return {
      found: true,
      x: pos.x,
      y: pos.y,
      value: typeof foundEl.value === "string" ? foundEl.value : "",
      text: textOf(foundEl),
      tag: String(foundEl.tagName || "").toLowerCase(),
      type: String(foundEl.type || "").toLowerCase(),
    };
  }

  if (action === "readEmailValue") {
    const el = matchByCss(
      [
        'input[type="email"]',
        'input[name="email"]',
        'input[name="username"]',
        'input[autocomplete="username"]',
        'input[id*="email" i]',
        'input[placeholder*="Email" i]',
        'input[placeholder*="邮箱"]',
      ],
      false
    );
    return {
      found: Boolean(el),
      value: el && typeof el.value === "string" ? el.value : "",
    };
  }

  return { error: `unknown action: ${action}` };
})
