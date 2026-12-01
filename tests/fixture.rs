use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use imessage_database::plist::{Dictionary, Value};
use imessage_md::{
    export::{self, STATE_FILE, Summary, Zone},
    snapshot,
};
use rusqlite::{Connection, params};

const APPLE_EPOCH: i64 = 978_307_200;

fn ns(unix: i64) -> i64 {
    (unix - APPLE_EPOCH) * 1_000_000_000
}

fn guid(n: i32) -> String {
    format!("00000000-0000-0000-0000-{n:012}")
}

const SCHEMA: &str = "
CREATE TABLE message (
    ROWID INTEGER PRIMARY KEY, guid TEXT, text TEXT, service TEXT, handle_id INTEGER,
    destination_caller_id TEXT, subject TEXT, date INTEGER, date_read INTEGER,
    date_delivered INTEGER, is_from_me INTEGER, is_read INTEGER, item_type INTEGER DEFAULT 0,
    other_handle INTEGER DEFAULT 0, share_status INTEGER DEFAULT 0, share_direction INTEGER DEFAULT 0,
    group_title TEXT, group_action_type INTEGER DEFAULT 0, associated_message_guid TEXT,
    associated_message_type INTEGER DEFAULT 0, balloon_bundle_id TEXT, expressive_send_style_id TEXT,
    thread_originator_guid TEXT, thread_originator_part TEXT, date_edited INTEGER DEFAULT 0,
    associated_message_emoji TEXT, attributedBody BLOB, message_summary_info BLOB, payload_data BLOB
);
CREATE TABLE chat (
    ROWID INTEGER PRIMARY KEY, guid TEXT, chat_identifier TEXT, service_name TEXT, display_name TEXT
);
CREATE TABLE handle (ROWID INTEGER PRIMARY KEY, id TEXT, service TEXT, person_centric_id TEXT);
CREATE TABLE chat_handle_join (chat_id INTEGER, handle_id INTEGER);
CREATE TABLE chat_message_join (chat_id INTEGER, message_id INTEGER, message_date INTEGER);
CREATE TABLE attachment (
    ROWID INTEGER PRIMARY KEY, guid TEXT, filename TEXT, uti TEXT, mime_type TEXT,
    transfer_name TEXT, total_bytes INTEGER, is_sticker INTEGER DEFAULT 0, hide_attachment INTEGER DEFAULT 0,
    transfer_state INTEGER DEFAULT 0
);
CREATE TABLE message_attachment_join (message_id INTEGER, attachment_id INTEGER);
";

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Fixture {
    fn messages(&self) -> PathBuf {
        self.root.join("Library/Messages")
    }
    fn address_book(&self) -> PathBuf {
        self.root.join("AddressBook")
    }
    fn snap(&self) -> PathBuf {
        self.root.join("snap")
    }
    fn vault(&self) -> PathBuf {
        self.root.join("vault")
    }
    fn db(&self) -> Connection {
        Connection::open(self.messages().join("chat.db")).unwrap()
    }
}

#[derive(Default)]
struct Msg<'a> {
    rowid: i32,
    chat: i32,
    handle: i32,
    from_me: bool,
    unix: i64,
    text: Option<&'a str>,
    assoc: Option<String>,
    assoc_type: i32,
    reply_to: Option<String>,
    balloon: Option<&'a str>,
    item_type: i32,
    group_title: Option<&'a str>,
    date_edited: i64,
    summary: Option<Vec<u8>>,
}

fn insert(db: &Connection, m: Msg) {
    db.execute(
        "INSERT INTO message (ROWID, guid, text, service, handle_id, date, is_from_me,
            associated_message_guid, associated_message_type, thread_originator_guid,
            balloon_bundle_id, item_type, group_title, date_edited, message_summary_info)
         VALUES (?1, ?2, ?3, 'iMessage', ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            m.rowid,
            guid(m.rowid),
            m.text,
            m.handle,
            ns(m.unix),
            m.from_me,
            m.assoc,
            m.assoc_type,
            m.reply_to,
            m.balloon,
            m.item_type,
            m.group_title,
            m.date_edited,
            m.summary,
        ],
    )
    .unwrap();
    db.execute(
        "INSERT INTO chat_message_join VALUES (?1, ?2, ?3)",
        params![m.chat, m.rowid, ns(m.unix)],
    )
    .unwrap();
}

