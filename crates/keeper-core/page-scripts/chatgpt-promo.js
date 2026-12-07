(async function chatgptPromoProbe(options) {
  const opts = options && typeof options === "object" ? options : {};
  const fetchTimeoutMs =
    Number.isFinite(opts.fetchTimeoutMs) && opts.fetchTimeoutMs > 0
      ? opts.fetchTimeoutMs
      : 4000;
  const campaigns = Array.isArray(opts.campaigns) ? opts.campaigns : [];
  const readyAttempts =
    Number.isFinite(opts.tokenReadyAttempts) && opts.tokenReadyAttempts > 0
      ? Math.floor(opts.tokenReadyAttempts)
      : 4;
  const readyDelayMs =
    Number.isFinite(opts.tokenReadyDelayMs) && opts.tokenReadyDelayMs >= 0
      ? opts.tokenReadyDelayMs
      : 900;
  const readyBudgetMs =
    Number.isFinite(opts.tokenReadyBudgetMs) && opts.tokenReadyBudgetMs > 0
      ? opts.tokenReadyBudgetMs
      : 7000;

  const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
  const startedAt = Date.now();

  const fetchTextWithTimeout = async (url, init) => {
    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), fetchTimeoutMs);
    try {
      const response = await fetch(url, { ...(init || {}), signal: controller.signal });
      return { status: response.status, text: await response.text() };
    } finally {
      clearTimeout(timer);
    }
  };

  const readToken = async () => {
    const result = await fetchTextWithTimeout("/api/auth/session", {
      headers: { accept: "application/json" },
    });
    if (result.status !== 200) {
      return { ok: false, detail: `会话接口返回 ${result.status}` };
    }
    const session = JSON.parse(result.text);
    const token =
      session && typeof session === "object" && !Array.isArray(session)
        ? session.accessToken
        : null;
    if (typeof token !== "string" || !token.trim()) {
      return { ok: false, detail: "session 未提供 accessToken" };
    }
    const id = session.account?.id;
    const accountId =
      typeof id === "string" && /^[a-z\d_-]{1,128}$/iu.test(id) ? id : null;
    const email =
      typeof session.user?.email === "string" && session.user.email.trim()
        ? session.user.email.trim()
        : null;
    return { ok: true, token, accountId, email };
  };

  let token = null;
  let accountId = null;
  let email = null;
  let lastDetail = "未能读取优惠检查凭据";
  for (let attempt = 0; attempt < readyAttempts; attempt++) {
    if (attempt > 0 && Date.now() - startedAt >= readyBudgetMs) break;
    if (attempt > 0) await sleep(readyDelayMs);
    let candidate;
    try {
      candidate = await readToken();
    } catch (error) {
      lastDetail = `读取优惠检查凭据失败：${String(error && error.message ? error.message : error)}`;
      continue;
    }
    if (candidate.ok !== true) {
      lastDetail = candidate.detail;
      continue;
    }
    try {
      const me = await fetchTextWithTimeout("/backend-api/me", {
        headers: {
          accept: "application/json",
          authorization: `Bearer ${candidate.token}`,
        },
      });
      if (me.status === 200) {
        token = candidate.token;
        accountId = candidate.accountId;
        email = candidate.email;
        break;
      }
      lastDetail = `登录凭据尚未生效（鉴权接口返回 ${me.status}），未查询优惠资格`;
    } catch (error) {
      lastDetail = `校验登录凭据失败：${String(error && error.message ? error.message : error)}`;
    }
  }
  if (!token) return { ok: false, detail: lastDetail };

  const inspectCampaign = async (campaign) => {
    const coupon =
      campaign && typeof campaign.coupon === "string" ? campaign.coupon : "";
    if (!coupon) return { ok: false, coupon, detail: "优惠券配置无效" };
    const url =
      `/backend-api/promo_campaign/check_coupon?coupon=${encodeURIComponent(coupon)}` +
      "&is_coupon_from_query_param=true";
    try {
      const result = await fetchTextWithTimeout(url, {
        headers: {
          accept: "application/json",
          authorization: `Bearer ${token}`,
        },
      });
      if (result.status !== 200) {
        return {
          ok: false,
          coupon,
          detail: `优惠接口返回 ${result.status}`,
        };
      }
      let payload;
      try {
        payload = JSON.parse(result.text);
      } catch {
        return { ok: false, coupon, detail: "优惠接口未返回 JSON" };
      }
      const validObject =
        !!payload && typeof payload === "object" && !Array.isArray(payload);
      if (!validObject || payload.coupon !== coupon) {
        return { ok: false, coupon, detail: `${coupon}：优惠接口返回结构不符合预期` };
      }
      if (payload.state === "offline") {
        return {
          ok: false,
          coupon,
          detail: `${coupon}：优惠接口未认证本次请求（返回 offline），无法确认资格；稍后重试即可`,
        };
      }
      if (payload.state !== "eligible" && payload.state !== "not_eligible") {
        return { ok: false, coupon, detail: `${coupon}：优惠接口返回未知状态，无法确认资格` };
      }
      return { ok: true, coupon, eligible: payload.state === "eligible" };
    } catch (error) {
      return {
        ok: false,
        coupon,
        detail: `优惠接口请求失败：${String(error && error.message ? error.message : error)}`,
      };
    }
  };

  const inspectAccountOffers = async () => {
    if (!accountId || !opts.accountsCheckPath) return null;
    const path = opts.accountsCheckPath;
    try {
      const result = await fetchTextWithTimeout(
        `${path}?timezone_offset_min=${new Date().getTimezoneOffset()}`,
        {
          headers: {
            accept: "application/json",
            authorization: `Bearer ${token}`,
            "chatgpt-account-id": accountId,
            "x-openai-target-path": path,
            "x-openai-target-route": path,
          },
        }
      );
      return result.status === 200 ? JSON.parse(result.text) : null;
    } catch {
      return null;
    }
  };

  const [results, offers] = await Promise.all([
    Promise.all(campaigns.map(inspectCampaign)),
    inspectAccountOffers(),
  ]);

  return {
    ok: true,
    ...(offers ? { offers, accountId } : {}),
    ...(email ? { email } : {}),
    campaigns: Object.fromEntries(
      results.map((result) => [
        result.coupon,
        result.ok === true
          ? { ok: true, eligible: result.eligible === true }
          : { ok: false, detail: String(result.detail || "未能确认该优惠券") },
      ])
    ),
  };
})
