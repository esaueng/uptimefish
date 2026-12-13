//! Accounts, users, sessions and API tokens.

use sqlx::{Executor, FromRow, Row};
use uptimefish_core::Timestamp;

use super::{Conn, Db, DbRow, Pool, count, id_from, ms, one, sql_id, time};
use crate::account::{check_name, email_key};
use crate::error::{Result, StorageError};
use crate::id::{AccountId, ApiTokenId, SessionId, UserId};
use crate::secret::PasswordHash;
use crate::{
    Account, ApiToken, DEFAULT_ACCOUNT_NAME, NewApiToken, NewUser, Role, Session, TokenHash, User,
    UserUpdate,
};

#[derive(FromRow)]
struct AccountRow {
    id: i64,
    name: String,
    created_at: i64,
}

impl From<AccountRow> for Account {
    fn from(row: AccountRow) -> Self {
        Account {
            id: AccountId(id_from(row.id)),
            name: row.name,
            created_at: time(row.created_at),
        }
    }
}

pub(super) async fn create_account(pool: &Pool, name: &str, now: Timestamp) -> Result<Account> {
    check_name(name)?;
    let row: AccountRow = sqlx::query_as(
        "INSERT INTO accounts (name, created_at) VALUES ($1, $2) RETURNING id, name, created_at",
    )
    .bind(name)
    .bind(ms(now))
    .fetch_one(pool)
    .await?;
    Ok(row.into())
}

pub(super) async fn account(pool: &Pool, id: AccountId) -> Result<Account> {
    let row: AccountRow = sqlx::query_as("SELECT id, name, created_at FROM accounts WHERE id = $1")
        .bind(sql_id(id.get()))
        .fetch_one(pool)
        .await?;
    Ok(row.into())
}

/// Every row the account owns goes with it, through the schema's
/// `ON DELETE CASCADE` references.
pub(super) async fn delete_account(conn: &mut Conn, id: AccountId) -> Result<()> {
    let deleted = sqlx::query("DELETE FROM accounts WHERE id = $1")
        .bind(sql_id(id.get()))
        .execute(conn)
        .await?
        .rows_affected();
    if deleted == 0 {
        return Err(StorageError::NotFound);
    }
    Ok(())
}

pub(super) async fn oldest_account(conn: &mut Conn) -> Result<Option<Account>> {
    let row: Option<AccountRow> =
        sqlx::query_as("SELECT id, name, created_at FROM accounts ORDER BY id LIMIT 1")
            .fetch_optional(conn)
            .await?;
    Ok(row.map(Into::into))
}

pub(super) async fn ensure_default_account(conn: &mut Conn, now: Timestamp) -> Result<Account> {
    if let Some(account) = oldest_account(&mut *conn).await? {
        return Ok(account);
    }
    let row: AccountRow = sqlx::query_as(
        "INSERT INTO accounts (name, created_at) VALUES ($1, $2) RETURNING id, name, created_at",
    )
    .bind(DEFAULT_ACCOUNT_NAME)
    .bind(ms(now))
    .fetch_one(conn)
    .await?;
    Ok(row.into())
}

macro_rules! user_columns {
    () => {
        "id, account_id, email, password_hash, role, created_at, updated_at"
    };
}

#[derive(FromRow)]
struct UserRow {
    id: i64,
    account_id: i64,
    email: String,
    password_hash: String,
    role: String,
    created_at: i64,
    updated_at: i64,
}

impl UserRow {
    fn into_user(self) -> Result<User> {
        Ok(User {
            id: UserId(id_from(self.id)),
            account: AccountId(id_from(self.account_id)),
            email: self.email,
            password_hash: PasswordHash::stored(self.password_hash),
            role: self
                .role
                .parse()
                .map_err(|_| StorageError::bad_value("role"))?,
            created_at: time(self.created_at),
            updated_at: time(self.updated_at),
        })
    }
}

pub(super) async fn count_users<'e>(executor: impl Executor<'e, Database = Db>) -> Result<u64> {
    let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM users")
        .fetch_one(executor)
        .await?;
    Ok(count(n))
}

