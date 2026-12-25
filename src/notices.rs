//! Things the owner should hear once in the chat, such as a failed backup.
//! They wait in the database, so a restart loses none and repeats none.

use rusqlite::params;

use crate::jobs::queue::{Queue, db};

/// Tells the owner, unless something with this key was told before.
pub fn tell_once(queue: &Queue, key: &str, text: &str) -> Result<(), String> {
    queue
        .conn
        .execute(
            "INSERT OR IGNORE INTO notices (key, text) VALUES (?1, ?2)",
            params![key, text],
        )
        .map_err(db)?;
    Ok(())
}

/// Tells the owner, even when the same was told before.
pub fn tell(queue: &Queue, text: &str) -> Result<(), String> {
    queue
        .conn
        .execute(
            "INSERT INTO notices (key, text) VALUES ('told ' || hex(randomblob(8)), ?1)",
            params![text],
        )
        .map_err(db)?;
    Ok(())
}

/// What was not sent yet, oldest first, as key and text.
pub fn unsent(queue: &Queue) -> Result<Vec<(String, String)>, String> {
    let mut statement = queue
        .conn
        .prepare_cached("SELECT key, text FROM notices WHERE sent = 0 ORDER BY rowid")
        .map_err(db)?;
    let notices = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .map_err(db)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(db)?;
    Ok(notices)
}

pub fn mark_sent(queue: &Queue, key: &str) -> Result<(), String> {
    queue
        .conn
        .execute("UPDATE notices SET sent = 1 WHERE key = ?1", params![key])
        .map_err(db)?;
    Ok(())
}
