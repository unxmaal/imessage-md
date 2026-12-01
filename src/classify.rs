use std::{
    collections::{BTreeMap, HashMap},
    io::{Read, Write},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use anyhow::Result;

use crate::{
    contacts::Contacts,
    export::ConvView,
    labels::{CATEGORIES, Labels, Row, UNDECIDED, canon},
};

const OPT_OUT: &[&str] = &[
    "reply stop",
    "text stop",
    "txt stop",
    "stop to end",
    "stop to opt",
    "stop to cancel",
    "stop to unsubscribe",
    "stop2end",
    "stop2quit",
    "to opt out",
    "to opt-out",
    "unsubscribe",
    "msg&data rates",
    "msg & data rates",
    "msg&data",
];

const SCAM: &[&str] = &[
    "gift card",
    "you have won",
    "you've won",
    "claim your prize",
    "claim your reward",
    "verify your account",
    "account has been suspended",
    "account is suspended",
    "account has been locked",
    "unpaid toll",
    "toll balance",
    "outstanding toll",
    "package could not be delivered",
    "could not deliver your package",
    "redelivery",
    "update your address",
    "wire transfer",
    "bitcoin",
    "investment opportunity",
    "work from home",
];

/// phone, short_code, email, business or unknown.
pub fn sender_kind(handle: &str) -> &'static str {
    let h = handle.trim();
    if h.starts_with("urn:") {
        return "business";
    }
    if h.contains('@') {
        return "email";
    }
    let digits = h.chars().filter(char::is_ascii_digit).count();
    let plain = h.chars().all(|c| c.is_ascii_digit());
    if plain && (1..=6).contains(&digits) {
        "short_code"
    } else if digits >= 7 {
        "phone"
    } else {
        "unknown"
    }
}

#[derive(Debug, PartialEq)]
pub struct Features {
    pub kind: &'static str,
    pub replied: bool,
    pub all_contacts: bool,
    pub messages: usize,
    pub links: f64,
    pub opt_out: bool,
    pub scam: bool,
}

pub fn features(conv: &ConvView, contacts: &Contacts) -> Features {
    let kind = if conv.group {
        "group"
    } else {
        conv.handles.first().map_or("unknown", |h| sender_kind(h))
    };
    let mut linked = 0;
    let mut opt_out = false;
    let mut scam = false;
    for m in &conv.messages {
        let text = m.lines.join("\n").to_lowercase();
        if text.contains("http://") || text.contains("https://") || text.contains("www.") {
            linked += 1;
        }
        opt_out |= OPT_OUT.iter().any(|p| text.contains(p));
        scam |= SCAM.iter().any(|p| text.contains(p));
    }
    let messages = conv.messages.len();
    Features {
        kind,
        replied: conv.messages.iter().any(|m| m.from_me),
        all_contacts: !conv.handles.is_empty()
            && conv.handles.iter().all(|h| contacts.name_for(h).is_some()),
        messages,
        links: if messages == 0 {
            0.0
        } else {
            linked as f64 / messages as f64
        },
        opt_out,
        scam,
    }
}

/// Rule name and category; `undecided` when no rule is sure.
pub fn rule(f: &Features) -> (&'static str, &'static str) {
    if f.replied {
        return ("replied", "personal");
    }
    if f.all_contacts {
        return ("contacts", "personal");
    }
    if matches!(f.kind, "short_code" | "business") {
        if f.scam {
            return ("scam_phrase", "spam");
        }
        if f.opt_out {
            return ("opt_out", "marketing");
        }
        return (f.kind, "automated");
    }
    ("none", UNDECIDED)
}

#[derive(Debug, Default)]
pub struct Summary {
    pub conversations: usize,
    pub new: usize,
    pub changed: usize,
    pub unchanged: usize,
    pub by_rule: BTreeMap<(String, String), usize>,
}

impl std::fmt::Display for Summary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(
            f,
            "conversations:  {} ({} new, {} with new messages, {} unchanged)",
            self.conversations, self.new, self.changed, self.unchanged
        )?;
        writeln!(f, "rule tier:")?;
        for ((cat, rule), n) in &self.by_rule {
            writeln!(f, "  {cat:<13} {rule:<12} {n}")?;
        }
        Ok(())
    }
}

