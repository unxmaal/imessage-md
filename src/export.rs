use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use imessage_database::{
    chrono::{DateTime, Datelike, Local, NaiveDateTime, Utc},
    message_types::{
        app::AppMessage,
        edited::EditStatus,
        url::URLMessage,
        variants::{
            Announcement, BalloonProvider, CustomBalloon, Tapback, TapbackAction, URLOverride,
            Variant,
        },
    },
    tables::{
        attachment::{Attachment, MediaType},
        capabilities::Capabilities,
        chat::Chat,
        chat_handle::ChatToHandle,
        handle::{Handle, HandleGroups},
        messages::{
            Message,
            models::{BubbleComponent, GroupAction},
        },
        table::get_connection,
    },
    util::{plist::parse_ns_keyed_archiver, query_context::QueryContext},
};
use rusqlite::Connection;

use crate::{
    contacts::Contacts,
    labels::Labels,
    snapshot::{CHAT_DB, CopyStats, copy_if_changed, is_offloaded, transfer_states},
};

pub const STATE_FILE: &str = ".imessage-md-state.tsv";
pub const ATTACHMENT_DIR: &str = "attachments";
pub const UNFILED_DIR: &str = "_unfiled";
pub const FILTERED_DIR: &str = "_filtered";
pub const REVIEW_DIR: &str = "_review";
const MAX_GROUP_NAMES: usize = 4;
const REPLY_PREVIEW_CHARS: usize = 80;

#[derive(Clone, Copy, Debug)]
pub enum Zone {
    Local,
    Utc,
}

impl Zone {
    fn naive(self, at: DateTime<Utc>) -> NaiveDateTime {
        match self {
            Zone::Local => at.with_timezone(&Local).naive_local(),
            Zone::Utc => at.naive_utc(),
        }
    }
}

#[derive(Debug, Default)]
pub struct Summary {
    pub conversations: usize,
    pub messages: usize,
    pub year_files_written: usize,
    pub year_files_unchanged: usize,
    pub attachments_copied: u64,
    pub attachments_skipped: u64,
    pub attachments_offloaded: u64,
    pub attachments_missing: u64,
    pub unresolved_handles: usize,
    pub messages_without_chat: usize,
    pub orphans_in_conversations: usize,
    pub orphans_unfiled: usize,
    pub unfiled_folders: usize,
    pub orphan_reactions: usize,
    pub orphans_skipped: BTreeMap<&'static str, usize>,
    pub decode_failures: usize,
    pub filtered: BTreeMap<String, usize>,
    pub folders_moved: usize,
}

impl std::fmt::Display for Summary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "conversations:          {}", self.conversations)?;
        writeln!(f, "messages:               {}", self.messages)?;
        writeln!(
            f,
            "year files:             {} written, {} unchanged",
            self.year_files_written, self.year_files_unchanged
        )?;
        writeln!(
            f,
            "attachments:            {} copied, {} already present, {} in iCloud only, {} missing",
            self.attachments_copied,
            self.attachments_skipped,
            self.attachments_offloaded,
            self.attachments_missing
        )?;
        writeln!(f, "unresolved handles:     {}", self.unresolved_handles)?;
        let skipped: usize = self.orphans_skipped.values().sum();
        write!(
            f,
            "messages without chat:  {}: {} into conversations, {} into {UNFILED_DIR}/ ({} folders), {} reactions, {} skipped",
            self.messages_without_chat,
            self.orphans_in_conversations,
            self.orphans_unfiled,
            self.unfiled_folders,
            self.orphan_reactions,
            skipped
        )?;
        if skipped > 0 {
            let reasons: Vec<String> = self
                .orphans_skipped
                .iter()
                .map(|(r, n)| format!("{r}: {n}"))
                .collect();
            write!(f, " ({})", reasons.join(", "))?;
        }
        writeln!(f)?;
        if !self.filtered.is_empty() || self.folders_moved > 0 {
            let cats: Vec<String> = self
                .filtered
                .iter()
                .map(|(c, n)| format!("{c}: {n}"))
                .collect();
            let cats = if cats.is_empty() {
                String::new()
            } else {
                format!(" ({})", cats.join(", "))
            };
            writeln!(
                f,
                "filtered:               {} into {FILTERED_DIR}/{cats}, {} folders moved",
                self.filtered.values().sum::<usize>(),
                self.folders_moved
            )?;
        }
        write!(f, "undecodable rows:       {}", self.decode_failures)
    }
}

/// Filesystem- and wikilink-safe name, at most `max` bytes.
pub fn sanitize(name: &str, max: usize) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        let bad = c.is_control() || "/\\:*?\"<>|[]#^".contains(c);
        out.push(if bad { '_' } else { c });
    }
    let mut out = out.trim().trim_matches('.').trim().to_string();
    if out.len() > max {
        let mut cut = max;
        while !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
        out = out.trim_end().to_string();
    }
    if out.is_empty() {
        "Unknown".to_string()
    } else {
        out
    }
}

