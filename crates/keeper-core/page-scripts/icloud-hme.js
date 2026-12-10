((options) => {
  const opts = options && typeof options === "object" ? options : {};
  const action = String(opts.action || "");

  function isVisible(el) {
    if (!el || !el.isConnected) return false;
    const view = (el.ownerDocument && el.ownerDocument.defaultView) || window;
    let cur = el;
    while (cur && cur.nodeType === 1) {
      const style = view.getComputedStyle(cur);
      if (!style || style.display === "none" || style.visibility === "hidden") return false;
      cur = cur.parentElement;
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

  function accessibleName(el) {
    if (!el) return "";
    const doc = el.ownerDocument || document;
    const ariaLabel = el.getAttribute && el.getAttribute("aria-label");
    if (ariaLabel && ariaLabel.trim()) return ariaLabel.trim();
    const labelledBy = el.getAttribute && el.getAttribute("aria-labelledby");
    if (labelledBy && labelledBy.trim()) {
      const joined = labelledBy
        .trim()
        .split(/\s+/)
        .map((id) => {
          const ref = doc.getElementById(id);
          return ref ? textOf(ref) : "";
        })
        .filter(Boolean)
        .join(" ")
        .trim();
      if (joined) return joined;
    }
    const tag = String(el.tagName || "").toLowerCase();
    if (tag === "input" || tag === "textarea") {
      if (el.id) {
        try {
          const lbl = doc.querySelector(`label[for="${CSS.escape(el.id)}"]`);
          if (lbl) {
            const t = textOf(lbl);
            if (t) return t;
          }
        } catch (_) {}
      }
      const parentLabel = el.closest && el.closest("label");
      if (parentLabel) {
        const t = textOf(parentLabel);
        if (t) return t;
      }
      const ph = el.getAttribute && el.getAttribute("placeholder");
      if (ph && ph.trim()) return ph.trim();
      return "";
    }
    const ownText = textOf(el);
    if (ownText) return ownText;
    const title = el.getAttribute && el.getAttribute("title");
    return title ? title.trim() : "";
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

  function queryButtons(root) {
    return Array.from((root || document).querySelectorAll('button, [role="button"]'));
  }

  function findButtonsByName(root, regex) {
    return queryButtons(root).filter((el) => regex.test(accessibleName(el)));
  }

  function collectSameOriginDocs(rootDoc, frames, out) {
    out.push({ doc: rootDoc, frames });
    const iframes = Array.from(rootDoc.querySelectorAll("iframe"));
    for (const frame of iframes) {
      if (!isVisible(frame)) continue;
      try {
        const childDoc = frame.contentDocument;
        if (childDoc && childDoc !== rootDoc) {
          collectSameOriginDocs(childDoc, frames.concat([frame]), out);
        }
      } catch (_) {}
    }
    return out;
  }

  function centerInTopViewport(el, frames, scroll) {
    const pos = centerOf(el, scroll);
    let ox = 0;
    let oy = 0;
    for (const frame of frames) {
      const r = frame.getBoundingClientRect();
      ox += r.left;
      oy += r.top;
    }
    return { x: pos.x + ox, y: pos.y + oy, width: pos.width, height: pos.height };
  }

  if (action === "findManagementEntry") {
    const titleRe = /^(隐藏邮件地址|隱藏我的電子郵件|Hide My Email)$/i;
    const docs = collectSameOriginDocs(document, [], []);
    const visibleButtons = [];
    for (const entry of docs) {
      const articles = Array.from(entry.doc.querySelectorAll('article, [role="article"]'));
      for (const article of articles) {
        const name = accessibleName(article);
        if (!titleRe.test(name)) continue;
        const btns = Array.from(article.querySelectorAll('button[aria-haspopup="dialog"]'));
        for (const btn of btns) {
          if (isVisible(btn)) visibleButtons.push({ btn, frames: entry.frames });
        }
      }
    }
    if (visibleButtons.length === 1) {
      const pos = centerInTopViewport(visibleButtons[0].btn, visibleButtons[0].frames, true);
      return { count: 1, visible: true, x: pos.x, y: pos.y };
    }
    return { count: visibleButtons.length, visible: false };
  }

  if (action === "isSignInVisible") {
    const docs = collectSameOriginDocs(document, [], []);
    for (const entry of docs) {
      const btns = findButtonsByName(entry.doc, /^(登录|登入|Sign In)$/i);
      if (btns.some(isVisible)) return { visible: true };
    }
    return { visible: false };
  }

  function resolveScope(opts) {
    const needle = typeof opts.frameUrlContains === "string" ? opts.frameUrlContains : "";
    if (!needle) return { doc: document, frames: [] };
    const docs = collectSameOriginDocs(document, [], []);
    for (const entry of docs) {
      if (entry.frames.length === 0) continue;
      const lastFrame = entry.frames[entry.frames.length - 1];
      const src = (lastFrame && lastFrame.getAttribute && lastFrame.getAttribute("src")) || "";
      let href = "";
      try {
        href = (entry.doc.location && entry.doc.location.href) || "";
      } catch (_) {}
      if (src.includes(needle) || href.includes(needle)) return entry;
    }
    return null;
  }

  if (action === "findAddButton") {
    const scope = resolveScope(opts);
    if (!scope) return { count: 0, visible: false, enabled: false };
    const btns = findButtonsByName(
      scope.doc,
      /^(添加|加入|新增|设置新的电子邮件地址|設定新的電子郵件地址|Add|Set Up New Email Address)$/i
    );
    const vis = btns.filter(isVisible);
    if (btns.length === 1 && vis.length === 1) {
      const pos = centerInTopViewport(vis[0], scope.frames, true);
      return { count: 1, visible: true, enabled: isEnabled(vis[0]), x: pos.x, y: pos.y };
    }
    return { count: btns.length, visible: vis.length > 0, enabled: false };
  }

  if (action === "findCreateButton") {
    const scope = resolveScope(opts);
    if (!scope) return { count: 0, visible: false, enabled: false };
    const btns = findButtonsByName(
      scope.doc,
      /^(创建电子邮件地址|建立電子郵件地址|Create email address)$/i
    );
    const vis = btns.filter(isVisible);
    if (vis.length >= 1) {
      const btn = vis[0];
      const pos = centerInTopViewport(btn, scope.frames, true);
      return { count: btns.length, visible: true, enabled: isEnabled(btn), x: pos.x, y: pos.y };
    }
    return { count: btns.length, visible: false, enabled: false };
  }

  if (action === "readCandidate") {
    const scope = resolveScope(opts);
    if (!scope) return { count: 0, visible: false, email: "" };
    const els = Array.from(scope.doc.querySelectorAll(".AddEmailPage .GeneratedEmail-hme"));
    if (els.length === 0) return { count: 0, visible: false, email: "" };
    if (els.length > 1) return { count: els.length, visible: els.some(isVisible), email: "" };
    const el = els[0];
    const vis = isVisible(el);
    return { count: 1, visible: vis, email: vis ? textOf(el) : "" };
  }

  if (action === "findFormFields" || action === "readFormValues") {
    const scope = resolveScope(opts);
    if (!scope) {
      return action === "readFormValues"
        ? { labelFound: false, labelValue: "", noteFound: false, noteValue: "" }
        : { labelFound: false, label: null, noteFound: false, note: null };
    }
    const labelRe =
      /为电子邮件地址设置标签|為電子郵件地址加上標籤|為電子郵件地址設定標籤|Label your email address/i;
    const textboxes = Array.from(
      scope.doc.querySelectorAll('input:not([type="hidden"]):not([type="checkbox"]):not([type="radio"]):not([type="button"]):not([type="submit"]), [role="textbox"]')
    );
    const labelEl =
      textboxes.find((el) => {
        if (!isVisible(el)) return false;
        const name = accessibleName(el);
        const ph = (el.getAttribute && el.getAttribute("placeholder")) || "";
        return labelRe.test(name) || labelRe.test(ph);
      }) || null;
    const noteEl =
      Array.from(scope.doc.querySelectorAll("textarea")).find((el) => isVisible(el)) || null;

    if (action === "readFormValues") {
      return {
        labelFound: Boolean(labelEl),
        labelValue: labelEl && typeof labelEl.value === "string" ? labelEl.value : "",
        noteFound: Boolean(noteEl),
        noteValue: noteEl && typeof noteEl.value === "string" ? noteEl.value : "",
      };
    }

    const onlyField = typeof opts.field === "string" ? opts.field : "";
    const labelPos =
      labelEl && (onlyField === "" || onlyField === "label")
        ? centerInTopViewport(labelEl, scope.frames, true)
        : null;
    const notePos =
      noteEl && (onlyField === "" || onlyField === "note")
        ? centerInTopViewport(noteEl, scope.frames, true)
        : null;
    return {
      labelFound: Boolean(labelEl),
      label: labelPos
        ? {
            x: labelPos.x,
            y: labelPos.y,
            value: typeof labelEl.value === "string" ? labelEl.value : "",
          }
        : null,
      noteFound: Boolean(noteEl),
      note: notePos
        ? {
            x: notePos.x,
            y: notePos.y,
            value: typeof noteEl.value === "string" ? noteEl.value : "",
          }
        : null,
    };
  }

  if (action === "findEmailRow") {
    const scope = resolveScope(opts);
    if (!scope) return { count: 0, visible: false };
    const targetEmail = String(opts.email || "").trim().toLowerCase();
    const inactiveOnly = Boolean(opts.inactiveOnly);
    const root = inactiveOnly ? scope.doc.querySelector(".HomePage-inactiveEmailList") : scope.doc;
    if (!root || !targetEmail) return { count: 0, visible: false };
    // 严格仅匹配地址专用字段 .searchable-card-subtitle，绝不匹配标签或备注
    const matches = queryButtons(root).filter((btn) => {
      const subtitles = Array.from(btn.querySelectorAll(".searchable-card-subtitle"));
      return subtitles.some((sub) => textOf(sub).toLowerCase() === targetEmail);
    });
    if (matches.length === 1) {
      const btn = matches[0];
      const pos = centerInTopViewport(btn, scope.frames, true);
      return { count: 1, visible: isVisible(btn), x: pos.x, y: pos.y };
    }
    return { count: matches.length, visible: matches.some(isVisible) };
  }

  if (action === "readDetailEmail") {
    const scope = resolveScope(opts);
    if (!scope) return { count: 0, visible: false, email: "" };
    const els = Array.from(scope.doc.querySelectorAll(".EmailDetail-hmeField .LabeledField-value"));
    if (els.length !== 1) return { count: els.length, visible: false, email: "" };
    const vis = isVisible(els[0]);
    return { count: 1, visible: vis, email: vis ? textOf(els[0]) : "" };
  }

  if (action === "findDetailAction") {
    const scope = resolveScope(opts);
    if (!scope) return { count: 0, visible: false, enabled: false };
    const act = String(opts.detailAction || "");
    const re =
      act === "deactivate"
        ? /^(停用电子邮件地址|停用電子郵件地址|Deactivate email address)$/i
        : /^(删除地址|删除电子邮件地址|刪除地址|刪除電子郵件地址|Delete address|Delete email address)$/i;
    const btns = findButtonsByName(scope.doc, re).filter(isVisible);
    if (btns.length >= 1) {
      const pos = centerInTopViewport(btns[0], scope.frames, true);
      return { count: btns.length, visible: true, enabled: isEnabled(btns[0]), x: pos.x, y: pos.y };
    }
    return { count: 0, visible: false, enabled: false };
  }

  if (action === "findConfirmDialog") {
    const scope = resolveScope(opts);
    if (!scope) return { alertCount: 0, alertVisible: false, promptCount: 0, buttonFound: false };
    const act = String(opts.detailAction || "");
    const promptRe =
      act === "deactivate"
        ? /^(?:是否要停用此电子邮件地址[？?]|停用电子邮件地址[？?]|是否要停用此電子郵件地址[？?]|停用電子郵件地址[？?]|Deactivate email address\?)$/i
        : /^(?:是否要删除此电子邮件地址[？?]|删除电子邮件地址[？?]|是否要刪除此電子郵件地址[？?]|刪除電子郵件地址[？?]|Delete email address\?)$/i;
    const btnRe = act === "deactivate" ? /^(停用|Deactivate)$/i : /^(删除|刪除|Delete)$/i;

    const dialogs = Array.from(scope.doc.querySelectorAll('[role="dialog"]')).filter((d) =>
      Boolean(d.querySelector("#alert-panel"))
    );
    if (dialogs.length !== 1 || !isVisible(dialogs[0])) {
      return { alertCount: dialogs.length, alertVisible: false, promptCount: 0, buttonFound: false };
    }
    const dialog = dialogs[0];
    // 精确匹配包含提示文案的最内层文本节点（对齐 Playwright alert.getByText(prompt).count() === 1）
    const promptMatches = Array.from(dialog.querySelectorAll("*")).filter((el) => {
      if (!isVisible(el)) return false;
      const directText = textOf(el);
      if (!promptRe.test(directText)) return false;
      return !Array.from(el.children || []).some((ch) => isVisible(ch) && promptRe.test(textOf(ch)));
    });
    const confirmBtns = findButtonsByName(dialog, btnRe).filter(isVisible);
    const btn = confirmBtns.length === 1 ? confirmBtns[0] : null;
    const pos = btn ? centerInTopViewport(btn, scope.frames, true) : null;
    return {
      alertCount: 1,
      alertVisible: true,
      promptCount: promptMatches.length,
      buttonFound: Boolean(btn),
      button: pos ? { x: pos.x, y: pos.y, enabled: isEnabled(btn) } : null,
    };
  }

  if (action === "isAlertVisible") {
    const scope = resolveScope(opts);
    if (!scope) return { visible: false };
    const panel = scope.doc.querySelector("#alert-panel");
    return { visible: Boolean(panel && isVisible(panel)) };
  }

  return { error: `unknown action: ${action}` };
})
