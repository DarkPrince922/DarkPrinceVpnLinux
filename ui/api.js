// Клиент кабинета Bedolaga.
//
// Запросы уходят не из страницы, а через Rust — у окна приложения свой
// источник, и браузерное правило одного источника наружу бы его не пустило.

const DEFAULT_BASE = "https://cabinet.dprince.online/api";

const invoke = (command, args) => window.__TAURI__.core.invoke(command, args);

const store = {
    get base() {
        const saved = localStorage.getItem("dp_base")?.trim().replace(/\/+$/, "");
        // Ранее штатный адрес мог сохраниться в настройках приложения.
        if (!saved || saved === "https://dprince.online/api" || saved === "https://cabinet.darkprincepanel.ru/api") {
            return DEFAULT_BASE;
        }
        return saved;
    },
    get access() {
        return localStorage.getItem("dp_access");
    },
    get refresh() {
        return localStorage.getItem("dp_refresh");
    },
    get expiresAt() {
        return Number(localStorage.getItem("dp_expires") || 0);
    },
    get loggedIn() {
        return Boolean(this.refresh);
    },
    /// Ссылка, которой поделился владелец подписки. Она живёт отдельно от
    /// токенов кабинета: гость может войти в свой аккаунт и не потерять VPN,
    /// пока не оформит собственную подписку.
    get guestSubscription() {
        return localStorage.getItem("dp_guest_subscription") || "";
    },
    set guestSubscription(url) {
        if (url) localStorage.setItem("dp_guest_subscription", url);
        else localStorage.removeItem("dp_guest_subscription");
    },
    /// Версия обновления, полосу про которую закрыли крестиком. Переживает
    /// перезапуск: иначе полоса возвращалась бы при каждом запуске. Выход из
    /// аккаунта её не сбрасывает — обновление к аккаунту отношения не имеет.
    get updateHidden() {
        return localStorage.getItem("dp_update_hidden") || "";
    },
    set updateHidden(version) {
        localStorage.setItem("dp_update_hidden", version);
    },
    // Отдельная метка на каждый вход. Сохраняется при перезапуске и обновлении токенов.
    get scope() {
        let id = localStorage.getItem("dp_session");
        if (!id) {
            id = crypto.randomUUID?.() || Array.from(crypto.getRandomValues(new Uint32Array(4))).join("-");
            localStorage.setItem("dp_session", id);
        }
        return JSON.stringify([this.base, id]);
    },
    forgetAccount() {
        for (const key of ["dp_access", "dp_refresh", "dp_expires", "dp_subscription",
            "dp_last_subs", "dp_server", "dp_server_keys", "dp_sub_id", "dp_session"]) {
            localStorage.removeItem(key);
        }
    },
    save(auth, renewing = false) {
        if (!auth || !auth.access_token) return false;
        if (!renewing) this.forgetAccount();
        localStorage.setItem("dp_access", auth.access_token);
        if (auth.refresh_token) localStorage.setItem("dp_refresh", auth.refresh_token);
        const seconds = Number(auth.expires_in || 0);
        localStorage.setItem("dp_expires", String(seconds > 0 ? Date.now() + seconds * 1000 : 0));
        return true;
    },
    clear() {
        this.forgetAccount();
        return this.onClear?.();
    },
    clearGuest() {
        localStorage.removeItem("dp_guest_subscription");
    },
};

/// Хвост ?subscription_id=… для адресов кабинета, которые умеют мультитариф.
/// Пусто, если номера нет: тогда кабинет решает сам, и это правильно —
/// подписка у человека одна.
function forSub(subscriptionId) {
    return subscriptionId ? `?subscription_id=${encodeURIComponent(subscriptionId)}` : "";
}

function messageForStatus(status, serverMessage) {
    if (serverMessage) return serverMessage;
    if (status === 400 || status === 422) return "Неверные данные. Проверьте введённые значения.";
    if (status === 401) return "Неверный логин или пароль.";
    if (status === 402) return "Не хватает средств на балансе. Пополните счёт и повторите.";
    if (status === 403) return "Доступ запрещён.";
    if (status === 404) return "Сервис не найден.";
    if (status === 429) return "Слишком много попыток. Подождите немного.";
    if (status >= 500) return "Сервер временно недоступен.";
    return `Ошибка сервера (${status}).`;
}