pub(super) async fn create_user<'e>(
    executor: impl Executor<'e, Database = Db>,
    account: AccountId,
    user: &NewUser,
    now: Timestamp,
) -> Result<User> {
    let key = email_key(&user.email)?;
    let row: UserRow = sqlx::query_as(concat!(
        "INSERT INTO users (account_id, email, email_key, password_hash, role, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $6) RETURNING ",
        user_columns!()
    ))
    .bind(sql_id(account.get()))
    .bind(&user.email)
    .bind(key)
    .bind(user.password_hash.as_str())
    .bind(user.role.as_str())
    .bind(ms(now))
    .fetch_one(executor)
    .await?;
    row.into_user()
}

pub(super) async fn user(pool: &Pool, account: AccountId, id: UserId) -> Result<User> {
    let row: UserRow = sqlx::query_as(concat!(
        "SELECT ",
        user_columns!(),
        " FROM users WHERE id = $1 AND account_id = $2"
    ))
    .bind(sql_id(id.get()))
    .bind(sql_id(account.get()))
    .fetch_one(pool)
    .await?;
    row.into_user()
}

pub(super) async fn user_by_email(pool: &Pool, email: &str) -> Result<Option<User>> {
    let Ok(key) = email_key(email) else {
        return Ok(None);
    };
    let row: Option<UserRow> = sqlx::query_as(concat!(
        "SELECT ",
        user_columns!(),
        " FROM users WHERE email_key = $1"
    ))
    .bind(key)
    .fetch_optional(pool)
    .await?;
    row.map(UserRow::into_user).transpose()
}

pub(super) async fn users(pool: &Pool, account: AccountId) -> Result<Vec<User>> {
    let rows: Vec<UserRow> = sqlx::query_as(concat!(
        "SELECT ",
        user_columns!(),
        " FROM users WHERE account_id = $1 ORDER BY id"
    ))
    .bind(sql_id(account.get()))
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(UserRow::into_user).collect()
}

pub(super) async fn count_owners<'e>(
    executor: impl Executor<'e, Database = Db>,
    account: AccountId,
) -> Result<u64> {
    let (n,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM users WHERE account_id = $1 AND role = $2")
            .bind(sql_id(account.get()))
            .bind(Role::Owner.as_str())
            .fetch_one(executor)
            .await?;
    Ok(count(n))
}

pub(super) async fn update_user<'e>(
    executor: impl Executor<'e, Database = Db>,
    account: AccountId,
    id: UserId,
    update: &UserUpdate,
    now: Timestamp,
) -> Result<User> {
    let key = update.email.as_deref().map(email_key).transpose()?;
    let row: UserRow = sqlx::query_as(concat!(
        "UPDATE users SET email = COALESCE($1, email), email_key = COALESCE($2, email_key), \
         password_hash = COALESCE($3, password_hash), role = COALESCE($4, role), updated_at = $5 \
         WHERE id = $6 AND account_id = $7 RETURNING ",
        user_columns!()
    ))
    .bind(update.email.as_deref())
    .bind(key)
    .bind(update.password_hash.as_ref().map(PasswordHash::as_str))
    .bind(update.role.map(|role| role.as_str()))
    .bind(ms(now))
    .bind(sql_id(id.get()))
    .bind(sql_id(account.get()))
    .fetch_one(executor)
    .await?;
    row.into_user()
}

pub(super) async fn delete_user<'e>(
    executor: impl Executor<'e, Database = Db>,
    account: AccountId,
    id: UserId,
) -> Result<()> {
    let done = sqlx::query("DELETE FROM users WHERE id = $1 AND account_id = $2")
        .bind(sql_id(id.get()))
        .bind(sql_id(account.get()))
        .execute(executor)
        .await?;
    one(done.rows_affected())
}

#[derive(FromRow)]
struct SessionRow {
    id: i64,
    user_id: i64,
    account_id: i64,
    created_at: i64,
    last_seen_at: i64,
    expires_at: i64,
}

impl From<SessionRow> for Session {
    fn from(row: SessionRow) -> Self {
        Session {
            id: SessionId(id_from(row.id)),
            user: UserId(id_from(row.user_id)),
            account: AccountId(id_from(row.account_id)),
            created_at: time(row.created_at),
            last_seen_at: time(row.last_seen_at),
            expires_at: time(row.expires_at),
        }
    }
}

