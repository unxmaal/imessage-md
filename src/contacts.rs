use std::{collections::HashMap, path::Path};

use anyhow::Result;
use rusqlite::{Connection, OpenFlags};

use crate::snapshot::{ADDRESS_BOOK, address_books};

/// Lookup key for a handle: lowercased email, or the last 10 digits of a phone number.
pub fn handle_key(handle: &str) -> Option<String> {
    let handle = handle.trim();
    if handle.contains('@') {
        let email = handle
            .trim_start_matches("mailto:")
            .trim_start_matches('<')
            .trim_end_matches('>')
            .to_lowercase();
        return (!email.is_empty()).then_some(email);
    }
    if handle.contains("urn:") {
        return None;
    }
    let digits: String = handle.chars().filter(char::is_ascii_digit).collect();
    if digits.len() < 7 {
        return None;
    }
    let start = digits.len().saturating_sub(10);
    Some(digits[start..].to_string())
}

#[derive(Debug, Default)]
pub struct Contacts {
    names: HashMap<String, String>,
}

fn record_name(first: Option<String>, last: Option<String>, org: Option<String>) -> Option<String> {
    let full = [first, last]
        .into_iter()
        .flatten()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if !full.is_empty() {
        return Some(full);
    }
    org.map(|o| o.trim().to_string()).filter(|o| !o.is_empty())
}

fn has_column(conn: &Connection, table: &str, column: &str) -> bool {
    conn.prepare(&format!("SELECT {column} FROM {table} LIMIT 0"))
        .is_ok()
}

impl Contacts {
    /// Load every AddressBook database in a snapshot. First match wins, in path order.
    pub fn load_snapshot(snapshot: &Path) -> Result<Self> {
        let mut contacts = Self::default();
        let root = snapshot.join(ADDRESS_BOOK);
        for rel in address_books(&root) {
            if let Err(e) = contacts.add_db(&root.join(&rel)) {
                eprintln!("warning: address book {}: {e:#}", rel.display());
            }
        }
        Ok(contacts)
    }

    pub fn add_db(&mut self, path: &Path) -> Result<()> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let org = if has_column(&conn, "ZABCDRECORD", "ZORGANIZATION") {
            "ZORGANIZATION"
        } else {
            "NULL"
        };
        let not_me = if has_column(&conn, "ZABCDRECORD", "ZCONTAINERWHERECONTACTISME") {
            "WHERE ZCONTAINERWHERECONTACTISME IS NULL"
        } else {
            ""
        };
        let mut people = HashMap::new();
        let mut stmt = conn.prepare(&format!(
            "SELECT Z_PK, ZFIRSTNAME, ZLASTNAME, {org} FROM ZABCDRECORD {not_me} ORDER BY Z_PK"
        ))?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            if let Some(name) = record_name(row.get(1)?, row.get(2)?, row.get(3)?) {
                people.insert(row.get::<_, i64>(0)?, name);
            }
        }
        let email = if has_column(&conn, "ZABCDEMAILADDRESS", "ZADDRESSNORMALIZED") {
            "ZADDRESSNORMALIZED"
        } else {
            "ZADDRESS"
        };
        for (table, column) in [
            ("ZABCDPHONENUMBER", "ZFULLNUMBER"),
            ("ZABCDEMAILADDRESS", email),
        ] {
            let mut stmt = conn.prepare(&format!(
                "SELECT ZOWNER, {column} FROM {table} \
                 WHERE ZOWNER IS NOT NULL AND {column} IS NOT NULL ORDER BY Z_PK"
            ))?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let owner: i64 = row.get(0)?;
                let value: String = row.get(1)?;
                if let (Some(name), Some(key)) = (people.get(&owner), handle_key(&value)) {
                    self.names.entry(key).or_insert_with(|| name.clone());
                }
            }
        }
        Ok(())
    }

    pub fn name_for(&self, handle: &str) -> Option<&str> {
        self.names.get(&handle_key(handle)?).map(String::as_str)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phone_keys_compare_last_ten_digits() {
        assert_eq!(
            handle_key("+1 (555) 010-2030").as_deref(),
            Some("5550102030")
        );
        assert_eq!(handle_key("555.010.2030").as_deref(), Some("5550102030"));
        assert_eq!(handle_key("15550102030"), handle_key("+15550102030"));
        assert_eq!(
            handle_key("+44 20 7946 0000").as_deref(),
            Some("2079460000")
        );
    }

    #[test]
    fn short_codes_and_urns_do_not_resolve() {
        assert_eq!(handle_key("262966"), None);
        assert_eq!(handle_key("urn:biz:1234567890"), None);
    }

    #[test]
    fn emails_are_case_insensitive() {
        assert_eq!(
            handle_key("Alice@Example.COM").as_deref(),
            Some("alice@example.com")
        );
        assert_eq!(
            handle_key("<bob@example.com>").as_deref(),
            Some("bob@example.com")
        );
    }

    #[test]
    fn names_fall_back_to_organisation() {
        assert_eq!(
            record_name(Some("A".into()), None, None).as_deref(),
            Some("A")
        );
        assert_eq!(
            record_name(Some("A".into()), Some("B".into()), Some("Org".into())).as_deref(),
            Some("A B")
        );
        assert_eq!(
            record_name(None, Some(" ".into()), Some("Org".into())).as_deref(),
            Some("Org")
        );
        assert_eq!(record_name(None, None, None), None);
    }
}
