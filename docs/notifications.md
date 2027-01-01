# Personal notification delivery

Accounts can choose email and Telegram independently for each activity or security event. Existing email choices and in-app notifications are preserved. Email delivery requires instance SMTP configuration. Password-reset and address-confirmation messages remain separate from these preferences.

Telegram uses a personal BotFather bot token, numeric chat ID (negative group IDs are supported), and an optional positive topic ID. The saved token is encrypted and never returned by the settings API. Keeping, replacing and removing the credential are explicit operations. A successful test or delivery confirms exactly the saved destination generation; a late result for an older generation cannot confirm a new destination.

Connecting Telegram copies the current email event choices into Telegram in the same protected transaction, including email changes in that request. An explicit Telegram choice in the request takes precedence. Replacing an already configured token or recipient preserves custom Telegram choices; removing and reconnecting starts from email again. This uses the saved email preferences even when SMTP is unavailable. Each activity/security block offers Select all / Deselect all separately for each channel; each bulk action is one atomic save and disabling delivery uses the same fresh-proof policy as an individual switch.

Every Telegram credential/recipient change and every reduction in delivery requires the existing fresh-proof policy. For an account with MFA this means its current second factor or a verified user-verifying passkey; a password-only sudo session is insufficient. Accounts without MFA retain the existing password/passkey/SSO policy. The ten-minute proof window is not extended by refresh or navigation. A cancelled or failed challenge leaves the settings unchanged.

Disabling or redirecting delivery queues a warning to the **previously confirmed destinations**. New preferences do not suppress that warning. The old Telegram destination receives only the time, changed field/category names and a settings link. Its old encrypted token and recipient snapshot are retained only while delivery is pending, for at most six attempts and 24 hours, and erased at terminal completion or expiry. Logout-all does not cancel this warning. When deletion completes for an active human account, pending mandatory warnings are kept in an independent queue with the original encrypted destination, locale, changed field names, attempt budget and expiry. Ordinary account notifications are deleted. Deleting a deactivated account discards its pending warnings. The worker erases each detached warning on delivery, terminal failure or expiry. While a deletion is in progress the dispatcher leaves the account's pending notifications alone, so a deletion that fails and is rolled back still delivers them; if a server stops between starting and finishing a deletion, its next start finishes the deletion, or reopens the account when it may not be finished, and the same applies. Delivery can fail if the old token has been revoked or the service is unavailable; it is not guaranteed. The existing previous-email-address warning on email changes remains a separate recovery path and is not duplicated by this outbox.

Save the page to store the current interface language (`en`, `ru`, `zh-CN`). Ordinary pending and test notifications use that saved language. The mandatory warning to a previous destination uses the language saved before the change. User-provided names are not translated. Testing uses the saved configuration and a clearly marked synthetic event: it never issues a token, changes MFA or accepts an arbitrary recipient/body. Each channel reports its own result. Pending tests are deduplicated, with one test per event per minute and at most six events per account per minute.

## New-device policy and rollout

Only a completely successful login can create a new-device alert. A signed, random browser witness cookie identifies a browser separately for each account; IP addresses and user-agent strings are descriptive context, not device identity. The cookie is HttpOnly, SameSite=Lax, path `/`, Secure on HTTPS, and has an absolute 180-day lifetime. Only authentication endpoints issue it; ordinary API traffic and session refresh do not create or renew it. The signature uses a domain-separated key derived from the JWT signing secret.

After upgrade, the first completed login of **each browser for each account** generates an alert. No known browsers are seeded from existing sessions, login logs, IP addresses or user agents. Cookie deletion, private browsing, expiry or rotation of the JWT signing key also makes a browser new. A password change or reset — the holder's own, through a reset link or by an administrator — forgets every known browser of the account, so the next completed login from each alerts again; logout and signing out everywhere keep them.

Every successful password login without a valid witness produces an alert; there is no daily suppression that could hide another login. CLI scripts should use a suitably scoped PAT, or preserve and present the witness cookie between password logins. PAT, Git and ordinary API requests are not login completions and do not generate new-device alerts. No alert is emitted at the password-only stage of an unfinished MFA ceremony, on failed/cancelled authentication, or on session refresh.

A lockout queues an `account_locked` notice when a new lock window opens, at most once per account in 24 hours across all channels. Further attempts may continue within that period. A failed second factor below the lock threshold produces no notice. Spending a recovery code queues `backup_code_used` with the number still unused. A delivery queue failure is logged. The account stays locked or the recovery code stays spent. Both categories follow the upgrade defaults for security notices below.

## Operators

Migration `m20261105_000001_notification_channels` adds `notification_profiles`, `notification_deliveries` and `known_browsers`. Existing six-column email settings stay authoritative for their legacy categories. New security email choices default on; Telegram stays off until connected, when it inherits the email choices. Existing configured accounts are not changed automatically. The migration creates no known-browser evidence.

