//! Database operations for users.

use anyhow::{Context, Result};
use sea_orm::sea_query::{Expr, Query, SelectStatement};
use sea_orm::*;

use super::administration_ops::{
    begin_about_account, begin_on_instance, hold_account_and_administrator, refused,
    NotAdministrator,
};
use crate::entities::user::{self, ActiveModel, Entity as UserEntity, Model as User};
use crate::exact;

/// The change would leave the instance without an open administrator account
/// (card_e49592b4fd03). Typed, so a caller maps it to a conflict rather than
/// matching text.
#[derive(Debug)]
pub struct LastAdministrator;

impl std::fmt::Display for LastAdministrator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the instance would be left without an active administrator")
    }
}

impl std::error::Error for LastAdministrator {}

/// An administrator, active, not being retired, not a bot.
pub(super) fn open_administrator() -> Condition {
    Condition::all()
        .add(user::Column::IsAdmin.eq(true))
        .add(user::Column::IsActive.eq(true))
        .add(user::Column::DeletedAt.is_null())
        .add(user::Column::BotOwnerId.is_null())
}

/// The account still has organizations or repositories to its name, by name,
/// and [`delete_by_id`] changed nothing (card_67f40facacf8). Typed for the same
/// reason as [`LastAdministrator`].
#[derive(Debug)]
pub struct StillOwns {
    pub organizations: Vec<String>,
    pub repositories: Vec<String>,
}

impl std::fmt::Display for StillOwns {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the account still owns organizations [{}] and repositories [{}]",
            self.organizations.join(", "),
            self.repositories.join(", ")
        )
    }
}

impl std::error::Error for StillOwns {}

impl StillOwns {
    /// `None` when the account can go.
    ///
    /// A repository deleted earlier keeps a row marked `deleted_at` and nothing
    /// in storage; those go with the account.
    async fn read(transaction: &DatabaseTransaction, user_id: i64) -> Result<Option<Self>> {
        use crate::entities::repository;
        use crate::ops::org_ops;

        let mut organizations: Vec<String> = org_ops::list_orgs_owned_by(transaction, user_id)
            .await?
            .into_iter()
            .chain(org_ops::list_orgs_solely_owned_by(transaction, user_id).await?)
            .map(|org| org.name)
            .collect();
        organizations.sort();
        organizations.dedup();
        let repositories: Vec<String> = repository::Entity::find()
            .select_only()
            .column(repository::Column::Name)
            .filter(repository::Column::OwnerId.eq(user_id))
            .filter(repository::Column::DeletedAt.is_null())
            .order_by_asc(repository::Column::Id)
            .into_tuple()
            .all(transaction)
            .await
            .context("db: list what the account still owns")?;
        Ok(
            (!organizations.is_empty() || !repositories.is_empty()).then_some(Self {
                organizations,
                repositories,
            }),
        )
    }
}

/// Whether `account` is one of [`open_administrator`].
pub(super) fn is_open_administrator(account: &User) -> bool {
    account.is_admin
        && account.is_active
        && account.deleted_at.is_none()
        && account.bot_owner_id.is_none()
}

/// The accounts [`lock_administrators_and_touch`] is to lock, read before its
/// transaction begins.
///
/// Before, because on MySQL the first plain read of a transaction fixes what all
/// the later ones see. Nothing to read on SQLite, which locks no rows.
async fn administrators_to_lock(db: &DatabaseConnection) -> Result<Vec<i64>> {
    if db.get_database_backend() == DbBackend::Sqlite {
        return Ok(Vec::new());
    }
    UserEntity::find()
        .select_only()
        .column(user::Column::Id)
        .filter(open_administrator())
        .into_tuple()
        .all(db)
        .await
        .context("db: read administrators")
}

/// Hold the open administrators and `target` until `transaction` ends, and
/// return the open administrators as they are now, by id.
///
/// Every write that can take an administrator out of that set goes through
/// here first, and so does one that puts an account into it. So two of them — two
/// administrators demoting each other, one deleting the other — run one after the
/// other and the second sees the first.
///
/// A server locks the accounts one by one, by id (step 2 of
/// [`crate::namespace_locks`]), and what they are is decided on the rows as
/// locked. `known` only says which to lock ([`administrators_to_lock`]). It may
/// be out of date: who has been demoted since does not count, and who has been
/// promoted since is not counted, so that at worst a change is refused that the
/// next request may make. `target` is always looked at: it may be the one that
/// was promoted, and the last. So is `by`, who asks.
///
/// They are not locked by the condition itself. MySQL locks every row it reads
/// on the way, and with no index to go by that is every account there is and the
/// place where the next one is to be registered (card_cb5385aa9c29). PostgreSQL
/// would not see a promotion committed while it waits for the first row.
///
/// SQLite has no row locks and serializes writers instead, but only from a
/// transaction's first write. So there the account is touched first and the read
/// happens under the write lock. With the read first, both would read "two
/// administrators"; the loser would then be refused at its write with
/// `SQLITE_BUSY_SNAPSHOT` and saved only by the callers' `retry_transaction` —
/// the race test stays green that way too, so this order is what keeps the
/// guarantee from resting on the retry.
///
/// The set is "open" as everywhere else: administrator, active, not being
/// retired, not a bot. A locked-out administrator still counts; the lock is
/// temporary and an administrator can lift it.
async fn lock_administrators_and_touch(
    transaction: &DatabaseTransaction,
    known: &[i64],
    by: Option<i64>,
    target: i64,
) -> Result<Vec<i64>> {
    if ConnectionTrait::get_database_backend(transaction) == DbBackend::Sqlite {
        UserEntity::update_many()
            .col_expr(
                user::Column::SessionVersion,
                Expr::col(user::Column::SessionVersion),
            )
            .filter(user::Column::Id.eq(target))
            .exec(transaction)
            .await
            .context("db: touch the account")?;
        return UserEntity::find()
            .select_only()
            .column(user::Column::Id)
            .filter(open_administrator())
            .order_by_asc(user::Column::Id)
            .into_tuple()
            .all(transaction)
            .await
            .context("db: read administrators");
    }
    let locked = crate::namespace_locks::lock_accounts(
        transaction,
        known.iter().copied().chain(by).chain([target]),
    )
    .await?;
    let mut administrators: Vec<i64> = locked
        .into_values()
        .filter(is_open_administrator)
        .map(|account| account.id)
        .collect();
    administrators.sort_unstable();
    Ok(administrators)
}

/// Whether `target`, about to stop being an open administrator, is the last.
fn is_last_administrator(administrators: &[i64], target: i64) -> bool {
    administrators.len() == 1 && administrators[0] == target
}

/// Find a user by username, exactly as spelled.
///
/// The comparison is the backend's own: case-sensitive on SQLite and
/// PostgreSQL, case-insensitive under MySQL's default collation. Whether a name
/// is *free* is a different question and is asked in any case — see
/// `rg_core::namespace::owner_name_is_taken`.
pub async fn find_by_username(db: &DatabaseConnection, username: &str) -> Result<Option<User>> {
    UserEntity::find()
        .filter(user::Column::Username.eq(username))
        .one(db)
        .await
        .context("db: find user by username")
}

/// The account a person signs in to by what they typed: its address, or its
/// username as it is spelled. An account of a directory is found by its username
/// in any case, as the directory itself would find it.
pub async fn find_by_sign_in_name(db: &DatabaseConnection, typed: &str) -> Result<Option<User>> {
    if typed.contains('@') {
        return find_by_email(db, typed).await;
    }
    match find_by_username(db, typed).await? {
        Some(user) => Ok(Some(user)),
        None => find_ldap_account_in_any_case(db, typed).await,
    }
}

/// The directory account whose username is `name` in any case. `None` as well
/// when another account has that name in another case: such pairs predate the
/// rule that forbids them (`m20261014_000001_owner_names_fold_case`), and only
/// the very name says which of the two is meant.
pub async fn find_ldap_account_in_any_case(
    db: &DatabaseConnection,
    name: &str,
) -> Result<Option<User>> {
    // Through an index, so that a name nobody has costs no walk over the accounts.
    if !super::owner_name_ops::is_held_in_any_case(db, name).await? {
        return Ok(None);
    }
    let mut found = UserEntity::find()
        .filter(exact::may_be_in_any_case(
            user::Column::Username,
            &name.to_ascii_lowercase(),
        ))
        .all(db)
        .await
        .context("db: find a directory account in any case")?;
    found.retain(|user| user.username.eq_ignore_ascii_case(name));
    Ok(only(found).filter(|user| user.auth_provider == "ldap"))
}

/// The one of `found`, or none when there are several.
fn only(mut found: Vec<User>) -> Option<User> {
    let last = found.pop();
    last.filter(|_| found.is_empty())
}

/// Find a user by username, ignoring one already claimed for retirement.
///
/// The lookup that decides whether a *new* thing may join the account's
/// namespace — creating or importing a repository into it, above all — has to
/// use this one rather than [`find_by_username`]: an account whose storage is
/// being retired is no longer a namespace anything may enter, and
/// `repositories.owner_id` is `ON DELETE CASCADE`, so a row that lands there
/// anyway is not merely orphaned but destroyed.
///
/// Deliberately keyed on `deleted_at`, not on `is_active`: deactivation is an
/// orthogonal toggle that says nothing about whether the namespace still
/// exists, and an organization whose owner is deactivated still accepts
/// repositories.
pub async fn find_active_by_username(
    db: &DatabaseConnection,
    username: &str,
) -> Result<Option<User>> {
    UserEntity::find()
        .filter(user::Column::Username.eq(username))
        .filter(user::Column::DeletedAt.is_null())
        .one(db)
        .await
        .context("db: find active user by username")
}

/// Claim an account for retirement, reporting whether this call claimed it.
///
/// `deleted_at` is the account's retirement marker: set while the storage of
/// its repositories is being retired, and gone together with the row itself
/// once it is. Deleting an account spans storage no database transaction can
/// hold, so the row cannot simply disappear at the end of one — something has
/// to say "this namespace is closing" for the whole span, and this is it. The
/// column already denies every credential through
/// [`Model::is_usable`](crate::entities::user::Model::is_usable), which is the
/// behaviour a closing account wants anyway.
///
/// One conditional statement, and the row count is the answer: `false` means
/// the account is already being retired by somebody else (or is already gone),
/// so this caller does not own the deletion and must not start retiring storage
/// a concurrent deleter is also retiring.
///
/// Refused with [`LastAdministrator`] when the account is the instance's last
/// open administrator, decided under the lock every demotion takes too.
pub async fn begin_user_retirement(db: &DatabaseConnection, id: i64) -> Result<bool> {
    crate::contention::retry_transaction("begin user retirement", || {
        claim_user_retirement(db, None, id)
    })
    .await
}

/// [`begin_user_retirement`] for `by`, an administrator of the instance:
/// [`NotAdministrator::Instance`] if they are none by the time of the claim.
pub async fn begin_user_retirement_by_administrator(
    db: &DatabaseConnection,
    by: i64,
    id: i64,
) -> Result<bool> {
    crate::contention::retry_transaction("begin user retirement", || {
        claim_user_retirement(db, Some(by), id)
    })
    .await
}

async fn claim_user_retirement(db: &DatabaseConnection, by: Option<i64>, id: i64) -> Result<bool> {
    let known = administrators_to_lock(db).await?;
    let txn = db.begin().await?;
    let administrators = lock_administrators_and_touch(&txn, &known, by, id).await?;
    if by.is_some_and(|by| !administrators.contains(&by)) {
        return refused(txn, NotAdministrator::Instance.into()).await;
    }
    if is_last_administrator(&administrators, id) {
        txn.rollback().await?;
        return Err(LastAdministrator.into());
    }
    let now = chrono::Utc::now();
    let result = UserEntity::update_many()
        .col_expr(user::Column::DeletedAt, Expr::value(Some(now)))
        .col_expr(user::Column::UpdatedAt, Expr::value(now))
        .filter(user::Column::Id.eq(id))
        .filter(user::Column::DeletedAt.is_null())
        .exec(&txn)
        .await
        .context("db: begin user retirement")?;
    // Pending notifications stay queued: the dispatcher does not touch an
    // account being retired. Aborting resumes delivery. On deletion, eligible
    // mandatory warnings move to the retired queue before the rest cascade.
    // Cancelling here let a deletion that was made to fail erase a pending
    // security warning while the account lived on.
    txn.commit().await?;
    Ok(result.rows_affected > 0)
}

/// Release a retirement claim whose deletion could not finish.
///
/// A deletion that fails half-way leaves the account and its unretired
/// repositories exactly where they were, so the marker has to come off too —
/// otherwise a retryable failure would leave an account nobody can create in,
/// nobody can log in as, and no request can reopen.
pub async fn abort_user_retirement(db: &DatabaseConnection, id: i64) -> Result<()> {
    UserEntity::update_many()
        .col_expr(
            user::Column::DeletedAt,
            Expr::value(Option::<chrono::DateTime<chrono::Utc>>::None),
        )
        .filter(user::Column::Id.eq(id))
        .exec(db)
        .await
        .context("db: abort user retirement")?;
    Ok(())
}

/// The accounts claimed for retirement.
///
/// A finished deletion takes the row along and a failed one takes the claim off,
/// so whatever is here belongs to a deletion that is under way or to one that
/// died. The claim does not say which.
pub async fn list_user_retirements(db: &DatabaseConnection) -> Result<Vec<User>> {
    UserEntity::find()
        .filter(user::Column::DeletedAt.is_not_null())
        .order_by_asc(user::Column::Id)
        .all(db)
        .await
        .context("db: list user retirements")
}

/// Whether an account is still open for new members of its namespace.
///
/// `false` covers both "claimed for retirement" and "already gone": to anything
/// asking whether it may still join this namespace the two are the same answer.
/// As with [`find_active_by_username`], this is not `is_active`.
pub async fn user_namespace_is_open(db: &DatabaseConnection, id: i64) -> Result<bool> {
    let count = UserEntity::find()
        .filter(user::Column::Id.eq(id))
        .filter(user::Column::DeletedAt.is_null())
        .count(db)
        .await
        .context("db: check user retirement state")?;
    Ok(count > 0)
}

/// Find the account whose address `email` is, however it was typed: with other
/// capitals, spaces around it, or as `Name <address>`.
///
/// Every account is stored under [`crate::email_address::email_lookup_key`] of
/// its address, except those that shared a mailbox before there was one
/// spelling: they keep the address as they registered it, and an exact match is
/// preferred so that typing it still finds them. An address with another accent
/// is another address, whatever the column's collation says.
pub async fn find_by_email(db: &DatabaseConnection, email: &str) -> Result<Option<User>> {
    let typed = email.trim();
    let key = crate::email_address::email_lookup_key(email);
    let mut found = UserEntity::find()
        .filter(exact::is_in(
            db.get_database_backend(),
            user::Column::Email,
            &[typed.to_owned(), key.clone()],
        ))
        .order_by_asc(user::Column::Id)
        .all(db)
        .await
        .context("db: find user by email")?;
    let best = found
        .iter()
        .position(|user| user.email == typed)
        .or_else(|| found.iter().position(|user| user.email == key));
    Ok(best.map(|best| found.swap_remove(best)))
}

