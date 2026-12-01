use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    fs,
    path::Path,
};

use anyhow::{Context, Result, bail};

pub const LABELS_FILE: &str = "imessage-md-labels.tsv";
pub const CATEGORIES: [&str; 5] = ["personal", "automated", "marketing", "spam", "wrong_number"];
pub const UNDECIDED: &str = "undecided";
const COLUMNS: [&str; 15] = [
    "key",
    "folder",
    "category",
    "source",
    "confidence",
    "kind",
    "rule",
    "rule_category",
    "links",
    "model_category",
    "model_p",
    "model_id",
    "human",
    "entries",
    "last_rowid",
];

/// The canonical category for a name or a common short form.
pub fn canon(s: &str) -> Option<&'static str> {
    let s = s.trim().to_lowercase().replace(['-', ' '], "_");
    let s = match s.as_str() {
        "auto" | "automated_useful" => "automated",
        "promo" | "promotion" | "ads" => "marketing",
        "scam" | "spam_scam" | "phishing" => "spam",
        "wrong" | "wrong_no" | "wrongnumber" => "wrong_number",
        "person" => "personal",
        "undecided" => return Some(UNDECIDED),
        other => other,
    };
    CATEGORIES.iter().copied().find(|c| *c == s)
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Row {
    pub key: String,
    pub folder: String,
    pub kind: String,
    pub rule: String,
    pub rule_category: String,
    pub links: f64,
    pub model_category: String,
    pub model_p: Option<f64>,
    pub model_id: String,
    pub human: String,
    pub entries: usize,
    pub last_rowid: i32,
}

#[derive(Debug, Default)]
pub struct Labels {
    pub trusted: BTreeSet<String>,
    pub rows: BTreeMap<String, Row>,
}

fn clean(s: &str) -> String {
    s.replace(['\t', '\n', '\r'], " ")
}

impl Labels {
    pub fn load(path: &Path) -> Result<Self> {
        let mut labels = Self::default();
        let text = match fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(labels),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let mut header: Option<Vec<&str>> = None;
        for (n, line) in text.lines().enumerate() {
            if let Some(conf) = line.strip_prefix("# trusted:") {
                for c in conf.split(',').filter(|c| !c.trim().is_empty()) {
                    match canon(c) {
                        Some(c) if c != UNDECIDED => {
                            labels.trusted.insert(c.to_string());
                        }
                        _ => bail!("{}:{}: unknown trusted category", path.display(), n + 1),
                    }
                }
                continue;
            }
            if line.starts_with('#') || line.trim().is_empty() {
                continue;
            }
            let fields: Vec<&str> = line.split('\t').collect();
            let Some(cols) = &header else {
                header = Some(fields);
                continue;
            };
            let get = |name: &str| -> &str {
                cols.iter()
                    .position(|c| *c == name)
                    .and_then(|i| fields.get(i).copied())
                    .unwrap_or("")
            };
            let row = Row {
                key: get("key").to_string(),
                folder: get("folder").to_string(),
                kind: get("kind").to_string(),
                rule: get("rule").to_string(),
                rule_category: get("rule_category").to_string(),
                links: get("links").parse().unwrap_or(0.0),
                model_category: get("model_category").to_string(),
                model_p: get("model_p").parse().ok(),
                model_id: get("model_id").to_string(),
                human: canon(get("human"))
                    .filter(|c| *c != UNDECIDED)
                    .unwrap_or("")
                    .to_string(),
                entries: get("entries").parse().unwrap_or(0),
                last_rowid: get("last_rowid").parse().unwrap_or(0),
            };
            if !row.key.is_empty() {
                labels.rows.insert(row.key.clone(), row);
            }
        }
        Ok(labels)
    }