/// Apply the rule tier. Rows whose conversation is unchanged keep their labels; human labels are never touched.
pub fn classify(convs: &[ConvView], contacts: &Contacts, labels: &mut Labels) -> Summary {
    let mut s = Summary::default();
    for conv in convs {
        s.conversations += 1;
        let mut row = match labels.find_key(&conv.key, &conv.guids) {
            Some(k) => labels.rows.remove(&k).unwrap_or_default(),
            None => Row::default(),
        };
        let fresh = row.key.is_empty();
        let same = !fresh && row.entries == conv.entries && row.last_rowid == conv.last_rowid;
        row.key = conv.key.clone();
        row.folder = conv.folder.clone();
        if same {
            s.unchanged += 1;
        } else {
            if fresh {
                s.new += 1;
            } else {
                s.changed += 1;
            }
            let f = features(conv, contacts);
            let (name, cat) = rule(&f);
            row.kind = f.kind.to_string();
            row.rule = name.to_string();
            row.rule_category = cat.to_string();
            row.links = f.links;
            row.model_category.clear();
            row.model_p = None;
            row.model_id.clear();
            row.entries = conv.entries;
            row.last_rowid = conv.last_rowid;
        }
        *s.by_rule
            .entry((row.rule_category.clone(), row.rule.clone()))
            .or_default() += 1;
        labels.rows.insert(row.key.clone(), row);
    }
    s
}

pub const MAX_MESSAGES: usize = 20;
const MAX_CHARS: usize = 500;

pub const QUESTION: &str = "Classify this text message conversation from the phone owner's Messages app. \
\"Me\" is the owner, \"Contact\" is someone in the owner's address book, \"Unknown-N\" is a number or address not in it. \
personal: a real person the owner knows or deals with directly (friends, family, colleagues, a tradesperson, a doctor's office texting from a person's number). \
automated: useful machine-sent messages the owner asked for (verification codes, delivery or order updates, appointment reminders, bank, utility or service alerts). \
marketing: promotions, sales, newsletters, political or charity fundraising. \
spam: unsolicited scams or junk (phishing, fake delivery or toll notices, prize, crypto, loan or job offers, unsolicited group blasts). \
wrong_number: a real person who meant to text someone else.";

pub fn schema() -> String {
    serde_json::json!({
        "category": {
            "type": "enum",
            "choices": CATEGORIES,
            "description": "personal, automated, marketing, spam or wrong_number, as defined in the question",
        }
    })
    .to_string()
}

fn is_attachment(line: &str) -> bool {
    line.starts_with("![[attachments/")
        || line.starts_with("[[attachments/")
        || line.starts_with("*in iCloud, not downloaded:")
        || line.starts_with("*missing attachment:")
}

/// The first messages as plain text, senders reduced to Me / Contact / Unknown-<n>.
pub fn transcript(conv: &ConvView, contacts: &Contacts) -> String {
    let mut unknown: HashMap<&str, usize> = HashMap::new();
    let mut out = String::new();
    for m in conv.messages.iter().take(MAX_MESSAGES) {
        let who = if m.from_me {
            "Me".to_string()
        } else {
            match m.handle.as_deref() {
                Some(h) if contacts.name_for(h).is_some() => "Contact".to_string(),
                Some(h) => {
                    let next = unknown.len() + 1;
                    format!("Unknown-{}", unknown.entry(h).or_insert(next))
                }
                None => "Unknown".to_string(),
            }
        };
        let parts: Vec<String> = m
            .lines
            .iter()
            .map(|l| {
                if is_attachment(l) {
                    "[attachment]".to_string()
                } else {
                    l.trim_start_matches('\\').trim().to_string()
                }
            })
            .filter(|l| !l.is_empty())
            .collect();
        let mut text = parts.join(" / ");
        if text.chars().count() > MAX_CHARS {
            text = text.chars().take(MAX_CHARS).collect::<String>() + "…";
        }
        out.push_str(&who);
        out.push_str(": ");
        out.push_str(&text);
        out.push('\n');
    }
    out
}

#[derive(Debug)]
pub enum Answer {
    Category {
        category: &'static str,
        p: f64,
        model: String,
    },
    Refused(String),
}

fn short(s: &str) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    flat.chars().take(300).collect()
}

/// One `soh local decide` call. Any failure is a refusal; the caller stops.
pub fn ask(soh: &str, text: &str, timeout: Duration) -> Answer {
    let child = Command::new(soh)
        .args(["local", "decide", "--json", "--schema", &schema(), QUESTION])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => return Answer::Refused(format!("cannot run {soh}: {e}")),
    };
    let mut stdin = child.stdin.take();
    let input = text.to_string();
    let writer = std::thread::spawn(move || {
        if let Some(s) = stdin.as_mut() {
            let _ = s.write_all(input.as_bytes());
        }
    });
    let mut stdout = child.stdout.take();
    let reader = std::thread::spawn(move || {
        let mut buf = String::new();
        if let Some(s) = stdout.as_mut() {
            let _ = s.read_to_string(&mut buf);
        }
        buf
    });
    let mut stderr = child.stderr.take();
    let err_reader = std::thread::spawn(move || {
        let mut buf = String::new();
        if let Some(s) = stderr.as_mut() {
            let _ = s.read_to_string(&mut buf);
        }
        buf
    });
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if start.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => break None,
        }
    };
    let _ = writer.join();
    let out = reader.join().unwrap_or_default();
    let err = err_reader.join().unwrap_or_default();
    let Some(status) = status else {
        return Answer::Refused(format!("no answer within {} s", timeout.as_secs()));
    };
    let json = out
        .lines()
        .rev()
        .find_map(|l| serde_json::from_str::<serde_json::Value>(l.trim()).ok());
    let Some(v) = json else {
        return Answer::Refused(format!("{status}: {}", short(&err)));
    };
    if v["ok"] != serde_json::Value::Bool(true) {
        let why = ["error", "reason", "message", "refused"]
            .iter()
            .find_map(|k| v[*k].as_str())
            .map(short)
            .unwrap_or_else(|| short(&err));
        return Answer::Refused(format!("refused: {why}"));
    }
    let Some(category) = v["answers"]["category"].as_str().and_then(canon) else {
        return Answer::Refused("answer has no known category".into());
    };
    if category == UNDECIDED {
        return Answer::Refused("answer has no known category".into());
    }
    let p = v["probabilities"]["category"][category]
        .as_f64()
        .unwrap_or(0.0);
    let model = v["spec"]
        .as_str()
        .or(v["model"].as_str())
        .unwrap_or("soh decide")
        .to_string();
    Answer::Category { category, p, model }
}