/// Whether an account other than `except` has the mailbox `email` names, in
/// whatever spelling it is stored.
///
/// [`find_by_email`] answers who signs in with the text somebody typed, and so
/// misses an account that kept an older spelling of the address. Whoever is to
/// be given an address asks this instead: the mailbox is that account's too
/// (card_3c13f24b88ab).
pub async fn mailbox_is_taken(
    db: &DatabaseConnection,
    email: &str,
    except: Option<i64>,
) -> Result<bool> {
    use crate::email_address::{canonical_email, email_lookup_key};

    let key = email_lookup_key(email);
    let others = || match except {
        Some(id) => UserEntity::find().filter(user::Column::Id.ne(id)),
        None => UserEntity::find(),
    };
    // Every account written since there is one spelling, through the index. The
    // column's own collation has a say here: what it calls equal cannot be
    // stored twice.
    let stored = others()
        .filter(
            Condition::any()
                .add(exact::taken_for(user::Column::Email, email.trim()))
                .add(exact::taken_for(user::Column::Email, &key)),
        )
        .count(db)
        .await
        .context("db: look for an email address")?;
    if stored > 0 || canonical_email(&key).is_none() {
        return Ok(stored > 0);
    }
    // The older spellings differ in the case of letters or have something
    // around the address. The database narrows them down, and the same function
    // that made `key` decides. A character a pattern gives a meaning to, or
    // whose case a database may not know (SQLite: any outside ASCII), matches
    // anything here.
    let around: String = key
        .chars()
        .map(|c| match c {
            'a'..='z' | '0'..='9' | '@' | '.' | '-' | '+' => c,
            _ => '%',
        })
        .collect();
    let candidates: Vec<String> = others()
        .select_only()
        .column(user::Column::Email)
        .filter(exact::may_be_like_in_any_case(
            user::Column::Email,
            &format!("%{around}%"),
        ))
        .into_tuple()
        .all(db)
        .await
        .context("db: look for other spellings of an email address")?;
    Ok(candidates
        .iter()
        .any(|stored| email_lookup_key(stored) == key))
}

/// `email` as an account is stored with it. The doors refuse what is not a bare
/// address, with a message for the person; whatever passes them is written in
/// the one spelling [`find_by_email`] looks for.
fn stored_email(email: &str) -> String {
    crate::email_address::canonical_email(email).unwrap_or_else(|| email.to_string())
}

/// The one account whose e-mail is `email` in any case of letters; `None` also
/// when several are. `email` is in lower case.
pub async fn find_only_by_email_in_any_case(
    db: &DatabaseConnection,
    email: &str,
) -> Result<Option<User>> {
    let mut found = UserEntity::find()
        .filter(exact::may_be_in_any_case(user::Column::Email, email))
        .all(db)
        .await
        .context("db: find user by email in any case")?;
    found.retain(|user| user.email.to_lowercase() == email);
    Ok(if found.len() == 1 { found.pop() } else { None })
}

/// Find a directory identity by the provider and stable LDAP uid that own it. A
/// directory compares a `uid` without its case (RFC 4519). Of two accounts from
/// before that was heeded here, only the very uid tells which one is meant.
///
/// The caller must not substitute a username for this pair: usernames are
/// account-local labels and can legitimately belong to an unrelated user.
pub async fn find_by_ldap_provider_and_uid(
    db: &DatabaseConnection,
    ldap_provider_id: i64,
    ldap_uid: &str,
) -> Result<Option<User>> {
    let mut found = UserEntity::find()
        .filter(user::Column::AuthProvider.eq("ldap"))
        .filter(user::Column::LdapProviderId.eq(ldap_provider_id))
        .filter(exact::may_be_in_any_case(
            user::Column::LdapUid,
            &ldap_uid.to_ascii_lowercase(),
        ))
        .all(db)
        .await
        .context("db: find user by LDAP provider and uid")?;
    let uid = |user: &User| user.ldap_uid.clone().unwrap_or_default();
    if let Some(exact) = found.iter().position(|user| uid(user) == ldap_uid) {
        return Ok(Some(found.swap_remove(exact)));
    }
    found.retain(|user| uid(user).eq_ignore_ascii_case(ldap_uid));
    Ok(only(found))
}

/// Find a user by id.
pub async fn find_by_id(db: &impl ConnectionTrait, id: i64) -> Result<Option<User>> {
    UserEntity::find_by_id(id)
        .one(db)
        .await
        .context("db: find user by id")
}

/// Load several accounts at once, for a listing that has to name them.
///
/// A membership row carries a `user_id` and nothing else, so a list of members
/// rendered from those rows alone can only say "User #3". Resolving the names
/// one row at a time would put a query per member on the page; this is the one
/// round-trip that lets the caller build an id → account map before it maps
/// over the rows.
///
/// An id matching nothing is simply absent from the result — the caller decides
/// what an unnamed row looks like, since dropping the row would hide a
/// membership that really is there.
pub async fn find_by_ids(db: &DatabaseConnection, ids: &[i64]) -> Result<Vec<User>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    UserEntity::find()
        .filter(user::Column::Id.is_in(ids.iter().copied()))
        .all(db)
        .await
        .context("db: find users by id")
}

/// Revoke every bearer session issued for a user before this call.
///
/// Password resets and logout deliberately share this primitive: a timestamp
/// cannot order a JWT's second-resolution `iat` against a database timestamp
/// without leaving a one-second survivor or rejecting the replacement token.
/// The monotonically increasing version is exact and the expression keeps
/// concurrent revocations from losing one another's update.
///
/// Personal access tokens and SSH keys are separate, durable credentials. They
/// intentionally survive a password change; account deactivation remains the
/// explicit operation that revokes every credential type at once.
pub async fn invalidate_sessions(db: &DatabaseConnection, user_id: i64) -> Result<User> {
    let result = UserEntity::update_many()
        .col_expr(
            user::Column::SessionVersion,
            Expr::col(user::Column::SessionVersion).add(1),
        )
        .col_expr(user::Column::UpdatedAt, Expr::value(chrono::Utc::now()))
        .filter(user::Column::Id.eq(user_id))
        .exec(db)
        .await
        .context("db: revoke user sessions")?;
    if result.rows_affected == 0 {
        anyhow::bail!("user {} not found", user_id);
    }
    find_by_id(db, user_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("user {} not found after session revocation", user_id))
}

pub async fn count_by_ldap_provider(db: &DatabaseConnection, provider_id: i64) -> Result<u64> {
    UserEntity::find()
        .filter(user::Column::LdapProviderId.eq(provider_id))
        .count(db)
        .await
        .context("db: count users by LDAP provider")
}

/// Count active (non-deleted) users — backs the `plombir_git_users` gauge.
pub async fn count_active(db: &DatabaseConnection) -> Result<u64> {
    UserEntity::find()
        .filter(user::Column::DeletedAt.is_null())
        .count(db)
        .await
        .context("db: count active users")
}

/// Whether this instance has ever had a user row, tombstones included.
///
/// Bootstrap authorization runs on every self-registration, including open
/// instances with a large account table. Fetching one primary key keeps that
/// check constant-work instead of turning it into a full-table `COUNT(*)`.
pub async fn has_any(db: &DatabaseConnection) -> Result<bool> {
    UserEntity::find()
        .select_only()
        .column(user::Column::Id)
        .limit(1)
        .into_tuple::<i64>()
        .one(db)
        .await
        .map(|id| id.is_some())
        .context("db: check whether any user exists")
}

/// List all users with pagination.
///
/// `offset` is a row offset, and the slicing is spelled out with
/// `.offset().limit()` — as every neighbour in this module does — rather than
/// through `Paginator::fetch_page`. That is not a style preference: `fetch_page`
/// takes a 0-based *page index* and builds `OFFSET page_size * page` itself, so
/// this parameter (which every caller fills from `PaginationParams::offset()`)
/// was being multiplied by the page size a second time. The real SQL offset came
/// out as `per_page² × (page − 1)`: with 25 users and `per_page = 20`,
/// `GET /api/v1/admin/users?page=2` asked for row 400, answered `200` with an
/// empty `data`, and still reported `total = 25` and `total_pages = 2`
/// (card_1e3c1cff05b4).
///
/// `found` narrows the list, and the total with it; `None` is everybody.
pub async fn list_users(
    db: &DatabaseConnection,
    found: Option<Condition>,
    offset: u64,
    limit: u64,
) -> Result<(Vec<User>, i64)> {
    let found = found.unwrap_or_else(Condition::all);
    let total = UserEntity::find()
        .filter(found.clone())
        .count(db)
        .await
        .context("db: count users")?;
    let users = UserEntity::find()
        .filter(found)
        .order_by_desc(user::Column::CreatedAt)
        .order_by_desc(user::Column::Id)
        .offset(offset)
        .limit(limit)
        .all(db)
        .await
        .context("db: list users")?;

    Ok((users, total as i64))
}

/// Create a new user and return the persisted model.
///
/// MySQL answers one of two creates of one name with a deadlock. Begun again,
/// it hears that the name is taken (card_fbe18cb6878a).
pub async fn create(db: &DatabaseConnection, model: ActiveModel) -> Result<User> {
    create_for(db, None, model).await
}

/// [`create`] for `by`, an administrator of the instance, as in
/// [`begin_on_instance`].
pub async fn create_for(
    db: &DatabaseConnection,
    by: Option<i64>,
    mut model: ActiveModel,
) -> Result<User> {
    if let ActiveValue::Set(email) = &model.email {
        model.email = Set(stored_email(email));
    }
    crate::contention::retry_transaction("create an account", || create_once(db, by, model.clone()))
        .await
}

async fn create_once(db: &DatabaseConnection, by: Option<i64>, model: ActiveModel) -> Result<User> {
    let txn = begin_on_instance(db, by).await?;
    let user = model.insert(&txn).await.context("db: create user")?;
    // A new administrator is an instance trust change like a promotion: the
    // other administrators hear of it, whether it came from the admin API, the
    // CLI or the first-run bootstrap (where the only recipient is the new
    // administrator).
    if user.is_admin && !user.is_bot() {
        super::security_notification_ops::system_event(
            &txn,
            "account_authority_changed",
            Some(user.id),
        )
        .await?;
    }
    if user.is_bot() {
        super::notification_delivery_ops::account_event(
            &txn,
            user.id,
            crate::notification::Event::BotCreated,
            None,
            Some(user.username.clone()),
            None,
        )
        .await?;
    }
    txn.commit().await?;
    Ok(user)
}

///
/// Update the mutable admin-owned fields of an account that is still open.
///
/// A user row remains physically present while repository storage is retired,
/// but `deleted_at` closes it to new mutations. The conditional statement is
/// therefore keyed by both the stable id and the retirement marker; a concurrent
/// physical DELETE is the same `None` outcome. The verification read is in the
/// same retryable transaction so a later retirement cannot turn a committed
/// admin update into a false 404, and it also distinguishes a MySQL no-op update
/// from an absent row.
///
/// Refused with [`LastAdministrator`] when it would demote or deactivate the
/// instance's last open administrator, the account itself included.
pub async fn update_by_id(
    db: &DatabaseConnection,
    id: i64,
    display_name: Option<Option<String>>,
    bio: Option<Option<String>>,
    is_admin: Option<bool>,
    is_active: Option<bool>,
) -> Result<Option<User>> {
    update_for(db, None, id, display_name, bio, is_admin, is_active).await
}

/// [`update_by_id`] for `by`, an administrator of the instance:
/// [`NotAdministrator::Instance`] if they are none by the time of the write. Of two
/// administrators who demote each other, the second is refused here.
pub async fn update_by_administrator(
    db: &DatabaseConnection,
    by: i64,
    id: i64,
    display_name: Option<Option<String>>,
    bio: Option<Option<String>>,
    is_admin: Option<bool>,
    is_active: Option<bool>,
) -> Result<Option<User>> {
    update_for(db, Some(by), id, display_name, bio, is_admin, is_active).await
}

async fn update_for(
    db: &DatabaseConnection,
    by: Option<i64>,
    id: i64,
    display_name: Option<Option<String>>,
    bio: Option<Option<String>>,
    is_admin: Option<bool>,
    is_active: Option<bool>,
) -> Result<Option<User>> {
    let display_name = &display_name;
    let bio = &bio;
    let is_admin = &is_admin;
    let is_active = &is_active;
    // A display-name edit does not serialize behind the administrators. A change
    // of a right does, also one that gives it: the administrators are told of it,
    // and a notice locks the account it goes to. Taken after this one, that would
    // meet a demotion that has them and waits for this one (card_cb5385aa9c29).
    let changes_authority = is_admin.is_some() || is_active.is_some();
    crate::contention::retry_transaction("admin user update", || async move {
        let known = if changes_authority {
            administrators_to_lock(db).await?
        } else {
            Vec::new()
        };
        let transaction = db.begin().await.context("db: begin admin user update")?;
        let administrators = if changes_authority {
            let administrators =
                lock_administrators_and_touch(&transaction, &known, by, id).await?;
            if by.is_some_and(|by| !administrators.contains(&by)) {
                return refused(transaction, NotAdministrator::Instance.into()).await;
            }
            Some(administrators)
        } else {
            if let Err(refusal) = hold_account_and_administrator(&transaction, by, id).await {
                return refused(transaction, refusal).await;
            }
            UserEntity::update_many()
                .col_expr(
                    user::Column::SessionVersion,
                    Expr::col(user::Column::SessionVersion),
                )
                .filter(user::Column::Id.eq(id))
                .exec(&transaction)
                .await?;
            None
        };
        let previous = UserEntity::find_by_id(id).one(&transaction).await?;
        let result: Result<Option<User>> = async {
            let mut update = UserEntity::update_many();
            let mut has_changes = false;
            if let Some(display_name) = display_name {
                update =
                    update.col_expr(user::Column::DisplayName, Expr::value(display_name.clone()));
                has_changes = true;
            }
            if let Some(bio) = bio {
                update = update.col_expr(user::Column::Bio, Expr::value(bio.clone()));
                has_changes = true;
            }
            if let Some(is_admin) = is_admin {
                update = update.col_expr(user::Column::IsAdmin, Expr::value(*is_admin));
                has_changes = true;
            }
            if let Some(is_active) = is_active {
                // Retirement of login authority is permanent for sessions that
                // existed at deactivation; reactivation must not revive them.
                // `previous` was read under the user lock. A repeated disable
                // is a no-op and does not consume another generation.
                if !is_active && previous.as_ref().is_some_and(|user| user.is_active) {
                    update = update.col_expr(
                        user::Column::SessionVersion,
                        Expr::col(user::Column::SessionVersion).add(1),
                    );
                }
                update = update.col_expr(user::Column::IsActive, Expr::value(*is_active));
                has_changes = true;
            }

            let rows_affected = if has_changes {
                update
                    .filter(user::Column::Id.eq(id))
                    .filter(user::Column::DeletedAt.is_null())
                    .exec(&transaction)
                    .await
                    .context("db: update user by admin")?
                    .rows_affected
            } else {
                0
            };
            open_user_after_update(&transaction, id, rows_affected, "admin user update").await
        }
        .await;
        // Decided on the set as locked, not on a fresh COUNT: on MySQL a plain
        // read later in this transaction may still see its older snapshot.
        let result = result.and_then(|updated| {
            let stays_open = updated
                .as_ref()
                .is_none_or(|current| current.is_admin && current.is_active);
            match &administrators {
                Some(administrators)
                    if is_last_administrator(administrators, id) && !stays_open =>
                {
                    Err(LastAdministrator.into())
                }
                _ => Ok(updated),
            }
        });
        match result {
            Ok(updated) => {
                if let (Some(old), Some(current)) = (&previous, &updated) {
                    if old.is_active && !current.is_active {
                        super::email_confirmation_ops::invalidate_email_changes(&transaction, id)
                            .await?;
                    }
                    if old.is_admin != current.is_admin || old.is_active != current.is_active {
                        super::security_notification_ops::system_event(
                            &transaction,
                            "account_authority_changed",
                            Some(id),
                        )
                        .await?;
                    }
                }
                transaction
                    .commit()
                    .await
                    .context("db: commit admin user update")?;
                Ok(updated)
            }
            Err(error) => {
                if let Err(rollback_error) = transaction.rollback().await {
                    return Err(error)
                        .context(format!("db: roll back admin user update: {rollback_error}"));
                }
                Err(error)
            }
        }
    })
    .await
}