/// YAML double-quoted scalar.
pub fn yaml_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20
                || c == '\u{7f}'
                || c == '\u{85}'
                || c == '\u{2028}'
                || c == '\u{2029}'
                || c == '\u{feff}' =>
            {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Escape a line of message text so Markdown does not read it as structure.
pub fn escape_line(line: &str) -> String {
    let trimmed = line.trim_start();
    let indent = &line[..line.len() - trimmed.len()];
    let mut out = String::with_capacity(line.len() + 2);
    out.push_str(indent);
    match trimmed.chars().next() {
        Some(c) if "#>-+*=|`~".contains(c) => {
            out.push('\\');
        }
        Some(c) if c.is_ascii_digit() => {
            let digits = trimmed
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(trimmed.len());
            if trimmed[digits..].starts_with(". ") || trimmed[digits..].starts_with(") ") {
                out.push_str(&trimmed[..digits]);
                out.push('\\');
                out.push_str(&trimmed[digits..]);
                return out;
            }
        }
        _ => {}
    }
    out.push_str(trimmed);
    out
}

fn one_line(s: &str, max_chars: usize) -> String {
    let flat: String = s
        .replace('\u{FFFC}', "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if flat.chars().count() > max_chars {
        let mut cut: String = flat.chars().take(max_chars).collect();
        cut.push('…');
        cut
    } else {
        flat
    }
}

/// Map a stored attachment path onto the snapshot copy; `None` when it lives elsewhere.
pub fn snapshot_attachment_path(snapshot: &Path, stored: &str) -> Option<PathBuf> {
    const MARK: &str = "Library/Messages/";
    let idx = stored.find(MARK)?;
    let rest = &stored[idx + MARK.len()..];
    if rest.split('/').any(|p| p == "..") {
        return None;
    }
    Some(snapshot.join(rest))
}

fn is_embeddable(att: &Attachment, name: &str) -> bool {
    match att.mime_type() {
        MediaType::Image(_) | MediaType::Video(_) => true,
        MediaType::Unknown | MediaType::Other(_) => {
            let ext = name.rsplit('.').next().unwrap_or("").to_lowercase();
            matches!(
                ext.as_str(),
                "jpg" | "jpeg" | "png" | "gif" | "heic" | "webp" | "mov" | "mp4" | "m4v"
            )
        }
        _ => false,
    }
}

fn tapback_label(t: &Tapback) -> String {
    match t {
        Tapback::Loved => "❤️".into(),
        Tapback::Liked => "👍".into(),
        Tapback::Disliked => "👎".into(),
        Tapback::Laughed => "😂".into(),
        Tapback::Emphasized => "‼️".into(),
        Tapback::Questioned => "❓".into(),
        Tapback::Emoji(Some(e)) => (*e).to_string(),
        Tapback::Emoji(None) => "emoji".into(),
        Tapback::Sticker => "sticker".into(),
    }
}

struct Conversation {
    key: String,
    dir: String,
    guids: Vec<String>,
    service: String,
    display_name: Option<String>,
    identifier: String,
    handle_ids: BTreeSet<i32>,
    folder: String,
    entries: Vec<Entry>,
}

struct Entry {
    rowid: i32,
    guid: String,
    at: NaiveDateTime,
    kind: EntryKind,
}

enum EntryKind {
    Message {
        sender: String,
        from_me: bool,
        handle: Option<i32>,
        reply_to: Option<String>,
        lines: Vec<String>,
    },
    Event(String),
}

struct Reaction {
    at: NaiveDateTime,
    rowid: i32,
    text: String,
}

struct Pending {
    conv: usize,
    src: PathBuf,
    name: String,
    display: String,
}

struct Exporter<'a> {
    db: Connection,
    caps: Capabilities,
    snapshot: &'a Path,
    zone: Zone,
    contacts: &'a Contacts,
    handles: HashMap<i32, String>,
    unresolved: BTreeSet<i32>,
    transfer: HashMap<i32, i64>,
    offloaded: u64,
    missing: u64,
    pending: Vec<Pending>,
}

