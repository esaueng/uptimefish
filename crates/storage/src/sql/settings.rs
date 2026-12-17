//! Per-account settings.

use serde_json::Value;
use sqlx::types::Json;

use super::{Pool, sql_id};
use crate::error::{Result, StorageError};
use crate::id::AccountId;
use crate::setting::{MAX_VALUE_BYTES, check_key};

pub(super) async fn get(pool: &Pool, account: AccountId, key: &str) -> Result<Option<Value>> {
    check_key(key)?;
    let row: Option<(Json<Value>,)> =
        sqlx::query_as("SELECT value FROM settings WHERE account_id = $1 AND key = $2")
            .bind(sql_id(account.get()))
            .bind(key)
            .fetch_optional(pool)
            .await?;
    Ok(row.map(|(value,)| value.0))
}

/// The setting `key`, and whether a published status page of the account
/// shows the account's theme (`use_theme` on, fish look), from one
/// statement, so the two describe the same moment.
pub(super) async fn with_theme_shown(
    pool: &Pool,
    account: AccountId,
    key: &str,
) -> Result<(Option<Value>, bool)> {
    check_key(key)?;
    let (value, shown): (Option<Json<Value>>, i64) = sqlx::query_as(
        "SELECT (SELECT value FROM settings WHERE account_id = $1 AND key = $2), \
         CAST(CASE WHEN EXISTS (SELECT 1 FROM status_pages WHERE account_id = $1 \
         AND published = TRUE AND use_theme = TRUE AND look = 'fish') \
         THEN 1 ELSE 0 END AS BIGINT)",
    )
    .bind(sql_id(account.get()))
    .bind(key)
    .fetch_one(pool)
    .await?;
    Ok((value.map(|value| value.0), shown != 0))
}

pub(super) async fn list(pool: &Pool, account: AccountId) -> Result<Vec<(String, Value)>> {
    let rows: Vec<(String, Json<Value>)> =
        sqlx::query_as("SELECT key, value FROM settings WHERE account_id = $1 ORDER BY key")
            .bind(sql_id(account.get()))
            .fetch_all(pool)
            .await?;
    Ok(rows
        .into_iter()
        .map(|(key, value)| (key, value.0))
        .collect())
}

pub(super) async fn set(pool: &Pool, account: AccountId, key: &str, value: &Value) -> Result<()> {
    check_key(key)?;
    let size = serde_json::to_vec(value)
        .map_err(StorageError::corrupt)?
        .len();
    if size > MAX_VALUE_BYTES {
        return Err(StorageError::Invalid("the setting value is too large"));
    }
    sqlx::query(
        "INSERT INTO settings (account_id, key, value) VALUES ($1, $2, $3) \
         ON CONFLICT (account_id, key) DO UPDATE SET value = excluded.value",
    )
    .bind(sql_id(account.get()))
    .bind(key)
    .bind(Json(value))
    .execute(pool)
    .await?;
    Ok(())
}

pub(super) async fn delete(pool: &Pool, account: AccountId, key: &str) -> Result<bool> {
    check_key(key)?;
    let done = sqlx::query("DELETE FROM settings WHERE account_id = $1 AND key = $2")
        .bind(sql_id(account.get()))
        .bind(key)
        .execute(pool)
        .await?;
    Ok(done.rows_affected() > 0)
}