fn unsent_summary() -> Vec<u8> {
    let mut otr = Dictionary::new();
    otr.insert("0".into(), Value::Dictionary(Dictionary::new()));
    let mut root = Dictionary::new();
    root.insert("otr".into(), Value::Dictionary(otr));
    root.insert("rp".into(), Value::Array(vec![Value::Integer(0.into())]));
    let mut buf = Vec::new();
    Value::Dictionary(root).to_writer_binary(&mut buf).unwrap();
    buf
}

const T2023: i64 = 1_704_063_600; // 2023-12-31 23:00:00 UTC
const T2024: i64 = 1_704_067_500; // 2024-01-01 00:05:00 UTC

fn build() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let fx = Fixture { _dir: dir, root };
    fs::create_dir_all(fx.messages()).unwrap();
    let db = fx.db();
    db.execute_batch(SCHEMA).unwrap();
    db.execute_batch(
        "
        INSERT INTO handle VALUES (1, '+15550100001', 'iMessage', NULL);
        INSERT INTO handle VALUES (2, 'Bob@Example.com', 'iMessage', NULL);
        INSERT INTO handle VALUES (3, '+15550109999', 'iMessage', NULL);
        INSERT INTO handle VALUES (4, '+15550100004', 'iMessage', NULL);
        INSERT INTO handle VALUES (5, '+15550100005', 'iMessage', NULL);
        INSERT INTO handle VALUES (6, '+15550106666', 'iMessage', NULL);
        INSERT INTO chat VALUES (6, 'iMessage;-;+15550106666', '+15550106666', 'iMessage', NULL);
        INSERT INTO chat_handle_join VALUES (6, 6);
        INSERT INTO chat VALUES (1, 'iMessage;-;+15550100001', '+15550100001', 'iMessage', '');
        INSERT INTO chat VALUES (3, 'iMessage;+;chat000000000003', 'chat000000000003', 'iMessage', 'Trip');
        INSERT INTO chat VALUES (4, 'iMessage;-;+15550100004', '+15550100004', 'iMessage', NULL);
        INSERT INTO chat VALUES (5, 'iMessage;-;+15550100005', '+15550100005', 'iMessage', NULL);
        INSERT INTO chat_handle_join VALUES (1, 1), (3, 1), (3, 2), (3, 3), (4, 4), (5, 5);
        INSERT INTO attachment VALUES (1, 'att-1', '~/Library/Messages/Attachments/aa/00/A1/IMG_0001.jpg',
            'public.jpeg', 'image/jpeg', 'IMG_0001.jpg', 3, 0, 0, 5);
        INSERT INTO attachment VALUES (2, 'att-2', '~/Library/Messages/Attachments/bb/01/A2/report.pdf',
            'com.adobe.pdf', 'application/pdf', 'report.pdf', 10, 0, 0, 5);
        INSERT INTO attachment VALUES (3, 'att-3', NULL,
            'public.jpeg', 'image/jpeg', 'IMG_0003.jpg', 30, 0, 0, 0);
        INSERT INTO attachment VALUES (4, 'att-4', '~/Library/Messages/Attachments/cc/02/A4/preview.pluginPayloadAttachment',
            'public.jpeg', 'image/jpeg', 'preview.pluginPayloadAttachment', 5, 0, 1, 0);
        INSERT INTO message_attachment_join VALUES (2, 1), (5, 2), (5, 3), (7, 4);
        ",
    )
    .unwrap();
    let alice = 1;
    insert(
        &db,
        Msg {
            rowid: 1,
            chat: 1,
            handle: alice,
            unix: T2023,
            text: Some("# not a heading"),
            ..Default::default()
        },
    );
    insert(
        &db,
        Msg {
            rowid: 2,
            chat: 1,
            from_me: true,
            unix: T2024,
            text: Some("\u{FFFC}Happy new year"),
            ..Default::default()
        },
    );
    insert(
        &db,
        Msg {
            rowid: 3,
            chat: 1,
            handle: alice,
            unix: T2024 + 60,
            text: Some("Loved \u{201c}Happy new year\u{201d}"),
            assoc: Some(format!("p:0/{}", guid(2))),
            assoc_type: 2000,
            ..Default::default()
        },
    );
    insert(
        &db,
        Msg {
            rowid: 4,
            chat: 1,
            handle: alice,
            unix: T2024 + 120,
            text: Some("thanks!"),
            reply_to: Some(guid(2)),
            ..Default::default()
        },
    );
    insert(
        &db,
        Msg {
            rowid: 5,
            chat: 1,
            from_me: true,
            unix: T2024 + 180,
            text: Some("\u{FFFC}"),
            ..Default::default()
        },
    );
    insert(
        &db,
        Msg {
            rowid: 6,
            chat: 1,
            handle: alice,
            unix: T2024 + 240,
            date_edited: ns(T2024 + 250),
            summary: Some(unsent_summary()),
            ..Default::default()
        },
    );
    insert(
        &db,
        Msg {
            rowid: 7,
            chat: 1,
            handle: alice,
            unix: T2024 + 300,
            text: Some("https://example.com/page"),
            balloon: Some("com.apple.messages.URLBalloonProvider"),
            ..Default::default()
        },
    );
    insert(
        &db,
        Msg {
            rowid: 8,
            chat: 3,
            handle: 2,
            unix: T2024,
            item_type: 2,
            group_title: Some("Trip"),
            ..Default::default()
        },
    );
    insert(
        &db,
        Msg {
            rowid: 9,
            chat: 3,
            handle: 2,
            unix: T2024 + 10,
            text: Some("who is driving"),
            ..Default::default()
        },
    );
    insert(
        &db,
        Msg {
            rowid: 10,
            chat: 3,
            handle: 3,
            unix: T2024 + 20,
            text: Some("not me\n- or me"),
            ..Default::default()
        },
    );
    insert(
        &db,
        Msg {
            rowid: 11,
            chat: 4,
            handle: 4,
            unix: T2024,
            text: Some("sam one"),
            ..Default::default()
        },
    );
    insert(
        &db,
        Msg {
            rowid: 12,
            chat: 5,
            handle: 5,
            unix: T2024,
            text: Some("sam two"),
            ..Default::default()
        },
    );
    insert(
        &db,
        Msg {
            rowid: 13,
            chat: 99,
            handle: 5,
            unix: T2024,
            text: Some("orphan"),
            ..Default::default()
        },
    );
    db.execute("DELETE FROM chat_message_join WHERE chat_id = 99", [])
        .unwrap();
    drop(db);

    let att = fx.messages().join("Attachments/aa/00/A1");
    fs::create_dir_all(&att).unwrap();
    fs::write(att.join("IMG_0001.jpg"), b"jpg").unwrap();

    fs::create_dir_all(fx.address_book().join("Sources/S1")).unwrap();
    write_address_book(
        &fx.address_book().join("AddressBook-v22.abcddb"),
        &[
            (1, Some("Me"), Some("Myself"), true),
            (2, Some("Alice"), Some("Example"), false),
        ],
        &[(2, "(555) 010-0001")],
        &[],
    );
    write_address_book(
        &fx.address_book().join("Sources/S1/AddressBook-v22.abcddb"),
        &[
            (1, Some("Bob"), None, false),
            (2, Some("Sam"), None, false),
            (3, Some("Sam"), None, false),
        ],
        &[(2, "+1 555 010 0004"), (3, "555-010-0005")],
        &[(1, "bob@example.com")],
    );
    fx
}

