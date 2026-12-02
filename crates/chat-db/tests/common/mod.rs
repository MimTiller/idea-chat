//! Shared plumbing for the chat-db test binaries: every test makes its own
//! `chat_test_<uuid v7>` database and never drops it, so each run first
//! cleans up the throwaway ones older than 2 hours.

use sqlx::PgConnection;

#[test]
fn stale_names_are_the_ones_older_than_two_hours() {
    // first 48 bits = 018bcfe56800 = 1700000000000 ms
    let old = "chat_test_018bcfe5680000000000000000000000";
    assert!(stale(old, 1700007200001)); // 2h + 1 ms older
    assert!(!stale(old, 1700007200000)); // exactly 2h: not more
    assert!(!stale(old, 1700003600000)); // fresh
    assert!(!stale("chat_test_018bcfe56800000000000000000000", 1700007200001)); // 30 hex
    assert!(!stale("chat_test_0z8bcfe5680000000000000000000000", 1700007200001)); // not hex
    assert!(!stale("other_018bcfe5680000000000000000000000", 1700007200001)); // wrong prefix
}


const TWO_HOURS_MS: u64 = 2 * 60 * 60 * 1000;

/// True when `name` is a `chat_test_<32 hex>` database whose v7 timestamp
/// (the first 48 bits, milliseconds) is more than 2 hours older than
/// `now_ms`. A malformed name is false.
pub fn stale(name: &str, now_ms: u64) -> bool {
    let Some(hex) = name.strip_prefix("chat_test_") else {
        return false;
    };
    if hex.len() != 32 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    let Ok(created_ms) = u64::from_str_radix(&hex[..12], 16) else {
        return false;
    };
    now_ms.saturating_sub(created_ms) > TWO_HOURS_MS
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

/// Drop every stale `chat_test_*` database nobody is connected to,
/// ignoring any error. Returns how many were dropped.
pub async fn drop_stale(admin: &mut PgConnection) -> usize {
    let names: Vec<String> = match sqlx::query_scalar(
        "SELECT datname FROM pg_database WHERE datname LIKE 'chat_test_%'",
    )
    .fetch_all(&mut *admin)
    .await
    {
        Ok(names) => names,
        Err(_) => return 0,
    };
    let now = now_ms();
    let mut dropped = 0;
    for name in names {
        if !stale(&name, now) {
            continue;
        }
        let conns: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity WHERE database = $1",
        )
        .bind(&name)
        .fetch_one(&mut *admin)
        .await
        .unwrap_or(0);
        if conns > 0 {
            continue;
        }
        // `DROP DATABASE ... WITH (FORCE)` is not allowed: only one nobody
        // is connected to, and any error is ignored.
        if sqlx::query(&format!("DROP DATABASE {name}"))
            .execute(&mut *admin)
            .await
            .is_ok()
        {
            dropped += 1;
            eprintln!("dropped stale test database {name}");
        }
    }
    dropped
}
