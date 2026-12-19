//! SQL: reads, writes, bound parameters and transactions.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::client::Client;
use crate::error::{Error, Result};
use crate::params::Param;
use crate::response::Response;

/// The refusal when the server did not grant server-side binding. One wording,
/// so it is searchable.
const NO_SERVER_PARAMS: &str = "this server did not grant server-side parameters (SERVER_PARAMS \
was not in the granted feature set), so this client will not bind `?` placeholders on this \
connection. It will not render the values into the statement text instead: escaping and binding \
are not the same guarantee. Upgrade the server, or build the statement yourself";

/// A SQL result set: the column names, and each row's values as the server
/// rendered them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Rows {
    /// Column names, in the order the values come in.
    #[serde(default, deserialize_with = "crate::serde_null::or_default")]
    pub columns: Vec<String>,
    /// One entry per row.
    #[serde(default, deserialize_with = "crate::serde_null::or_default")]
    pub rows: Vec<Vec<String>>,
}

impl Rows {
    /// How many rows came back.
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// Whether the result set is empty.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// One row's value for a column, by name.
    pub fn get(&self, row: usize, column: &str) -> Option<&str> {
        let index = self.columns.iter().position(|c| c == column)?;
        self.rows.get(row)?.get(index).map(String::as_str)
    }

    /// Every row as a map keyed by column name, for name-based access.
    pub fn maps(&self) -> Vec<HashMap<&str, &str>> {
        self.rows
            .iter()
            .map(|row| {
                self.columns
                    .iter()
                    .zip(row.iter())
                    .map(|(c, v)| (c.as_str(), v.as_str()))
                    .collect()
            })
            .collect()
    }
}

/// One statement of a transaction script, with the values bound to its
/// placeholders.
#[derive(Debug, Clone, PartialEq)]
pub struct Statement {
    /// The statement text, with `?` placeholders.
    pub sql: String,
    /// The values for those placeholders, in order.
    pub params: Vec<Param>,
}

impl Statement {
    /// A statement with no parameters.
    pub fn new(sql: impl Into<String>) -> Self {
        Self {
            sql: sql.into(),
            params: Vec::new(),
        }
    }

    /// A statement and the values bound to it.
    ///
    /// ```
    /// use tricoredb::{params, Statement};
    /// let s = Statement::with_params("INSERT INTO t VALUES (?, ?)", params![1, "ada"]);
    /// assert_eq!(s.params.len(), 2);
    /// ```
    pub fn with_params(sql: impl Into<String>, params: impl Into<Vec<Param>>) -> Self {
        Self {
            sql: sql.into(),
            params: params.into(),
        }
    }
}

impl From<&str> for Statement {
    fn from(sql: &str) -> Self {
        Statement::new(sql)
    }
}

/// What the server did with a transaction.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct TransactionResult {
    /// How many statements ran.
    #[serde(default)]
    pub statements: i64,
    /// How many writes were made durable.
    #[serde(default)]
    pub committed_writes: i64,
    /// How many buffered writes were thrown away.
    #[serde(default)]
    pub discarded_writes: i64,
    /// `"began"`, `"committed"` or `"rolled_back"`. Empty for a nested block,
    /// which reports [`TransactionResult::nested_depth`] instead.
    #[serde(default, rename = "transaction")]
    pub outcome: String,
    /// Set when the keyword opened or closed a nested block rather than the
    /// transaction itself: how many nested blocks are still open. The outer
    /// transaction is open whenever this is set, zero included.
    #[serde(default)]
    pub nested_depth: Option<i64>,
}