The common encrypted-column registry covers `notification_profiles.telegram_token_encrypted`, `notification_deliveries.previous_destination_encrypted` and `notification_deliveries.previous_token_encrypted`. Migration `m20261229_000001_retired_notification_warnings` adds an independent queue for warnings pending at account deletion. The registry also covers its columns `retired_notification_warnings.destination_encrypted` and `retired_notification_warnings.token_encrypted`. Normal key-check/rekey procedures cover all five; the copied old-token ciphertext is a direct column, not nested ciphertext inside another encrypted JSON document.

Stop every Plombir Git server using the database before rotating the encryption key, including on PostgreSQL and MySQL. Restart them with the new key only after rotation completes. A running dispatcher with the old key can permanently fail Telegram deliveries to the current destination. The startup key check only runs when a server starts. A dispatcher that cannot decrypt a previous destination or its saved token leaves the warning queued. It retries preparation after a minute without spending a delivery attempt or extending the original expiry.

Telegram egress is fixed to HTTPS `api.telegram.org`, with no redirects, configurable base URL or environment proxy. **Direct outbound HTTPS access is required.** Requests use plain text without a parse mode, disable link previews, and have bounded connect/total timeouts and response size. A Telegram chat migration is a terminal error; the recipient must be changed through the protected settings flow. Recheck connection-logging behavior when upgrading pinned reqwest: the scoped tracing regression does not cover every global log-to-tracing bridge.

The dispatcher runs without SMTP as well. It rechecks the current account, preferences, destination generation and repository permission before each ordinary send. Stale private payloads are cancelled, not redirected to a new address. Transient failures use bounded backoff and Telegram `retry_after`, with six attempts and a fixed 24-hour lifetime. Terminal rows retain only outcome metadata for 30 days. Cleanup after restart erases expired snapshots before dispatch. A stopped process cannot erase bytes until it restarts. New activity email uses the same per-event durable queue as Telegram. Pending versions of a folded thread are coalesced; deleting the source cancels its pending jobs. Historical `email_pending` rows from before this migration have no captured recipient/generation: they are retired with `legacy_destination_unknown`, preserving the in-app notification and preferences. They are not sent to a potentially changed address. The former per-person email digest is replaced by bounded per-event delivery.

A crash after remote acceptance but before local acknowledgement can duplicate a message; SMTP and Telegram do not provide end-to-end exactly-once delivery.

### Delivery order and limits

Every queued row has a class, set from its event when it is enqueued (migration `m20261113_000002_notification_delivery_priority` classifies rows already queued):

- **0 — the account's own credentials and factors** (new device, password, email, MFA, passkeys, keys and tokens of the account itself, notification settings, administrator resets). Only the account holder or an instance administrator can cause these.
- **1 — account lockouts and security of shared resources** (repository and organization access and security, webhooks, mirrors, CI security, deploy keys, runners, bots and agent profiles). Other members can cause these for a recipient.
- **2 — activity** (mentions, reviews, assignments, thread activity, CI results).

Each page of up to 50 rows takes class 0 first, then class 1, then at most 10 activity rows. In classes 0 and 1 one recipient takes at most 5 rows of a page, and classes 1 and 2 each keep 5 places while they have due rows. Rows of a page are sent one after another; the dispatcher starts the next page at once while pages settle rows and sleeps 5 seconds only when there is nothing to send. A fold of a thread cancels the queued rows of its earlier versions when the new version is enqueued; a version already being sent is stopped by the dispatcher instead.

Security rows are also bounded when they are enqueued, keeping the oldest. Every row records its source: the signed-in account whose action caused it, or none for a system action. At most 5 rows of one kind — recipient, event, channel, destination (for a warning to a previous destination, that destination), repository, test flag and source — and at most 50 rows of one event for one recipient from one source, whatever their kind, wait at a time; all sources together may hold at most 200 rows of one event for one recipient. Warnings to a previous destination have budgets of their own, so ordinary rows cannot take their place. A row past any bound is recorded as `cancelled` with `coalesced` and no payload: it is dropped, not delayed. Rows already waiting are never displaced, so nobody who can cause an event can push out a warning somebody else caused, and the oldest rows of an event — such as the warning to the destination a takeover started from — are always kept. Because the first two bounds are per source, an owner of one organization who adds and removes an account in a loop fills only that owner's budget; a notice an owner of another organization causes for the same account is still queued. Only a flood spread over enough accounts to reach the 200-row ceiling can drop a genuine notice, and not silently: since a dropped row means other security rows to the same recipient are waiting, the next security notice sent to the account itself (not to a previous destination) says how many notices were not sent, and the dropped rows become `coalesced_reported`. Waiting security rows are therefore bounded by 400 × the number of security events per recipient. Each dropped row still leaves a terminal row, kept for 30 days like any other, so a flood still grows the table.