/// Create an `oauth2` account row with high-level parameters, and nothing else.
///
/// A first SSO sign-in does not come through here: it needs the account and its
/// identity link in one transaction, which is
/// `oauth_account_ops::link_with_new_user`. This is the fixture spelling.
pub async fn create_user(
    db: &DatabaseConnection,
    username: &str,
    email: &str,
    password_hash: &str,
    display_name: &str,
) -> Result<User> {
    create(
        db,
        oauth_user_model(username, email, password_hash, display_name),
    )
    .await
}

/// The row [`create_user`] inserts — `auth_provider = "oauth2"`, no second
/// factor, nothing locked.
///
/// Shared with `oauth_account_ops::link_with_new_user`, which has to insert the
/// same row inside the transaction that also writes the account's first
/// external-identity link.
pub(crate) fn oauth_user_model(
    username: &str,
    email: &str,
    password_hash: &str,
    display_name: &str,
) -> ActiveModel {
    use crate::entities::user;
    let now = chrono::Utc::now();
    user::ActiveModel {
        id: NotSet,
        username: Set(username.to_string()),
        email: Set(stored_email(email)),
        password_hash: Set(if password_hash.is_empty() {
            "".into()
        } else {
            password_hash.to_string()
        }),
        display_name: Set(if display_name.is_empty() {
            None
        } else {
            Some(display_name.to_string())
        }),
        avatar_url: Set(None),
        bio: Set(None),
        is_admin: Set(false),
        is_active: Set(true),
        auth_provider: Set("oauth2".into()),
        ldap_uid: Set(None),
        ldap_provider_id: Set(None),
        totp_secret: Set(None),
        pending_totp_secret: Set(None),
        pending_totp_secret_at: Set(None),
        mfa_enabled: Set(false),
        totp_last_step: Set(None),
        last_login_at: Set(None),
        login_attempts: Set(0),
        locked_until: Set(None),
        session_version: Set(0),
        created_at: Set(now),
        updated_at: Set(now),
        deleted_at: Set(None),
        bot_owner_id: Set(None),
        password_change_required: Set(false),
        email_verified_at: Set(None),
    }
}

/// Create a bot account owned by `owner_id`.
///
/// A bot has no password and no external identity: `auth_provider = "bot"`
/// is a provider no login form reaches, so the only credential it can ever
/// present is a Personal Access Token its owner minted for it. It is never an
/// administrator, whatever the owner is.
pub async fn create_bot(
    db: &DatabaseConnection,
    owner_id: i64,
    username: &str,
    email: &str,
    display_name: Option<&str>,
) -> Result<User> {
    let now = chrono::Utc::now();
    create(
        db,
        user::ActiveModel {
            id: NotSet,
            username: Set(username.to_string()),
            email: Set(email.to_string()),
            password_hash: Set(String::new()),
            display_name: Set(display_name.map(str::to_string)),
            avatar_url: Set(None),
            bio: Set(None),
            is_admin: Set(false),
            is_active: Set(true),
            auth_provider: Set(BOT_AUTH_PROVIDER.into()),
            ldap_uid: Set(None),
            ldap_provider_id: Set(None),
            totp_secret: Set(None),
            pending_totp_secret: Set(None),
            pending_totp_secret_at: Set(None),
            mfa_enabled: Set(false),
            totp_last_step: Set(None),
            last_login_at: Set(None),
            login_attempts: Set(0),
            locked_until: Set(None),
            session_version: Set(0),
            created_at: Set(now),
            updated_at: Set(now),
            deleted_at: Set(None),
            bot_owner_id: Set(Some(owner_id)),
            password_change_required: Set(false),
            email_verified_at: Set(None),
        },
    )
    .await
}

/// `users.auth_provider` of a bot account — a provider no login form reaches.
pub const BOT_AUTH_PROVIDER: &str = "bot";

/// The bots a person owns, oldest first.
pub async fn list_bots_by_owner(db: &DatabaseConnection, owner_id: i64) -> Result<Vec<User>> {
    UserEntity::find()
        .filter(user::Column::BotOwnerId.eq(owner_id))
        .order_by_asc(user::Column::CreatedAt)
        .order_by_asc(user::Column::Id)
        .all(db)
        .await
        .context("db: list bots by owner")
}

/// Create a directory-backed user after successful LDAP authentication.
pub async fn create_ldap_user(
    db: &DatabaseConnection,
    ldap_provider_id: i64,
    username: &str,
    email: &str,
    display_name: Option<&str>,
    ldap_uid: Option<&str>,
) -> Result<User> {
    let now = chrono::Utc::now();
    create(
        db,
        user::ActiveModel {
            id: NotSet,
            username: Set(username.to_string()),
            email: Set(email.to_string()),
            password_hash: Set(String::new()),
            display_name: Set(display_name.map(str::to_string)),
            avatar_url: Set(None),
            bio: Set(None),
            is_admin: Set(false),
            is_active: Set(true),
            auth_provider: Set("ldap".into()),
            ldap_uid: Set(ldap_uid.map(str::to_string)),
            ldap_provider_id: Set(Some(ldap_provider_id)),
            totp_secret: Set(None),
            pending_totp_secret: Set(None),
            pending_totp_secret_at: Set(None),
            mfa_enabled: Set(false),
            totp_last_step: Set(None),
            last_login_at: Set(None),
            login_attempts: Set(0),
            locked_until: Set(None),
            session_version: Set(0),
            created_at: Set(now),
            updated_at: Set(now),
            deleted_at: Set(None),
            bot_owner_id: Set(None),
            password_change_required: Set(false),
            email_verified_at: Set(None),
        },
    )
    .await
}

/// Refresh non-authoritative LDAP identity metadata after a successful bind.
/// Email is deliberately not changed here because it is globally unique and
/// may require an administrator to resolve a directory collision.
///
/// `None` means the account was claimed for retirement, deleted, or rebound to
/// another LDAP provider after the caller resolved it. The already-observed
/// identity must never turn that outcome into a fresh provision.
pub async fn sync_ldap_identity(
    db: &DatabaseConnection,
    user_id: i64,
    ldap_provider_id: i64,
    display_name: Option<&str>,
    ldap_uid: Option<&str>,
) -> Result<Option<User>> {
    let provider_is_compatible = Condition::any()
        .add(user::Column::LdapProviderId.eq(ldap_provider_id))
        // Accounts created before provider identity was persisted are adopted
        // only after the login path has proved there is exactly one candidate.
        .add(user::Column::LdapProviderId.is_null());
    let result = UserEntity::update_many()
        .col_expr(
            user::Column::DisplayName,
            Expr::value(display_name.map(str::to_string)),
        )
        .col_expr(
            user::Column::LdapUid,
            Expr::value(ldap_uid.map(str::to_string)),
        )
        .col_expr(
            user::Column::LdapProviderId,
            Expr::value(Some(ldap_provider_id)),
        )
        .col_expr(user::Column::UpdatedAt, Expr::value(chrono::Utc::now()))
        .filter(user::Column::Id.eq(user_id))
        .filter(user::Column::AuthProvider.eq("ldap"))
        .filter(user::Column::DeletedAt.is_null())
        .filter(provider_is_compatible)
        .exec(db)
        .await
        .context("db: sync LDAP identity")?;

    match result.rows_affected {
        // MySQL can report zero for an unchanged UPDATE. The scoped re-read is
        // the portable distinction between that and a row which disappeared.
        0 | 1 => UserEntity::find()
            .filter(user::Column::Id.eq(user_id))
            .filter(user::Column::AuthProvider.eq("ldap"))
            .filter(user::Column::LdapProviderId.eq(ldap_provider_id))
            .filter(user::Column::DeletedAt.is_null())
            .one(db)
            .await
            .context("db: find user after LDAP identity sync"),
        rows => anyhow::bail!("db: LDAP identity sync affected {rows} rows for user {user_id}"),
    }
}

async fn open_user_after_update<C>(
    db: &C,
    user_id: i64,
    rows_affected: u64,
    operation: &str,
) -> Result<Option<User>>
where
    C: ConnectionTrait,
{
    match rows_affected {
        0 | 1 => UserEntity::find()
            .filter(user::Column::Id.eq(user_id))
            .filter(user::Column::DeletedAt.is_null())
            .one(db)
            .await
            .with_context(|| format!("db: find user after {operation}")),
        rows => anyhow::bail!("db: {operation} affected {rows} rows for user {user_id}"),
    }
}

/// Stage the TOTP secret of an enrolment in progress, for an account that is
/// still open.
///
/// Deliberately not a write to `totp_secret`: that column is what the login
/// path verifies against, and this call happens on the *preparatory* step, when
/// nothing has proved that anybody holds the new secret. Overwriting the live
/// one here left an account with `mfa_enabled = true` against a secret no
/// authenticator had — the owner had only to open the wizard and walk away
/// (card_08400088bb40). [`enable_mfa_with_backup_codes`] promotes what is
/// staged here, and only after a code computed from it has been presented.
///
/// The HTTP setup path has already read the user to build the authenticator
/// label. A concurrent account deletion can claim the row in between by setting
/// `deleted_at`, or remove it entirely. `None` keeps both ordinary outcomes out
/// of SeaORM's backend-shaped `RecordNotUpdated` error and prevents setup from
/// handing out a secret that was not stored.
pub async fn stage_pending_totp_secret(
    db: &DatabaseConnection,
    user_id: i64,
    encrypted_secret: &str,
) -> Result<Option<User>> {
    stage_pending_totp_secret_with_after_read(db, user_id, encrypted_secret, || {
        std::future::ready(Ok(()))
    })
    .await
}

/// Test seam for the read in `POST /users/mfa/setup` that precedes this write.
async fn stage_pending_totp_secret_with_after_read<F, Fut>(
    db: &DatabaseConnection,
    user_id: i64,
    encrypted_secret: &str,
    after_read: F,
) -> Result<Option<User>>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    let after_read = &after_read;
    crate::contention::retry_transaction("stage pending TOTP secret", || async move {
        after_read().await?;
        let transaction = db.begin().await.context("db: begin TOTP secret staging")?;
        let result: Result<Option<User>> = async {
            let update = UserEntity::update_many()
                .col_expr(
                    user::Column::PendingTotpSecret,
                    Expr::value(Some(encrypted_secret.to_string())),
                )
                .col_expr(
                    user::Column::PendingTotpSecretAt,
                    Expr::value(Some(chrono::Utc::now())),
                )
                .col_expr(user::Column::UpdatedAt, Expr::value(chrono::Utc::now()))
                .filter(user::Column::Id.eq(user_id))
                .filter(user::Column::DeletedAt.is_null())
                .exec(&transaction)
                .await
                .context("db: stage pending TOTP secret")?;
            open_user_after_update(
                &transaction,
                user_id,
                update.rows_affected,
                "TOTP secret staging",
            )
            .await
        }
        .await;
        match result {
            Ok(updated) => {
                transaction
                    .commit()
                    .await
                    .context("db: commit TOTP secret staging")?;
                Ok(updated)
            }
            Err(error) => {
                if let Err(rollback_error) = transaction.rollback().await {
                    return Err(error).context(format!(
                        "db: roll back TOTP secret staging: {rollback_error}"
                    ));
                }
                Err(error)
            }
        }
    })
    .await
}

/// Enable MFA for a user.
///
/// Generic over the connection so it can run inside a caller's transaction.
/// Enrolment must go through [`enable_mfa_with_backup_codes`] rather than call
/// this directly — on its own it publishes a second factor whose recovery set is
/// still a separate commit away.
pub async fn enable_mfa<C>(db: &C, user_id: i64) -> Result<User>
where
    C: ConnectionTrait,
{
    enable_mfa_with_after_read(db, user_id, || std::future::ready(Ok(())))
        .await?
        .ok_or_else(|| anyhow::anyhow!("user {} not found", user_id))
}

/// The read-before-write half of MFA enrolment.
///
/// `after_read` is a private test seam. Production passes a ready future; the
/// contention regression commits another connection after the transaction has
/// taken its user snapshot and before its first write.
async fn enable_mfa_with_after_read<C, F, Fut>(
    db: &C,
    user_id: i64,
    after_read: F,
) -> Result<Option<User>>
where
    C: ConnectionTrait,
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    let model = UserEntity::find()
        .filter(user::Column::Id.eq(user_id))
        .filter(user::Column::DeletedAt.is_null())
        .one(db)
        .await
        .context("db: find user for MFA enable")?;
    if model.is_none() {
        return Ok(None);
    }
    after_read().await?;
    let result = UserEntity::update_many()
        .col_expr(user::Column::MfaEnabled, Expr::value(true))
        .col_expr(user::Column::UpdatedAt, Expr::value(chrono::Utc::now()))
        .filter(user::Column::Id.eq(user_id))
        .filter(user::Column::DeletedAt.is_null())
        .exec(db)
        .await
        .context("db: enable MFA")?;
    open_user_after_update(db, user_id, result.rows_affected, "MFA enable").await
}