/// How [`Client::query_cached`] caches a result set.
///
/// A TTL is always required: the cache is durable and has no memory ceiling by
/// default, so an entry with no expiry would live forever. Build one with
/// [`QueryCacheOptions::new`] and adjust it with the chaining setters.
///
/// `scope` is the one setting that is about correctness rather than tuning:
/// two callers that must not share a cached answer — a per-tenant or per-user
/// query — must pass different scopes, or one will read the other's rows. The
/// scope is mixed into the key, never sent as data.
#[derive(Debug, Clone, PartialEq)]
pub struct QueryCacheOptions {
    /// How long a freshly computed entry lives.
    pub ttl: Duration,
    /// The cache namespace. Keep query-cache entries in their own namespace so
    /// a limit or a purge can target them.
    pub namespace: String,
    /// Override the derived key. Leave `None` to key on the statement, its
    /// values, the database and the scope.
    pub key: Option<String>,
    /// An identity the cached rows belong to, mixed into the key so callers in
    /// different scopes never share an entry.
    pub scope: Option<String>,
    /// Recompute and overwrite even on a hit.
    pub force: bool,
    /// Use stale-while-revalidate with stampede protection
    /// ([`Client::cache_get_fresh`]) instead of a plain get/set.
    pub stampede: bool,
    /// In stampede mode, how long an entry stays fresh before one caller is
    /// asked to recompute it. Defaults to the TTL.
    pub fresh: Option<Duration>,
    /// In stampede mode, the name this caller holds a refresh lease under.
    /// Defaults to a per-call unique id.
    pub owner: Option<String>,
    /// In stampede mode, how long the refresh lease lasts.
    pub lease: Duration,
}

impl QueryCacheOptions {
    /// Options that cache for `ttl` in the `query_cache` namespace.
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            namespace: "query_cache".to_string(),
            key: None,
            scope: None,
            force: false,
            stampede: false,
            fresh: None,
            owner: None,
            lease: Duration::from_secs(5),
        }
    }

    /// Set the cache namespace.
    pub fn namespace(mut self, namespace: impl Into<String>) -> Self {
        self.namespace = namespace.into();
        self
    }

    /// Set an explicit key, overriding the derived one.
    pub fn key(mut self, key: impl Into<String>) -> Self {
        self.key = Some(key.into());
        self
    }

    /// Scope the entry to an identity, so callers in other scopes do not read
    /// it.
    pub fn scope(mut self, scope: impl Into<String>) -> Self {
        self.scope = Some(scope.into());
        self
    }

    /// Recompute and overwrite even on a hit.
    pub fn force(mut self, force: bool) -> Self {
        self.force = force;
        self
    }

    /// Turn on stale-while-revalidate with stampede protection.
    pub fn stampede(mut self, stampede: bool) -> Self {
        self.stampede = stampede;
        self
    }

    /// Set the fresh window (stampede mode).
    pub fn fresh(mut self, fresh: Duration) -> Self {
        self.fresh = Some(fresh);
        self
    }

    /// Name this caller for the refresh lease (stampede mode).
    pub fn owner(mut self, owner: impl Into<String>) -> Self {
        self.owner = Some(owner.into());
        self
    }

    /// Set how long the refresh lease lasts (stampede mode).
    pub fn lease(mut self, lease: Duration) -> Self {
        self.lease = lease;
        self
    }
}

impl Client {
    /// Run a statement that is not a `SELECT`: DDL, `INSERT`, `UPDATE`,
    /// `DELETE`, or a transaction script.
    pub fn execute(&mut self, sql: &str) -> Result<Response> {
        let body = self.sql_body(sql, &[])?;
        self.send(json!({"Sql": {"Exec": body}}))
    }

    /// Run a statement with its values bound **by the server**.
    ///
    /// The values travel beside the statement and are substituted at value
    /// positions the grammar has already fixed, so a value cannot become syntax
    /// however it is spelled — a quote, a backslash, or an argument that is
    /// itself a complete SQL statement is stored as the text it is.
    ///
    /// ```no_run
    /// # fn main() -> tricoredb::Result<()> {
    /// # let mut db = tricoredb::Client::connect(&tricoredb::Options::default())?;
    /// use tricoredb::params;
    /// db.execute_params("INSERT INTO users VALUES (?, ?)", &params![1, "O'Hara"])?;
    /// # Ok(()) }
    /// ```
    ///
    /// This needs the `SERVER_PARAMS` capability
    /// ([`Client::server_params_granted`]). Against a server that did not grant
    /// it, the call fails before anything is sent rather than falling back to
    /// building the statement text here.
    pub fn execute_params(&mut self, sql: &str, params: &[Param]) -> Result<Response> {
        let body = self.sql_body(sql, params)?;
        self.send(json!({"Sql": {"Exec": body}}))
    }

    /// Run a `SELECT`. The server refuses a write sent this way.
    pub fn query(&mut self, sql: &str) -> Result<Rows> {
        let body = self.sql_body(sql, &[])?;
        let response = self.send(json!({"Sql": {"Query": body}}))?;
        rows_of(&response, "query")
    }

