// IAM Identity Center automation for Kiro. Copilot supplies its own driver.
(email, password, userCode, aws) => {
  // Entra keeps an offscreen copy of the other step's input. It still has
  // dimensions and an offsetParent, even when it is transparent and hidden.
  const visible = el => !!el && !el.disabled && el.offsetParent !== null
    && !el.closest('[aria-hidden="true"],[inert],.moveOffScreen')
    && (el.checkVisibility
      ? el.checkVisibility({ checkOpacity: true, checkVisibilityCSS: true })
      : getComputedStyle(el).visibility === 'visible' && getComputedStyle(el).opacity !== '0');
  const first = selectors => selectors.flatMap(s => [...document.querySelectorAll(s)]).find(visible);
  // An organization may require an interactive credential update. This is not
  // the ordinary login form: never fill its current/new/confirmation fields.
  const newPassword = first(['#newPassword', 'input[name="newpasswd"]', 'input[name="newPassword"]', 'input[autocomplete="new-password"]']);
  const confirmPassword = first(['#confirmNewPassword', 'input[name="confirmnewpasswd"]', 'input[name="confirmPassword"]']);
  if (newPassword && (userCode || confirmPassword)) return 'blocked:password-update-required';

  const errors = [...document.querySelectorAll('#passwordError,#usernameError,[role="alert"],.error,.error-message,.alert-error')]
    .filter(visible).map(el => el.innerText || '').join(' ');
  if (/account.{0,30}locked|too many.{0,30}attempts|too many.{0,30}tried|账户.{0,10}锁定/i.test(errors)) return 'blocked:account-locked';
  if (/account or password is incorrect|incorrect.{0,20}password|password.{0,20}incorrect|password.{0,20}isn.t correct|密码不正确|密码有误/i.test(errors)) return 'blocked:invalid-credentials';

  const setValue = (el, value) => {
    if (!visible(el) || el.value) return false;
    const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set;
    setter.call(el, value);
    el.dispatchEvent(new Event('input', { bubbles: true }));
    el.dispatchEvent(new Event('change', { bubbles: true }));
    return true;
  };
  const clickable = el => visible(el) && !el.matches(':disabled') && !el.closest('[aria-disabled="true"]');
  const nativeButton = 'button,input[type="submit"],input[type="button"]';
  if (userCode) {
    const text = document.body?.innerText || '';
    if (first(['input[autocomplete="one-time-code"]', 'input[name="otc"]', 'input[name*="otp" i]', 'input[id*="otp" i]', '#captcha', 'iframe[src*="captcha"]'])
        || /multi.factor authentication|enter (?:the |your )?(?:verification|security|authenticator) code|approve (?:the |this |a )?(?:sign.in|request)|输入验证码|多重身份验证|批准登录/i.test(text)) {
      return 'blocked:interactive-verification';
    }
    if (aws) {
      const normalize = code => code.replace(/[-\s]/g, '').toUpperCase();
      const expected = normalize(userCode);
      const query = new URLSearchParams(location.search).get('user_code');
      const fragment = new URLSearchParams(location.hash.split('?')[1]).get('user_code');
      const mismatch = code => code && normalize(code) !== expected;
      if ([query, fragment].some(mismatch)) return 'blocked:device-code-mismatch';

      // AWS renders confirmation, consent and completion at the same URL.
      // The daemon still waits for the token endpoint after browser approval.
      if (first(['[data-testid="consent-success-component"]', '.device-success-contents'])) return 'approved';
      const consent = first(['.device-consent-contents']);
      if (consent) {
        const heading = consent.querySelector('h2')?.innerText.trim().replace(/\s+/g, ' ');
        const scopes = consent.querySelectorAll('[data-testid="scope-expandable-header"]');
        const service = scopes[0]?.querySelector('strong')?.innerText.trim();
        if (!heading || !service) return 'waiting:page';
        if (heading !== 'Allow crosslane to access your data?' || scopes.length !== 1 || service !== 'Kiro') {
          return 'blocked:unexpected-consent';
        }
        const allow = consent.querySelector('[data-testid="allow-access-button"] button[type="submit"]');
        if (!clickable(allow) || allow.dataset.crosslaneSubmitted) return 'waiting:page';
        allow.dataset.crosslaneSubmitted = 'true';
        allow.click();
        return 'allow';
      }
      const field = first(['input[name="user_code"]', 'input[name="userCode"]', 'input#user_code', 'input#user-code', 'input#userCode',
        'input[data-testid="user-code-input"]', '[data-testid="user-code-input"] input']);
      const codePanel = first(['[data-testid="query-param-user-code"]', '.device-verification-user-code']);
      const displayed = first(['.device-verification-user-code', '[data-testid="user-code"]', '[data-testid="device-code"]', '#user-code', '#userCode']);
      let shown = displayed?.value || displayed?.innerText.trim();
      if (!codePanel && !displayed && !field) {
        // Adjacent inline buttons can run into the code in body.innerText.
        shown = [...document.querySelectorAll('strong,code')].filter(visible)
          .map(el => el.innerText.trim()).find(value => /^[A-Z0-9]{4}-[A-Z0-9]{4}$/.test(value))
          || text.match(/\b[A-Z0-9]{4}-[A-Z0-9]{4}\b/)?.[0];
      }
      if ([shown, field?.value].some(mismatch)) return 'blocked:device-code-mismatch';
      // A prefilled challenge is displayed as text on the AWS sign-in page.
      // Wait for the code itself before enabling any path to the primary button.
      if (codePanel || (shown && !field)) {
        const confirm = codePanel
          ? first(['[data-testid="test-primary-button"] button[type="submit"]'])
          : [...document.querySelectorAll('button')].find(el => clickable(el) && /^confirm and continue$/i.test(el.innerText.trim()));
        if (!shown || !clickable(confirm) || confirm.dataset.crosslaneSubmitted) return 'waiting:page';
        confirm.dataset.crosslaneSubmitted = 'true';
        confirm.click();
        return codePanel ? 'device-confirm' : 'allow-text';
      }
      if (field) {
        setValue(field, userCode);
        if (normalize(field.value) !== expected) return 'blocked:device-code-mismatch';
        const next = [...document.querySelectorAll(nativeButton)].find(el => clickable(el)
          && /^(?:next|continue|submit|confirm(?: and continue)?|继续|提交|确认(?:并继续)?)$/i.test((el.innerText || el.value || '').trim()));
        if (next && !field.dataset.crosslaneSubmitted) {
          field.dataset.crosslaneSubmitted = 'true';
          next.click();
        }
        return 'device-code';
      }
    }
    // Do not treat an MFA input or its Continue button as device consent.
    if ([...document.querySelectorAll('input')].some(el => visible(el)
        && /otp|code|verification|one.?time/i.test(`${el.name} ${el.id} ${el.autocomplete}`))) {
      return 'blocked:interactive-verification';
    }
  }
  const user = first(['input[name="loginfmt"]','input[name="username"]','input[type="email"]','input[name="email"]','#i0116','#username','#email','input[autocomplete="username"]','input[autocomplete="email"]']);
  const pass = first(['input[name="passwd"]','input[type="password"]','input[name="password"]','#i0118','#passwordInput','#password']);
  if (userCode && (user || pass)) {
    // Some forms enable their submit button on a later render. Fill only
    // empty fields, and never submit the same credential field twice.
    const field = pass || user;
    if (field.dataset.crosslaneSubmitted) return 'waiting:page';
    const identity = !aws && first(['.identityBanner #displayName'])?.innerText.trim();
    if ((identity && identity.includes('@') && identity.toLowerCase() !== email.toLowerCase())
        || (user?.value && user.value.trim().toLowerCase() !== email.toLowerCase())) {
      return 'blocked:account-mismatch';
    }
    setValue(user, email);
    setValue(pass, password);
    const submit = first(['#idSIButton9','button[type="submit"]','input[type="submit"]']);
    if (clickable(submit) && field.value === (pass ? password : email)) {
      field.dataset.crosslaneSubmitted = 'true';
      submit.click();
    }
    return pass ? 'password' : 'username';
  }
  if (setValue(user, email)) {
    const next = first(['#idSIButton9','button[type="submit"]','input[type="submit"]']);
    if (next) next.click();
    return 'username';
  }
  if (setValue(pass, password)) {
    const submit = first(['#idSIButton9','button[type="submit"]','input[type="submit"]']);
    if (submit) submit.click();
    return 'password';
  }
  // Entra reuses the password page's submit/back IDs. Only accept a positive
  // KMSI choice in the isolated device session. PKCE keeps choosing “No”.
  const prompt = userCode ? /^\s*(?:stay signed in|保持登录状态)\s*[?？]\s*$/im : /stay signed in|保持登录状态/i;
  const choice = first([userCode ? '#idSIButton9' : '#idBtn_Back']);
  if ((!userCode || !aws) && clickable(choice)
      && (first(['#KmsiCheckboxField']) || prompt.test(document.body.innerText))) {
    if (choice.dataset.crosslaneSubmitted) return 'waiting:page';
    if (userCode && (!choice.matches(nativeButton)
        || !/^(?:yes|是)$/i.test((choice.innerText || choice.value || '').trim()))) return 'waiting:page';
    choice.dataset.crosslaneSubmitted = 'true';
    choice.click();
    return 'kmsi';
  }
  // Unrecognized device pages must never fall through to generic PKCE buttons.
  if (userCode) return 'waiting:page';
  const allowText = el => /^(allow|authorize|allow access|continue|confirm|允许|确认授权|确认并继续)/i.test((el.innerText || el.value || '').trim());
  const allowControl = el => {
    if (el.matches(nativeButton)) return clickable(el) ? el : undefined;
    // AWS can put the test ID on a component surrounding the form button.
    const buttons = [...el.querySelectorAll(nativeButton)];
    if (buttons.length) {
      const submits = buttons.filter(button => button.type === 'submit');
      const targets = submits.length ? submits : buttons;
      const labelled = targets.filter(allowText);
      if (labelled.length) return labelled.find(clickable);
      if (targets.length === 1 && clickable(targets[0])) return targets[0];
      return undefined;
    }
    return el.matches('a[href],[role="button"]') && clickable(el) ? el : undefined;
  };
  const allow = [
    'button[name="allow"]', '[data-testid="allow-button"]', '[data-testid="allow-access-button"]',
    'button[value="allow"]', '#allow-button', 'button.awsui-button--primary', '#cli_login_button',
    'button[data-analytics="allowButton"]'
  ].flatMap(selector => [...document.querySelectorAll(selector)]).map(allowControl)
    .find(Boolean);
  if (allow) { allow.click(); return 'allow'; }
  const textAllow = [...document.querySelectorAll('button,input[type="submit"]')]
    .find(el => clickable(el) && allowText(el));
  if (textAllow) { textAllow.click(); return 'allow-text'; }
  const visibleInputs = [...document.querySelectorAll('input')].filter(visible);
  const hasOtp = visibleInputs.some(el =>
    /otp|code|verification|one.?time/i.test(`${el.name} ${el.id} ${el.autocomplete}`));
  if (hasOtp) return 'waiting:mfa';
  if (errors.trim()) return 'waiting:error';
  if (visibleInputs.length) return 'waiting:unrecognized-input';
  return 'waiting:page';
}