fn write_address_book(
    path: &Path,
    people: &[(i64, Option<&str>, Option<&str>, bool)],
    phones: &[(i64, &str)],
    emails: &[(i64, &str)],
) {
    let db = Connection::open(path).unwrap();
    db.execute_batch(
        "CREATE TABLE ZABCDRECORD (Z_PK INTEGER PRIMARY KEY, Z_ENT INTEGER, ZFIRSTNAME TEXT,
            ZLASTNAME TEXT, ZORGANIZATION TEXT, ZCONTAINERWHERECONTACTISME INTEGER);
         CREATE TABLE ZABCDPHONENUMBER (Z_PK INTEGER PRIMARY KEY, ZOWNER INTEGER, ZFULLNUMBER TEXT);
         CREATE TABLE ZABCDEMAILADDRESS (Z_PK INTEGER PRIMARY KEY, ZOWNER INTEGER, ZADDRESS TEXT,
            ZADDRESSNORMALIZED TEXT);",
    )
    .unwrap();
    for (pk, first, last, me) in people {
        db.execute(
            "INSERT INTO ZABCDRECORD VALUES (?1, 22, ?2, ?3, NULL, ?4)",
            params![pk, first, last, me.then_some(1)],
        )
        .unwrap();
    }
    for (owner, number) in phones {
        db.execute(
            "INSERT INTO ZABCDPHONENUMBER (ZOWNER, ZFULLNUMBER) VALUES (?1, ?2)",
            params![owner, number],
        )
        .unwrap();
    }
    for (owner, email) in emails {
        db.execute(
            "INSERT INTO ZABCDEMAILADDRESS (ZOWNER, ZADDRESS, ZADDRESSNORMALIZED) VALUES (?1, ?2, ?2)",
            params![owner, email],
        )
        .unwrap();
    }
}