    /// Run a `SELECT` with its values bound by the server. See
    /// [`Client::execute_params`].
    pub fn query_params(&mut self, sql: &str, params: &[Param]) -> Result<Rows> {
        let body = self.sql_body(sql, params)?;
        let response = self.send(json!({"Sql": {"Query": body}}))?;
        rows_of(&response, "query")
    }

    /// Run a `SELECT` through a cache-aside layer: on a hit return the cached
    /// rows, on a miss run the query, cache the rows for the TTL, and return
    /// them.
    ///
    /// The cache is the server's own durable cache, so this spreads the result
    /// of an expensive read across callers and processes without a second
    /// store. Two things make it safe to rely on:
    ///
    /// - A **TTL is mandatory** ([`QueryCacheOptions::new`] takes it). The
    ///   cache has no eviction or memory ceiling by default, so an entry with
    ///   no expiry would accumulate without bound.
    /// - **Scope** ([`QueryCacheOptions::scope`]) is mixed into the key. A
    ///   query whose rows depend on who is asking — a tenant id, a user id —
    ///   must set a scope, or two callers will share one entry and one will
    ///   read the other's data. The key already includes the database and the
    ///   bound values; scope covers identity the statement text does not carry.
    ///
    /// A cached entry that does not decode as a result set is **rejected**, not
    /// served as empty rows: a forged or corrupt value cannot make a hit look
    /// like a legitimate empty answer. Restrict who may write the cache
    /// namespace (cache writes are a distinct RBAC privilege) so the entries
    /// this trusts can only come from this path.
    ///
    /// ```no_run
    /// # fn main() -> tricoredb::Result<()> {
    /// # let mut db = tricoredb::Client::connect(&tricoredb::Options::default())?;
    /// use std::time::Duration;
    /// use tricoredb::{params, QueryCacheOptions};
    /// let opts = QueryCacheOptions::new(Duration::from_secs(30)).scope("tenant-42");
    /// let rows = db.query_cached(
    ///     "SELECT id, name FROM orders WHERE tenant = ?",
    ///     &params!["tenant-42"],
    ///     &opts,
    /// )?;
    /// # let _ = rows;
    /// # Ok(()) }
    /// ```
    pub fn query_cached(
        &mut self,
        sql: &str,
        params: &[Param],
        options: &QueryCacheOptions,
    ) -> Result<Rows> {
        let key = self.query_cache_key(sql, params, options);
        let namespace = options.namespace.clone();

        if options.stampede {
            return self.query_cached_stampede(sql, params, options, &namespace, &key);
        }

        if !options.force {
            if let Some(bytes) = self.cache_get(&namespace, &key)? {
                return rows_from_cache(&bytes);
            }
        }
        let rows = self.query_params(sql, params)?;
        let payload = serialize_rows(&rows)?;
        self.cache_set_ttl(&namespace, &key, &payload, Some(options.ttl))?;
        Ok(rows)
    }

    fn query_cached_stampede(
        &mut self,
        sql: &str,
        params: &[Param],
        options: &QueryCacheOptions,
        namespace: &str,
        key: &str,
    ) -> Result<Rows> {
        let owner = options.owner.clone().unwrap_or_else(unique_owner);
        let fresh = options.fresh.unwrap_or(options.ttl);
        // Bounded so a stuck lease-holder cannot pin a caller here forever.
        for _ in 0..50 {
            if options.force {
                return self.recompute_fresh(sql, params, options, namespace, key, fresh);
            }
            let read = self.cache_get_fresh(namespace, key, &owner, options.lease)?;
            match read.state {
                crate::FreshState::Fresh => {
                    if let Some(bytes) = read.value {
                        return rows_from_cache(&bytes);
                    }
                }
                crate::FreshState::Stale => {
                    if read.refresh {
                        return self.recompute_fresh(sql, params, options, namespace, key, fresh);
                    }
                    if let Some(bytes) = read.value {
                        return rows_from_cache(&bytes);
                    }
                }
                crate::FreshState::Missing | crate::FreshState::Miss => {
                    if read.lease {
                        return self.recompute_fresh(sql, params, options, namespace, key, fresh);
                    }
                    let wait = read.retry_after_ms.unwrap_or(50).min(100);
                    std::thread::sleep(Duration::from_millis(wait));
                    continue;
                }
            }
            // Fresh/Stale state with no value is a malformed answer: fall back
            // to recomputing rather than looping.
            return self.recompute_fresh(sql, params, options, namespace, key, fresh);
        }
        // The lease never came our way in time: compute without caching rather
        // than block forever.
        self.query_params(sql, params)
    }