function extractMessage(body, status) {
    try {
        const data = JSON.parse(body);
        const raw = data.detail ?? data.message ?? data.error;
        // У кабинета 402 значит ровно одно: не хватило денег на балансе.
        // Подробности он кладёт объектом и по-английски, поэтому берём
        // отсюда только сумму, а текст собираем свой.
        if (status === 402) {
            const missing = raw && typeof raw === "object" ? raw.missing_kopeks : null;
            return typeof missing === "number" && missing > 0
                ? `Не хватает ${(missing / 100).toLocaleString("ru-RU", { minimumFractionDigits: 2, maximumFractionDigits: 2 })} ₽ на балансе. Пополните счёт и повторите.`
                : null;
        }
        if (typeof raw === "string") return raw;
        if (Array.isArray(raw) && typeof raw[0]?.msg === "string") return raw[0].msg;
    } catch {
        // не JSON — сообщение возьмём по коду
    }
    return null;
}

// Обновление строго одиночное: несколько экранов, открывшихся разом, иначе
// отправили бы столько же одинаковых запросов на обновление. Ротации при
// этом нет — /cabinet/auth/refresh возвращает тот же refresh-токен обратно.
let refreshing = null;

async function refreshTokens() {
    const scope = store.scope;
    if (refreshing?.scope === scope) return refreshing.promise;
    const token = store.refresh;
    if (!token) return null;

    const promise = (async () => {
        try {
            const response = await invoke("http", {
                request: {
                    method: "POST",
                    url: `${store.base}/cabinet/auth/refresh`,
                    headers: { "Content-Type": "application/json" },
                    body: JSON.stringify({ refresh_token: token }),
                },
            });
            if (store.scope !== scope || store.refresh !== token) return null;
            if (response.status < 200 || response.status >= 300) {
                // Выходим из аккаунта только на 401. Раньше сюда попадал
                // любой ответ 4xx, и человек оказывался на экране входа из-за
                // 429 «слишком часто» или 404 от страницы провайдера вместо
                // кабинета — при живой сессии.
                //
                // 401 достаточно: /cabinet/auth/refresh отвечает им на любую
                // беду с токеном — просрочен, отозван, нет в базе, аккаунт не
                // активен, — и никогда не отвечает 403. Значит 403 пришёл не
                // от кабинета, а от чего-то по дороге.
                if (response.status === 401) {
                    await store.clear();
                    location.reload();
                }
                return null;
            }
            const auth = JSON.parse(response.body);
            return store.save(auth, true) ? auth.access_token : null;
        } catch {
            return scope === store.scope ? store.access : null;
        } finally {
            setTimeout(() => { if (refreshing?.promise === promise) refreshing = null; }, 0);
        }
    })();

    refreshing = { scope, promise };
    return promise;
}

async function validToken() {
    const token = store.access;
    if (!token) return null;
    const expiresAt = store.expiresAt;
    if (expiresAt > 0 && Date.now() > expiresAt - 30000) return refreshTokens();
    return token;
}

// Без токена — только вход, регистрация с нуля, подтверждение почты и
// пароль. «email» целиком сюда нельзя: соседний /email/register без хвоста —
// это привязка почты к уже вошедшему аккаунту, ей токен нужен.
const AUTH_FREE = /\/cabinet\/auth\/(deeplink|email\/(login|register\/standalone|verify|resend)|password|refresh)/;

