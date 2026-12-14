//! The config file's shape, before validation.
//!
//! Every field is optional, so a missing file and an empty file give the
//! defaults, and unknown keys are rejected. Numbers, booleans and lists also
//! accept strings, because environment variables are strings.

use std::fmt;
use std::str::FromStr;

use serde::Deserialize;
use serde::de::{self, Deserializer};

use crate::secret::Secret;

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Raw {
    pub server: RawServer,
    pub database: RawDatabase,
    pub checks: RawChecks,
    pub spool: RawSpool,
    pub retention: RawRetention,
    pub smtp: Option<RawSmtp>,
    pub auth: RawAuth,
    pub log: RawLog,
    pub witness: Option<RawWitness>,
    pub agents: RawAgents,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct RawServer {
    pub listen: Option<String>,
    pub base_url: Option<String>,
    pub trusted_proxy_header: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct RawDatabase {
    pub url: Option<Secret>,
    pub migrate: Option<Flag>,
    pub standby_url: Option<Secret>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct RawSpool {
    pub max_result_bytes: Option<Num<u64>>,
    pub min_free_bytes: Option<Num<u64>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct RawChecks {
    pub network: Option<String>,
    pub allow_cidrs: Option<List>,
    pub tailscale_socket: Option<String>,
    pub twingate_interface: Option<String>,
    pub twingate_key_path: Option<String>,
    pub max_concurrent: Option<Num<usize>>,
    pub dns_upstream: Option<String>,
    pub location_name: Option<String>,
    pub location_id: Option<Num<u64>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct RawRetention {
    pub results_days: Option<Num<u32>>,
    pub rollups_days: Option<Num<u32>>,
    pub deliveries_days: Option<Num<u32>>,
    pub unconfirmed_subscribers_days: Option<Num<u32>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct RawSmtp {
    pub host: Option<String>,
    pub port: Option<Num<u16>>,
    pub security: Option<String>,
    pub username: Option<String>,
    pub password: Option<Secret>,
    pub from: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct RawAuth {
    pub allow_signup: Option<Flag>,
    pub session_idle_hours: Option<Num<u32>>,
    pub session_absolute_days: Option<Num<u32>>,
    pub subscription_link_hours: Option<Num<u32>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct RawAgents {
    pub enabled: Option<Flag>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct RawWitness {
    pub url: Option<String>,
    pub token: Option<Secret>,
    pub node: Option<String>,
    pub peer_listen: Option<String>,
    pub peer_url: Option<String>,
    pub peer_token: Option<Secret>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct RawLog {
    pub level: Option<String>,
    pub format: Option<String>,
}

/// A whole number, written as a number or a string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Num<T>(pub T);

impl<'de, T> Deserialize<'de> for Num<T>
where
    T: TryFrom<i64> + FromStr,
{
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let out_of_range = |shown: &dyn fmt::Display| {
            de::Error::custom(format_args!("{shown} is not a valid whole number here"))
        };
        match toml::Value::deserialize(deserializer)? {
            toml::Value::Integer(n) => T::try_from(n).map(Num).map_err(|_| out_of_range(&n)),
            toml::Value::String(s) => s
                .trim()
                .parse()
                .map(Num)
                .map_err(|_| out_of_range(&format_args!("{s:?}"))),
            _ => Err(de::Error::custom("expected a whole number")),
        }
    }
}

/// Strings, written as an array or as one comma-separated string. Blank
/// items in a string are skipped, so a trailing comma does no harm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct List(pub Vec<String>);

impl<'de> Deserialize<'de> for List {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match toml::Value::deserialize(deserializer)? {
            toml::Value::String(s) => Ok(List(
                s.split(',')
                    .map(str::trim)
                    .filter(|item| !item.is_empty())
                    .map(str::to_owned)
                    .collect(),
            )),
            toml::Value::Array(items) => items
                .into_iter()
                .map(|item| match item {
                    toml::Value::String(s) => Ok(s),
                    _ => Err(de::Error::custom("expected a list of strings")),
                })
                .collect::<Result<_, _>>()
                .map(List),
            _ => Err(de::Error::custom("expected a list of strings")),
        }
    }
}

/// `true` or `false`, written as a boolean or a string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Flag(pub bool);

impl<'de> Deserialize<'de> for Flag {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match toml::Value::deserialize(deserializer)? {
            toml::Value::Boolean(b) => Ok(Flag(b)),
            toml::Value::String(s) if s.trim().eq_ignore_ascii_case("true") => Ok(Flag(true)),
            toml::Value::String(s) if s.trim().eq_ignore_ascii_case("false") => Ok(Flag(false)),
            _ => Err(de::Error::custom("expected true or false")),
        }
    }
}