    fn recompute_fresh(
        &mut self,
        sql: &str,
        params: &[Param],
        options: &QueryCacheOptions,
        namespace: &str,
        key: &str,
        fresh: Duration,
    ) -> Result<Rows> {
        let rows = self.query_params(sql, params)?;
        let payload = serialize_rows(&rows)?;
        self.cache_set_fresh(namespace, key, &payload, fresh, Some(options.ttl))?;
        Ok(rows)
    }

    /// Drop the cached entry for a query, so the next [`Client::query_cached`]
    /// recomputes it. Returns whether an entry was there. Pass the same `sql`,
    /// `params` and options (namespace, key, scope) the cached call used.
    pub fn query_cache_invalidate(
        &mut self,
        sql: &str,
        params: &[Param],
        options: &QueryCacheOptions,
    ) -> Result<bool> {
        let key = self.query_cache_key(sql, params, options);
        self.cache_delete(&options.namespace, &key)
    }

    /// The cache key for a query: a hash of the database, the statement, its
    /// bound values and the scope, length-framed so no field can bleed into
    /// the next.
    fn query_cache_key(&self, sql: &str, params: &[Param], options: &QueryCacheOptions) -> String {
        if let Some(key) = &options.key {
            return key.clone();
        }
        let params_json = serde_json::to_vec(params).unwrap_or_default();
        let scope = options.scope.as_deref().unwrap_or("");
        crate::digest::framed_hex(&[
            self.database().as_bytes(),
            sql.as_bytes(),
            &params_json,
            scope.as_bytes(),
        ])
    }

    /// Build the `{sql, params}` body.
    ///
    /// How many placeholders a statement has is left to the server: it counts
    /// them against the parameters it was given and refuses a mismatch by name,
    /// and it also understands `$n`, which a client-side scan for `?` would
    /// miscount. One authority on that question is the point.
    fn sql_body(&self, sql: &str, params: &[Param]) -> Result<Value> {
        if params.is_empty() {
            return Ok(json!({"sql": sql}));
        }
        if !self.server_params_granted() {
            return Err(Error::feature_refusal(NO_SERVER_PARAMS));
        }
        for (index, param) in params.iter().enumerate() {
            param.validate(index)?;
        }
        Ok(json!({"sql": sql, "params": params}))
    }

    /// Run a whole `BEGIN … COMMIT` script in **one request**.
    ///
    /// One round trip, one replication event, and it works on every node,
    /// including those that withhold session transactions. Use it when every
    /// statement is known up front; use [`Client::begin`] when a later statement
    /// depends on what an earlier one read.
    ///
    /// ```no_run
    /// # fn main() -> tricoredb::Result<()> {
    /// # let mut db = tricoredb::Client::connect(&tricoredb::Options::default())?;
    /// use tricoredb::{params, Statement};
    /// let result = db.transaction(&[
    ///     Statement::with_params("UPDATE accounts SET balance = balance - ? WHERE id = ?", params![10, 1]),
    ///     Statement::with_params("UPDATE accounts SET balance = balance + ? WHERE id = ?", params![10, 2]),
    /// ])?;
    /// assert_eq!(result.outcome, "committed");
    /// # Ok(()) }
    /// ```
    pub fn transaction(&mut self, statements: &[Statement]) -> Result<TransactionResult> {
        let (script, params) = build_transaction_script(statements)?;
        let response = self.execute_params(&script, &params)?;
        response.decode("transaction")
    }

    /// Open a transaction that stays open across requests on this connection.
    ///
    /// Every statement until [`Client::commit`] or [`Client::rollback`] runs
    /// inside it, at one snapshot, invisible to other connections until
    /// committed. The transaction belongs to this connection's socket: another
    /// connection cannot commit it, and a dropped socket rolls it back.
    ///
    /// Needs the `SESSION_TXN` capability ([`Client::session_txn_granted`]).
    /// Without it this fails before writing anything, rather than sending a
    /// `BEGIN` the server would run as a one-statement script;
    /// [`Client::transaction`] works everywhere.
    ///
    /// Sent inside an open transaction, `BEGIN` opens a nested block backed by
    /// a savepoint: its [`Client::commit`] releases it, its
    /// [`Client::rollback`] undoes only the block, and the outer transaction
    /// stays open either way. [`Client::in_transaction`] follows the outer
    /// transaction, so it stays true until that one ends.
    pub fn begin(&mut self) -> Result<TransactionResult> {
        if !self.session_txn_granted() {
            return Err(Error::feature_refusal(
                "this server did not grant session transactions (SESSION_TXN was not in the \
granted feature set), so begin/commit/rollback cannot open a transaction on this connection. \
Use transaction(...) to send the whole unit as one request",
            ));
        }
        self.transaction_control("BEGIN")
    }