// ================= доступность кабинета =================
//
// Бывает, что сервис лежит: технические работы, упал сервер бота. VPN при
// этом работать не перестаёт — узлы живут сами по себе, подписка сохранена.
// Ломается только то, что требует кабинета: оплата, продление, устройства.
// Здесь копится одно знание — «кабинет не отвечает», — по нему экран
// показывает спокойную полосу и гасит кнопки, которые всё равно не сработали
// бы. Обрыв или 5xx дважды подряд — сервис недоступен; любой нормальный
// ответ — снова жив. 4xx не в счёт: это работающий кабинет, который просто
// отказывает. Пока лежит — раз в 30 секунд проверяем сами.
// «Кабинет не ответил» — не всегда наша беда: без интернета вовсе или при
// белых списках у оператора надпись «сервис недоступен» была бы неправдой.
// Поэтому, когда кабинет не ответил, спрашиваем ещё два адреса — российский
// из белых списков и зарубежный: ничего не открывается — нет сети; только
// российский — белые списки; оба — значит, лежим мы.
const serviceHealth = {
    down: false,
    status: "ok", // ok | down | restricted | offline
    failures: 0,
    listeners: [],
    timer: null,
    classifying: false,

    onChange(listener) {
        this.listeners.push(listener);
    },

    ok() {
        this.failures = 0;
        if (this.down) this.setStatus("ok");
    },

    failed() {
        this.failures += 1;
        if (this.failures >= 2) this.classify();
    },

    /** Открывается ли адрес вообще — ответил хоть чем-то. */
    async reachable(url) {
        try {
            await invoke("http", { request: { method: "HEAD", url, headers: {}, body: null, timeout_ms: 6000 } });
            return true;
        } catch {
            return false;
        }
    },

    async classify() {
        if (this.classifying) return;
        this.classifying = true;
        try {
            const [domestic, foreign] = await Promise.all([
                this.reachable("https://ya.ru"),
                this.reachable("https://cp.cloudflare.com/generate_204"),
            ]);
            // пока проверяли, кабинет мог ответить — тогда всё уже хорошо
            if (this.failures === 0) return;
            this.setStatus(!domestic && !foreign ? "offline" : !foreign ? "restricted" : "down");
        } finally {
            this.classifying = false;
        }
    },

    /** [down] — для совместимости: true значит «кабинет недоступен, причина неизвестна». */
    set(down) {
        this.setStatus(down ? "down" : "ok");
    },

    setStatus(status) {
        const changed = status !== this.status;
        this.status = status;
        this.down = status !== "ok";
        clearInterval(this.timer);
        if (this.down) this.timer = setInterval(() => this.recheck(), 30000);
        if (changed) this.listeners.forEach((listener) => listener(this.down, status));
    },

    async recheck() {
        try {
            const response = await invoke("http", {
                request: { method: "GET", url: `${store.base}/cabinet/branding`, headers: {}, body: null, timeout_ms: 8000 },
            });
            if (response.status < 500) return this.ok();
        } catch {
            // всё ещё не отвечает
        }
        // сеть могла появиться, а кабинет нет — уточняем причину
        this.failures = Math.max(this.failures, 2);
        this.classify();
    },
};

class UnconfirmedPurchase extends Error {}

async function request(path, { method = "GET", body, raw = false, purchase = false } = {}) {
    const url = `${store.base}/${path}`;
    const needsAuth = !AUTH_FREE.test(url);
    const scope = store.scope;
    const checkSession = () => {
        if (scope !== store.scope) throw new Error("Сессия изменилась.");
    };

    const send = async (token) => {
        checkSession();
        const headers = {};
        if (body !== undefined) headers["Content-Type"] = "application/json";
        if (token) headers.Authorization = `Bearer ${token}`;
        let response;
        try {
            response = await invoke("http", {
                request: {
                    method,
                    url,
                    headers,
                    body: body === undefined ? null : JSON.stringify(body),
                },
            });
        } catch (error) {
            serviceHealth.failed();
            throw error;
        }
        checkSession();
        if (response.status >= 500) serviceHealth.failed();
        else serviceHealth.ok();
        return response;
    };

    let response = await send(needsAuth ? await validToken() : null);

    if (response.status === 401 && needsAuth && store.refresh) {
        const token = await refreshTokens();
        if (token) response = await send(token);
    }

    if (raw) return response;
    if (response.status < 200 || response.status >= 300) {
        throw new Error(messageForStatus(response.status, extractMessage(response.body, response.status)));
    }
    let data;
    try {
        data = JSON.parse(response.body);
    } catch {
        if (!purchase) return {};
    }
    if (purchase) {
        // Страница обслуживания иногда отвечает HTTP 200. Покупку повторять вслепую нельзя.
        const status = String(data?.status || "").toLowerCase();
        const rejected = data?.error || data?.success === false || data?.ok === false ||
            ["failed", "error", "rejected", "pending", "cancelled"].includes(status);
        const confirmed = !rejected && (data?.success === true || data?.ok === true ||
            status === "success" || data?.subscription_id != null || data?.subscription?.id != null ||
            data?.end_date || data?.new_end_date);
        if (!confirmed) {
            throw new UnconfirmedPurchase("Кабинет не подтвердил операцию. Проверьте баланс и подписку перед повторной оплатой.");
        }
    }
    return data ?? {};
}