fn run(fx: &Fixture) -> Summary {
    snapshot::snapshot(&fx.messages(), &fx.address_book(), &fx.snap()).unwrap();
    export::export(&fx.snap(), &fx.vault(), Zone::Utc).unwrap()
}

fn read(fx: &Fixture, rel: &str) -> String {
    fs::read_to_string(fx.vault().join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

fn tree(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                let rel = p.strip_prefix(dir).unwrap().to_string_lossy().to_string();
                out.push((rel, fs::read(&p).unwrap()));
            }
        }
    }
    out.sort();
    out
}

#[test]
fn exports_conversations_with_names_years_and_attachments() {
    let fx = build();
    let s = run(&fx);

    let mut folders: Vec<String> = fs::read_dir(fx.vault())
        .unwrap()
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    folders.sort();
    assert_eq!(folders, ["Alice Example", "Sam", "Sam (2)", "Trip"]);
    assert!(fx.vault().join(STATE_FILE).is_file());

    let y2023 = read(&fx, "Alice Example/2023.md");
    assert!(y2023.contains("## 2023-12-31"), "{y2023}");
    assert!(
        y2023.contains("**Alice Example** 23:00\n\\# not a heading\n"),
        "{y2023}"
    );

    let y2024 = read(&fx, "Alice Example/2024.md");
    assert!(y2024.contains("## 2024-01-01"));
    assert!(y2024.contains("**Me** 00:05\nHappy new year\n![[attachments/1-IMG_0001.jpg]]\n*Reactions: ❤️ Alice Example*\n"), "{y2024}");
    assert!(
        y2024.contains("**Alice Example** 00:07\n> Replying to **Me**: Happy new year\nthanks!\n"),
        "{y2024}"
    );
    assert!(
        y2024.contains(
            "*missing attachment: report.pdf*\n*in iCloud, not downloaded: IMG_0003.jpg*\n"
        ),
        "{y2024}"
    );
    assert!(!y2024.contains("preview"), "{y2024}");
    assert!(
        y2024.contains("*00:09 Alice Example unsent a message*"),
        "{y2024}"
    );
    assert!(y2024.contains("https://example.com/page"), "{y2024}");
    assert!(
        !y2024.contains("Loved"),
        "tapback rendered as a message: {y2024}"
    );
    assert_eq!(
        fs::read(fx.vault().join("Alice Example/attachments/1-IMG_0001.jpg")).unwrap(),
        b"jpg"
    );

    let trip = read(&fx, "Trip/2024.md");
    assert!(
        trip.contains("*00:05 Bob named the conversation \"Trip\"*"),
        "{trip}"
    );
    assert!(trip.contains("**Bob** 00:05\nwho is driving\n"), "{trip}");
    assert!(
        trip.contains("**+15550109999** 00:05\nnot me\n\\- or me\n"),
        "{trip}"
    );

    assert_eq!(s.conversations, 4);
    assert_eq!(s.messages, 10);
    assert_eq!(
        (
            s.attachments_copied,
            s.attachments_skipped,
            s.attachments_offloaded,
            s.attachments_missing
        ),
        (1, 0, 1, 1)
    );
    assert_eq!(s.unresolved_handles, 1);
    assert_eq!(s.messages_without_chat, 1);
    assert_eq!(s.orphans_in_conversations, 1);
}

fn insert_orphan(db: &Connection, m: Msg) {
    let rowid = m.rowid;
    insert(db, m);
    db.execute(
        "DELETE FROM chat_message_join WHERE message_id = ?1",
        [rowid],
    )
    .unwrap();
}