impl Exporter<'_> {
    fn handle_name(&mut self, handle_id: i32) -> String {
        match self.handles.get(&handle_id) {
            Some(h) => match self.contacts.name_for(h) {
                Some(n) => n.to_string(),
                None => {
                    self.unresolved.insert(handle_id);
                    h.clone()
                }
            },
            None => "Unknown".to_string(),
        }
    }

    fn sender(&mut self, msg: &Message) -> String {
        if msg.is_from_me() {
            return "Me".to_string();
        }
        match msg.handle_id {
            Some(id) if id != 0 => self.handle_name(id),
            _ => "Unknown".to_string(),
        }
    }

    fn app_text(&self, msg: &Message, balloon: &CustomBalloon) -> String {
        let fallback = || {
            msg.text
                .as_deref()
                .map(|t| t.replace('\u{FFFC}', "").trim().to_string())
                .filter(|t| !t.is_empty())
        };
        match balloon {
            CustomBalloon::Handwriting => return "*(handwritten message)*".into(),
            CustomBalloon::DigitalTouch => return "*(Digital Touch message)*".into(),
            CustomBalloon::Polls => return "*(poll)*".into(),
            _ => {}
        }
        let parsed = msg
            .payload_data(&self.db)
            .and_then(|p| parse_ns_keyed_archiver(&p).ok());
        let Some(parsed) = parsed else {
            return fallback().unwrap_or_else(|| "*(app message)*".into());
        };
        if let CustomBalloon::URL = balloon {
            if let Ok(URLOverride::Normal(URLMessage {
                title,
                url,
                original_url,
                ..
            })) = URLMessage::get_url_message_override(&parsed)
                && let Some(link) = url.or(original_url)
            {
                return match title.filter(|t| !t.trim().is_empty()) {
                    Some(t) => format!("[{}]({link})", one_line(t, 200).replace(['[', ']'], "")),
                    None => link.to_string(),
                };
            }
            return fallback().unwrap_or_else(|| "*(link)*".into());
        }
        let app = AppMessage::from_map(&parsed).ok();
        let label = app
            .as_ref()
            .and_then(|a| a.app_name)
            .map(str::to_string)
            .or_else(|| match balloon {
                CustomBalloon::ApplePay => Some("Apple Pay".into()),
                CustomBalloon::Fitness => Some("Fitness".into()),
                CustomBalloon::Slideshow => Some("Photos".into()),
                CustomBalloon::CheckIn => Some("Check In".into()),
                CustomBalloon::FindMy => Some("Find My".into()),
                CustomBalloon::Business => Some("Business Chat".into()),
                CustomBalloon::Application(id) => Some((*id).to_string()),
                _ => None,
            })
            .unwrap_or_else(|| "app".into());
        let mut parts: Vec<String> = Vec::new();
        if let Some(a) = &app {
            for p in [a.title, a.subtitle, a.caption, a.subcaption, a.ldtext]
                .into_iter()
                .flatten()
            {
                let p = one_line(p, 200);
                if !p.is_empty() && !parts.contains(&p) {
                    parts.push(p);
                }
            }
        }
        if parts.is_empty()
            && let Some(t) = fallback()
        {
            parts.push(one_line(&t, 200));
        }
        let mut out = format!("*({label})*");
        if !parts.is_empty() {
            out.push(' ');
            out.push_str(&parts.join(" — "));
        }
        if let Some(u) = app.as_ref().and_then(|a| a.url) {
            let _ = write!(out, " <{u}>");
        }
        out
    }

    fn body_text(&self, msg: &Message) -> Vec<String> {
        let mut texts = Vec::new();
        let variant = msg.variant();
        for (i, comp) in msg.components.iter().enumerate() {
            match comp {
                BubbleComponent::Run(ranges) => {
                    let part = msg.edited_parts.as_ref().and_then(|e| e.part(i));
                    if let Some(p) = part
                        && matches!(p.status, EditStatus::Edited)
                        && let (Some(first), Some(last)) =
                            (p.edit_history.first(), p.edit_history.last())
                    {
                        let mut t = last.text.replace('\u{FFFC}', "");
                        if p.edit_history.len() > 1 {
                            let _ =
                                write!(t, " *(edited; was: \"{}\")*", one_line(&first.text, 200));
                        } else {
                            t.push_str(" *(edited)*");
                        }
                        texts.push(t);
                        continue;
                    }
                    if let Some(p) = part
                        && matches!(p.status, EditStatus::Unsent)
                    {
                        texts.push("*(unsent)*".into());
                        continue;
                    }
                    let Some(full) = msg.text.as_deref() else {
                        continue;
                    };
                    let mut t = String::new();
                    for r in ranges.iter().filter(|r| r.attachment.is_none()) {
                        if let Some(s) = full.get(r.start..r.end) {
                            t.push_str(s);
                        }
                    }
                    let t = t.replace('\u{FFFC}', "");
                    if !t.trim().is_empty() {
                        texts.push(t);
                    }
                }
                BubbleComponent::App => {
                    let balloon = match &variant {
                        Variant::App(b) => Some(b),
                        _ => None,
                    };
                    match balloon {
                        Some(b) => texts.push(self.app_text(msg, b)),
                        None => texts.extend(msg.text.clone()),
                    }
                }
                BubbleComponent::Retracted => texts.push("*(unsent)*".into()),
            }
        }
        if msg.components.is_empty()
            && let Some(t) = msg.text.as_deref()
        {
            let t = t.replace('\u{FFFC}', "");
            if !t.trim().is_empty() {
                texts.push(t);
            }
        }
        texts
    }

    fn attachment_lines(&mut self, msg: &Message, conv: usize) -> Vec<String> {
        let mut lines = Vec::new();
        let atts = match Attachment::from_message(&self.db, msg, &self.caps) {
            Ok(a) => a,
            Err(e) => {
                eprintln!("warning: attachments for message {}: {e}", msg.rowid);
                return lines;
            }
        };
        for att in atts {
            let display = att
                .filename()
                .and_then(|f| f.rsplit('/').next())
                .unwrap_or("attachment")
                .to_string();
            let src = att
                .filename
                .as_deref()
                .and_then(|f| snapshot_attachment_path(self.snapshot, f))
                .filter(|p| p.is_file());
            let Some(src) = src else {
                if is_offloaded(&self.transfer, att.rowid) {
                    self.offloaded += 1;
                    lines.push(format!(
                        "*in iCloud, not downloaded: {}*",
                        one_line(&display, 200)
                    ));
                } else {
                    self.missing += 1;
                    lines.push(format!("*missing attachment: {}*", one_line(&display, 200)));
                }
                continue;
            };
            let name = format!("{}-{}", att.rowid, sanitize(&display, 120));
            let bang = if is_embeddable(&att, &name) { "!" } else { "" };
            lines.push(format!("{bang}[[{ATTACHMENT_DIR}/{name}]]"));
            self.pending.push(Pending {
                conv,
                src,
                name,
                display,
            });
        }
        lines
    }

    fn announcement(&mut self, who: &str, a: Announcement) -> String {
        match a {
            Announcement::FullyUnsent => format!("{who} unsent a message"),
            Announcement::AudioMessageKept => format!("{who} kept an audio message"),
            Announcement::GroupAction(g) => match g {
                GroupAction::ParticipantAdded(h) => {
                    format!("{who} added {}", self.handle_name(h))
                }
                GroupAction::ParticipantRemoved(h) => {
                    format!("{who} removed {}", self.handle_name(h))
                }
                GroupAction::NameChange(n) => {
                    format!("{who} named the conversation \"{}\"", one_line(n, 200))
                }
                GroupAction::ParticipantLeft => format!("{who} left the conversation"),
                GroupAction::GroupIconChanged => format!("{who} changed the group photo"),
                GroupAction::GroupIconRemoved => format!("{who} removed the group photo"),
                GroupAction::ChatBackgroundChanged => format!("{who} changed the background"),
                GroupAction::ChatBackgroundRemoved => format!("{who} removed the background"),
                GroupAction::PhoneNumberChanged(_) => format!("{who} changed their phone number"),
            },
        }
    }
}