const api = {
    me: () => request("cabinet/auth/me"),
    // привязка почты к вошедшему аккаунту и объединение с занятой почтой
    linkEmail: (email, password) =>
        request("cabinet/auth/email/register", { method: "POST", body: { email, password } }),
    verifyEmailMerge: (code) =>
        request("cabinet/auth/email/merge/verify", { method: "POST", body: { code } }),
    mergePreview: (token) => request(`cabinet/auth/merge/${encodeURIComponent(token)}`),
    executeMerge: (token, keepFrom) =>
        request(`cabinet/auth/merge/${encodeURIComponent(token)}`, {
            method: "POST",
            body: { keep_subscription_from: keepFrom },
        }),
    deepLinkRequest: () => request("cabinet/auth/deeplink/request", { method: "POST", body: {} }),
    deepLinkPoll: (token) =>
        request("cabinet/auth/deeplink/poll", { method: "POST", body: { token }, raw: true }),
    emailLogin: (email, password) =>
        request("cabinet/auth/email/login", { method: "POST", body: { email, password } }),
    emailRegister: (email, password, referralCode) =>
        request("cabinet/auth/email/register/standalone", {
            method: "POST",
            body: {
                email,
                password,
                language: "ru",
                referral_code: referralCode || undefined,
            },
        }),
    forgotPassword: (email) =>
        request("cabinet/auth/password/forgot", { method: "POST", body: { email } }),
    logout: (refreshToken) =>
        request("cabinet/auth/logout", { method: "POST", body: { refresh_token: refreshToken } }),
    subscriptions: () => request("cabinet/subscriptions"),
    subscription: () => request("cabinet/subscription"),
    connectionLink: () => request("cabinet/subscription/connection-link"),

    // --- тарифы, продление, баланс ---
    // Те же адреса, что у кабинета на сайте. Считает всё сервер: приложение
    // показывает варианты и отправляет выбор, цен само не выдумывает.
    purchaseOptions: () => request("cabinet/subscription/purchase-options"),
    purchaseTariff: (tariffId, periodDays) =>
        request("cabinet/subscription/purchase-tariff", {
            purchase: true,
            method: "POST",
            body: { tariff_id: tariffId, period_days: periodDays },
        }),
    // Номер подписки обязателен при мультитарифе: без него кабинет выбирает
    // «текущую» сам, и продление уходит не в ту, на которую нажали, а цены
    // показываются от чужой подписки.
    renewalOptions: (subscriptionId) =>
        request(`cabinet/subscription/renewal-options${forSub(subscriptionId)}`),
    renew: (periodDays, subscriptionId) =>
        request(`cabinet/subscription/renew${forSub(subscriptionId)}`, {
            purchase: true,
            method: "POST",
            body: { period_days: periodDays },
        }),
    balance: () => request("cabinet/balance"),

    // --- устройства, промокоды, рефералы ---
    devices: (subscriptionId) =>
        request(`cabinet/subscription/devices${forSub(subscriptionId)}`),
    removeDevice: (hwid, subscriptionId) =>
        request(
            `cabinet/subscription/devices/${encodeURIComponent(hwid)}${forSub(subscriptionId)}`,
            { method: "DELETE" }
        ),
    activatePromo: (code) =>
        request("cabinet/promocode/activate", { method: "POST", body: { code } }),
    referral: () => request("cabinet/referral"),
};