/// Turn the second factor on and publish its backup-code set in one commit.
///
/// Enrolment used to be two independent commits with the codes carried back by
/// the response, and the order made the failure worse than a rollback: the flag
/// landed first, so a failing code write left the account with a second factor
/// and its owner with no recovery material — under a `500` that told them the
/// enrolment had not happened. Both writes land or neither does, so the answer
/// the caller receives is the state that is stored.
///
/// `codes` are the plaintext codes the response will show; only their hashes are
/// stored (see [`crate::ops::mfa_backup_code_ops::set_codes`]).
pub async fn enable_mfa_with_backup_codes(
    db: &DatabaseConnection,
    user_id: i64,
    codes: &[String],
) -> Result<Option<User>> {
    enable_mfa_with_backup_codes_with_after_read(db, user_id, codes, || std::future::ready(Ok(())))
        .await
}

/// Publish exactly the pending factor verified by the HTTP caller. A competing
/// setup, rotation, password change or account retirement invalidates that
/// proof. The conditional promotion and recovery codes share one transaction.
pub async fn complete_mfa_enrolment(
    db: &DatabaseConnection,
    expected: &User,
    codes: &[String],
) -> Result<bool> {
    let Some(pending) = expected.pending_totp_secret.as_deref() else {
        return Ok(false);
    };
    crate::contention::retry_transaction("complete MFA enrolment", || async {
        let transaction = db.begin().await?;
        let mut update = UserEntity::update_many()
            .col_expr(user::Column::MfaEnabled, Expr::value(true))
            .col_expr(user::Column::TotpSecret, Expr::value(pending))
            .col_expr(
                user::Column::PendingTotpSecret,
                Expr::value(Option::<String>::None),
            )
            .col_expr(
                user::Column::PendingTotpSecretAt,
                Expr::value(Option::<chrono::DateTime<chrono::Utc>>::None),
            )
            .col_expr(user::Column::TotpLastStep, Expr::value(Option::<i64>::None))
            .col_expr(user::Column::UpdatedAt, Expr::value(chrono::Utc::now()))
            .filter(user::Column::Id.eq(expected.id))
            .filter(user::Column::SessionVersion.eq(expected.session_version))
            .filter(user::Column::MfaEnabled.eq(expected.mfa_enabled))
            .filter(user::Column::PendingTotpSecret.eq(pending))
            .filter(user::Column::IsActive.eq(true))
            .filter(user::Column::DeletedAt.is_null());
        update = match expected.totp_secret.as_deref() {
            Some(secret) => update.filter(user::Column::TotpSecret.eq(secret)),
            None => update.filter(user::Column::TotpSecret.is_null()),
        };
        if update.exec(&transaction).await?.rows_affected != 1 {
            transaction.commit().await?;
            return Ok(false);
        }
        crate::ops::mfa_backup_code_ops::set_codes(&transaction, expected.id, codes).await?;
        super::notification_delivery_ops::account_event(
            &transaction,
            expected.id,
            if expected.mfa_enabled {
                crate::notification::Event::MfaReplaced
            } else {
                crate::notification::Event::MfaEnabled
            },
            None,
            None,
            None,
        )
        .await?;
        transaction.commit().await?;
        Ok(true)
    })
    .await
}

/// Move a staged enrolment secret into the column the login path verifies
/// against, inside the caller's transaction.
///
/// Conditional in SQL rather than read-then-write, for the two reasons that
/// matter here: the copy cannot lose a secret staged between the read and the
/// write, and an enrolment with nothing staged — which is what an account
/// enabling MFA through a path that never called `setup` looks like — leaves
/// `totp_secret` alone instead of nulling the live factor. A row that had no
/// pending secret is therefore untouched, and `rows_affected` is not an error
/// condition.
async fn promote_pending_totp_secret<C>(db: &C, user_id: i64) -> Result<()>
where
    C: ConnectionTrait,
{
    UserEntity::update_many()
        .col_expr(
            user::Column::TotpSecret,
            Expr::col(user::Column::PendingTotpSecret),
        )
        .col_expr(
            user::Column::PendingTotpSecret,
            Expr::value(Option::<String>::None),
        )
        .col_expr(
            user::Column::PendingTotpSecretAt,
            Expr::value(Option::<chrono::DateTime<chrono::Utc>>::None),
        )
        // The spent-step marker belongs to the secret that is being retired. A
        // code from the *new* authenticator is not a replay of anything, so
        // carrying the marker over would refuse the first code of a rotation for
        // up to 30 seconds — a wrong answer, and one that arrives right after
        // the owner has changed how they get in.
        .col_expr(user::Column::TotpLastStep, Expr::value(Option::<i64>::None))
        .col_expr(user::Column::UpdatedAt, Expr::value(chrono::Utc::now()))
        .filter(user::Column::Id.eq(user_id))
        .filter(user::Column::DeletedAt.is_null())
        .filter(user::Column::PendingTotpSecret.is_not_null())
        .exec(db)
        .await
        .context("db: promote the pending TOTP secret")?;
    Ok(())
}

/// The retryable transaction behind [`enable_mfa_with_backup_codes`].
async fn enable_mfa_with_backup_codes_with_after_read<F, Fut>(
    db: &DatabaseConnection,
    user_id: i64,
    codes: &[String],
    after_read: F,
) -> Result<Option<User>>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    let after_read = &after_read;
    crate::contention::retry_transaction("enable MFA", || async move {
        let transaction = db.begin().await.context("db: begin MFA enrolment")?;
        let result: Result<Option<User>> = async {
            let Some(user) = enable_mfa_with_after_read(&transaction, user_id, after_read).await?
            else {
                return Ok(None);
            };
            // After the read seam, deliberately: the first statement of this
            // transaction has to stay the user read the contention tests take
            // their snapshot at, and a write issued ahead of it takes a lock
            // that turns a competing commit into `database is locked` instead
            // of the retry this transaction is built to answer with. Same
            // commit either way — `user` above is the pre-promotion snapshot,
            // and nothing reads its secret.
            promote_pending_totp_secret(&transaction, user_id).await?;
            crate::ops::mfa_backup_code_ops::set_codes(&transaction, user_id, codes)
                .await
                .context("db: store MFA backup codes")?;
            Ok(Some(user))
        }
        .await;
        match result {
            Ok(user) => {
                transaction
                    .commit()
                    .await
                    .context("db: commit MFA enrolment")?;
                Ok(user)
            }
            Err(error) => {
                if let Err(rollback_error) = transaction.rollback().await {
                    return Err(error)
                        .context(format!("db: roll back MFA enrolment: {rollback_error}"));
                }
                Err(error)
            }
        }
    })
    .await
}

/// Spend a TOTP time step, reporting whether this call is the one that spent it.
///
/// A compare-and-swap, not a write: the `WHERE` names the exact state the caller
/// believed it was acting on — an account that has never spent a step, or has
/// spent an *older* one — so the database picks the winner in one statement.
/// The predecessor was nothing at all. `verify_code` is a pure function of the
/// secret and the clock, so with `skew = 1` over a 30-second step an intercepted
/// code passed the second factor for as long as it stayed inside its ~90-second
/// window, and two concurrent `POST /users/mfa/verify` carrying one code were
/// answered two sessions. Same shape as
/// [`crate::ops::mfa_backup_code_ops::verify_and_consume`] and
/// [`crate::ops::password_reset_token_ops::consume`], for the same reason: the
/// backup code got its `used` column, and the TOTP step had no state to hold at
/// all.
///
/// The comparison is strictly monotonic (`<`, not `!=`), which also closes the
/// other half of the window: after step *n* is spent, a code from *n-1* that is
/// still inside the skew window is refused rather than accepted as "a different
/// step". A clock that walks backwards therefore costs an honest holder a
/// 30-second wait — the same tradeoff `session_version` makes, and the safe side
/// of it.
///
/// `rows_affected` is a safe answer on every backend here because the `WHERE`
/// guarantees the row it matches really changes (`totp_last_step` goes `NULL` or
/// something smaller → `step`), so MySQL's *changed* rows count and
/// PostgreSQL/SQLite's *matched* rows count agree.
///
/// `false` covers both "already spent" and "no such user" — deliberately: the
/// caller must answer it with the same `401 invalid TOTP code` a wrong code
/// gets, or a distinguishable reply tells whoever replayed the code that it was
/// genuine and merely late.
pub async fn consume_totp_step(
    db: &DatabaseConnection,
    user_id: i64,
    step: u64,
) -> Result<bool, DbErr> {
    // The column is a signed 64-bit integer on every backend; a `u64` step is
    // seconds-since-epoch divided by 30, so the cast cannot lose a bit this side
    // of the year 292-billion.
    let step = step as i64;
    let result = UserEntity::update_many()
        .col_expr(user::Column::TotpLastStep, Expr::value(step))
        .filter(user::Column::Id.eq(user_id))
        .filter(
            Condition::any()
                .add(user::Column::TotpLastStep.is_null())
                .add(user::Column::TotpLastStep.lt(step)),
        )
        .exec(db)
        .await?;
    Ok(result.rows_affected == 1)
}

/// Disable MFA for an account that is still open.
pub async fn disable_mfa(db: &DatabaseConnection, user_id: i64) -> Result<Option<User>> {
    disable_mfa_with_after_read(db, user_id, || std::future::ready(Ok(()))).await
}

/// Result of the operator's atomic reset of all login factors.
pub enum OperatorFactorReset {
    Missing,
    NoFactors,
    Completed {
        user: Box<User>,
        totp_removed: bool,
        passkeys_removed: u64,
    },
}

/// Revoke sessions, enrolled/pending TOTP, backup codes, passkeys and pending
/// address changes in one commit. User-row locking precedes every child table.
/// `by` as in [`begin_on_instance`].
pub async fn reset_factors_by_administrator(
    db: &DatabaseConnection,
    by: Option<i64>,
    user_id: i64,
) -> Result<OperatorFactorReset> {
    use crate::entities::passkey_credential;
    crate::contention::retry_transaction("operator factor reset", || async {
        let txn = begin_about_account(db, by, user_id).await?;
        UserEntity::update_many()
            .col_expr(
                user::Column::SessionVersion,
                Expr::col(user::Column::SessionVersion),
            )
            .filter(user::Column::Id.eq(user_id))
            .exec(&txn)
            .await?;
        let Some(before) = UserEntity::find_by_id(user_id)
            .filter(user::Column::DeletedAt.is_null())
            .one(&txn)
            .await?
        else {
            txn.rollback().await?;
            return Ok(OperatorFactorReset::Missing);
        };
        let passkey_count = passkey_credential::Entity::find()
            .filter(passkey_credential::Column::UserId.eq(user_id))
            .count(&txn)
            .await?;
        if !before.mfa_enabled && passkey_count == 0 {
            txn.rollback().await?;
            return Ok(OperatorFactorReset::NoFactors);
        }
        let changed = UserEntity::update_many()
            .col_expr(
                user::Column::SessionVersion,
                Expr::col(user::Column::SessionVersion).add(1),
            )
            .col_expr(user::Column::MfaEnabled, Expr::value(false))
            .col_expr(
                user::Column::TotpSecret,
                Expr::value(Option::<String>::None),
            )
            .col_expr(user::Column::TotpLastStep, Expr::value(Option::<i64>::None))
            .col_expr(
                user::Column::PendingTotpSecret,
                Expr::value(Option::<String>::None),
            )
            .col_expr(
                user::Column::PendingTotpSecretAt,
                Expr::value(Option::<chrono::DateTime<chrono::Utc>>::None),
            )
            .col_expr(user::Column::UpdatedAt, Expr::value(chrono::Utc::now()))
            .filter(user::Column::Id.eq(user_id))
            .filter(user::Column::DeletedAt.is_null())
            .exec(&txn)
            .await?;
        let Some(user) = open_user_after_update(
            &txn,
            user_id,
            changed.rows_affected,
            "operator factor reset",
        )
        .await?
        else {
            txn.rollback().await?;
            return Ok(OperatorFactorReset::Missing);
        };
        // A conditional write lost to a retirement or trigger refusal must not
        // publish success merely because a still-open snapshot can be read.
        if user.session_version != before.session_version + 1 || user.mfa_enabled {
            txn.rollback().await?;
            return Ok(OperatorFactorReset::Missing);
        }
        super::mfa_backup_code_ops::set_codes(&txn, user_id, &[]).await?;
        let passkeys_removed = passkey_credential::Entity::delete_many()
            .filter(passkey_credential::Column::UserId.eq(user_id))
            .exec(&txn)
            .await?
            .rows_affected;
        super::email_confirmation_ops::invalidate_email_changes(&txn, user_id).await?;
        if before.mfa_enabled {
            super::notification_delivery_ops::account_event(
                &txn,
                user_id,
                crate::notification::Event::MfaDisabled,
                None,
                None,
                None,
            )
            .await?;
        }
        super::notification_delivery_ops::account_event(
            &txn,
            user_id,
            crate::notification::Event::AdminFactorsReset,
            None,
            None,
            None,
        )
        .await?;
        txn.commit()
            .await
            .context("db: commit operator factor reset")?;
        Ok(OperatorFactorReset::Completed {
            user: Box::new(user),
            totp_removed: before.mfa_enabled,
            passkeys_removed,
        })
    })
    .await
}