pub fn load_state(out: &Path) -> Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    let path = out.join(STATE_FILE);
    if let Ok(text) = fs::read_to_string(&path) {
        for line in text.lines() {
            if let Some((k, v)) = line.split_once('\t') {
                map.insert(k.to_string(), v.to_string());
            }
        }
    }
    Ok(map)
}

fn save_state(out: &Path, state: &BTreeMap<String, String>) -> Result<()> {
    let mut text = String::new();
    for (k, v) in state {
        let _ = writeln!(text, "{k}\t{v}");
    }
    write_if_changed(&out.join(STATE_FILE), &text)?;
    Ok(())
}

/// Write `content` unless the file already holds exactly these bytes.
fn write_if_changed(path: &Path, content: &str) -> Result<bool> {
    if fs::read(path).ok().as_deref() == Some(content.as_bytes()) {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("md.partial");
    fs::write(&tmp, content)?;
    fs::rename(&tmp, path)?;
    Ok(true)
}

fn render_year(
    conv: &Conversation,
    year: i32,
    entries: &[&Entry],
    previews: &HashMap<String, (String, String)>,
    reactions: &HashMap<String, Vec<Reaction>>,
    participants: &[(String, String)],
) -> String {
    let mut s = String::new();
    s.push_str("---\n");
    let title = conv.folder.rsplit('/').next().unwrap_or(&conv.folder);
    let _ = writeln!(s, "title: {}", yaml_str(title));
    if let Some(n) = &conv.display_name {
        let _ = writeln!(s, "group_name: {}", yaml_str(n));
    }
    let _ = writeln!(s, "year: {year}");
    let _ = writeln!(s, "service: {}", yaml_str(&conv.service));
    s.push_str(if conv.guids.is_empty() {
        "chat_guids: []\n"
    } else {
        "chat_guids:\n"
    });
    for g in &conv.guids {
        let _ = writeln!(s, "  - {}", yaml_str(g));
    }
    if participants.is_empty() {
        s.push_str("participants: []\n");
    } else {
        s.push_str("participants:\n");
        for (name, handle) in participants {
            let _ = writeln!(s, "  - name: {}", yaml_str(name));
            let _ = writeln!(s, "    handle: {}", yaml_str(handle));
        }
    }
    let count = entries
        .iter()
        .filter(|e| matches!(e.kind, EntryKind::Message { .. }))
        .count();
    let _ = writeln!(s, "messages: {count}");
    s.push_str("---\n");

    let mut day = None;
    for e in entries {
        let d = e.at.date();
        if day != Some(d) {
            let _ = write!(s, "\n## {}\n", d.format("%Y-%m-%d"));
            day = Some(d);
        }
        let time = e.at.format("%H:%M");
        match &e.kind {
            EntryKind::Event(text) => {
                let _ = write!(s, "\n*{time} {}*\n", text.replace('*', "\\*"));
            }
            EntryKind::Message {
                sender,
                reply_to,
                lines,
                ..
            } => {
                let _ = write!(s, "\n**{}** {time}\n", sender.replace('*', "\\*"));
                if let Some(parent) = reply_to {
                    match previews.get(parent) {
                        Some((who, text)) => {
                            let _ = writeln!(
                                s,
                                "> Replying to **{}**: {}",
                                who.replace('*', "\\*"),
                                escape_line(text)
                            );
                        }
                        None => s.push_str("> Replying to an earlier message\n"),
                    }
                }
                for l in lines {
                    s.push_str(l);
                    s.push('\n');
                }
                if let Some(rs) = reactions.get(&e.guid) {
                    let joined: Vec<&str> = rs.iter().map(|r| r.text.as_str()).collect();
                    let _ = writeln!(s, "*Reactions: {}*", joined.join(", "));
                }
            }
        }
    }
    s
}

fn folder_base(display: Option<&str>, names: &[String], identifier: &str) -> String {
    if let Some(d) = display {
        return sanitize(d, 100);
    }
    if names.is_empty() {
        return sanitize(identifier, 100);
    }
    let mut shown: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .take(MAX_GROUP_NAMES)
        .collect();
    let extra = names.len().saturating_sub(MAX_GROUP_NAMES);
    let more;
    if extra > 0 {
        more = format!("+{extra}");
        shown.push(&more);
    }
    sanitize(&shown.join(", "), 100)
}

pub fn export(snapshot: &Path, out: &Path, zone: Zone) -> Result<Summary> {
    let contacts = Contacts::load_snapshot(snapshot)?;
    export_with(snapshot, out, zone, &contacts, None)
}

/// Categories to move under `_filtered/`, and the labels that say which conversation is which.
pub struct Filter {
    pub hide: BTreeSet<String>,
    pub labels: Labels,
}

struct Collected<'a> {
    ex: Exporter<'a>,
    convs: Vec<Conversation>,
    previews: HashMap<String, (String, String)>,
    reactions: HashMap<String, Vec<Reaction>>,
    state: BTreeMap<String, String>,
    summary: Summary,
}

/// One exported conversation as `classify` sees it.
pub struct ConvView {
    pub key: String,
    pub guids: Vec<String>,
    pub folder: String,
    pub group: bool,
    pub handles: Vec<String>,
    pub messages: Vec<MsgView>,
    pub entries: usize,
    pub last_rowid: i32,
}

pub struct MsgView {
    pub from_me: bool,
    pub handle: Option<String>,
    pub lines: Vec<String>,
}