pub(super) async fn create_session(
    pool: &Pool,
    user: UserId,
    token: &TokenHash,
    now: Timestamp,
    expires_at: Timestamp,
) -> Result<Session> {
    let (account_id,): (i64,) = sqlx::query_as("SELECT account_id FROM users WHERE id = $1")
        .bind(sql_id(user.get()))
        .fetch_one(pool)
        .await?;
    let row: SessionRow = sqlx::query_as(
        "INSERT INTO sessions (user_id, token_hash, created_at, last_seen_at, expires_at) \
         VALUES ($1, $2, $3, $3, $4) \
         RETURNING id, user_id, $5 AS account_id, created_at, last_seen_at, expires_at",
    )
    .bind(sql_id(user.get()))
    .bind(token.as_bytes().as_slice())
    .bind(ms(now))
    .bind(ms(expires_at))
    .bind(account_id)
    .fetch_one(pool)
    .await?;
    Ok(row.into())
}

/// A session or API token joined with its user, whose columns are prefixed
/// `u_`.
struct WithUser<T> {
    item: T,
    user: UserRow,
}

impl<'r, T: FromRow<'r, DbRow>> FromRow<'r, DbRow> for WithUser<T> {
    fn from_row(row: &'r DbRow) -> sqlx::Result<Self> {
        Ok(Self {
            item: T::from_row(row)?,
            user: UserRow {
                id: row.try_get("u_id")?,
                account_id: row.try_get("u_account_id")?,
                email: row.try_get("u_email")?,
                password_hash: row.try_get("u_password_hash")?,
                role: row.try_get("u_role")?,
                created_at: row.try_get("u_created_at")?,
                updated_at: row.try_get("u_updated_at")?,
            },
        })
    }
}

impl<T> WithUser<T> {
    fn split(self) -> Result<(T, User)> {
        Ok((self.item, self.user.into_user()?))
    }
}

macro_rules! prefixed_user_columns {
    () => {
        "u.id AS u_id, u.account_id AS u_account_id, u.email AS u_email, \
         u.password_hash AS u_password_hash, u.role AS u_role, u.created_at AS u_created_at, \
         u.updated_at AS u_updated_at"
    };
}

pub(super) async fn session(
    pool: &Pool,
    token: &TokenHash,
    now: Timestamp,
) -> Result<Option<(Session, User)>> {
    let row: Option<WithUser<SessionRow>> = sqlx::query_as(concat!(
        "SELECT s.id, s.user_id, u.account_id, s.created_at, s.last_seen_at, s.expires_at, ",
        prefixed_user_columns!(),
        " FROM sessions s JOIN users u ON u.id = s.user_id \
         WHERE s.token_hash = $1 AND s.expires_at > $2"
    ))
    .bind(token.as_bytes().as_slice())
    .bind(ms(now))
    .fetch_optional(pool)
    .await?;
    row.map(|row| {
        let (session, user) = row.split()?;
        Ok((session.into(), user))
    })
    .transpose()
}

pub(super) async fn touch_session(
    pool: &Pool,
    id: SessionId,
    now: Timestamp,
    expires_at: Timestamp,
) -> Result<()> {
    let done = sqlx::query("UPDATE sessions SET last_seen_at = $1, expires_at = $2 WHERE id = $3")
        .bind(ms(now))
        .bind(ms(expires_at))
        .bind(sql_id(id.get()))
        .execute(pool)
        .await?;
    one(done.rows_affected())
}

pub(super) async fn delete_session(pool: &Pool, token: &TokenHash) -> Result<bool> {
    let done = sqlx::query("DELETE FROM sessions WHERE token_hash = $1")
        .bind(token.as_bytes().as_slice())
        .execute(pool)
        .await?;
    Ok(done.rows_affected() > 0)
}

pub(super) async fn delete_user_sessions(
    pool: &Pool,
    account: AccountId,
    user: UserId,
) -> Result<u64> {
    let done = sqlx::query(
        "DELETE FROM sessions WHERE user_id = $1 \
         AND user_id IN (SELECT id FROM users WHERE account_id = $2)",
    )
    .bind(sql_id(user.get()))
    .bind(sql_id(account.get()))
    .execute(pool)
    .await?;
    Ok(done.rows_affected())
}