/// The retryable transaction behind [`disable_mfa`].
///
/// `after_read` is a private test seam. Production passes a ready future; the
/// contention regression commits another connection after this transaction has
/// taken its read snapshot and before its first write.
async fn disable_mfa_with_after_read<F, Fut>(
    db: &DatabaseConnection,
    user_id: i64,
    after_read: F,
) -> Result<Option<User>>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    let after_read = &after_read;
    crate::contention::retry_transaction("disable MFA", || async move {
        let transaction = db.begin().await.context("db: begin MFA removal")?;
        let result: Result<Option<User>> = async {
            let model = UserEntity::find()
                .filter(user::Column::Id.eq(user_id))
                .filter(user::Column::DeletedAt.is_null())
                .one(&transaction)
                .await
                .context("db: find user for MFA disable")?;
            if model.is_none() {
                return Ok(None);
            }
            after_read().await?;
            let result = UserEntity::update_many()
                .col_expr(user::Column::MfaEnabled, Expr::value(false))
                .col_expr(
                    user::Column::TotpSecret,
                    Expr::value(Option::<String>::None),
                )
                // An enrolment that was half-finished when the factor came off
                // goes with it. Leaving it staged would let a code from a QR
                // scanned before the removal arm the account again, through an
                // `enable` that then has no live factor to ask a password for.
                .col_expr(
                    user::Column::PendingTotpSecret,
                    Expr::value(Option::<String>::None),
                )
                .col_expr(
                    user::Column::PendingTotpSecretAt,
                    Expr::value(Option::<chrono::DateTime<chrono::Utc>>::None),
                )
                .col_expr(user::Column::UpdatedAt, Expr::value(chrono::Utc::now()))
                .filter(user::Column::Id.eq(user_id))
                .filter(user::Column::DeletedAt.is_null())
                .exec(&transaction)
                .await
                .context("db: disable MFA")?;
            let Some(user) =
                open_user_after_update(&transaction, user_id, result.rows_affected, "MFA disable")
                    .await?
            else {
                return Ok(None);
            };

            // The unused backup codes go with the factor they recover. Each one is a
            // full bypass of the second factor, so leaving them behind keeps a live
            // credential for something the owner has just asked to remove — and
            // `GET /users/mfa/backup` went on reporting them as ten usable codes on
            // an account with no second factor at all (card_0a4c00fd1b89).
            //
            // Used codes are history rather than credentials and stay, which is the
            // same line `set_codes` already draws; passing an empty set is its
            // documented spelling of "revoke every unused code". In the same
            // transaction as the flag, for the reason enrolment is: the two halves
            // must not be separately observable, or a failure between them leaves an
            // account whose recovery material outlives the factor by exactly as long
            // as nobody notices.
            crate::ops::mfa_backup_code_ops::set_codes(&transaction, user_id, &[])
                .await
                .context("db: revoke MFA backup codes")?;
            if model.as_ref().is_some_and(|old| old.mfa_enabled) {
                super::notification_delivery_ops::account_event(
                    &transaction,
                    user_id,
                    crate::notification::Event::MfaDisabled,
                    None,
                    None,
                    None,
                )
                .await?;
            }
            Ok(Some(user))
        }
        .await;
        match result {
            Ok(user) => {
                transaction
                    .commit()
                    .await
                    .context("db: commit MFA removal")?;
                Ok(user)
            }
            Err(error) => {
                if let Err(rollback_error) = transaction.rollback().await {
                    return Err(error)
                        .context(format!("db: roll back MFA removal: {rollback_error}"));
                }
                Err(error)
            }
        }
    })
    .await
}