With the 0.4.3 bound of 100 rows per event the page query took about a millisecond for one recipient's worst case; the per-recipient ceiling is now four times that. Its cost grows with the number of recipients that have rows waiting: with 10 000 recipients holding 5 rows each (50 000 due rows of one class), measured on PostgreSQL 18 it took 25 ms, on MySQL 8.4 69 ms and on SQLite 112 ms per page.

Known limit: the per-source budgets are per recipient. One account can still cause class 1 rows for many recipients (for example by adding and removing members of an organization it owns) or activity for many subscribers. That delays class 1 and activity for those recipients, never their class 0 warnings. Sends are sequential, so throughput is bounded by SMTP and Telegram latency; a row expires undelivered after 24 hours.

## API contract

All personal settings and test routes require a login session; PATs cannot read the personal Telegram destination or change/test delivery. The old read/write endpoint retains its six-key `email` shape; legacy writes now share the same fresh-proof guard as the new fields. PAT clients that previously used the old email settings endpoint must use a browser login session.

- `GET /api/v1/users/me/notification-settings`: `email`, all `events: {key: {email, telegram}}`, saved `locale`, `revision`, `telegram: {token_configured, chat_id, message_thread_id, confirmed}`, and `capabilities: {email, email_reason}`. No credential or ciphertext.
- `PUT` the same endpoint: optional `email`, `events`, `locale`, `telegram`. Omitted fields are preserved. `telegram.action` is `keep`, `set` or `remove`. `set` requires numeric `chat_id`; omitted `token` keeps the saved secret, explicit `token` replaces it even if identical; omitted/null `message_thread_id` clears the topic. `remove` clears configuration and all Telegram choices. Unknown fields/events/locales reject. Mixed protected and unprotected changes reject atomically without fresh proof (`403 sudo_required`); a revoked session remains `401 session_revoked`.
- `POST /api/v1/users/me/notification-settings/test`: `{event: key}`. Returns `{event_id, channels: {email: {status, reason}, telegram: {status, reason}}}`. Status is `queued`, `inflight`, `sent`, `failed`, `unavailable` or `cancelled`; reasons are safe finite codes.
- `GET /api/v1/users/me/notification-settings/test?event_id=...`: poll the caller's test only. Other accounts' IDs and non-test events return 404. Cooldown/pending limits return 429.

The authorization, old/new comparison, configuration write and mandatory warning insert share one retryable transaction on the authoritative write pool. Authorization is re-evaluated from the locked current account on every retry. Network delivery happens after commit.


## Access and configuration notices (0.4.1)

The notification panel adds eight individually selectable email/Telegram categories:
`repository_access_changed`, `organization_access_changed`,
`repository_security_changed`, `organization_security_changed`, `webhook_changed`,
`mirror_changed`, `ci_security_changed`, and `admin_security_changed`.
They cover collaborator grants/changes/removals and private copies, organization
membership/teams, visibility/transfer/deletion, hook and mirror configuration,
branch/tag protection, CI secrets/variables/environments, and administrator trust changes.
Adding or removing a deploy key notifies the actor and the repository owner, or the organization owners, once each. The notice includes the repository name, the key title and fingerprint, and whether the key allows push. Organization-owner copies require continued ownership at dispatch.

An administrator trust change includes granting or revoking the administrator
flag or deactivating an account, creating an administrator through the admin
API or `plombir-git create-admin`, and promoting an existing account with
`create-admin`. Every active administrator is told, the affected account
included; on first-run bootstrap the new administrator is the only recipient.

On upgrade, a missing new category defaults to email enabled. Its Telegram choice
inherits the saved `notification_settings_changed` Telegram choice only for a
configured, confirmed destination. An explicitly saved per-category choice always
wins. Disabling an inherited choice requires fresh proof just like disabling any
other security notice. Saving identical values creates no duplicate event.

Enqueue and the mutation commit together: an outbox failure rolls the change back.
Personal repository owners, organization members with the owner role, and affected
accounts receive the relevant copies. Owner copies recheck authority at dispatch;
minimal historical copies tell an affected account about its removed access even
after revocation. Deletion/transfer notices retain only the historical identity.
Actor IP/device context is included only when the recipient is the actor. No remote
URL, hook/mirror credential, CI secret or variable value is included in these notices.
Delivery still follows each recipient's saved channel choices and locale.

A private-fork notice records the server-side copy creation; later cleanup of a
failed fork does not undo the fact that the copy was made. Existing private forks
are not physically destroyed when their owner's source access is revoked.

Administrative account-deletion notices use the HTTP actor context. Operator CLI
account deletion has no HTTP actor and does not create that administrative notice.
Transfer notices to former owners and collaborators name the previous namespace;
the destination's owners receive its current name. Bot access notices go to their
human owner. Anonymous account ceremonies retain their own request context, while
notifications to a different account omit the authenticated actor's IP and device.