#[derive(Debug, Default)]
pub struct ModelRun {
    pub asked: usize,
    pub classified: usize,
    pub remaining: usize,
    pub seconds: f64,
    pub by_category: BTreeMap<&'static str, usize>,
    pub refused: Option<String>,
}

impl std::fmt::Display for ModelRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mean = if self.asked > 0 {
            self.seconds / self.asked as f64
        } else {
            0.0
        };
        writeln!(
            f,
            "model tier:     {} classified, {} remaining undecided, {mean:.2} s per conversation",
            self.classified, self.remaining
        )?;
        for (c, n) in &self.by_category {
            writeln!(f, "  {c:<13} {n}")?;
        }
        if let Some(r) = &self.refused {
            writeln!(f, "stopped: {r}")?;
        }
        Ok(())
    }
}

/// Ask the model about every rule-undecided conversation it has not answered yet. Stops at the first refusal.
pub fn model_tier(
    convs: &[ConvView],
    contacts: &Contacts,
    labels: &mut Labels,
    soh: &str,
    limit: Option<usize>,
    mut checkpoint: impl FnMut(&Labels) -> Result<()>,
) -> Result<ModelRun> {
    let mut todo: Vec<&ConvView> = convs
        .iter()
        .filter(|c| {
            labels
                .rows
                .get(&c.key)
                .is_some_and(|r| r.rule_category == UNDECIDED && r.model_category.is_empty())
        })
        .collect();
    todo.sort_by(|a, b| a.key.cmp(&b.key));
    let mut run = ModelRun {
        remaining: todo.len(),
        ..Default::default()
    };
    for conv in todo.into_iter().take(limit.unwrap_or(usize::MAX)) {
        let text = transcript(conv, contacts);
        let start = Instant::now();
        let answer = ask(soh, &text, Duration::from_secs(180));
        match answer {
            Answer::Category { category, p, model } => {
                run.seconds += start.elapsed().as_secs_f64();
                run.asked += 1;
                run.classified += 1;
                run.remaining -= 1;
                *run.by_category.entry(category).or_default() += 1;
                if let Some(r) = labels.rows.get_mut(&conv.key) {
                    r.model_category = category.to_string();
                    r.model_p = Some(p);
                    r.model_id = model;
                }
                if run.classified.is_multiple_of(25) {
                    checkpoint(labels)?;
                    eprintln!("model: {} classified", run.classified);
                }
            }
            Answer::Refused(why) => {
                run.refused = Some(why);
                break;
            }
        }
    }
    checkpoint(labels)?;
    Ok(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sender_kinds() {
        assert_eq!(sender_kind("12345"), "short_code");
        assert_eq!(sender_kind("+15550100001"), "phone");
        assert_eq!(sender_kind("a@b.example"), "email");
        assert_eq!(sender_kind("urn:biz:0000"), "business");
        assert_eq!(sender_kind(""), "unknown");
    }

    fn f(kind: &'static str) -> Features {
        Features {
            kind,
            replied: false,
            all_contacts: false,
            messages: 1,
            links: 0.0,
            opt_out: false,
            scam: false,
        }
    }

    #[test]
    fn rules_in_order() {
        let mut x = f("short_code");
        assert_eq!(rule(&x), ("short_code", "automated"));
        x.opt_out = true;
        assert_eq!(rule(&x), ("opt_out", "marketing"));
        x.scam = true;
        assert_eq!(rule(&x), ("scam_phrase", "spam"));
        x.replied = true;
        assert_eq!(rule(&x), ("replied", "personal"));
        let mut p = f("phone");
        p.scam = true;
        assert_eq!(rule(&p), ("none", UNDECIDED));
        p.all_contacts = true;
        assert_eq!(rule(&p), ("contacts", "personal"));
    }
}
