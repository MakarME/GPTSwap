async function (operation, value, trace = false) {
    const isAuth = location.origin === "https://auth.openai.com";
    const isChat = location.origin === "https://chatgpt.com";
    if (!isAuth && !isChat) {
        const callback = ["localhost", "127.0.0.1"].includes(location.hostname) && location.pathname === "/auth/callback";
        return { stage: "waiting", diagnostics: trace ? { site: callback ? "callback" : "other" } : undefined };
    }

    const visible = (element) => element.getClientRects().length > 0 &&
        getComputedStyle(element).visibility === "visible" &&
        !element.closest('[hidden], [aria-hidden="true"], [inert]');
    const text = (element) => (element?.innerText || "").replace(/\s+/g, " ").trim();
    const page = document.querySelector("main") || document.body;
    const copy = text(page).toLowerCase();
    const path = location.pathname;
    if (isAuth || isChat && /^\/(?:api\/auth|auth|log-?in)(?:\/|$)/i.test(path)) {
        const params = new URLSearchParams(location.search);
        const details = [...["error", "error_code", "errorCode", "code", "error_description"].map((key) => params.get(key) || ""), copy];
        if (details.some((detail) => /\baccount_(?:deactivated|deleted)\b/i.test(detail) ||
            /(?:do not|don't) have an account because it has been deleted or deactivated|(?:this|your) account (?:has been|was) deleted or deactivated/i.test(detail) ||
            /нет аккаунта,? потому что он был удал[её]н или деактивирован|цей (?:обліковий запис|акаунт) (?:було |був )?видалено або деактивовано/iu.test(detail))) {
            return { stage: "deactivated" };
        }
    }
    if (!page) return { stage: "waiting" };
    const inputs = [...page.querySelectorAll("input")].filter((field) =>
        visible(field) && !field.disabled && !field.readOnly);
    const one = (selector) => {
        const matches = inputs.filter((field) => field.matches(selector));
        return matches.length === 1 ? matches[0] : undefined;
    };
    const buttons = [...page.querySelectorAll("button, a[href], [role=button]")].filter((button) =>
        visible(button) && !button.disabled && button.getAttribute("aria-disabled") !== "true");
    const buttonText = (button) => (text(button) || button.getAttribute("aria-label") || "").trim();
    const findButton = (pattern) => {
        const matches = buttons.filter((button) => pattern.test(buttonText(button)));
        return matches.length === 1 ? matches[0] : undefined;
    };
    const heading = [...page.querySelectorAll("h1, h2")].filter(visible).map(text).join(" ");
    const loginRoute = /^\/(?:log-in|login|sign-in)(?:\/|$)/i.test(path);
    const phone = inputs.some((field) => field.matches('[autocomplete="tel"], [autocomplete="tel-national"], [name="phone_number"]'));
    const phoneHeading = /phone number|phone verification|verify (?:your )?(?:phone|mobile)|номер(?:а)? телефона|номер телефону|смс|sms/i;
    const smsCopy = /(?:text message|sms) (?:verification|code)|code (?:to|sent to) your (?:phone|mobile)|смс-код|sms-код|код .*на телефон/i;
    const passwordChoice = isAuth && (
        buttons.find((button) => button.matches('[name="intent"][value="password"], [name="intent"][value="use_password"], a[href="/log-in/password"]')) ||
        findButton(/^(?:continue|sign in|log in|use|try) (?:with (?:a |your )?)?password(?: instead)?$|^(?:войти|продолжить|увійти) (?:с паролем|по паролю|за паролем|с помощью пароля)$|^(?:использовать пароль|ввод пароля)$/i)
    );
    const password = isAuth && one('input[type="password"][name]:not([autocomplete="new-password"]), input[autocomplete="current-password"]');
    const otp = isAuth && one('input[autocomplete="one-time-code"], input[name="code"], input[name="otp"], input[name="totp"]');
    const emailCode = isAuth && inputs.some(field => field.matches(
        'input[autocomplete="one-time-code"], input[name="otp"], input[name="code"], input[name="email_code"], input[name="email_otp"], input[inputmode="numeric"][maxlength="1"]'
    ));
    const emailRoute = /(?:^|\/)(?:email[-_](?:verification|otp|code|challenge)|verify[-_]email|log-in\/email[-_]code)(?:\/|$)/i.test(path);
    // Alternative sign-in buttons can mention the other factor. Use the actual
    // instructions, excluding links and buttons, to identify the current form.
    const instructions = buttons.reduce((content, button) => {
        const caption = text(button).toLowerCase();
        return caption ? content.replace(caption, " ") : content;
    }, copy);
    const emailMessage = /check your (?:email|inbox)|(?:sent|emailed) .{0,80}(?:email|inbox|[\w.+-]+@[\w.-]+)|(?:email|e-mail) (?:verification )?code|код .{0,65}(?:почт|письм|пошту|@)|(?:проверьте|перевірте) .{0,30}(?:почту|пошту)/iu.test(instructions);
    const email = isAuth && one('input[type="email"], input[autocomplete="email"], input[autocomplete="username"], input[name="email"], input[name="username"]');
    const totpField = otp?.name === "totp";
    const totpRoute = /(?:^|[\/_-])totp(?:[\/_-]|$)/i.test(path);
    const emailField = inputs.some(field => field.matches('[name="email_code"], [name="email_otp"]'));
    const appPattern = /authenticator|authentication app|app[- ]generated code|аутентификатор|автентифікатор|приложени[ея] для (?:двухфакторной )?(?:аутентификации|проверки подлинности)/i;
    const appMessage = appPattern.test(instructions);
    const explicitApp = totpField || totpRoute;
    const explicitEmail = emailRoute || emailField;
    const conflict = explicitApp && explicitEmail ||
        !explicitApp && !explicitEmail && appMessage && emailMessage;
    const authApp = !conflict && (explicitApp || !explicitEmail && appMessage);
    const sms = /(?:^|[\/_-])(?:phone|sms)(?:[\/_-]|$)/i.test(path) ||
        phoneHeading.test(heading) || smsCopy.test(copy) && !authApp;
    const badCode = /incorrect code|invalid (?:verification )?code|expired code|неверный код|недійсний код/i.test(copy);
    const cloudflare = [...document.querySelectorAll('iframe[src*="challenges.cloudflare.com"]')].some(visible);
    const blocker = /verify (?:that )?you are (?:a )?human|security challenge|checking your browser|подтвердите,? что вы человек/i.test(copy) ||
        /^(?:just a moment|один момент)[.… !]*$/i.test(document.title) ||
        cloudflare;

    // Report only fixed categories, never DOM text, URLs, attributes or values.
    const diagnostics = trace ? {
        site: isAuth ? "auth" : "chat",
        lang: (document.documentElement?.lang || "").toLowerCase().split("-")[0],
        route: emailRoute ? "email" : /password/i.test(path) ? "password" :
            /phone|sms/i.test(path) ? "phone" : /totp|mfa|authenticator/i.test(path) ? "mfa" :
            /consent|authorize/i.test(path) ? "consent" : /challenge|captcha/i.test(path) ? "challenge" :
            /verify|verification/i.test(path) ? "verify" : /callback/i.test(path) ? "callback" :
            /error/i.test(path) ? "error" : /account/i.test(path) ? "account" : loginRoute ? "login" : "other",
        forms: page.querySelectorAll("form").length, inputs: inputs.length, buttons: buttons.length,
        frames: page.querySelectorAll("iframe").length,
        code_boxes: inputs.filter(f => f.matches('[maxlength="1"]')).length,
        submit: buttons.filter(b => b.type === "submit").length,
        email: !!email, password: !!password, otp: !!otp || emailCode, phone, sms,
        auth_app: authApp, email_route: emailRoute, email_message: emailMessage,
        totp_field: totpField, totp_route: totpRoute, app_message: appMessage,
        email_field: emailField, factor_conflict: conflict,
        password_choice: !!passwordChoice, bad_code: badCode, challenge: blocker, cloudflare,
        captcha: /captcha|turnstile/i.test(copy) || !!page.querySelector('iframe[src*="captcha"]'),
        passkey: /passkey|security key|ключ доступа|ключ безопасности/i.test(copy),
        consent: /consent|allow access|разрешить доступ|предоставить доступ/i.test(copy),
        resend: /resend|send again|повторно|отправить ещё|отправить еще/i.test(copy),
        code_text: /\bcode\b|код|验证码|認証コード|código/i.test(copy),
        error: !!page.querySelector('[role="alert"], [aria-invalid="true"]'),
        disabled: !!page.querySelector("input:disabled,button:disabled"),
        hidden: !!page.querySelector('[hidden], [aria-hidden="true"]'),
        account_choice: /choose an account|выберите аккаунт|continue as/i.test(copy),
        loading: document.readyState !== "complete",
        numeric_input: inputs.some(f => f.matches('[inputmode="numeric"], [type="number"]')),
        text_input: inputs.some(f => f.type === "text"),
        one_time_code: inputs.some(f => f.matches('[autocomplete="one-time-code"]')),
        otp_name: inputs.some(f => f.matches('[name="otp"], [name="code"], [name="totp"]')),
        email_hint: /email|e-mail|почт|пошт|inbox|письм/i.test(copy),
        password_hint: /password|парол/i.test(copy),
        security_hint: /security|verify|verification|провер|подтверд|безопасност/i.test(copy),
        login_error: /incorrect password|wrong password|invalid credentials|неверный пароль|неправильный пароль/i.test(copy),
        rate_limited: /too many (?:requests|attempts)|rate limit|слишком много попыток/i.test(copy),
    } : undefined;
    if (phone || sms) return { stage: "phone", diagnostics };

    async function fill(stage, field) {
        if (operation !== stage) return { stage, diagnostics };
        const form = field.form || field.closest("form");
        const submit = form ? [...form.elements].filter((element) => visible(element) && element.type === "submit") : [];
        const next = submit.filter((button) => /^(?:continue|next|продолжить|далее|далі|продовжити)$/i.test(buttonText(button) || button.value));
        const button = next.length === 1 ? next[0] : submit.length === 1 ? submit[0] : null;
        if (typeof value !== "string" || !value || !button) {
            return { stage: "manual", diagnostics, reason: !value ? "missing_value" :
                !form ? "no_form" : !submit.length ? "no_submit" : "ambiguous_submit" };
        }
        const action = button.getAttribute("formaction") ?? form.getAttribute("action");
        if (action && new URL(action, document.baseURI).origin !== location.origin) return { stage: "manual", diagnostics, reason: "cross_origin" };
        field.focus();
        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set.call(field, value);
        field.dispatchEvent(new Event("input", { bubbles: true }));
        field.dispatchEvent(new Event("change", { bubbles: true }));
        await new Promise((resolve) => setTimeout(resolve, 0));
        const matched = field.value === value;
        if (button.disabled || button.getAttribute("aria-disabled") === "true") return { stage: "manual", diagnostics, reason: "disabled", matched };
        button.click();
        return { stage, acted: true, diagnostics, matched };
    }

    if (blocker) return { stage: "challenge", diagnostics };
    if (emailCode && conflict) return { stage: "manual", diagnostics, reason: "factor_conflict" };
    const emailVerification = emailCode && !authApp && !password && (explicitEmail || emailMessage);
    if (emailVerification && (!passwordChoice || operation === "inspectEmailCode")) {
        return { stage: "emailCode", diagnostics };
    }
    if (badCode) return { stage: authApp ? "invalidTotp" : "manual", diagnostics, reason: "invalid_code" };
    if (password && (loginRoute || /(?:^|\/)password(?:\/|$)/i.test(path) ||
        password.autocomplete === "current-password" || /log.?in|sign.?in|password|войти|вход|парол/i.test(heading))) {
        return fill("password", password);
    }
    if (otp && authApp) return fill("totp", otp);
    if (passwordChoice && !password) {
        if (operation === "choosePassword") passwordChoice.click();
        return { stage: "choosePassword", acted: operation === "choosePassword", diagnostics };
    }
    if (email && !otp && !password && (loginRoute ||
        /log.?in|sign.?in|continue|welcome|с возвращением|войти|вход|продолж|увійти/i.test(heading))) {
        return fill("email", email);
    }
    if (operation === "chooseAccount" || operation === "inspect") {
        const accountButtons = typeof value === "string" && buttons.filter((button) =>
            buttonText(button).split(/\s+/).some((part) => part.toLowerCase() === value.toLowerCase()));
        const choosing = /choose an account|select (?:an|your) account|continue as|выберите аккаунт|выберите учетную запись|продолжить как/i.test(copy);
        const continueButton = choosing && typeof value === "string" &&
            copy.split(/\s+/).includes(value.toLowerCase()) &&
            findButton(/^(?:continue|продолжить|продовжити)$/i);
        const chosen = accountButtons?.length === 1 ? accountButtons[0] : continueButton;
        if (choosing && chosen) {
            if (operation === "chooseAccount") chosen.click();
            return { stage: "chooseAccount", acted: operation === "chooseAccount", diagnostics };
        }
    }
    if (otp) return { stage: "manual", diagnostics, reason: "unknown_otp" };
    if (isAuth && /verify|verification|consent/.test(path)) return { stage: "manual", diagnostics, reason: "unknown_verification" };
    return { stage: "waiting", diagnostics };
}
