((options) => {
  const opts = options && typeof options === "object" ? options : {};
  const action = String(opts.action || "snapshot");

  const styles = new Map();
  const visibility = new Map();

  function styleOf(node) {
    if (!styles.has(node)) styles.set(node, window.getComputedStyle(node));
    return styles.get(node);
  }

  function hasBox(rects) {
    for (let i = 0; i < rects.length; i++) {
      const r = rects[i];
      if (r && r.width > 0 && r.height > 0) return true;
    }
    return false;
  }

  function textVisible(node) {
    if (typeof document.createRange !== "function") {
      return String(node.textContent || "").trim().length > 0;
    }
    try {
      const range = document.createRange();
      range.selectNodeContents(node);
      if (typeof range.getClientRects === "function") {
        const rects = range.getClientRects();
        if (rects && rects.length > 0) return hasBox(rects);
      }
    } catch (_) {}
    return false;
  }

  function isVisible(node) {
    if (!node || !node.isConnected) return false;
    if (visibility.has(node)) return visibility.get(node);
    const style = styleOf(node);
    if (!style || style.visibility !== "visible" || style.display === "none") {
      visibility.set(node, false);
      return false;
    }
    const ownRects = typeof node.getClientRects === "function" ? node.getClientRects() : [];
    let result = hasBox(ownRects);
    if (!result && style.display === "contents") {
      const children = Array.from(node.childNodes || []);
      result = children.some((child) => {
        if (child.nodeType === 3) return textVisible(child);
        if (child.nodeType === 1) return isVisible(child);
        return false;
      });
    }
    visibility.set(node, result);
    return result;
  }

  function renderedText(node) {
    if (!node) return "";
    const style = styleOf(node);
    if (style && style.display === "contents") {
      return Array.from(node.childNodes || [])
        .map((child) => {
          if (child.nodeType === 3) return textVisible(child) ? String(child.textContent || "") : "";
          if (child.nodeType !== 1 || !isVisible(child)) return "";
          const text = renderedText(child);
          const display = styleOf(child).display || "";
          return display === "contents" || display.startsWith("inline") ? text : `\n${text}\n`;
        })
        .join("");
    }
    if (typeof node.innerText === "string") return node.innerText;
    return String(node.textContent || "");
  }

  function isEnabled(node) {
    if (!node) return false;
    if (node.disabled === true) return false;
    const ariaDisabled = node.getAttribute && node.getAttribute("aria-disabled");
    if (ariaDisabled === "true") return false;
    return true;
  }

  function querySafe(selector) {
    if (!selector || typeof selector !== "string") return [];
    try {
      return Array.from(document.querySelectorAll(selector));
    } catch (_) {
      return [];
    }
  }

  function combinedSelector(list) {
    if (!Array.isArray(list)) return typeof list === "string" ? list : "";
    return list.filter((s) => typeof s === "string" && s.trim()).join(", ");
  }

  function composerValue(el) {
    if (!el) return "";
    if (typeof el.value === "string") return el.value;
    if (typeof el.innerText === "string") return el.innerText;
    return String(el.textContent || "");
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

  if (action === "snapshot") {
    const selectors = opts.selectors && typeof opts.selectors === "object" ? opts.selectors : {};
    const latestOnly = Boolean(opts.latestOnly);
    const userSel = combinedSelector(
      selectors.userMessage || [
        "[data-message-author-role='user']",
        "[data-turn='user']",
        "[data-content-search-unit-key$=':user']",
        "[data-chatgpt-search-unit-key$=':user']",
        "[data-user-message-bubble]",
      ]
    );
    const assistantSel = combinedSelector(selectors.assistantMessage);
    const stopSel = combinedSelector(selectors.stopButton);
    const composerSel = combinedSelector(selectors.composer);
    const loginSel = String(
      opts.loginSelector ||
        "button[data-testid='login-button'], a[href*='/auth/login'], #modal-no-auth-login"
    );

    const messages = (raw) => {
      const nodes = raw.filter(isVisible);
      // 同一条消息可能同时被回退 article 与内层角色节点命中，保留最内层角色节点
      return nodes.filter((node) => !nodes.some((child) => child !== node && node.contains(child)));
    };

    const unitSelector = "[data-content-search-unit-key], [data-chatgpt-search-unit-key]";
    const identity = (node) => {
      const owner = node.closest(
        `[data-message-id], [data-turn-id], [data-testid^='conversation-turn-'], ${unitSelector}, [data-turn-key]`
      );
      if (!owner) return null;
      return (
        owner.getAttribute("data-message-id") ||
        owner.getAttribute("data-turn-id") ||
        owner.getAttribute("data-testid") ||
        owner.getAttribute("data-content-search-unit-key") ||
        owner.getAttribute("data-chatgpt-search-unit-key") ||
        owner.getAttribute("data-turn-key") ||
        null
      );
    };

    const rawUsers = querySafe(userSel);
    const rawReplies = querySafe(assistantSel);
    const users = messages(rawUsers);
    const lastUser = users.length ? users[users.length - 1] : null;
    const replyNodes = messages(rawReplies);
    const streaming = (node) =>
      node.matches("[data-is-streaming='true'], [aria-busy='true']") ||
      Boolean(node.querySelector("[data-is-streaming='true'], [aria-busy='true']"));

    const replySlice = latestOnly ? replyNodes.slice(-1) : replyNodes;
    const replies = replySlice.map((node) => {
      const bodySelector = ".markdown, [data-markdown-text-style='assistant-message']";
      const markdown = [
        ...(node.matches(bodySelector) ? [node] : []),
        ...Array.from(node.querySelectorAll(bodySelector)),
      ].filter(isVisible);
      const roots = markdown.filter(
        (part) => !markdown.some((parent) => parent !== part && parent.contains(part))
      );
      const text = (
        roots.length
          ? roots.map(renderedText).join("\n")
          : node.closest(unitSelector)
            ? ""
            : renderedText(node)
      ).trim();
      const afterUser = Boolean(
        lastUser && lastUser.compareDocumentPosition(node) & 4 /* DOCUMENT_POSITION_FOLLOWING */
      );
      return {
        id: identity(node),
        text,
        afterUser,
        streaming: streaming(node),
      };
    });

    const input = querySafe(composerSel).find(isVisible) || null;
    const alerts = querySafe("[role='alert'], [data-testid='conversation-turn-error']")
      .filter(isVisible)
      .map((node) => renderedText(node).trim());
    const error =
      alerts.find((text) =>
        /something went wrong|error (?:occurred|generating)|network error|too many requests|usage limit|达到.{0,12}上限|出了点问题|发生错误|网络错误|请求过多/i.test(
          text
        )
      ) || null;

    const userSlice = latestOnly ? users.slice(-1) : users;
    const pathname = String((window.location && window.location.pathname) || "");
    const pageKind = /^\/c\//.test(pathname)
      ? "conversation"
      : pathname === "/"
        ? "new-chat"
        : "other";

    const stopList = Array.isArray(selectors.stopButton)
      ? selectors.stopButton
      : typeof selectors.stopButton === "string" && selectors.stopButton.trim()
        ? [selectors.stopButton]
        : [];
    let stopButtonMatched = null;
    let stopButtonMatchedIndex = null;
    for (let i = 0; i < stopList.length; i++) {
      const sel = stopList[i];
      if (typeof sel !== "string" || !sel.trim()) continue;
      if (querySafe(sel).some(isVisible)) {
        stopButtonMatched = sel;
        stopButtonMatchedIndex = i;
        break;
      }
    }

    return {
      replies,
      users: userSlice.map((node) => ({
        id: identity(node),
        text: renderedText(node).trim(),
      })),
      assistantCount: replyNodes.length,
      userCount: users.length,
      generating: stopButtonMatched !== null || replyNodes.some(streaming),
      stopButtonMatched,
      stopButtonMatchedIndex,
      composerText: input ? composerValue(input).trim() : null,
      loginRequired: querySafe(loginSel).some(isVisible),
      error: error ? error.slice(0, 300) : null,
      dom: {
        rawAssistantCount: rawReplies.length,
        rawUserCount: rawUsers.length,
        layoutlessAssistantCount: rawReplies.filter((n) => styleOf(n).display === "contents").length,
        layoutlessUserCount: rawUsers.filter((n) => styleOf(n).display === "contents").length,
        turnCount: querySafe("[data-testid^='conversation-turn-'], [data-turn-key]").length,
        searchUnitCount: querySafe(unitSelector).length,
        markdownCount: querySafe(".markdown, [data-markdown-text-style='assistant-message']").filter(
          isVisible
        ).length,
        frameCount: document.querySelectorAll("iframe").length,
        readyState: document.readyState,
        visibility: document.visibilityState,
        pageKind,
      },
    };
  }

  if (action === "findVisible") {
    const selectors = Array.isArray(opts.selectors) ? opts.selectors : [];
    const requireEnabled = opts.requireEnabled === true;
    const scroll = opts.scroll !== false;
    for (let i = 0; i < selectors.length; i++) {
      const sel = selectors[i];
      const matches = querySafe(sel);
      for (const el of matches) {
        if (!isVisible(el)) continue;
        if (requireEnabled && !isEnabled(el)) continue;
        const pos = centerOf(el, scroll);
        return {
          found: true,
          matched: sel,
          matchedIndex: i,
          x: pos.x,
          y: pos.y,
          value: composerValue(el),
          text: renderedText(el).trim(),
          enabled: isEnabled(el),
          isContentEditable: Boolean(el.isContentEditable),
        };
      }
    }
    return { found: false, matched: null, matchedIndex: -1 };
  }

  if (action === "countSelectors") {
    const selectors = Array.isArray(opts.selectors) ? opts.selectors : [];
    const counts = [];
    const visibleCounts = [];
    let totalCount = 0;
    let visibleCount = 0;
    let firstVisibleSelector = null;
    let firstVisibleIndex = -1;
    const seen = new Set();
    for (let i = 0; i < selectors.length; i++) {
      const sel = selectors[i];
      const matches = querySafe(sel);
      counts.push(matches.length);
      let selVisible = 0;
      for (const el of matches) {
        const vis = isVisible(el);
        if (vis) selVisible++;
        if (seen.has(el)) continue;
        seen.add(el);
        totalCount++;
        if (vis) {
          visibleCount++;
          if (firstVisibleSelector === null) {
            firstVisibleSelector = sel;
            firstVisibleIndex = i;
          }
        }
      }
      visibleCounts.push(selVisible);
    }
    return { totalCount, visibleCount, counts, visibleCounts, firstVisibleSelector, firstVisibleIndex };
  }

  if (action === "detectOverlays") {
    const memoryNux = querySafe("#modal-m3m-nux").some(isVisible);
    const loginModal = querySafe("#modal-no-auth-login, [data-testid='login-button']").some(
      isVisible
    );
    return { memoryNux, loginModal };
  }

  if (action === "readComposer") {
    const selectors = Array.isArray(opts.selectors) ? opts.selectors : [];
    for (const sel of selectors) {
      const el = querySafe(sel).find(isVisible);
      if (el) {
        const pos = centerOf(el, false);
        return {
          found: true,
          matched: sel,
          text: composerValue(el),
          x: pos.x,
          y: pos.y,
        };
      }
    }
    return { found: false, matched: null, text: null };
  }

  if (action === "focusComposer") {
    const selectors = Array.isArray(opts.selectors) ? opts.selectors : [];
    for (let i = 0; i < selectors.length; i++) {
      const sel = selectors[i];
      const el = querySafe(sel).find(isVisible);
      if (el) {
        const pos = centerOf(el, true);
        if (typeof el.focus === "function") el.focus();
        return {
          found: true,
          matched: sel,
          matchedIndex: i,
          x: pos.x,
          y: pos.y,
          text: composerValue(el),
          isContentEditable: Boolean(el.isContentEditable),
        };
      }
    }
    return { found: false, matched: null, matchedIndex: -1 };
  }

  return { error: `unknown action: ${action}` };
})