    /// Commit the transaction opened by [`Client::begin`].
    pub fn commit(&mut self) -> Result<TransactionResult> {
        self.transaction_control("COMMIT")
    }

    /// Discard the transaction opened by [`Client::begin`].
    pub fn rollback(&mut self) -> Result<TransactionResult> {
        self.transaction_control("ROLLBACK")
    }

    /// Run a closure inside a transaction: commit when it returns `Ok`, roll
    /// back when it returns `Err`.
    ///
    /// ```no_run
    /// # fn main() -> tricoredb::Result<()> {
    /// # let mut db = tricoredb::Client::connect(&tricoredb::Options::default())?;
    /// use tricoredb::params;
    /// db.with_transaction(|tx| {
    ///     tx.execute_params("UPDATE accounts SET balance = balance - ? WHERE id = ?", &params![10, 1])?;
    ///     tx.execute_params("UPDATE accounts SET balance = balance + ? WHERE id = ?", &params![10, 2])?;
    ///     Ok(())
    /// })?;
    /// # Ok(()) }
    /// ```
    ///
    /// The closure must send its statements on the client it is given. A
    /// statement on any other connection is outside the transaction.
    pub fn with_transaction<T>(
        &mut self,
        work: impl FnOnce(&mut Client) -> Result<T>,
    ) -> Result<T> {
        self.begin()?;
        match work(self) {
            Ok(value) => {
                self.commit()?;
                Ok(value)
            }
            Err(error) => {
                // The caller's error is the one that matters; the rollback is
                // best-effort because the server ends the transaction anyway
                // when this connection goes.
                if self.in_transaction() {
                    let _ = self.rollback();
                }
                Err(error)
            }
        }
    }

    /// Send one transaction-control keyword.
    ///
    /// Control travels as `Exec`, because the server authorizes it as a write.
    /// Every `COMMIT`/`ROLLBACK` reply — a refusal included — ends the
    /// transaction, since the server ends it either way. The exceptions are a
    /// request that never left this process, which stays as it was, and a
    /// reply carrying `nested_depth`: that one closed a nested block, and the
    /// transaction around it is still open.
    fn transaction_control(&mut self, keyword: &str) -> Result<TransactionResult> {
        match self.execute(keyword) {
            Ok(response) => {
                let result: TransactionResult = response.decode(keyword)?;
                self.set_txn_open(keyword == "BEGIN" || result.nested_depth.is_some());
                Ok(result)
            }
            Err(error) => {
                if keyword != "BEGIN" && !error.was_refused_locally() {
                    self.set_txn_open(false);
                }
                Err(error)
            }
        }
    }
}

fn rows_of(response: &Response, what: &str) -> Result<Rows> {
    let data = response.expect("Rows", what)?;
    serde_json::from_value(data.clone())
        .map_err(|e| Error::protocol(format!("malformed Rows payload: {e}")))
}

/// Encode a result set for the cache as a tagged JSON object, so a cached entry
/// is self-describing and a value written for another purpose cannot be
/// mistaken for one.
fn serialize_rows(rows: &Rows) -> Result<Vec<u8>> {
    let payload = json!({"__tricore_query_cache__": 1, "rows": rows});
    serde_json::to_vec(&payload)
        .map_err(|e| Error::protocol(format!("cannot encode rows for the cache: {e}")))
}

