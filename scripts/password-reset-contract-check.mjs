#!/usr/bin/env node

import { existsSync, readFileSync } from 'node:fs';
import path from 'node:path';

import { productionRustSource, rustFnBlock, stripRustComments } from './lib/rust-source.mjs';
import { productionTsSource, tsFunctionBody } from './lib/ts-source.mjs';

const root = process.cwd();
const resetPagePath = path.join(root, 'web/src/routes/reset-password/+page.svelte');
const forgotPagePath = path.join(root, 'web/src/routes/forgot-password/+page.svelte');
const authStorePath = path.join(root, 'web/src/lib/stores/auth.svelte.ts');
const loginPagePath = path.join(root, 'web/src/routes/login/+page.svelte');
const passwordValidatorPath = path.join(root, 'crates/rg-core/src/auth/password.rs');
const userServicePath = path.join(root, 'crates/rg-core/src/user/service.rs');

const resetPage = productionTsSource(readFileSync(resetPagePath, 'utf8'));
const forgotPage = existsSync(forgotPagePath) ? productionTsSource(readFileSync(forgotPagePath, 'utf8')) : '';
const authStore = productionTsSource(readFileSync(authStorePath, 'utf8'));
const loginPage = productionTsSource(readFileSync(loginPagePath, 'utf8'));
const passwordValidator = productionRustSource(readFileSync(passwordValidatorPath, 'utf8'));
const userService = stripRustComments(readFileSync(userServicePath, 'utf8'));

const failures = [];

function expect(source, pattern, message) {
  if (!pattern.test(source)) failures.push(message);
}

// Both backend assertions are read out of `reset_password`'s own body rather
// than out of the file. The previous spelling bridged from the name with
// `[\s\S]*` and was satisfied by a match anywhere below it: moving *either*
// block out into a neighbouring function of the same file left the gate green,
// so the reset could have stopped enforcing the password policy and stopped
// withholding the session from an MFA account without a word (card_a08ef8308236).
const resetPassword = rustFnBlock(userService, 'reset_password');
if (resetPassword === null) {
  failures.push('user/service.rs no longer defines a `pub async fn reset_password` this check can read');
} else {
  expect(
    resetPassword.body,
    /PasswordValidator::standard\(\)[\s\S]*?validate_with_username\(new_password,\s*&user\.username\)/,
    'Backend reset_password must keep using the standard password validator',
  );

  // The reset door is reachable precisely when a mailbox or a password is
  // already compromised, which is the case MFA is bought for. Both halves of the
  // hand-off are asserted here so neither can quietly drift back to "log them in".
  expect(
    resetPassword.body,
    /if user\.mfa_enabled[\s\S]*?PasswordResetOutcome::SecondFactorRequired/,
    'Backend reset_password must refuse the session for an account that owes a second factor',
  );
}
expect(
  resetPage,
  /if\s*\(res\.mfa_required\)/,
  'Reset page must honour the mfa_required answer instead of storing an empty token',
);
expect(
  resetPage,
  /mfa_required=1&username=/,
  'Reset page must hand the MFA case off to the login second-factor form',
);
expect(
  loginPage,
  /params\.get\('mfa_required'\)\s*===\s*'1'/,
  'Login page must accept the password-reset MFA hand-off, not only the SSO one',
);

expect(passwordValidator, /min_length:\s*8/, 'Backend standard password validator must require at least 8 characters');
expect(passwordValidator, /max_length:\s*128/, 'Backend standard password validator must cap passwords at 128 characters');
expect(passwordValidator, /require_uppercase:\s*true/, 'Backend standard password validator must require uppercase letters');
expect(passwordValidator, /require_lowercase:\s*true/, 'Backend standard password validator must require lowercase letters');
expect(passwordValidator, /require_digit:\s*true/, 'Backend standard password validator must require digits');
expect(passwordValidator, /require_special:\s*true/, 'Backend standard password validator must require special characters');

// Read inside `validatePassword`, not across the page. Every rule below is a
// character class, and the page carries a second copy of the whole policy as
// the `pattern=` attribute string on the input — so a file-wide `/\[A-Z\]/`
// went on passing with the uppercase rule deleted from the validator, quoting
// that attribute back at itself (card_a08ef8308236).
const validatePassword = tsFunctionBody(resetPage, 'validatePassword');
if (validatePassword === null) {
  failures.push('Reset page must validate password policy before calling the API');
} else {
  expect(validatePassword, /value\.length\s*<\s*8/, 'Reset page must enforce the backend minimum password length');
  expect(validatePassword, /value\.length\s*>\s*128/, 'Reset page must enforce the backend maximum password length');
  expect(validatePassword, /\/\\s\/\.test\(value\)/, 'Reset page must reject whitespace before submitting');
  expect(validatePassword, /\[A-Z\]/, 'Reset page must require an uppercase letter before submitting');
  expect(validatePassword, /\[a-z\]/, 'Reset page must require a lowercase letter before submitting');
  expect(validatePassword, /\[0-9\]/, 'Reset page must require a digit before submitting');
  expect(validatePassword, /specialChars\.test\(value\)/, 'Reset page must require a special character before submitting');
}
expect(resetPage, /auth\.resetPassword\(token,\s*password\)/, 'Reset page must still call the reset-password API after validation');
expect(resetPage, /import\s*\{[^}]*\badoptConfirmedSession\b[^}]*\}\s*from\s*['"]#lib\/stores\/auth\.svelte['"]/, 'Reset page must import the auth-store helper that takes a session');
expect(resetPage, /await\s+adoptConfirmedSession\(res\.token\)/, 'Reset page must hand the reset JWT to the auth store');
// The page leaves the token and the profile to the store, so the store is held to both.
const storeBody = (name) => {
  const body = tsFunctionBody(authStore, name);
  if (body === null) failures.push(`Cannot read ${name} of the auth store`);
  return body ?? '';
};
expect(storeBody('adoptConfirmedSession'), /await\s+adoptSession\(token\)/, 'adoptConfirmedSession must take the session it is given');
expect(storeBody('adoptSession'), /setToken\(token\)[\s\S]*await\s+auth\.me\(\)[\s\S]*currentUser\s*=/, 'The auth store must keep the JWT and load the profile it belongs to');
expect(loginPage, /href="\/forgot-password"/, 'Login page must link to the password reset request page');
expect(forgotPage, /auth\.forgotPassword\(/, 'Forgot password page must call the forgot-password API');
expect(forgotPage, /type="email"/, 'Forgot password page must collect an email address');
expect(forgotPage, /href="\/login"/, 'Forgot password page must link back to login');

if (failures.length > 0) {
  for (const failure of failures) {
    console.log(`FAIL ${failure}`);
  }
  process.exit(1);
}

console.log('Password reset frontend/backend contract ok');
