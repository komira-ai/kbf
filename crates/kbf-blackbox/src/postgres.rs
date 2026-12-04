//! The state store of a case's frontend: a database of its own on the Postgres server the driver
//! is given, made fresh for the case and dropped after it.
//!
//! The server may run with `synchronous_commit` off (buildrules' fixture does: it holds test data
//! only), which a frontend refuses: its state store must flush a commit before it answers. So each
//! database is made with `synchronous_commit` on as its own setting, which every session on it
//! takes over the server's default.

use crate::fail::{Ctx as _, Fail, Outcome};

/// A Postgres server, by the URL of any database on it.
#[derive(Debug, Clone)]
pub struct Server {
    url: String,
}

/// A database made on a [`Server`], dropped with this value.
#[derive(Debug)]
pub struct Database {
    server: Server,
    name: String,
    url: String,
}

impl Server {
    /// The server `url` names (`postgres://` or `postgresql://`, a password allowed).
    #[must_use]
    pub fn new(url: &str) -> Self {
        Self {
            url: url.to_owned(),
        }
    }

    /// Makes the database `name` (dropping one of that name first), with `synchronous_commit` on.
    ///
    /// # Errors
    /// The server could not be reached, or refused a statement.
    pub fn database(&self, name: &str) -> Outcome<Database> {
        check_name(name)?;
        let url = with_database(&self.url, name)?;
        self.run(&[
            &format!("DROP DATABASE IF EXISTS {name}"),
            &format!("CREATE DATABASE {name}"),
            &format!("ALTER DATABASE {name} SET synchronous_commit = on"),
        ])?;
        Ok(Database {
            server: self.clone(),
            name: name.to_owned(),
            url,
        })
    }

    /// Runs `statements` in turn on a connection of their own, off any async runtime (the
    /// client makes a runtime of its own, which tokio refuses inside another).
    fn run(&self, statements: &[&str]) -> Outcome {
        let url = self.url.clone();
        let statements: Vec<String> = statements.iter().map(|s| (*s).to_owned()).collect();
        std::thread::scope(|scope| {
            scope
                .spawn(move || {
                    let mut client = postgres::Client::connect(&url, postgres::NoTls)
                        .ctx("connect to the Postgres server")?;
                    for statement in &statements {
                        client.batch_execute(statement).ctx(statement)?;
                    }
                    Ok(())
                })
                .join()
                .unwrap_or_else(|_| Err(Fail::new("the Postgres client panicked")))
        })
    }
}

impl Database {
    /// The database's URL for `--state-store`: the server's, naming this database, without a
    /// password (the flag refuses one; the server trusts its local clients).
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        // Best effort: a database left behind is the server's to drop with the run.
        let _ = self.server.run(&[&format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            self.name
        )]);
    }
}

/// A database name the statements may hold unquoted: lowercase letters, digits and `_`, a letter
/// first.
fn check_name(name: &str) -> Outcome {
    let first = name.bytes().next().is_some_and(|b| b.is_ascii_lowercase());
    let rest = name
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    crate::fail::check(first && rest, format!("{name:?} is not a database name"))
}

/// `url` naming the database `name` in place of its own, without a password.
///
/// # Errors
/// `url` is not a `postgres://` or `postgresql://` URL.
pub fn with_database(url: &str, name: &str) -> Outcome<String> {
    let (scheme, rest) = url
        .split_once("://")
        .filter(|(scheme, _)| matches!(*scheme, "postgres" | "postgresql"))
        .ctx("the Postgres server's URL is not a postgres:// URL")?;
    let (authority, tail) = rest.split_once('/').unwrap_or((rest, ""));
    let query = tail.split_once('?').map_or("", |(_, query)| query);
    let authority = match authority.rsplit_once('@') {
        Some((user, host)) => {
            let user = user.split_once(':').map_or(user, |(user, _)| user);
            format!("{user}@{host}")
        }
        None => authority.to_owned(),
    };
    let query = if query.is_empty() {
        String::new()
    } else {
        format!("?{query}")
    };
    Ok(format!("{scheme}://{authority}/{name}{query}"))
}

#[cfg(test)]
#[path = "postgres_tests.rs"]
mod tests;