/// Decode a cached result set, rejecting anything that is not one.
///
/// A plain [`Rows`] deserialize would read `{}` or any object as an empty
/// result, so a forged or unrelated cache value would surface as a legitimate
/// empty answer. Requiring the tag this crate writes means only an entry this
/// crate cached is served; anything else is an error the caller sees.
fn rows_from_cache(bytes: &[u8]) -> Result<Rows> {
    let poisoned =
        || Error::protocol("a cached query entry is not a result set and was rejected".to_string());
    let value: Value = serde_json::from_slice(bytes).map_err(|_| poisoned())?;
    let object = value.as_object().ok_or_else(poisoned)?;
    if object
        .get("__tricore_query_cache__")
        .and_then(Value::as_u64)
        != Some(1)
    {
        return Err(poisoned());
    }
    let rows = object.get("rows").ok_or_else(poisoned)?;
    // Reject a payload whose rows field is not the expected shape, rather than
    // letting serde default a malformed one to empty.
    if !rows.is_object()
        || !rows.get("columns").map(Value::is_array).unwrap_or(false)
        || !rows.get("rows").map(Value::is_array).unwrap_or(false)
    {
        return Err(poisoned());
    }
    serde_json::from_value(rows.clone()).map_err(|_| poisoned())
}

/// A per-call unique owner id for stampede leases, when the caller named none.
fn unique_owner() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    format!("qc-{nanos}-{n}")
}

/// Assemble `BEGIN; …; COMMIT` and the flat parameter list that goes with it.
///
/// The parameters of every statement are concatenated in statement order, which
/// is how the server binds a multi-statement script: it walks the script left to
/// right and takes one parameter per placeholder. So the script keeps its
/// placeholders instead of having values pasted into it.
pub(crate) fn build_transaction_script(statements: &[Statement]) -> Result<(String, Vec<Param>)> {
    if statements.is_empty() {
        return Err(Error::invalid("a transaction needs at least one statement"));
    }
    let mut parts = Vec::with_capacity(statements.len());
    let mut params = Vec::new();
    for statement in statements {
        let text = statement.sql.trim().trim_end_matches(';').trim();
        if text.is_empty() {
            return Err(Error::invalid(
                "every statement in a transaction must be non-empty SQL",
            ));
        }
        let first = text
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase();
        // Caller-supplied transaction control changes what the script means in
        // a way the caller almost certainly did not intend.
        if matches!(first.as_str(), "BEGIN" | "START" | "COMMIT" | "ROLLBACK") {
            return Err(Error::invalid(format!(
                "transaction() brackets the script itself — remove the `{first}` statement"
            )));
        }
        parts.push(text.to_string());
        params.extend(statement.params.iter().cloned());
    }
    Ok((format!("BEGIN; {}; COMMIT", parts.join("; ")), params))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::params;

    #[test]
    fn a_script_keeps_its_placeholders_and_flattens_its_parameters() {
        let (script, params) = build_transaction_script(&[
            Statement::with_params("INSERT INTO t VALUES (?, ?)", params![1, "ada"]),
            Statement::with_params("UPDATE t SET name = ? WHERE id = ?", params!["bob", 1]),
        ])
        .unwrap();
        assert_eq!(
            script,
            "BEGIN; INSERT INTO t VALUES (?, ?); UPDATE t SET name = ? WHERE id = ?; COMMIT"
        );
        assert_eq!(params.len(), 4);
        assert_eq!(params[1], Param::Text("ada".into()));
        assert_eq!(params[2], Param::Text("bob".into()));
    }

    #[test]
    fn trailing_semicolons_and_whitespace_do_not_break_the_script() {
        let (script, _) =
            build_transaction_script(&[Statement::new("  INSERT INTO t VALUES (1) ;  ")]).unwrap();
        assert_eq!(script, "BEGIN; INSERT INTO t VALUES (1); COMMIT");
    }

    #[test]
    fn caller_supplied_transaction_control_is_refused() {
        for sql in ["BEGIN", "begin", "COMMIT", "ROLLBACK", "START TRANSACTION"] {
            let err = build_transaction_script(&[Statement::new(sql)]).unwrap_err();
            assert_eq!(err.kind, crate::ErrorKind::InvalidArgument);
        }
    }

    #[test]
    fn an_empty_transaction_is_refused() {
        assert!(build_transaction_script(&[]).is_err());
        assert!(build_transaction_script(&[Statement::new("  ;  ")]).is_err());
    }

    #[test]
    fn rows_can_be_read_by_column_name() {
        let rows = Rows {
            columns: vec!["id".into(), "name".into()],
            rows: vec![vec!["1".into(), "ada".into()]],
        };
        assert_eq!(rows.get(0, "name"), Some("ada"));
        assert_eq!(rows.get(0, "missing"), None);
        assert_eq!(rows.maps()[0]["id"], "1");
        assert_eq!(rows.len(), 1);
        assert!(!rows.is_empty());
    }
}