    pub fn render(&self) -> String {
        let mut s =
            String::from("# imessage-md labels: edit only the human column and the trusted line\n");
        let trusted: Vec<&str> = self.trusted.iter().map(String::as_str).collect();
        let _ = writeln!(s, "# trusted: {}", trusted.join(","));
        s.push_str(&COLUMNS.join("\t"));
        s.push('\n');
        for r in self.rows.values() {
            let (category, source, confidence) = self.resolve(r);
            let fields = [
                clean(&r.key),
                clean(&r.folder),
                category.to_string(),
                source,
                confidence,
                r.kind.clone(),
                r.rule.clone(),
                r.rule_category.clone(),
                format!("{:.2}", r.links),
                r.model_category.clone(),
                r.model_p.map(|p| format!("{p:.3}")).unwrap_or_default(),
                clean(&r.model_id),
                r.human.clone(),
                r.entries.to_string(),
                r.last_rowid.to_string(),
            ];
            s.push_str(&fields.join("\t"));
            s.push('\n');
        }
        s
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let text = self.render();
        if fs::read(path).ok().as_deref() == Some(text.as_bytes()) {
            return Ok(());
        }
        let tmp = path.with_extension("tsv.partial");
        fs::write(&tmp, text)?;
        fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Category, source and confidence: human beats a trusted model answer beats the rule.
    pub fn resolve(&self, r: &Row) -> (&'static str, String, String) {
        if let Some(h) = canon(&r.human).filter(|c| *c != UNDECIDED) {
            return (h, "human".into(), "1.00".into());
        }
        if r.rule_category == UNDECIDED
            && let Some(m) = canon(&r.model_category).filter(|c| self.trusted.contains(*c))
        {
            let p = r.model_p.map(|p| format!("{p:.3}")).unwrap_or_default();
            return (m, "model".into(), p);
        }
        match canon(&r.rule_category).filter(|c| *c != UNDECIDED) {
            Some(c) => (c, format!("rule:{}", r.rule), "1.00".into()),
            None => (UNDECIDED, format!("rule:{}", r.rule), String::new()),
        }
    }

    /// The row for a conversation: by its key, else by any of its chat guids (merges change the key).
    pub fn find_key(&self, key: &str, guids: &[String]) -> Option<String> {
        if self.rows.contains_key(key) {
            return Some(key.to_string());
        }
        guids.iter().find(|g| self.rows.contains_key(*g)).cloned()
    }

    pub fn category_of(&self, key: &str, guids: &[String]) -> Option<&'static str> {
        let k = self.find_key(key, guids)?;
        Some(self.resolve(&self.rows[&k]).0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(rule_category: &str, model: &str, human: &str) -> Row {
        Row {
            key: "k".into(),
            rule: "none".into(),
            rule_category: rule_category.into(),
            model_category: model.into(),
            model_p: (!model.is_empty()).then_some(0.95),
            human: human.into(),
            ..Default::default()
        }
    }

    #[test]
    fn human_beats_trusted_model_beats_rule() {
        let mut l = Labels::default();
        assert_eq!(l.resolve(&row(UNDECIDED, "spam", "")).0, UNDECIDED);
        l.trusted.insert("spam".into());
        assert_eq!(l.resolve(&row(UNDECIDED, "spam", "")).1, "model");
        assert_eq!(l.resolve(&row("automated", "spam", "")).0, "automated");
        assert_eq!(l.resolve(&row(UNDECIDED, "spam", "personal")).0, "personal");
    }

    #[test]
    fn round_trips_through_text() {
        let mut l = Labels::default();
        l.trusted.insert("marketing".into());
        let mut r = row(UNDECIDED, "marketing", "");
        r.folder = "A\tB".into();
        l.rows.insert("k".into(), r);
        let text = l.render();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(LABELS_FILE);
        fs::write(&p, &text).unwrap();
        let back = Labels::load(&p).unwrap();
        assert_eq!(back.render(), text);
        assert_eq!(back.rows["k"].folder, "A B");
    }

    #[test]
    fn canon_accepts_short_forms() {
        assert_eq!(canon(" Wrong "), Some("wrong_number"));
        assert_eq!(canon("scam"), Some("spam"));
        assert_eq!(canon("nonsense"), None);
    }
}