#[derive(Clone, Copy)]
enum AuthenticationFinalization<'a> {
    /// The first factor succeeded. Whether that completes login is decided
    /// from the row in the UPDATE itself: an account that currently carries MFA
    /// retains the shared failure counter until full proof. A password is proof
    /// only for the account as it was read for the check: `Some` of that row.
    PrimaryFactor(Option<&'a User>),
    /// A factor which completes authentication succeeded, for the account as it
    /// was read before the proof. A change committed in flight invalidates it.
    CompletedFor(&'a User),
    /// A password was proved without completing an interactive login. Preserve
    /// the shared failure counter while a second factor remains required. Only
    /// for the account as it was read for the check.
    FailuresOnly(&'a User),
    /// All required factors were proved against this account snapshot. Reset
    /// failures without recording a new login or accepting a changed identity.
    Reauthentication(&'a User),
}

impl<'a> AuthenticationFinalization<'a> {
    /// The row a password was checked against, when that is all that was proved.
    /// The factors are not part of it: whether a second one is owed is asked of
    /// the account as it is now.
    fn checked_password(self) -> Option<&'a User> {
        match self {
            Self::PrimaryFactor(checked) => checked,
            Self::FailuresOnly(checked) => Some(checked),
            _ => None,
        }
    }
}

/// Whether `current` still has the password, and the session generation, that
/// `checked` had.
fn password_still_stands(current: &User, checked: &User) -> bool {
    current.session_version == checked.session_version
        && current.password_hash == checked.password_hash
}

async fn finalize_authentication_state_if_open(
    db: &DatabaseConnection,
    user_id: i64,
    finalization: AuthenticationFinalization<'_>,
) -> Result<Option<User>> {
    let operation = match finalization {
        AuthenticationFinalization::PrimaryFactor(_) => "primary login",
        AuthenticationFinalization::CompletedFor(_) => "completed login",
        AuthenticationFinalization::FailuresOnly(_) => "login-failure reset",
        AuthenticationFinalization::Reauthentication(_) => "reauthentication",
    };
    crate::contention::retry_transaction(operation, || async move {
        let transaction = db
            .begin()
            .await
            .with_context(|| format!("db: begin {operation}"))?;
        let result: Result<Option<User>> = async {
            let now = chrono::Utc::now();
            let update = match finalization {
                // A new primary-factor challenge must not erase failures of the
                // second factor. Otherwise four wrong TOTP codes followed by a
                // fresh password challenge reset the shared counter to zero and
                // the fifth never locks the account. The same statement still
                // clears password failures and records completion when MFA is
                // currently off.
                AuthenticationFinalization::PrimaryFactor(_) => UserEntity::update_many()
                    .col_expr(user::Column::UpdatedAt, Expr::value(now))
                    .col_expr(
                        user::Column::LoginAttempts,
                        Expr::case(
                            Expr::col(user::Column::MfaEnabled).eq(false),
                            Expr::value(0),
                        )
                        .finally(Expr::col(user::Column::LoginAttempts))
                        .into(),
                    )
                    .col_expr(
                        user::Column::LockedUntil,
                        Expr::case(
                            Expr::col(user::Column::MfaEnabled).eq(false),
                            Expr::value(Option::<chrono::DateTime<chrono::Utc>>::None),
                        )
                        .finally(Expr::col(user::Column::LockedUntil))
                        .into(),
                    )
                    .col_expr(
                        user::Column::LastLoginAt,
                        Expr::case(
                            Expr::col(user::Column::MfaEnabled).eq(false),
                            Expr::value(Some(now)),
                        )
                        .finally(Expr::col(user::Column::LastLoginAt))
                        .into(),
                    ),
                AuthenticationFinalization::CompletedFor(_) => UserEntity::update_many()
                    .col_expr(user::Column::UpdatedAt, Expr::value(now))
                    .col_expr(user::Column::LoginAttempts, Expr::value(0))
                    .col_expr(
                        user::Column::LockedUntil,
                        Expr::value(Option::<chrono::DateTime<chrono::Utc>>::None),
                    )
                    .col_expr(user::Column::LastLoginAt, Expr::value(Some(now))),
                AuthenticationFinalization::FailuresOnly(_) => UserEntity::update_many()
                    .col_expr(user::Column::UpdatedAt, Expr::value(now))
                    .col_expr(
                        user::Column::LoginAttempts,
                        Expr::case(
                            Expr::col(user::Column::MfaEnabled).eq(false),
                            Expr::value(0),
                        )
                        .finally(Expr::col(user::Column::LoginAttempts))
                        .into(),
                    )
                    .col_expr(
                        user::Column::LockedUntil,
                        Expr::case(
                            Expr::col(user::Column::MfaEnabled).eq(false),
                            Expr::value(Option::<chrono::DateTime<chrono::Utc>>::None),
                        )
                        .finally(Expr::col(user::Column::LockedUntil))
                        .into(),
                    ),
                AuthenticationFinalization::Reauthentication(_) => UserEntity::update_many()
                    .col_expr(user::Column::UpdatedAt, Expr::value(now))
                    .col_expr(user::Column::LoginAttempts, Expr::value(0))
                    .col_expr(
                        user::Column::LockedUntil,
                        Expr::value(Option::<chrono::DateTime<chrono::Utc>>::None),
                    ),
            };
            let proved = match finalization {
                AuthenticationFinalization::Reauthentication(proved)
                | AuthenticationFinalization::CompletedFor(proved) => Some(proved),
                _ => None,
            };
            let update = if let Some(proved) = proved {
                let update = update
                    .filter(user::Column::SessionVersion.eq(proved.session_version))
                    .filter(user::Column::PasswordHash.eq(proved.password_hash.clone()))
                    .filter(user::Column::MfaEnabled.eq(proved.mfa_enabled));
                match &proved.totp_secret {
                    Some(secret) => update.filter(user::Column::TotpSecret.eq(secret.clone())),
                    None => update.filter(user::Column::TotpSecret.is_null()),
                }
            } else if let Some(checked) = finalization.checked_password() {
                update
                    .filter(user::Column::SessionVersion.eq(checked.session_version))
                    .filter(user::Column::PasswordHash.eq(checked.password_hash.clone()))
            } else {
                update
            };
            // Whoever asks has looked at these before, and both can have changed since.
            let update = update
                .filter(user::Column::Id.eq(user_id))
                .filter(user::Column::DeletedAt.is_null())
                .filter(user::Column::IsActive.eq(true))
                .filter(
                    sea_orm::Condition::any()
                        .add(user::Column::LockedUntil.is_null())
                        .add(user::Column::LockedUntil.lte(now)),
                )
                .exec(&transaction)
                .await
                .with_context(|| format!("db: {operation}"))?;
            let updated =
                open_user_after_update(&transaction, user_id, update.rows_affected, operation)
                    .await?;
            // MySQL may report zero changed rows for an unchanged update. Keep
            // that lifecycle classifier, but also classify a lost proof CAS.
            Ok(updated.filter(|current| {
                current.is_usable()
                    && current.locked_until.is_none_or(|until| until <= now)
                    && match finalization {
                        AuthenticationFinalization::Reauthentication(proved)
                        | AuthenticationFinalization::CompletedFor(proved) => {
                            password_still_stands(current, proved)
                                && current.mfa_enabled == proved.mfa_enabled
                                && current.totp_secret == proved.totp_secret
                        }
                        _ => finalization
                            .checked_password()
                            .is_none_or(|checked| password_still_stands(current, checked)),
                    }
            }))
        }
        .await;
        match result {
            Ok(updated) => {
                transaction
                    .commit()
                    .await
                    .with_context(|| format!("db: commit {operation}"))?;
                Ok(updated)
            }
            Err(error) => {
                if let Err(rollback_error) = transaction.rollback().await {
                    return Err(error)
                        .context(format!("db: roll back {operation}: {rollback_error}"));
                }
                Err(error)
            }
        }
    })
    .await
}

/// Finalize the first factor an identity provider vouched for, while the account
/// remains open. For a password see [`finalize_password_login`].
///
/// `None` is an account that is closed, disabled or locked by now, and its lock stands.
///
/// The MFA flag is read by the same conditional UPDATE which resets the
/// failures. A non-MFA account records a completed login; an MFA account does
/// not advance `last_login_at` until its second factor succeeds. The returned
/// row is the fresh source of both that decision and the session generation.
pub async fn finalize_primary_login(db: &DatabaseConnection, user_id: i64) -> Result<Option<User>> {
    finalize_authentication_state_if_open(
        db,
        user_id,
        AuthenticationFinalization::PrimaryFactor(None),
    )
    .await
}

/// [`finalize_primary_login`] for a password that was checked against `checked`.
///
/// `None` is also an account whose password or session generation is another one by
/// now, besides what it is for [`finalize_primary_login`]: the session would be born
/// after the change that was to end it.
pub async fn finalize_password_login(
    db: &DatabaseConnection,
    checked: &User,
) -> Result<Option<User>> {
    finalize_authentication_state_if_open(
        db,
        checked.id,
        AuthenticationFinalization::PrimaryFactor(Some(checked)),
    )
    .await
}

/// Record a completed login against the same account generation and factors
/// that were read before the passkey or the second factor was verified.
///
/// `None` is an account that is closed, locked or another one by now, and
/// nothing about it has changed here. Callers must stop before publishing a
/// success audit, login-log row, challenge, or session.
pub async fn record_successful_login_for_proved_account(
    db: &DatabaseConnection,
    proved: &User,
) -> Result<Option<User>> {
    finalize_authentication_state_if_open(
        db,
        proved.id,
        AuthenticationFinalization::CompletedFor(proved),
    )
    .await
}

/// Finalize password proof while the account remains open. Reset failures only
/// when MFA is off; a correct password must not erase second-factor failures.
///
/// `checked` is the row the password was checked against. `None` covers a
/// retirement claim, a physical DELETE, an account that is disabled or locked by
/// now, and one whose password or session generation has changed since `checked`
/// was read. The update and
/// its verification read share one retryable transaction so a successful reset
/// cannot be reported absent merely because retirement started immediately
/// after it, while a MySQL unchanged-update result still re-reads as success.
pub async fn reset_login_failures_if_open(
    db: &DatabaseConnection,
    checked: &User,
) -> Result<Option<User>> {
    finalize_authentication_state_if_open(
        db,
        checked.id,
        AuthenticationFinalization::FailuresOnly(checked),
    )
    .await
}

/// Clear failures after full reauthentication, only for the account and factor
/// snapshot actually proved. This does not advance `last_login_at`.
pub async fn reset_login_failures_after_reauthentication(
    db: &DatabaseConnection,
    proved: &User,
) -> Result<Option<User>> {
    finalize_authentication_state_if_open(
        db,
        proved.id,
        AuthenticationFinalization::Reauthentication(proved),
    )
    .await
}

/// Finalize a standing credential or derived-capability proof while its owner
/// remains open.
///
/// PAT, SSH-key and LFS action-URL verification, and the job-log socket's
/// periodic re-check, happen before an authenticated continuation is
/// published, and the owner may be retired or
/// deleted in between. This is the fresh read of the owner that decides it:
/// `None` is retirement or physical deletion, a database failure is still
/// `Err`, and nothing about the account changes.
///
/// `None` is also a bot whose owner cannot act ([`bot_owner_is_usable`]). The
/// question is asked here so that every door which reads an account through
/// this function stops the bot with its owner (card_9a450a31eb2d).
///
/// It is a read on purpose (card_b83b9bc36e3a). It used to be a no-op
/// `UPDATE … SET session_version = session_version` so it would take the row
/// lock `begin_user_retirement` takes — which made every `git clone`, LFS
/// object, registry layer and bot call a write transaction serialised on
/// SQLite's single writer. The lock bought no ordering a read does not give:
/// retirement claims the account with one autocommit `UPDATE`, so the read
/// either sees that claim committed and refuses, or runs before it and the
/// request is ordered ahead of the retirement — exactly the two outcomes the
/// update had, since it too released its lock before the request went on.
/// Nothing in retirement waits for, or re-checks, requests that already
/// passed this point under either design.
pub async fn finalize_standing_credential_owner(
    db: &DatabaseConnection,
    user_id: i64,
) -> Result<Option<User>> {
    let account = UserEntity::find_by_id(user_id)
        .filter(user::Column::DeletedAt.is_null())
        .one(db)
        .await
        .context("db: read standing credential owner")?;
    let Some(account) = account else {
        return Ok(None);
    };
    if !bot_owner_is_usable(db, &account).await? {
        tracing::warn!(
            user_id = account.id,
            "refusing a standing credential: the bot's owner is disabled or gone"
        );
        return Ok(None);
    }
    Ok(Some(account))
}

/// Whether the owner of the bot `account` can still act — a bot answers for
/// nothing on its own, so it stops the moment its owner does.
///
/// `Ok(true)` for a human account, which has no owner to consult.
pub async fn bot_owner_is_usable(db: &impl ConnectionTrait, account: &User) -> Result<bool> {
    let Some(owner_id) = account.bot_owner_id else {
        return Ok(true);
    };
    Ok(find_by_id(db, owner_id)
        .await?
        .is_some_and(|owner| owner.is_usable()))
}

/// `SELECT id` of the accounts that can act: the rule of [`User::is_usable`]
/// and [`bot_owner_is_usable`], for a statement about many of them.
pub(crate) fn accounts_that_can_act() -> SelectStatement {
    let usable = || {
        Condition::all()
            .add(user::Column::IsActive.eq(true))
            .add(user::Column::DeletedAt.is_null())
    };
    let people = Query::select()
        .column((user::Entity, user::Column::Id))
        .from(user::Entity)
        .cond_where(usable())
        .to_owned();
    Query::select()
        .column((user::Entity, user::Column::Id))
        .from(user::Entity)
        .cond_where(
            usable().add(
                Condition::any()
                    .add(user::Column::BotOwnerId.is_null())
                    .add(user::Column::BotOwnerId.in_subquery(people)),
            ),
        )
        .to_owned()
}

/// Which of `user_ids` can act ([`accounts_that_can_act`]).
pub async fn can_act_among(
    db: &DatabaseConnection,
    user_ids: &[i64],
) -> Result<std::collections::HashSet<i64>> {
    if user_ids.is_empty() {
        return Ok(Default::default());
    }
    let ids: Vec<i64> = UserEntity::find()
        .select_only()
        .column(user::Column::Id)
        .filter(user::Column::Id.is_in(user_ids.iter().copied()))
        .filter(user::Column::Id.in_subquery(accounts_that_can_act()))
        .into_tuple()
        .all(db)
        .await
        .context("db: read which accounts can act")?;
    Ok(ids.into_iter().collect())
}

/// Increment failed login attempts and lock account if threshold exceeded.
/// Returns whether the account is locked now.
///
/// Inside a standing lock nothing is written: a strike there would move the end
/// of the lock, and the owner would wait for a moment that a stranger keeps
/// putting off. The condition is in the statement, so an attempt that began
/// before the lock was set does not move it either.
///
/// A lock that is over takes its strikes with it. Counted on from there, one
/// request per lock would set the next one.
pub async fn record_failed_login(
    db: &DatabaseConnection,
    user_id: i64,
    max_attempts: i32,
) -> Result<bool> {
    let threshold = Ord::max(max_attempts, 1);
    crate::contention::retry_transaction("record failed login", || async {
        let txn = db.begin().await?;
        let now = chrono::Utc::now();
        let locked_until = now + chrono::Duration::minutes(15);
        // A statement of its own: MySQL reads what an UPDATE has assigned already,
        // so one that clears the lock could not tell afterwards that there was one.
        // Strikes that arrive together clear it once, and each of them counts.
        UserEntity::update_many()
            .col_expr(user::Column::LoginAttempts, Expr::value(0))
            .col_expr(
                user::Column::LockedUntil,
                Expr::value(None::<chrono::DateTime<chrono::Utc>>),
            )
            .filter(user::Column::Id.eq(user_id))
            .filter(user::Column::LockedUntil.lte(now))
            .exec(&txn)
            .await
            .context("db: clear a login lock that is over")?;
        let struck = UserEntity::update_many()
            // Keep this assignment before LoginAttempts. MySQL evaluates UPDATE
            // assignments left-to-right, while PostgreSQL/SQLite use the old row;
            // this ordering therefore makes the threshold expression portable.
            .col_expr(
                user::Column::LockedUntil,
                Expr::case(
                    Expr::col(user::Column::LoginAttempts).gte(threshold - 1),
                    Expr::value(locked_until),
                )
                .finally(Expr::col(user::Column::LockedUntil))
                .into(),
            )
            .col_expr(
                user::Column::LoginAttempts,
                Expr::col(user::Column::LoginAttempts).add(1),
            )
            .col_expr(user::Column::UpdatedAt, Expr::value(now))
            .filter(user::Column::Id.eq(user_id))
            .filter(user::Column::LockedUntil.is_null())
            .exec(&txn)
            .await
            .context("db: atomically record failed login")?;
        let updated = UserEntity::find_by_id(user_id)
            .one(&txn)
            .await
            .context("db: read user after failed login update")?
            .ok_or_else(|| {
                anyhow::anyhow!("user {} not found after failed login update", user_id)
            })?;
        let locked = updated
            .locked_until
            .is_some_and(|locked_until| locked_until > now);
        // Only the writer whose strike opened a new window owns the account row
        // and owes the account a notice.
        if struck.rows_affected != 0 && locked {
            super::notification_delivery_ops::enqueue_login_notice(
                &txn,
                user_id,
                crate::notification::Event::AccountLocked,
            )
            .await?;
        }
        txn.commit().await?;
        Ok(locked)
    })
    .await
}

/// Delete a user by ID, returning whether a row existed. Refused with
/// [`StillOwns`] while an organization or a repository is the account's.
///
/// `repositories.owner_id` is `ON DELETE CASCADE`, so this statement would
/// destroy the rows of repositories nobody has retired, an organization's among
/// them. The caller has looked before, but whatever arrived since — a handover
/// of an organization, a repository being created — it has not seen. This looks
/// again where nothing more can arrive: the organizations are locked first and
/// the account after them ([`crate::namespace_locks`] states the order), and
/// a row that would name the account waits for its lock.
///
/// `repo_stars.user_id` is `ON DELETE CASCADE`, so this also retracts every star
/// the account gave — and those stars sit on repositories belonging to *other*
/// accounts, which are not going anywhere. `repositories.stars_count` is
/// declared to be `COUNT(*)` over `repo_stars`, and the only other writer of it
/// is `toggle_star`, which refreshes exactly the one repository somebody just
/// starred: a repository nobody stars again would advertise the departed
/// account's star forever (card_957cc2683f70).
///
/// The inventory therefore has to be read *before* the delete — afterwards the
/// cascade has already taken the rows that name the affected repositories — and
/// the refresh has to run in the same transaction, so a failure on either side
/// rolls the deletion back instead of committing it next to counters nothing
/// will ever repair.
pub async fn delete_by_id(db: &DatabaseConnection, id: i64) -> Result<bool> {
    delete_by_id_with_after_read(db, id, None, || std::future::ready(Ok(()))).await
}

/// [`delete_by_id`] together with the line about it in the audit log: both, or
/// neither. A call that finds no account writes no line.
pub async fn delete_by_id_with_audit(
    db: &DatabaseConnection,
    id: i64,
    audit: &super::audit_log_ops::AuditEntry,
) -> Result<bool> {
    delete_by_id_with_after_read(db, id, Some(audit), || std::future::ready(Ok(()))).await
}

/// The retryable transaction behind [`delete_by_id`] and
/// [`delete_by_id_with_audit`].
///
/// `after_read` is a private test seam. Production passes a ready future; the
/// contention regression commits another connection after this transaction has
/// taken its read snapshot and before its first write.
async fn delete_by_id_with_after_read<F, Fut>(
    db: &DatabaseConnection,
    id: i64,
    audit: Option<&super::audit_log_ops::AuditEntry>,
    after_read: F,
) -> Result<bool>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    let after_read = &after_read;
    crate::contention::retry_transaction("delete user", || async move {
        // Read before the transaction: on MySQL its first plain read fixes what
        // every later one sees, and that has to happen under the locks.
        let organizations = super::org_ops::ids_naming_account(db, id).await?;
        let transaction = db.begin().await.context("db: begin user delete")?;
        for org_id in organizations {
            super::org_ops::lock_org(&transaction, org_id).await?;
        }
        let Some(model) = UserEntity::find_by_id(id)
            .lock_exclusive()
            .one(&transaction)
            .await
            .context("db: find user for delete")?
        else {
            transaction
                .commit()
                .await
                .context("db: commit absent user delete")?;
            return Ok(false);
        };
        if let Some(still_owns) = StillOwns::read(&transaction, id).await? {
            transaction
                .rollback()
                .await
                .context("db: roll back a refused user delete")?;
            return Err(still_owns.into());
        }
        // What they leave behind has no foreign key to go by.
        super::repository_purge_ops::record_of_account(&transaction, id).await?;

        let starred = crate::ops::repo_star_ops::list_starred_repo_ids(&transaction, id).await?;
        after_read().await?;

        // Match dispatcher eligibility before detaching a prior destination.
        if model.is_active && !model.is_bot() {
            super::retired_notification_warning_ops::preserve(&transaction, id).await?;
        }
        crate::serialized_user_grants::remove_user(&transaction, id).await?;
        let bot_owner = model.is_bot().then_some(model.bot_owner_id).flatten();
        let bot_name = model.username.clone();
        model
            .delete(&transaction)
            .await
            .context("db: delete user")?;
        if let Some(owner) = bot_owner {
            let event = super::notification_delivery_ops::QueueEvent::security(
                owner,
                crate::notification::Event::BotDeleted,
                Some(bot_name),
            );
            super::notification_delivery_ops::enqueue(&transaction, &event).await?;
        }
        if bot_owner.is_none()
            && crate::notification::current_actor_id().is_some_and(|actor| actor != id)
        {
            super::security_notification_ops::system_event(
                &transaction,
                "account_deleted",
                Some(id),
            )
            .await?;
        }
        crate::ops::repo_ops::refresh_stars_counts(&transaction, &starred).await?;
        super::audit_log_ops::insert_with(&transaction, audit).await?;
        transaction
            .commit()
            .await
            .context("db: commit user delete")?;
        Ok(true)
    })
    .await
}

/// Replace the password of `user_id` — its holder's own change, proved with
/// the password it had.
///
/// `expected_hash` is the hash the caller verified the current password
/// against, and the write is conditional on it still being the stored one. A
/// reset or an administrator's password that landed between the check and
/// this write is not overwritten by a request that proved a password which no
/// longer exists. `None` covers that, and an account that is gone or retiring.
///
/// In the same commit: every bearer session issued before is revoked
/// (`session_version`), any reset link still in a mailbox stops working, the
/// requirement to change an administrator-chosen password is met, and the
/// account's known browsers are forgotten, so each alerts again at its next
/// login.
/// Personal access tokens and SSH keys survive, as they survive a reset — see
/// [`invalidate_sessions`].
pub async fn change_password(
    db: &DatabaseConnection,
    user_id: i64,
    expected_hash: &str,
    new_hash: &str,
) -> Result<Option<User>> {
    write_password(
        db,
        None,
        user_id,
        Some(expected_hash),
        new_hash,
        false,
        "change password",
    )
    .await
}

/// Set a password an administrator chose for `user_id`, which its holder has
/// to replace before it opens a session.
///
/// Local accounts only: a directory or identity-provider account has no
/// password here to set. Revokes the account's sessions and reset links and
/// forgets its known browsers in the same commit. `None` when there is no such
/// local, open account. `by` as in [`begin_on_instance`].
pub async fn set_password_by_administrator(
    db: &DatabaseConnection,
    by: Option<i64>,
    user_id: i64,
    new_hash: &str,
) -> Result<Option<User>> {
    write_password(
        db,
        by,
        user_id,
        None,
        new_hash,
        true,
        "administrator password reset",
    )
    .await
}

async fn write_password(
    db: &DatabaseConnection,
    by: Option<i64>,
    user_id: i64,
    expected_hash: Option<&str>,
    new_hash: &str,
    change_required: bool,
    what: &'static str,
) -> Result<Option<User>> {
    crate::contention::retry_transaction(what, || async move {
        let transaction = begin_about_account(db, by, user_id)
            .await
            .with_context(|| format!("db: begin {what}"))?;
        let result: Result<Option<User>> = async {
            let mut update = UserEntity::update_many()
                .col_expr(
                    user::Column::PasswordHash,
                    Expr::value(new_hash.to_string()),
                )
                .col_expr(
                    user::Column::PasswordChangeRequired,
                    Expr::value(change_required),
                )
                .col_expr(
                    user::Column::SessionVersion,
                    Expr::col(user::Column::SessionVersion).add(1),
                )
                .col_expr(user::Column::UpdatedAt, Expr::value(chrono::Utc::now()))
                .filter(user::Column::Id.eq(user_id))
                .filter(user::Column::AuthProvider.eq("local"))
                .filter(user::Column::IsActive.eq(true))
                .filter(user::Column::DeletedAt.is_null());
            if let Some(expected_hash) = expected_hash {
                update = update.filter(user::Column::PasswordHash.eq(expected_hash));
            }
            let updated = update
                .exec(&transaction)
                .await
                .with_context(|| format!("db: write {what}"))?;
            match updated.rows_affected {
                0 => return Ok(None),
                1 => {}
                rows => anyhow::bail!("db: {what} affected {rows} rows for user {user_id}"),
            }
            crate::ops::password_reset_token_ops::invalidate_user_tokens(&transaction, user_id)
                .await
                .with_context(|| format!("db: invalidate reset links on {what}"))?;
            super::email_confirmation_ops::invalidate_email_changes(&transaction, user_id).await?;
            super::notification_delivery_ops::forget_known_browsers(&transaction, user_id).await?;
            UserEntity::find_by_id(user_id)
                .one(&transaction)
                .await
                .with_context(|| format!("db: reload user after {what}"))
        }
        .await;
        match result {
            Ok(Some(user)) => {
                super::notification_delivery_ops::account_event(
                    &transaction,
                    user_id,
                    if change_required {
                        crate::notification::Event::AdminPasswordReset
                    } else {
                        crate::notification::Event::PasswordChanged
                    },
                    None,
                    None,
                    None,
                )
                .await?;
                transaction
                    .commit()
                    .await
                    .with_context(|| format!("db: commit {what}"))?;
                Ok(Some(user))
            }
            Ok(None) => {
                transaction
                    .rollback()
                    .await
                    .with_context(|| format!("db: roll back {what}"))?;
                Ok(None)
            }
            Err(error) => {
                if let Err(rollback_error) = transaction.rollback().await {
                    return Err(error).context(format!("db: roll back {what}: {rollback_error}"));
                }
                Err(error)
            }
        }
    })
    .await
}

/// Move `user_id` to `email`, an address its holder has just proved — so the
/// same write marks it proved.
///
/// `None` when the account is gone or retiring. Another account holding the
/// address surfaces as the unique violation it is, for the caller to answer.
pub async fn update_email(
    db: &DatabaseConnection,
    user_id: i64,
    email: &str,
) -> Result<Option<User>> {
    crate::contention::retry_transaction("change account email", || async {
        let txn = db.begin().await?;
        UserEntity::update_many()
            .col_expr(
                user::Column::SessionVersion,
                Expr::col(user::Column::SessionVersion),
            )
            .filter(user::Column::Id.eq(user_id))
            .exec(&txn)
            .await?;
        let before = UserEntity::find_by_id(user_id).one(&txn).await?;
        let current = match before.filter(User::is_usable) {
            Some(before) => write_confirmed_email(&txn, &before, email).await?,
            None => None,
        };
        txn.commit().await?;
        Ok(current)
    })
    .await
}

/// Redeem a pending address change and write the new address in one transaction.
/// `link` is only a preliminary lookup: a conditional DELETE after the user lock
/// decides whether it survived any password/factor reset and remains live.
pub async fn complete_email_change(
    db: &DatabaseConnection,
    link: &crate::entities::email_confirmation::Model,
) -> Result<Option<(User, String)>> {
    use crate::entities::email_confirmation as confirmation;
    let Some(user_id) = link.user_id else {
        return Ok(None);
    };
    if link.purpose != confirmation::PURPOSE_EMAIL_CHANGE {
        return Ok(None);
    }
    crate::contention::retry_transaction("complete email change", || async {
        let txn = db
            .begin()
            .await
            .context("db: begin email change completion")?;
        UserEntity::update_many()
            .col_expr(
                user::Column::SessionVersion,
                Expr::col(user::Column::SessionVersion),
            )
            .filter(user::Column::Id.eq(user_id))
            .exec(&txn)
            .await?;
        let Some(before) = UserEntity::find_by_id(user_id)
            .one(&txn)
            .await?
            .filter(User::is_usable)
        else {
            txn.rollback().await?;
            return Ok(None);
        };
        // DELETE is a current read on MySQL too; a snapshot SELECT alone could
        // see a link already removed by a credential writer we waited behind.
        let spent = confirmation::Entity::delete_many()
            .filter(confirmation::Column::Id.eq(link.id))
            .filter(confirmation::Column::UserId.eq(user_id))
            .filter(confirmation::Column::TokenHash.eq(&link.token_hash))
            .filter(exact::eq(
                ConnectionTrait::get_database_backend(&txn),
                confirmation::Column::Email,
                &link.email,
            ))
            .filter(confirmation::Column::Purpose.eq(confirmation::PURPOSE_EMAIL_CHANGE))
            .filter(confirmation::Column::ExpiresAt.gt(chrono::Utc::now()))
            .exec(&txn)
            .await?;
        if spent.rows_affected != 1 {
            txn.rollback().await?;
            return Ok(None);
        }
        let Some(current) = write_confirmed_email(&txn, &before, &link.email).await? else {
            txn.rollback().await?;
            return Ok(None);
        };
        txn.commit()
            .await
            .context("db: commit email change completion")?;
        Ok(Some((current, before.email)))
    })
    .await
}

/// Caller holds the user lock. Notifications and both kinds of obsolete link
/// are changed in the same commit as the address itself.
async fn write_confirmed_email(
    txn: &DatabaseTransaction,
    before: &User,
    email: &str,
) -> Result<Option<User>> {
    let email = stored_email(email);
    let email = email.as_str();
    let now = chrono::Utc::now();
    UserEntity::update_many()
        .col_expr(user::Column::Email, Expr::value(email.to_string()))
        .col_expr(user::Column::EmailVerifiedAt, Expr::value(now))
        .col_expr(user::Column::UpdatedAt, Expr::value(now))
        .filter(user::Column::Id.eq(before.id))
        .filter(user::Column::IsActive.eq(true))
        .filter(user::Column::DeletedAt.is_null())
        .exec(txn)
        .await
        .context("db: change a user's email")?;
    let current = UserEntity::find_by_id(before.id)
        .filter(user::Column::IsActive.eq(true))
        .filter(user::Column::DeletedAt.is_null())
        .filter(exact::eq(
            ConnectionTrait::get_database_backend(txn),
            user::Column::Email,
            email,
        ))
        .one(txn)
        .await?;
    if current.is_some() && before.email != email {
        super::password_reset_token_ops::invalidate_user_tokens(txn, before.id).await?;
        super::email_confirmation_ops::invalidate_email_changes(txn, before.id).await?;
        super::notification_delivery_ops::account_event(
            txn,
            before.id,
            crate::notification::Event::EmailChanged,
            None,
            None,
            None,
        )
        .await?;
    }
    Ok(current)
}

/// Record that `user_id` proved it receives mail at `email`.
///
/// Conditional on the address still being `email`: a link mailed to the old
/// address must not mark a new one proved. `None` when nothing matched — the
/// account is gone, retiring, or its address changed since the link was sent.
pub async fn mark_email_verified(
    db: &DatabaseConnection,
    user_id: i64,
    email: &str,
) -> Result<Option<User>> {
    let now = chrono::Utc::now();
    let updated = UserEntity::update_many()
        .col_expr(user::Column::EmailVerifiedAt, Expr::value(now))
        .col_expr(user::Column::UpdatedAt, Expr::value(now))
        .filter(user::Column::Id.eq(user_id))
        .filter(exact::eq(
            db.get_database_backend(),
            user::Column::Email,
            email,
        ))
        .filter(user::Column::IsActive.eq(true))
        .filter(user::Column::DeletedAt.is_null())
        .exec(db)
        .await
        .context("db: mark a user's email verified")?;
    if updated.rows_affected == 0 {
        return Ok(None);
    }
    find_by_id(db, user_id).await
}

/// How many open accounts hold the instance-administrator flag.
pub async fn count_active_admins(db: &DatabaseConnection) -> Result<u64> {
    UserEntity::find()
        .filter(user::Column::IsAdmin.eq(true))
        .filter(user::Column::IsActive.eq(true))
        .filter(user::Column::DeletedAt.is_null())
        .count(db)
        .await
        .context("db: count instance administrators")
}

/// Explicit administrator unlock, distinct from successful authentication. `by`
/// as in [`begin_on_instance`].
pub async fn admin_unlock(
    db: &DatabaseConnection,
    by: Option<i64>,
    user_id: i64,
) -> Result<Option<User>> {
    crate::contention::retry_transaction("unlock an account", || admin_unlock_once(db, by, user_id))
        .await
}

async fn admin_unlock_once(
    db: &DatabaseConnection,
    by: Option<i64>,
    user_id: i64,
) -> Result<Option<User>> {
    let transaction = begin_about_account(db, by, user_id).await?;
    UserEntity::update_many()
        .col_expr(
            user::Column::SessionVersion,
            Expr::col(user::Column::SessionVersion),
        )
        .filter(user::Column::Id.eq(user_id))
        .exec(&transaction)
        .await?;
    let previous = UserEntity::find_by_id(user_id)
        .one(&transaction)
        .await?
        .filter(|row| row.deleted_at.is_none());
    let Some(previous) = previous else {
        transaction.rollback().await?;
        return Ok(None);
    };
    let result = UserEntity::update_many()
        .col_expr(user::Column::UpdatedAt, Expr::value(chrono::Utc::now()))
        .col_expr(user::Column::LoginAttempts, Expr::value(0))
        .col_expr(
            user::Column::LockedUntil,
            Expr::value(Option::<chrono::DateTime<chrono::Utc>>::None),
        )
        .filter(user::Column::Id.eq(user_id))
        .filter(user::Column::DeletedAt.is_null())
        .exec(&transaction)
        .await?;
    // A competing retirement/delete can suppress the write. Re-read before
    // recording success, preserving typed absence and never notifying an
    // unlock that did not happen.
    let updated =
        open_user_after_update(&transaction, user_id, result.rows_affected, "admin unlock").await?;
    if updated.is_some() && (previous.login_attempts != 0 || previous.locked_until.is_some()) {
        super::security_notification_ops::system_event(
            &transaction,
            "account_unlocked",
            Some(user_id),
        )
        .await?;
    }
    transaction.commit().await?;
    Ok(updated)
}

#[cfg(test)]
mod contention_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use sea_orm::ConnectionTrait;
    use tokio::sync::Notify;

    async fn scratch_db(name: &str) -> (DatabaseConnection, tempfile::TempDir) {
        let directory = tempfile::tempdir().expect("create temporary database directory");
        let db = crate::connect_with_pool(
            &format!(
                "sqlite://{}?mode=rwc",
                directory.path().join(name).display()
            ),
            crate::TEST_CONNECT_TIMEOUT_SECS,
            60,
            4,
        )
        .await
        .expect("connect to temporary database");
        crate::run_migrations(&db)
            .await
            .expect("migrate temporary database");
        (db, directory)
    }

    /// The interleaving is explicit rather than timing-based: the delete takes
    /// its read snapshot, another pooled connection commits, and only then is
    /// the first attempt allowed to issue its DELETE. Without the outer retry
    /// that attempt returns `SQLITE_BUSY_SNAPSHOT` and the user survives.
    #[tokio::test]
    async fn a_writer_commit_after_the_inventory_restarts_the_whole_user_delete() {
        let (db, _directory) = scratch_db("user-delete.db").await;
        let user = create_user(
            &db,
            "snapshot-delete",
            "snapshot-delete@example.invalid",
            "",
            "Snapshot Delete",
        )
        .await
        .expect("seed the account to delete");

        let attempts = AtomicUsize::new(0);
        let snapshot_taken = Notify::new();
        let resume_delete = Notify::new();
        let attempts_ref = &attempts;
        let snapshot_taken_ref = &snapshot_taken;
        let resume_delete_ref = &resume_delete;

        let deletion = delete_by_id_with_after_read(&db, user.id, None, || {
            let attempts = attempts_ref;
            let snapshot_taken = snapshot_taken_ref;
            let resume_delete = resume_delete_ref;
            async move {
                if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    snapshot_taken.notify_one();
                    resume_delete.notified().await;
                }
                Ok(())
            }
        });
        let displacer = async {
            snapshot_taken.notified().await;
            db.execute_unprepared(&format!(
                "UPDATE users SET display_name = 'committed after the snapshot' WHERE id = {}",
                user.id
            ))
            .await
            .expect("commit the write that makes the delete snapshot stale");
            resume_delete.notify_one();
        };

        let (deleted, ()) = tokio::join!(deletion, displacer);
        assert!(
            deleted.expect("a transiently contended user delete must succeed"),
            "the account disappeared before this delete could remove it"
        );
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            2,
            "the stale first snapshot was not discarded and rebuilt exactly once"
        );
        assert!(
            find_by_id(&db, user.id)
                .await
                .expect("read the account after deletion")
                .is_none(),
            "the retried delete reported success but left the account behind"
        );
    }

    #[tokio::test]
    async fn a_writer_commit_after_the_user_read_restarts_the_whole_mfa_enrolment() {
        let (db, _directory) = scratch_db("mfa-enable.db").await;
        let user = create_user(
            &db,
            "snapshot-mfa-enable",
            "snapshot-mfa-enable@example.invalid",
            "",
            "Snapshot MFA Enable",
        )
        .await
        .expect("seed the account whose second factor is enabled");
        let codes = vec!["alpha-one".to_string(), "beta-two".to_string()];

        let attempts = AtomicUsize::new(0);
        let snapshot_taken = Notify::new();
        let resume_enrolment = Notify::new();
        let attempts_ref = &attempts;
        let snapshot_taken_ref = &snapshot_taken;
        let resume_enrolment_ref = &resume_enrolment;

        let enrolment = enable_mfa_with_backup_codes_with_after_read(&db, user.id, &codes, || {
            let attempts = attempts_ref;
            let snapshot_taken = snapshot_taken_ref;
            let resume_enrolment = resume_enrolment_ref;
            async move {
                if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    snapshot_taken.notify_one();
                    resume_enrolment.notified().await;
                }
                Ok(())
            }
        });
        let displacer = async {
            snapshot_taken.notified().await;
            db.execute_unprepared(&format!(
                "UPDATE users SET display_name = 'committed after the snapshot' WHERE id = {}",
                user.id
            ))
            .await
            .expect("commit the write that makes the MFA-enrolment snapshot stale");
            resume_enrolment.notify_one();
        };

        let (enrolled, ()) = tokio::join!(enrolment, displacer);
        let enrolled = enrolled
            .expect("transient contention must not prevent MFA enrolment")
            .expect("the open account must still exist after MFA enrolment");
        assert!(
            enrolled.mfa_enabled,
            "the returned account must have MFA on"
        );
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            2,
            "the stale first snapshot was not discarded and rebuilt exactly once"
        );
        let stored = find_by_id(&db, user.id)
            .await
            .expect("read the account after MFA enrolment")
            .expect("MFA enrolment must not delete the account");
        assert!(stored.mfa_enabled, "the stored account must have MFA on");
        assert_eq!(
            stored.display_name.as_deref(),
            Some("committed after the snapshot"),
            "the retry reused the stale user model instead of reading a fresh snapshot"
        );
        assert_eq!(
            crate::ops::mfa_backup_code_ops::list_codes(&db, user.id)
                .await
                .expect("list backup codes after MFA enrolment")
                .len(),
            codes.len(),
            "the retried enrolment did not publish its complete recovery set"
        );
    }

    #[tokio::test]
    async fn an_ordinary_mfa_enrolment_failure_is_not_retried() {
        let (db, _directory) = scratch_db("mfa-enable-error.db").await;
        let user = create_user(
            &db,
            "failed-mfa-enable",
            "failed-mfa-enable@example.invalid",
            "",
            "Failed MFA Enable",
        )
        .await
        .expect("seed the account whose enrolment fails");
        let codes = vec!["never-live".to_string()];

        let attempts = AtomicUsize::new(0);
        let error = enable_mfa_with_backup_codes_with_after_read(&db, user.id, &codes, || {
            attempts.fetch_add(1, Ordering::SeqCst);
            std::future::ready(Err(anyhow::anyhow!("ordinary injected failure")))
        })
        .await
        .expect_err("the injected failure must reach the caller");

        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1,
            "a non-contention failure must not consume the retry budget"
        );
        assert!(format!("{error:#}").contains("ordinary injected failure"));
        let stored = find_by_id(&db, user.id)
            .await
            .expect("read the account after the refused enrolment")
            .expect("the refused enrolment must keep the account");
        assert!(
            !stored.mfa_enabled,
            "the refused attempt must roll the MFA flag back"
        );
        assert!(
            crate::ops::mfa_backup_code_ops::list_codes(&db, user.id)
                .await
                .expect("list backup codes after the refused enrolment")
                .is_empty(),
            "the refused attempt published recovery credentials"
        );
    }

    #[tokio::test]
    async fn a_writer_commit_after_the_user_read_restarts_the_whole_mfa_removal() {
        let (db, _directory) = scratch_db("mfa-disable.db").await;
        let user = create_user(
            &db,
            "snapshot-mfa-disable",
            "snapshot-mfa-disable@example.invalid",
            "",
            "Snapshot MFA Disable",
        )
        .await
        .expect("seed the account whose second factor is removed");
        let codes = vec!["alpha-one".to_string(), "beta-two".to_string()];
        enable_mfa_with_backup_codes(&db, user.id, &codes)
            .await
            .expect("enrol the second factor and its backup codes");
        assert_eq!(
            crate::ops::mfa_backup_code_ops::list_codes(&db, user.id)
                .await
                .expect("list seeded backup codes")
                .len(),
            codes.len(),
            "the fixture did not publish the credentials the removal must revoke"
        );

        let attempts = AtomicUsize::new(0);
        let snapshot_taken = Notify::new();
        let resume_removal = Notify::new();
        let attempts_ref = &attempts;
        let snapshot_taken_ref = &snapshot_taken;
        let resume_removal_ref = &resume_removal;

        let removal = disable_mfa_with_after_read(&db, user.id, || {
            let attempts = attempts_ref;
            let snapshot_taken = snapshot_taken_ref;
            let resume_removal = resume_removal_ref;
            async move {
                if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    snapshot_taken.notify_one();
                    resume_removal.notified().await;
                }
                Ok(())
            }
        });
        let displacer = async {
            snapshot_taken.notified().await;
            db.execute_unprepared(&format!(
                "UPDATE users SET display_name = 'committed after the snapshot' WHERE id = {}",
                user.id
            ))
            .await
            .expect("commit the write that makes the MFA-removal snapshot stale");
            resume_removal.notify_one();
        };

        let (removed, ()) = tokio::join!(removal, displacer);
        let removed = removed
            .expect("transient contention must not prevent MFA removal")
            .expect("the open account must still exist after MFA removal");
        assert!(
            !removed.mfa_enabled,
            "the returned account must have MFA off"
        );
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            2,
            "the stale first snapshot was not discarded and rebuilt exactly once"
        );
        let stored = find_by_id(&db, user.id)
            .await
            .expect("read the account after MFA removal")
            .expect("MFA removal must not delete the account");
        assert!(!stored.mfa_enabled, "the stored account must have MFA off");
        assert!(
            crate::ops::mfa_backup_code_ops::list_codes(&db, user.id)
                .await
                .expect("list backup codes after MFA removal")
                .is_empty(),
            "unused backup codes outlived the retried MFA removal"
        );
    }

    #[tokio::test]
    async fn an_ordinary_mfa_removal_failure_is_not_retried() {
        let (db, _directory) = scratch_db("mfa-disable-error.db").await;
        let user = create_user(
            &db,
            "failed-mfa-disable",
            "failed-mfa-disable@example.invalid",
            "",
            "Failed MFA Disable",
        )
        .await
        .expect("seed the account whose removal fails");
        let codes = vec!["still-live".to_string()];
        enable_mfa_with_backup_codes(&db, user.id, &codes)
            .await
            .expect("enrol the second factor and its backup code");

        let attempts = AtomicUsize::new(0);
        let error = disable_mfa_with_after_read(&db, user.id, || {
            attempts.fetch_add(1, Ordering::SeqCst);
            std::future::ready(Err(anyhow::anyhow!("ordinary injected failure")))
        })
        .await
        .expect_err("the injected failure must reach the caller");

        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1,
            "a non-contention failure must not consume the retry budget"
        );
        assert!(format!("{error:#}").contains("ordinary injected failure"));
        assert!(
            find_by_id(&db, user.id)
                .await
                .expect("read the account after the refused removal")
                .expect("the refused removal must keep the account")
                .mfa_enabled,
            "the refused attempt must roll the MFA flag back"
        );
        assert_eq!(
            crate::ops::mfa_backup_code_ops::list_codes(&db, user.id)
                .await
                .expect("list backup codes after the refused removal")
                .len(),
            codes.len(),
            "the refused attempt must keep the live recovery credentials"
        );
    }

    #[tokio::test]
    async fn a_retirement_claim_before_totp_storage_is_a_typed_absent_outcome() {
        let (db, _directory) = scratch_db("mfa-setup-retirement.db").await;
        let user = create_user(
            &db,
            "retiring-mfa-setup",
            "retiring-mfa-setup@example.invalid",
            "",
            "Retiring MFA Setup",
        )
        .await
        .expect("seed the account whose TOTP setup loses to retirement");

        let updated = stage_pending_totp_secret_with_after_read(
            &db,
            user.id,
            "must-never-be-stored",
            || async {
                assert!(
                    begin_user_retirement(&db, user.id).await?,
                    "the injected account retirement must win"
                );
                Ok(())
            },
        )
        .await
        .expect("retirement is an outcome, not a TOTP database error");

        assert!(updated.is_none(), "setup accepted a retiring account");
        let stored = find_by_id(&db, user.id)
            .await
            .expect("read the retiring account")
            .expect("retirement keeps the row until storage is retired");
        assert!(stored.deleted_at.is_some());
        assert_eq!(
            stored.pending_totp_secret, None,
            "the losing setup staged a TOTP secret"
        );
        assert_eq!(
            stored.totp_secret, None,
            "the losing setup published a TOTP secret"
        );
    }

    #[tokio::test]
    async fn a_retirement_commit_after_the_user_read_aborts_the_whole_mfa_enrolment() {
        let (db, _directory) = scratch_db("mfa-enable-retirement.db").await;
        let user = create_user(
            &db,
            "retiring-mfa-enable",
            "retiring-mfa-enable@example.invalid",
            "",
            "Retiring MFA Enable",
        )
        .await
        .expect("seed the account whose MFA enrolment loses to retirement");
        let codes = vec!["never-live-one".to_string(), "never-live-two".to_string()];
        let attempts = AtomicUsize::new(0);
        let attempts_ref = &attempts;

        let enrolled = enable_mfa_with_backup_codes_with_after_read(&db, user.id, &codes, || {
            let attempts = attempts_ref;
            async {
                if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    assert!(
                        begin_user_retirement(&db, user.id).await?,
                        "the injected account retirement must win"
                    );
                }
                Ok(())
            }
        })
        .await
        .expect("retirement is an outcome, not an MFA enrolment database error");

        assert!(enrolled.is_none(), "enrolment accepted a retiring account");
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1,
            "the retry re-entered the mutation after observing the retirement marker"
        );
        let stored = find_by_id(&db, user.id)
            .await
            .expect("read the retiring account")
            .expect("retirement keeps the row until storage is retired");
        assert!(stored.deleted_at.is_some());
        assert!(!stored.mfa_enabled, "the losing enrolment enabled MFA");
        assert!(
            crate::ops::mfa_backup_code_ops::list_codes(&db, user.id)
                .await
                .expect("list backup codes after the losing enrolment")
                .is_empty(),
            "the losing enrolment published recovery credentials"
        );
    }

    #[tokio::test]
    async fn a_retirement_commit_after_the_user_read_aborts_the_whole_mfa_removal() {
        let (db, _directory) = scratch_db("mfa-disable-retirement.db").await;
        let user = create_user(
            &db,
            "retiring-mfa-disable",
            "retiring-mfa-disable@example.invalid",
            "",
            "Retiring MFA Disable",
        )
        .await
        .expect("seed the account whose MFA removal loses to retirement");
        let codes = vec!["still-live-one".to_string(), "still-live-two".to_string()];
        enable_mfa_with_backup_codes(&db, user.id, &codes)
            .await
            .expect("enrol the second factor")
            .expect("the account is open before retirement");
        let attempts = AtomicUsize::new(0);
        let attempts_ref = &attempts;

        let removed = disable_mfa_with_after_read(&db, user.id, || {
            let attempts = attempts_ref;
            async {
                if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    assert!(
                        begin_user_retirement(&db, user.id).await?,
                        "the injected account retirement must win"
                    );
                }
                Ok(())
            }
        })
        .await
        .expect("retirement is an outcome, not an MFA removal database error");

        assert!(removed.is_none(), "removal accepted a retiring account");
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1,
            "the retry re-entered the mutation after observing the retirement marker"
        );
        let stored = find_by_id(&db, user.id)
            .await
            .expect("read the retiring account")
            .expect("retirement keeps the row until storage is retired");
        assert!(stored.deleted_at.is_some());
        assert!(
            stored.mfa_enabled,
            "the losing removal changed the MFA flag"
        );
        assert_eq!(
            crate::ops::mfa_backup_code_ops::list_codes(&db, user.id)
                .await
                .expect("list backup codes after the losing removal")
                .len(),
            codes.len(),
            "the losing removal partially revoked the recovery set"
        );
    }

    #[tokio::test]
    async fn primary_login_finalization_reads_mfa_and_records_completion_atomically() {
        let (db, _directory) = scratch_db("primary-login-finalization.db").await;
        let plain = create_user(
            &db,
            "plain-login",
            "plain-login@example.invalid",
            "",
            "Plain Login",
        )
        .await
        .expect("seed the plain login account");
        let mfa = create_user(
            &db,
            "mfa-login",
            "mfa-login@example.invalid",
            "",
            "MFA Login",
        )
        .await
        .expect("seed the MFA login account");
        enable_mfa(&db, mfa.id)
            .await
            .expect("enable the second factor");
        record_failed_login(&db, mfa.id, 5)
            .await
            .expect("seed a failed MFA attempt");

        let plain = finalize_primary_login(&db, plain.id)
            .await
            .expect("finalize the plain login")
            .expect("the plain account remains open");
        assert!(!plain.mfa_enabled);
        assert!(
            plain.last_login_at.is_some(),
            "a primary factor completes login when MFA is off"
        );

        let mfa = finalize_primary_login(&db, mfa.id)
            .await
            .expect("finalize the MFA primary factor")
            .expect("the MFA account remains open");
        assert!(mfa.mfa_enabled);
        assert_eq!(
            mfa.login_attempts, 1,
            "a fresh primary-factor challenge erased the second-factor failure"
        );
        assert_eq!(
            mfa.last_login_at, None,
            "a primary factor must not claim a completed MFA login"
        );
        let mfa = record_successful_login_for_proved_account(&db, &mfa)
            .await
            .expect("finalize the completed MFA login")
            .expect("the MFA account remains open");
        assert!(mfa.last_login_at.is_some());
    }

    /// Every door asks here, and one that read the lock earlier may be late:
    /// the strike itself has to leave a standing lock alone.
    #[tokio::test]
    async fn a_failed_login_counts_only_outside_the_lock() {
        let (db, _directory) = scratch_db("failed-login-inside-lock.db").await;
        let user = create_user(&db, "struck", "struck@example.invalid", "", "Struck")
            .await
            .expect("seed the account");
        for strike in 1..=2 {
            assert_eq!(
                record_failed_login(&db, user.id, 2).await.unwrap(),
                strike == 2
            );
        }
        let locked = find_by_id(&db, user.id).await.unwrap().unwrap();
        assert!(record_failed_login(&db, user.id, 2).await.unwrap());
        assert_eq!(find_by_id(&db, user.id).await.unwrap().unwrap(), locked);

        let mut over = locked.into_active_model();
        over.locked_until = Set(Some(chrono::Utc::now() - chrono::Duration::seconds(1)));
        over.update(&db).await.unwrap();
        // A lock that is over starts the count anew: as many as before it.
        for strike in 1..=2 {
            assert_eq!(
                record_failed_login(&db, user.id, 2).await.unwrap(),
                strike == 2
            );
            let struck = find_by_id(&db, user.id).await.unwrap().unwrap();
            assert_eq!(struck.login_attempts, strike);
            assert_eq!(struck.locked_until.is_some(), strike == 2);
        }

        assert!(record_failed_login(&db, user.id + 1, 2).await.is_err());
    }

    #[tokio::test]
    async fn a_login_does_not_lift_a_lock_that_came_after_the_check() {
        let (db, _directory) = scratch_db("login-meets-lock.db").await;
        let user = create_user(&db, "locked", "locked@example.invalid", "", "Locked")
            .await
            .expect("seed the account");
        assert!(record_failed_login(&db, user.id, 1).await.unwrap());
        let locked = find_by_id(&db, user.id).await.unwrap().unwrap();
        let refused = async |stands: &User| {
            for login in [
                finalize_primary_login(&db, user.id).await,
                finalize_password_login(&db, &user).await,
                reset_login_failures_if_open(&db, &user).await,
            ] {
                assert!(login.unwrap().is_none());
            }
            assert_eq!(
                &find_by_id(&db, user.id).await.unwrap().unwrap(),
                stands,
                "a refused login changed the account"
            );
        };
        refused(&locked).await;

        let mut over = locked.into_active_model();
        over.locked_until = Set(Some(chrono::Utc::now() - chrono::Duration::seconds(1)));
        over.is_active = Set(false);
        over.update(&db).await.unwrap();
        let disabled = find_by_id(&db, user.id).await.unwrap().unwrap();
        refused(&disabled).await;

        let mut enabled = disabled.into_active_model();
        enabled.is_active = Set(true);
        enabled.update(&db).await.unwrap();
        let login = finalize_primary_login(&db, user.id).await.unwrap();
        let login = login.expect("the lock is over");
        assert_eq!((login.login_attempts, login.locked_until), (0, None));
    }

    #[tokio::test]
    async fn login_finalizers_treat_retirement_and_delete_as_typed_absence() {
        let (db, _directory) = scratch_db("login-finalizer-lifecycle.db").await;
        let retiring = create_user(
            &db,
            "retiring-login",
            "retiring-login@example.invalid",
            "",
            "Retiring Login",
        )
        .await
        .expect("seed the retiring login account");
        assert!(begin_user_retirement(&db, retiring.id)
            .await
            .expect("claim the account for retirement"));
        assert!(finalize_primary_login(&db, retiring.id)
            .await
            .expect("retirement is an outcome, not a database error")
            .is_none());
        assert!(record_successful_login_for_proved_account(&db, &retiring)
            .await
            .expect("retirement is an outcome, not a database error")
            .is_none());

        let deleted = create_user(
            &db,
            "deleted-login",
            "deleted-login@example.invalid",
            "",
            "Deleted Login",
        )
        .await
        .expect("seed the deleted login account");
        assert!(delete_by_id(&db, deleted.id)
            .await
            .expect("delete the login account"));
        assert!(record_successful_login_for_proved_account(&db, &deleted)
            .await
            .expect("physical deletion is an outcome, not a database error")
            .is_none());
    }
}