/// Conversations as `export` would write them; folder names come from `vault`'s state file when given.
pub fn conversations(
    snapshot: &Path,
    vault: Option<&Path>,
    contacts: &Contacts,
) -> Result<Vec<ConvView>> {
    let c = collect(snapshot, vault, Zone::Utc, contacts)?;
    let handles = &c.ex.handles;
    let mut out = Vec::new();
    for mut conv in c.convs {
        if conv.entries.is_empty() {
            continue;
        }
        conv.entries.sort_by_key(|e| (e.at, e.rowid));
        let messages = conv
            .entries
            .iter()
            .filter_map(|e| match &e.kind {
                EntryKind::Message {
                    from_me,
                    handle,
                    lines,
                    ..
                } => Some(MsgView {
                    from_me: *from_me,
                    handle: handle.and_then(|h| handles.get(&h).cloned()),
                    lines: lines.clone(),
                }),
                EntryKind::Event(_) => None,
            })
            .collect();
        out.push(ConvView {
            key: conv.key,
            group: conv.display_name.is_some() || conv.handle_ids.len() > 1,
            handles: conv
                .handle_ids
                .iter()
                .filter_map(|h| handles.get(h).cloned())
                .collect(),
            guids: conv.guids,
            folder: conv.folder,
            entries: conv.entries.len(),
            last_rowid: conv.entries.iter().map(|e| e.rowid).max().unwrap_or(0),
            messages,
        });
    }
    Ok(out)
}

/// Move `folder` to `dir` when it sits at another known place (top level or any `_filtered/<category>/`).
fn relocate(out: &Path, folder: &str, dir: &str) -> Result<bool> {
    let dst = out.join(dir);
    if dst.exists() {
        return Ok(false);
    }
    let mut candidates = vec![out.join(folder)];
    if let Ok(cats) = fs::read_dir(out.join(FILTERED_DIR)) {
        let mut cats: Vec<PathBuf> = cats.flatten().map(|e| e.path()).collect();
        cats.sort();
        candidates.extend(cats.into_iter().map(|c| c.join(folder)));
    }
    let Some(src) = candidates.into_iter().find(|c| c.is_dir()) else {
        return Ok(false);
    };
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::rename(&src, &dst)
        .with_context(|| format!("moving {} to {}", src.display(), dst.display()))?;
    let filtered = out.join(FILTERED_DIR);
    let mut up = src.parent();
    while let Some(d) = up {
        if !d.starts_with(&filtered) || fs::remove_dir(d).is_err() {
            break;
        }
        up = d.parent();
    }
    Ok(true)
}

pub fn export_with(
    snapshot: &Path,
    out: &Path,
    zone: Zone,
    contacts: &Contacts,
    filter: Option<&Filter>,
) -> Result<Summary> {
    fs::create_dir_all(out)?;
    let Collected {
        mut ex,
        mut convs,
        previews,
        reactions,
        state,
        mut summary,
    } = collect(snapshot, Some(out), zone, contacts)?;

    for conv in &mut convs {
        if conv.entries.is_empty() {
            continue;
        }
        let category = filter.and_then(|f| {
            f.labels
                .category_of(&conv.key, &conv.guids)
                .filter(|c| f.hide.contains(*c))
        });
        conv.dir = match category {
            Some(c) => {
                *summary.filtered.entry(c.to_string()).or_default() += 1;
                format!("{FILTERED_DIR}/{c}/{}", conv.folder)
            }
            None => conv.folder.clone(),
        };
        if relocate(out, &conv.folder, &conv.dir)? {
            summary.folders_moved += 1;
        }
    }

    let mut copy = CopyStats::default();
    let mut failed: HashMap<usize, HashMap<String, String>> = HashMap::new();
    for p in std::mem::take(&mut ex.pending) {
        let dst = out
            .join(&convs[p.conv].dir)
            .join(ATTACHMENT_DIR)
            .join(&p.name);
        if let Err(e) = copy_if_changed(&p.src, &dst, &mut copy) {
            eprintln!("warning: {e:#}");
            ex.missing += 1;
            failed.entry(p.conv).or_default().insert(
                p.name,
                format!("*missing attachment: {}*", one_line(&p.display, 200)),
            );
        }
    }
    let prefix = format!("[[{ATTACHMENT_DIR}/");
    for (i, names) in failed {
        for e in &mut convs[i].entries {
            if let EntryKind::Message { lines, .. } = &mut e.kind {
                for l in lines.iter_mut() {
                    let name = l
                        .trim_start_matches('!')
                        .strip_prefix(&prefix)
                        .and_then(|r| r.strip_suffix("]]"));
                    if let Some(text) = name.and_then(|n| names.get(n)) {
                        *l = text.clone();
                    }
                }
            }
        }
    }

    for conv in &mut convs {
        if conv.entries.is_empty() {
            continue;
        }
        conv.entries.sort_by_key(|e| (e.at, e.rowid));
        summary.conversations += 1;
        for h in &conv.handle_ids {
            ex.handle_name(*h);
        }
        let mut participants: Vec<(String, String)> = conv
            .handle_ids
            .iter()
            .filter_map(|h| {
                let handle = ex.handles.get(h)?.clone();
                let name = contacts.name_for(&handle).unwrap_or(&handle).to_string();
                Some((name, handle))
            })
            .collect();
        participants.sort();
        participants.dedup();
        let mut by_year: BTreeMap<i32, Vec<&Entry>> = BTreeMap::new();
        for e in &conv.entries {
            by_year.entry(e.at.year()).or_default().push(e);
        }
        for (year, entries) in &by_year {
            summary.messages += entries
                .iter()
                .filter(|e| matches!(e.kind, EntryKind::Message { .. }))
                .count();
            let text = render_year(conv, *year, entries, &previews, &reactions, &participants);
            let path = out.join(&conv.dir).join(format!("{year}.md"));
            if write_if_changed(&path, &text)? {
                summary.year_files_written += 1;
            } else {
                summary.year_files_unchanged += 1;
            }
        }
    }
    save_state(out, &state)?;

    summary.attachments_copied = copy.copied;
    summary.attachments_skipped = copy.skipped;
    summary.attachments_offloaded = ex.offloaded;
    summary.attachments_missing = ex.missing;
    summary.unresolved_handles = ex.unresolved.len();
    Ok(summary)
}