pub(super) async fn prune_sessions(pool: &Pool, now: Timestamp) -> Result<u64> {
    let done = sqlx::query("DELETE FROM sessions WHERE expires_at <= $1")
        .bind(ms(now))
        .execute(pool)
        .await?;
    Ok(done.rows_affected())
}

macro_rules! token_columns {
    () => {
        "id, account_id, user_id, name, read_only, created_at, last_used_at, expires_at"
    };
}

#[derive(FromRow)]
struct TokenRow {
    id: i64,
    account_id: i64,
    user_id: i64,
    name: String,
    read_only: bool,
    created_at: i64,
    last_used_at: Option<i64>,
    expires_at: Option<i64>,
}

impl From<TokenRow> for ApiToken {
    fn from(row: TokenRow) -> Self {
        ApiToken {
            id: ApiTokenId(id_from(row.id)),
            account: AccountId(id_from(row.account_id)),
            user: UserId(id_from(row.user_id)),
            name: row.name,
            read_only: row.read_only,
            created_at: time(row.created_at),
            last_used_at: row.last_used_at.map(time),
            expires_at: row.expires_at.map(time),
        }
    }
}

pub(super) async fn create_api_token(
    pool: &Pool,
    account: AccountId,
    token: &NewApiToken,
    now: Timestamp,
) -> Result<ApiToken> {
    check_name(&token.name)?;
    let row: TokenRow = sqlx::query_as(concat!(
        "INSERT INTO api_tokens (account_id, user_id, name, token_hash, read_only, created_at, expires_at) \
         SELECT account_id, id, $3, $4, $5, $6, $7 FROM users WHERE id = $2 AND account_id = $1 \
         RETURNING ",
        token_columns!()
    ))
    .bind(sql_id(account.get()))
    .bind(sql_id(token.user.get()))
    .bind(&token.name)
    .bind(token.token_hash.as_bytes().as_slice())
    .bind(token.read_only)
    .bind(ms(now))
    .bind(token.expires_at.map(ms))
    .fetch_one(pool)
    .await?;
    Ok(row.into())
}

pub(super) async fn api_tokens(pool: &Pool, account: AccountId) -> Result<Vec<ApiToken>> {
    let rows: Vec<TokenRow> = sqlx::query_as(concat!(
        "SELECT ",
        token_columns!(),
        " FROM api_tokens WHERE account_id = $1 ORDER BY id"
    ))
    .bind(sql_id(account.get()))
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(ApiToken::from).collect())
}

pub(super) async fn api_token_by_hash(
    pool: &Pool,
    token: &TokenHash,
    now: Timestamp,
) -> Result<Option<(ApiToken, User)>> {
    let row: Option<WithUser<TokenRow>> = sqlx::query_as(concat!(
        "SELECT t.id, t.account_id, t.user_id, t.name, t.read_only, t.created_at, \
         t.last_used_at, t.expires_at, ",
        prefixed_user_columns!(),
        " FROM api_tokens t JOIN users u ON u.id = t.user_id AND u.account_id = t.account_id \
         WHERE t.token_hash = $1 AND (t.expires_at IS NULL OR t.expires_at > $2)"
    ))
    .bind(token.as_bytes().as_slice())
    .bind(ms(now))
    .fetch_optional(pool)
    .await?;
    row.map(|row| {
        let (token, user) = row.split()?;
        Ok((token.into(), user))
    })
    .transpose()
}

pub(super) async fn touch_api_token(pool: &Pool, id: ApiTokenId, now: Timestamp) -> Result<()> {
    let done = sqlx::query("UPDATE api_tokens SET last_used_at = $1 WHERE id = $2")
        .bind(ms(now))
        .bind(sql_id(id.get()))
        .execute(pool)
        .await?;
    one(done.rows_affected())
}

pub(super) async fn delete_api_token(
    pool: &Pool,
    account: AccountId,
    id: ApiTokenId,
) -> Result<()> {
    let done = sqlx::query("DELETE FROM api_tokens WHERE id = $1 AND account_id = $2")
        .bind(sql_id(id.get()))
        .bind(sql_id(account.get()))
        .execute(pool)
        .await?;
    one(done.rows_affected())
}
