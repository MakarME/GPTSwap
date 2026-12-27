async function (operation, value) {
    const isAuth = location.origin === "https://auth.openai.com";
    const isChat = location.origin === "https://chatgpt.com";
    if (!isAuth && !isChat) return { stage: "waiting" };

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
    const emailMessage = /check your (?:email|inbox)|(?:sent|send|emailed) .{0,80}(?:email|inbox|[\w.+-]+@[\w.-]+)|(?:email|e-mail) (?:verification )?code|код .{0,65}(?:почт|письм|пошту|@)|(?:проверьте|перевірте) .{0,30}(?:почту|пошту)/iu.test(copy);
    const email = isAuth && one('input[type="email"], input[autocomplete="email"], input[autocomplete="username"], input[name="email"], input[name="username"]');
    const authApp = otp?.name === "totp" || /authenticator|authentication app|app[- ]generated code|аутентификатор|автентифікатор|приложени[ея] для (?:двухфакторной )?(?:аутентификации|проверки подлинности)/i.test(copy) ||
        /(?:^|[\/_-])totp(?:[\/_-]|$)/i.test(path);
    if (phone || /(?:^|[\/_-])(?:phone|sms)(?:[\/_-]|$)/i.test(path) ||
        phoneHeading.test(heading) || smsCopy.test(copy) && !authApp) {
        return { stage: "phone" };
    }
    const badCode = /incorrect code|invalid (?:verification )?code|expired code|неверный код|недійсний код/i.test(copy);
    const blocker = /verify (?:that )?you are (?:a )?human|security challenge|checking your browser|подтвердите,? что вы человек/i.test(copy) ||
        /^(?:just a moment|один момент)[.… !]*$/i.test(document.title) ||
        [...document.querySelectorAll('iframe[src*="challenges.cloudflare.com"]')].some(visible);

    async function fill(stage, field) {
        if (operation !== stage) return { stage };
        const form = field.form || field.closest("form");
        const submit = form ? [...form.elements].filter((element) => visible(element) && element.type === "submit") : [];
        const next = submit.filter((button) => /^(?:continue|next|продолжить|далее|далі|продовжити)$/i.test(buttonText(button) || button.value));
        const button = next.length === 1 ? next[0] : submit.length === 1 ? submit[0] : null;
        if (typeof value !== "string" || !value || !button) {
            return { stage: "manual" };
        }
        const action = button.getAttribute("formaction") ?? form.getAttribute("action");
        if (action && new URL(action, document.baseURI).origin !== location.origin) return { stage: "manual" };
        field.focus();
        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set.call(field, value);
        field.dispatchEvent(new Event("input", { bubbles: true }));
        field.dispatchEvent(new Event("change", { bubbles: true }));
        await new Promise((resolve) => setTimeout(resolve, 0));
        if (button.disabled || button.getAttribute("aria-disabled") === "true") return { stage: "manual" };
        button.click();
        return { stage, acted: true };
    }

    if (blocker) return { stage: "challenge" };
    const emailVerification = emailCode && !authApp && !password && (emailRoute || emailMessage);
    if (emailVerification && (!passwordChoice || operation === "inspectEmailCode")) {
        return { stage: "emailCode" };
    }
    if (badCode) return { stage: "manual" };
    if (password && (loginRoute || /(?:^|\/)password(?:\/|$)/i.test(path) ||
        password.autocomplete === "current-password" || /log.?in|sign.?in|password|войти|вход|парол/i.test(heading))) {
        return fill("password", password);
    }
    if (otp && authApp) return fill("totp", otp);
    if (passwordChoice && !password) {
        if (operation === "choosePassword") passwordChoice.click();
        return { stage: "choosePassword", acted: operation === "choosePassword" };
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
            return { stage: "chooseAccount", acted: operation === "chooseAccount" };
        }
    }
    return { stage: otp || isAuth && /verify|verification|consent/.test(path) ? "manual" : "waiting" };
}