fn collect<'a>(
    snapshot: &'a Path,
    out: Option<&Path>,
    zone: Zone,
    contacts: &'a Contacts,
) -> Result<Collected<'a>> {
    let db_path = snapshot.join(CHAT_DB);
    let db = get_connection(&db_path)
        .map_err(|e| anyhow::anyhow!("{e}"))
        .with_context(|| format!("opening {}", db_path.display()))?;
    let caps = Capabilities::determine(&db).map_err(|e| anyhow::anyhow!("{e}"))?;

    let chats = Chat::by_rowid(&db).map_err(|e| anyhow::anyhow!("{e}"))?;
    let mut chat_guids: HashMap<i32, String> = HashMap::new();
    {
        let mut stmt = db.prepare("SELECT ROWID, guid FROM chat")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            chat_guids.insert(
                r.get(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            );
        }
    }
    let participants =
        ChatToHandle::participants_by_chat(&db).map_err(|e| anyhow::anyhow!("{e}"))?;
    let handle_rows = Handle::load(&db).map_err(|e| anyhow::anyhow!("{e}"))?;
    let groups = HandleGroups::from_rows(&handle_rows).finalize();
    let handles: HashMap<i32, String> = handle_rows.into_iter().map(|h| (h.rowid, h.id)).collect();
    let lookup = ChatToHandle::get_chat_lookup_map(&db).unwrap_or_default();
    let dedup = ChatToHandle::dedupe(&participants, &lookup, &groups, &chats);

    let transfer = transfer_states(&db);
    let mut ex = Exporter {
        db,
        caps,
        snapshot,
        zone,
        contacts,
        handles,
        unresolved: BTreeSet::new(),
        transfer,
        offloaded: 0,
        missing: 0,
        pending: Vec::new(),
    };

    // Group chat rows into conversations.
    let mut by_key: BTreeMap<String, Vec<i32>> = BTreeMap::new();
    let mut chat_ids: Vec<i32> = chats.keys().copied().collect();
    chat_ids.sort_unstable();
    for id in chat_ids {
        let key = match dedup.get(&id) {
            Some(d) => format!("d{d}"),
            None => format!("c{id}"),
        };
        by_key.entry(key).or_default().push(id);
    }
    let mut convs: Vec<Conversation> = Vec::new();
    let mut conv_of_chat: HashMap<i32, usize> = HashMap::new();
    for members in by_key.into_values() {
        let mut guids: Vec<String> = members
            .iter()
            .filter_map(|m| chat_guids.get(m).cloned())
            .filter(|g| !g.is_empty())
            .collect();
        guids.sort();
        guids.dedup();
        let first = &chats[&members[0]];
        let display_name = members
            .iter()
            .filter_map(|m| chats[m].display_name())
            .next()
            .map(str::to_string);
        let mut services: BTreeSet<String> = BTreeSet::new();
        let mut handle_ids = BTreeSet::new();
        for m in &members {
            services.insert(chats[m].service().to_string());
            if let Some(p) = participants.get(m) {
                handle_ids.extend(p.iter().copied());
            }
        }
        let idx = convs.len();
        for m in &members {
            conv_of_chat.insert(*m, idx);
        }
        convs.push(Conversation {
            key: guids
                .first()
                .cloned()
                .unwrap_or_else(|| format!("chat:{}", first.chat_identifier)),
            dir: String::new(),
            identifier: first.chat_identifier.clone(),
            guids,
            service: services.into_iter().collect::<Vec<_>>().join(", "),
            display_name,
            handle_ids,
            folder: String::new(),
            entries: Vec::new(),
        });
    }

    // Stable folder names: reuse the state file's choice for any known chat guid.
    let mut state = match out {
        Some(o) => load_state(o)?,
        None => BTreeMap::new(),
    };
    let mut taken: HashSet<String> = state.values().map(|v| v.to_lowercase()).collect();
    if let Some(Ok(entries)) = out.map(fs::read_dir) {
        for e in entries.flatten() {
            if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                taken.insert(e.file_name().to_string_lossy().to_lowercase());
            }
        }
    }
    for reserved in [UNFILED_DIR, FILTERED_DIR, REVIEW_DIR] {
        taken.insert(reserved.to_lowercase());
    }
    let mut order: Vec<usize> = (0..convs.len()).collect();
    order.sort_by(|a, b| convs[*a].guids.cmp(&convs[*b].guids));
    for idx in order {
        let known = convs[idx].guids.iter().find_map(|g| state.get(g).cloned());
        let folder = match known {
            Some(f) => f,
            None => {
                let mut names: Vec<String> = convs[idx]
                    .handle_ids
                    .clone()
                    .into_iter()
                    .map(|h| ex.handle_name(h))
                    .collect();
                names.sort();
                names.dedup();
                let base = folder_base(
                    convs[idx].display_name.as_deref(),
                    &names,
                    &convs[idx].identifier,
                );
                let mut name = base.clone();
                let mut n = 2;
                while taken.contains(&name.to_lowercase()) {
                    name = format!("{base} ({n})");
                    n += 1;
                }
                taken.insert(name.to_lowercase());
                name
            }
        };
        for g in &convs[idx].guids {
            state.insert(g.clone(), folder.clone());
        }
        convs[idx].folder = folder;
    }

    let mut one_to_one: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, c) in convs.iter().enumerate() {
        let hs: BTreeSet<&String> = c
            .handle_ids
            .iter()
            .filter_map(|h| ex.handles.get(h))
            .collect();
        if c.display_name.is_none() && hs.len() == 1 {
            one_to_one
                .entry(hs.into_iter().next().unwrap().clone())
                .or_default()
                .push(i);
        }
    }
    let unfiled_prefix = format!("{UNFILED_DIR}/");
    let mut unfiled_taken: HashSet<String> = state
        .values()
        .filter_map(|v| v.strip_prefix(&unfiled_prefix))
        .map(str::to_lowercase)
        .collect();
    if let Some(Ok(entries)) = out.map(|o| fs::read_dir(o.join(UNFILED_DIR))) {
        for e in entries.flatten() {
            unfiled_taken.insert(e.file_name().to_string_lossy().to_lowercase());
        }
    }
    let mut unfiled: HashMap<String, usize> = HashMap::new();
    let mut unfiled_services: HashMap<usize, BTreeSet<String>> = HashMap::new();
    let mut orphan_seen: HashSet<i32> = HashSet::new();
    let mut tapback_seen: HashSet<i32> = HashSet::new();
    let mut orphan_targets: Vec<String> = Vec::new();

    // Count only handles seen in exported conversations, not ones named while allocating folders.
    ex.unresolved.clear();
    let mut summary = Summary::default();
    let mut previews: HashMap<String, (String, String)> = HashMap::new();
    let mut reactions: HashMap<String, Vec<Reaction>> = HashMap::new();
    let mut seen: HashSet<(usize, i32)> = HashSet::new();
    let context = QueryContext::default();
    {
        let db = Connection::open_with_flags(
            &db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let mut stmt =
            Message::stream_rows(&db, &ex.caps, &context).map_err(|e| anyhow::anyhow!("{e}"))?;
        let rows = Message::rows(&mut stmt, []).map_err(|e| anyhow::anyhow!("{e}"))?;
        for row in rows {
            let msg = match row {
                Ok(m) => m,
                Err(e) => {
                    summary.decode_failures += 1;
                    eprintln!("warning: skipping undecodable message row: {e}");
                    continue;
                }
            };
            let chat_conv = msg.chat_rowid().and_then(|c| conv_of_chat.get(&c).copied());
            let orphan = chat_conv.is_none();
            if orphan {
                if !orphan_seen.insert(msg.rowid) {
                    continue;
                }
                summary.messages_without_chat += 1;
            }
            let at = ex.zone.naive(msg.date().unwrap_or_default());

            if let Variant::Tapback(_, action, tapback) = msg.variant() {
                if !tapback_seen.insert(msg.rowid) {
                    continue;
                }
                let target = msg.clean_associated_guid().map(|(_, t)| t.to_string());
                match target {
                    Some(target) if action == TapbackAction::Added => {
                        let who = ex.sender(&msg);
                        if orphan {
                            summary.orphan_reactions += 1;
                            orphan_targets.push(target.clone());
                        }
                        reactions.entry(target).or_default().push(Reaction {
                            at,
                            rowid: msg.rowid,
                            text: format!("{} {who}", tapback_label(&tapback)),
                        });
                    }
                    _ if orphan => {
                        *summary
                            .orphans_skipped
                            .entry("tapback removal")
                            .or_default() += 1;
                    }
                    _ => {}
                }
                continue;
            }
            if matches!(msg.variant(), Variant::Vote | Variant::PollUpdate) {
                if orphan {
                    *summary.orphans_skipped.entry("poll vote").or_default() += 1;
                }
                continue;
            }
            let conv_idx = match chat_conv {
                Some(i) => i,
                None => {
                    let is_event = msg.item_type != 0
                        || msg.get_announcement().is_some()
                        || msg.shared_location_kind().is_some()
                        || matches!(msg.variant(), Variant::SharePlay);
                    let handle = msg
                        .handle_id
                        .filter(|h| *h != 0)
                        .and_then(|h| ex.handles.get(&h).cloned());
                    let home = handle
                        .as_ref()
                        .filter(|_| !is_event)
                        .and_then(|h| one_to_one.get(h))
                        .filter(|v| v.len() == 1)
                        .map(|v| v[0]);
                    match home {
                        Some(i) => {
                            summary.orphans_in_conversations += 1;
                            i
                        }
                        None => {
                            let handle = handle.unwrap_or_default();
                            let i = match unfiled.get(&handle) {
                                Some(i) => *i,
                                None => {
                                    let key = format!("{UNFILED_DIR}:{handle}");
                                    let folder = match state.get(&key) {
                                        Some(f) => f.clone(),
                                        None => {
                                            let name = if handle.is_empty() {
                                                "Unknown"
                                            } else {
                                                contacts.name_for(&handle).unwrap_or(&handle)
                                            };
                                            let base = sanitize(name, 100);
                                            let mut leaf = base.clone();
                                            let mut n = 2;
                                            while unfiled_taken.contains(&leaf.to_lowercase()) {
                                                leaf = format!("{base} ({n})");
                                                n += 1;
                                            }
                                            unfiled_taken.insert(leaf.to_lowercase());
                                            let f = format!("{unfiled_prefix}{leaf}");
                                            state.insert(key, f.clone());
                                            f
                                        }
                                    };
                                    convs.push(Conversation {
                                        key: format!("{UNFILED_DIR}:{handle}"),
                                        dir: String::new(),
                                        guids: Vec::new(),
                                        service: String::new(),
                                        display_name: None,
                                        identifier: handle.clone(),
                                        handle_ids: BTreeSet::new(),
                                        folder,
                                        entries: Vec::new(),
                                    });
                                    unfiled.insert(handle, convs.len() - 1);
                                    convs.len() - 1
                                }
                            };
                            if let Some(h) = msg.handle_id.filter(|h| ex.handles.contains_key(h)) {
                                convs[i].handle_ids.insert(h);
                            }
                            if let Some(s) = msg.service.as_deref().filter(|s| !s.is_empty()) {
                                unfiled_services.entry(i).or_default().insert(s.to_string());
                            }
                            summary.orphans_unfiled += 1;
                            i
                        }
                    }
                }
            };
            if !seen.insert((conv_idx, msg.rowid)) {
                continue;
            }
            let who = ex.sender(&msg);

            let kind = if let Some(a) = msg.get_announcement() {
                EntryKind::Event(ex.announcement(&who, a))
            } else if let Some(kind) = msg.shared_location_kind() {
                use imessage_database::tables::messages::models::SharedLocation;
                EntryKind::Event(match kind {
                    SharedLocation::Started => format!("{who} started sharing location"),
                    SharedLocation::Stopped => format!("{who} stopped sharing location"),
                })
            } else if matches!(msg.variant(), Variant::SharePlay) {
                EntryKind::Event(format!("{who} started SharePlay"))
            } else {
                let mut lines = Vec::new();
                if let Some(subj) = msg.subject.as_deref().filter(|s| !s.trim().is_empty()) {
                    lines.push(format!("**Subject:** {}", one_line(subj, 500)));
                }
                let texts = ex.body_text(&msg);
                let preview = one_line(&texts.join(" "), REPLY_PREVIEW_CHARS);
                for t in &texts {
                    for l in t.lines() {
                        lines.push(if l.starts_with("*(") || l.starts_with('[') {
                            l.to_string()
                        } else {
                            escape_line(l)
                        });
                    }
                }
                let is_app = matches!(msg.variant(), Variant::App(CustomBalloon::URL));
                if !is_app {
                    lines.extend(ex.attachment_lines(&msg, conv_idx));
                }
                let preview = if preview.is_empty() && msg.has_attachments() {
                    "(attachment)".to_string()
                } else {
                    preview
                };
                previews.insert(msg.guid.clone(), (who.clone(), preview));
                EntryKind::Message {
                    sender: who,
                    from_me: msg.is_from_me(),
                    handle: msg.handle_id.filter(|h| *h != 0),
                    reply_to: msg.thread_originator_guid.clone(),
                    lines,
                }
            };
            convs[conv_idx].entries.push(Entry {
                rowid: msg.rowid,
                guid: msg.guid.clone(),
                at,
                kind,
            });
        }
    }
    for rs in reactions.values_mut() {
        rs.sort_by_key(|r| (r.at, r.rowid));
    }
    for (i, services) in unfiled_services {
        convs[i].service = services.into_iter().collect::<Vec<_>>().join(", ");
    }
    summary.unfiled_folders = unfiled.len();
    let rendered: HashSet<&str> = convs
        .iter()
        .flat_map(|c| c.entries.iter().map(|e| e.guid.as_str()))
        .collect();
    let lost = orphan_targets
        .iter()
        .filter(|t| !rendered.contains(t.as_str()))
        .count();
    if lost > 0 {
        summary.orphan_reactions -= lost;
        *summary
            .orphans_skipped
            .entry("reaction to a message not exported")
            .or_default() += lost;
    }

    Ok(Collected {
        ex,
        convs,
        previews,
        reactions,
        state,
        summary,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_strips_path_and_link_characters() {
        assert_eq!(sanitize("a/b:c|d[e]#f^g", 100), "a_b_c_d_e__f_g");
        assert_eq!(sanitize("  ..hidden.. ", 100), "hidden");
        assert_eq!(sanitize("", 100), "Unknown");
        assert_eq!(sanitize("ééé", 3), "é");
    }

    #[test]
    fn yaml_strings_escape_quotes_and_controls() {
        assert_eq!(yaml_str("a\"b\\c\nd\u{1}"), "\"a\\\"b\\\\c\\nd\\u0001\"");
    }

    #[test]
    fn escape_line_neutralises_markdown_structure() {
        assert_eq!(escape_line("# not a heading"), "\\# not a heading");
        assert_eq!(escape_line("---"), "\\---");
        assert_eq!(escape_line("> quote"), "\\> quote");
        assert_eq!(escape_line("1. item"), "1\\. item");
        assert_eq!(escape_line("10 apples"), "10 apples");
        assert_eq!(escape_line("plain"), "plain");
    }

    #[test]
    fn attachment_paths_map_into_snapshot_only() {
        let snap = Path::new("/snap");
        assert_eq!(
            snapshot_attachment_path(snap, "~/Library/Messages/Attachments/ab/01/X/a.jpg"),
            Some(PathBuf::from("/snap/Attachments/ab/01/X/a.jpg"))
        );
        assert_eq!(
            snapshot_attachment_path(snap, "/Users/x/Library/Messages/Attachments/a.jpg"),
            Some(PathBuf::from("/snap/Attachments/a.jpg"))
        );
        assert_eq!(snapshot_attachment_path(snap, "/var/folders/a.jpg"), None);
        assert_eq!(
            snapshot_attachment_path(snap, "~/Library/Messages/../../.ssh/id"),
            None
        );
    }

    #[test]
    fn folder_names_cap_long_groups() {
        let names: Vec<String> = ["A", "B", "C", "D", "E", "F"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(folder_base(None, &names, "x"), "A, B, C, D, +2");
        assert_eq!(folder_base(Some("Trip"), &names, "x"), "Trip");
        assert_eq!(folder_base(None, &[], "chat123"), "chat123");
    }
}
