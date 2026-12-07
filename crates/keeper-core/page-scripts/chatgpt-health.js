(async function chatgptHealthProbe(options) {
  const opts = options && typeof options === "object" ? options : {};
  const fetchTimeoutMs =
    Number.isFinite(opts.fetchTimeoutMs) && opts.fetchTimeoutMs > 0
      ? opts.fetchTimeoutMs
      : 4000;
  const retryDelayMs =
    Number.isFinite(opts.retryDelayMs) && opts.retryDelayMs >= 0
      ? opts.retryDelayMs
      : 1500;
  const maxAttempts =
    Number.isFinite(opts.attempts) && opts.attempts > 0
      ? Math.floor(opts.attempts)
      : 3;

  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  const isPlainObject = (value) => {
    if (!value || typeof value !== "object" || Array.isArray(value)) return false;
    const prototype = Object.getPrototypeOf(value);
    return prototype === Object.prototype || prototype === null;
  };
  const classifySessionPayload = (value) => {
    if (!isPlainObject(value)) return "invalid";
    const keys = Object.keys(value);
    if (keys.length === 0) return "empty";

    const hasUser = Object.prototype.hasOwnProperty.call(value, "user");
    const hasToken = Object.prototype.hasOwnProperty.call(value, "accessToken");
    if (!hasUser && !hasToken) return "invalid";

    const userIsObject = isPlainObject(value.user);
    if (hasUser && value.user !== null && !userIsObject) return "invalid";
    if (
      userIsObject &&
      value.user.email != null &&
      typeof value.user.email !== "string"
    ) {
      return "invalid";
    }
    if (
      hasToken &&
      value.accessToken !== null &&
      typeof value.accessToken !== "string"
    ) {
      return "invalid";
    }

    const hasMeaningfulSession =
      userIsObject || typeof value.accessToken === "string";
    if (
      !hasMeaningfulSession &&
      (Object.prototype.hasOwnProperty.call(value, "error") ||
        Object.prototype.hasOwnProperty.call(value, "message"))
    ) {
      return "invalid";
    }

    const userExplicitlyEmpty = !hasUser || value.user === null;
    const tokenExplicitlyEmpty = !hasToken || value.accessToken === null;
    if (userExplicitlyEmpty && tokenExplicitlyEmpty) return "empty";

    return "incomplete";
  };

  const detectChallengePage = () => {
    try {
      const marker = `${document.title ?? ""}\n${document.body?.innerText?.slice(0, 1000) ?? ""}`;
      return (
        /just a moment|verify you are human|checking your browser|security verification|验证您是真人|安全验证/i.test(
          marker
        ) ||
        !!document.querySelector(
          'iframe[src*="challenges.cloudflare.com"], input[name="cf-turnstile-response"]'
        )
      );
    } catch {
      return false;
    }
  };

  const detectLoggedOutPage = () => {
    try {
      return Array.from(
        document.querySelectorAll("#modal-no-auth-login, [data-testid='login-button']")
      ).some((element) => {
        if (element.hidden || element.getAttribute?.("aria-hidden") === "true") return false;
        const style = element.ownerDocument?.defaultView?.getComputedStyle?.(element);
        return style?.display !== "none" && style?.visibility !== "hidden";
      });
    } catch {
      return false;
    }
  };

  const fetchTextWithTimeout = async (url, init) => {
    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), fetchTimeoutMs);
    try {
      const response = await fetch(url, {
        ...(init || {}),
        signal: controller.signal,
      });
      const text = await response.text();
      return { response, text };
    } finally {
      clearTimeout(timer);
    }
  };

  const out = {
    sessionOk: false,
    sessionAttempts: 0,
    sessionJsonCount: 0,
    sessionEmptyCount: 0,
  };
  let sess = null;

  out.challengePage = detectChallengePage();

  for (let attempt = 0; attempt < maxAttempts; attempt++) {
    out.sessionAttempts++;
    try {
      const { response: res, text } = await fetchTextWithTimeout(
        "/api/auth/session",
        { headers: { accept: "application/json" } }
      );
      out.sessionStatus = res.status;
      if (res.ok) {
        try {
          const payload = JSON.parse(text);
          const payloadKind = classifySessionPayload(payload);
          if (payloadKind !== "invalid") {
            sess = payload;
            out.sessionOk = true;
            out.sessionJsonCount++;
            if (payloadKind === "empty") out.sessionEmptyCount++;
            else out.sessionIncomplete = true;
          } else {
            out.invalidSessionJson = text.slice(0, 120);
          }
        } catch {
          out.notJson = text.slice(0, 120);
        }
      }
    } catch (e) {
      out.sessionError = String(e && e.message ? e.message : e);
    }
    if (sess?.user?.email && (!opts.captureAccessToken || sess.accessToken)) break;
    out.retried = attempt + 1;
    if (attempt < maxAttempts - 1) await sleep(retryDelayMs);
  }

  out.challengePage = out.challengePage || detectChallengePage();
  out.loggedOutPage = detectLoggedOutPage();

  out.email = sess?.user?.email ?? null;
  out.name = sess?.user?.name ?? null;
  const token = sess?.accessToken;
  out.hasToken = !!token;

  if (token) {
    try {
      const { response: res, text } = await fetchTextWithTimeout(
        "/backend-api/me",
        {
          headers: {
            accept: "application/json",
            authorization: "Bearer " + token,
          },
        }
      );
      out.meStatus = res.status;

      try {
        const payload = JSON.parse(text);
        const rootIsObject =
          !!payload && typeof payload === "object" && !Array.isArray(payload);
        const meId =
          rootIsObject && typeof payload.id === "string"
            ? payload.id.trim()
            : "";
        const meEmail =
          rootIsObject && typeof payload.email === "string"
            ? payload.email.trim()
            : "";
        const sessionEmail = String(sess?.user?.email ?? "").trim();
        out.meParseOk = rootIsObject;
        out.meValidUser =
          !!meId &&
          !!meEmail &&
          meEmail.includes("@") &&
          !!sessionEmail &&
          meEmail.toLowerCase() === sessionEmail.toLowerCase();
        if (
          opts.captureAccessToken &&
          res.status === 200 &&
          out.meValidUser &&
          typeof token === "string" &&
          /^[!-~]{1,16384}$/u.test(token)
        ) {
          out.accessToken = token;
        }
      } catch {
        out.meParseOk = false;
        out.meValidUser = false;
      }

      out.meTokenInvalid =
        res.status === 401 &&
        text
          .toLowerCase()
          .includes("your authentication token has been invalidated");
    } catch (e) {
      out.meError = String(e && e.message ? e.message : e);
    }
  }
  return out;
})