fn add_orphans(fx: &Fixture) {
    let db = fx.db();
    insert_orphan(
        &db,
        Msg {
            rowid: 30,
            handle: 3,
            unix: T2024 + 400,
            text: Some("no one to one chat"),
            ..Default::default()
        },
    );
    insert_orphan(
        &db,
        Msg {
            rowid: 31,
            handle: 4,
            unix: T2024 + 410,
            item_type: 1,
            ..Default::default()
        },
    );
    insert_orphan(
        &db,
        Msg {
            rowid: 32,
            from_me: true,
            unix: T2024 + 420,
            text: Some("sent to nobody"),
            ..Default::default()
        },
    );
    insert_orphan(
        &db,
        Msg {
            rowid: 33,
            handle: 4,
            unix: T2024 + 430,
            text: Some("Laughed at \u{201c}who is driving\u{201d}"),
            assoc: Some(format!("p:0/{}", guid(9))),
            assoc_type: 2003,
            ..Default::default()
        },
    );
    insert_orphan(
        &db,
        Msg {
            rowid: 34,
            handle: 3,
            unix: T2024 + 440,
            text: Some("Liked \u{201c}gone\u{201d}"),
            assoc: Some(format!("p:0/{}", guid(77))),
            assoc_type: 2001,
            ..Default::default()
        },
    );
}

#[test]
fn orphans_go_to_their_one_to_one_conversation_or_unfiled() {
    let fx = build();
    add_orphans(&fx);
    let s = run(&fx);

    assert!(
        read(&fx, "Sam (2)/2024.md").contains("**Sam** 00:05\norphan\n"),
        "orphan with a matching handle belongs in its 1:1 conversation"
    );
    let unknown = read(&fx, "_unfiled/+15550109999/2024.md");
    assert!(
        unknown.contains("**+15550109999** 00:11\nno one to one chat\n"),
        "{unknown}"
    );
    let front = unknown
        .split("\n---\n")
        .next()
        .unwrap()
        .trim_start_matches("---\n");
    let doc = &yaml_rust2::YamlLoader::load_from_str(front).unwrap()[0];
    assert_eq!(doc["title"].as_str(), Some("+15550109999"));
    assert!(doc["chat_guids"].as_vec().unwrap().is_empty());
    assert_eq!(
        doc["participants"][0]["handle"].as_str(),
        Some("+15550109999")
    );

    let sam = read(&fx, "_unfiled/Sam/2024.md");
    assert!(
        sam.contains("*00:11 Sam added "),
        "group event stays out of 1:1: {sam}"
    );
    assert!(!read(&fx, "Sam/2024.md").contains(" added "));
    assert!(read(&fx, "_unfiled/Unknown/2024.md").contains("**Me** 00:12\nsent to nobody\n"));
    assert!(
        read(&fx, "Trip/2024.md").contains("who is driving\n*Reactions: 😂 Sam*\n"),
        "orphan tapback attaches to its parent's conversation"
    );

    assert_eq!(s.messages_without_chat, 6);
    assert_eq!(s.orphans_in_conversations, 1);
    assert_eq!(s.orphans_unfiled, 3);
    assert_eq!(s.unfiled_folders, 3);
    assert_eq!(s.orphan_reactions, 1);
    assert_eq!(
        s.orphans_skipped.get("reaction to a message not exported"),
        Some(&1)
    );
    let text = s.to_string();
    assert!(
        text.contains("messages without chat:  6: 1 into conversations, 3 into _unfiled/ (3 folders), 1 reactions, 1 skipped (reaction to a message not exported: 1)"),
        "{text}"
    );

    let before = tree(&fx.vault());
    let again = run(&fx);
    assert_eq!(again.year_files_written, 0);
    assert_eq!(again.unresolved_handles, s.unresolved_handles);
    assert_eq!(tree(&fx.vault()), before);
}

#[test]
fn snapshot_counts_offloaded_attachments_before_copying() {
    let fx = build();
    let s = snapshot::snapshot(&fx.messages(), &fx.address_book(), &fx.snap()).unwrap();
    assert_eq!(
        s.attachments,
        snapshot::AttachmentCounts {
            on_disk: 1,
            offloaded: 1,
            missing: 1
        }
    );

    let out = Command::new(env!("CARGO_BIN_EXE_imessage-md"))
        .args(["snapshot", "--out"])
        .arg(fx.root.join("snap2"))
        .arg("--messages")
        .arg(fx.messages())
        .arg("--address-book")
        .arg(fx.address_book())
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    let counts = stdout.find("attachments:       1 on disk, 1 in iCloud only, 1 missing\n");
    let files = stdout.find("files:");
    assert!(counts.is_some() && counts < files, "{stdout}");
    assert!(
        stdout.contains("README, \"Attachments in iCloud\""),
        "{stdout}"
    );
}

#[test]
fn frontmatter_is_valid_yaml_with_participants_and_guid() {
    let fx = build();
    run(&fx);
    for rel in ["Alice Example/2024.md", "Trip/2024.md"] {
        let text = read(&fx, rel);
        let body = text.strip_prefix("---\n").unwrap();
        let (front, _) = body.split_once("\n---\n").unwrap();
        let docs = yaml_rust2::YamlLoader::load_from_str(front).unwrap();
        let doc = &docs[0];
        assert_eq!(doc["year"].as_i64(), Some(2024));
        assert!(
            doc["chat_guids"][0]
                .as_str()
                .unwrap()
                .starts_with("iMessage;")
        );
        assert!(doc["participants"][0]["handle"].as_str().is_some());
    }
    let trip = read(&fx, "Trip/2024.md");
    let front = trip
        .split("\n---\n")
        .next()
        .unwrap()
        .trim_start_matches("---\n");
    let doc = &yaml_rust2::YamlLoader::load_from_str(front).unwrap()[0];
    let names: Vec<&str> = doc["participants"]
        .as_vec()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["+15550109999", "Alice Example", "Bob"]);
    assert_eq!(doc["group_name"].as_str(), Some("Trip"));
}

#[test]
fn rerun_is_byte_identical_and_only_touches_changed_years() {
    let fx = build();
    run(&fx);
    let before = tree(&fx.vault());

    let s = run(&fx);
    assert_eq!(s.year_files_written, 0);
    assert_eq!(s.unresolved_handles, 1);
    assert_eq!((s.attachments_copied, s.attachments_skipped), (0, 1));
    assert_eq!(tree(&fx.vault()), before);

    let y2023 = fx.vault().join("Alice Example/2023.md");
    let mtime_2023 = fs::metadata(&y2023).unwrap().modified().unwrap();
    insert(
        &fx.db(),
        Msg {
            rowid: 20,
            chat: 1,
            handle: 1,
            unix: T2024 + 3600,
            text: Some("later"),
            ..Default::default()
        },
    );
    let s = run(&fx);
    assert_eq!(s.year_files_written, 1);
    assert_eq!(
        fs::metadata(&y2023).unwrap().modified().unwrap(),
        mtime_2023
    );
    assert!(read(&fx, "Alice Example/2024.md").contains("**Alice Example** 01:05\nlater\n"));
}

#[test]
fn folder_names_stay_stable_when_contacts_change() {
    let fx = build();
    run(&fx);
    let ab = Connection::open(fx.address_book().join("AddressBook-v22.abcddb")).unwrap();
    ab.execute(
        "UPDATE ZABCDRECORD SET ZFIRSTNAME = 'Alicia' WHERE Z_PK = 2",
        [],
    )
    .unwrap();
    drop(ab);
    run(&fx);
    assert!(fx.vault().join("Alice Example/2024.md").is_file());
    assert!(!fx.vault().join("Alicia Example").exists());
    assert!(read(&fx, "Alice Example/2024.md").contains("**Alicia Example**"));
}

#[test]
fn cli_refuses_paths_inside_a_git_work_tree() {
    let fx = build();
    let repo = fx.root.join("repo");
    fs::create_dir_all(repo.join(".git")).unwrap();
    let bin = env!("CARGO_BIN_EXE_imessage-md");

    let out = Command::new(bin)
        .args(["snapshot", "--out"])
        .arg(repo.join("snap"))
        .arg("--messages")
        .arg(fx.messages())
        .arg("--address-book")
        .arg(fx.address_book())
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("git work tree"));
    assert!(!repo.join("snap").exists());

    snapshot::snapshot(&fx.messages(), &fx.address_book(), &fx.snap()).unwrap();
    let out = Command::new(bin)
        .args(["export", "--snapshot"])
        .arg(fx.snap())
        .arg("--out")
        .arg(repo.join("vault"))
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("git work tree"));
    assert!(!repo.join("vault").exists());

    let out = Command::new(bin)
        .args(["export", "--utc", "--snapshot"])
        .arg(fx.snap())
        .arg("--out")
        .arg(fx.vault())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("conversations:          4"));
}
