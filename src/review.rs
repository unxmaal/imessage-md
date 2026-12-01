use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
};

use anyhow::Result;

use crate::{
    export::{FILTERED_DIR, REVIEW_DIR, load_state},
    labels::{CATEGORIES, Labels, UNDECIDED, canon},
};

pub const SHEET: &str = "labels.md";

/// Resolved source, sender kind, model answer.
type Stratum = (String, String, String);

pub fn sheet_path(vault: &Path) -> PathBuf {
    vault.join(REVIEW_DIR).join(SHEET)
}

fn fnv(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Where a folder sits in the vault now: top level or under `_filtered/<category>/`.
fn find_dir(vault: &Path, folder: &str) -> Option<String> {
    if vault.join(folder).is_dir() {
        return Some(folder.to_string());
    }
    let mut cats: Vec<String> = fs::read_dir(vault.join(FILTERED_DIR))
        .ok()?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    cats.sort();
    cats.into_iter()
        .map(|c| format!("{FILTERED_DIR}/{c}/{folder}"))
        .find(|d| vault.join(d).is_dir())
}

fn newest_year(vault: &Path, dir: &str) -> Option<String> {
    fs::read_dir(vault.join(dir))
        .ok()?
        .flatten()
        .filter_map(|e| {
            e.file_name()
                .to_string_lossy()
                .strip_suffix(".md")
                .map(str::to_string)
        })
        .max()
}

#[derive(Debug, Default)]
pub struct Import {
    pub imported: usize,
    pub unknown_keys: usize,
    pub bad_lines: Vec<usize>,
}

/// Copy every filled-in `human::` value from a sheet into the labels.
pub fn import(labels: &mut Labels, sheet: &str) -> Import {
    let mut r = Import::default();
    for (n, line) in sheet.lines().enumerate() {
        let Some(start) = line.find("[key:: ") else {
            continue;
        };
        let Some((_, human)) = line.rsplit_once("human::") else {
            continue;
        };
        let rest = &line[start + "[key:: ".len()..];
        let Some(end) = rest.find(']') else {
            continue;
        };
        let key = &rest[..end];
        let human = human.trim();
        if human.is_empty() {
            continue;
        }
        let Some(cat) = canon(human).filter(|c| *c != UNDECIDED) else {
            r.bad_lines.push(n + 1);
            continue;
        };
        match labels.rows.get_mut(key) {
            Some(row) => {
                if row.human != cat {
                    row.human = cat.to_string();
                }
                r.imported += 1;
            }
            None => r.unknown_keys += 1,
        }
    }
    r
}

#[derive(Debug, Default)]
pub struct Sheet {
    pub path: PathBuf,
    pub lines: usize,
    pub strata: usize,
}

/// Stratified sample (rule source x sender kind x model answer) of conversations nobody has labelled yet.
pub fn sheet(labels: &Labels, vault: &Path, n: usize) -> Result<Sheet> {
    let state = load_state(vault)?;
    let mut strata: BTreeMap<Stratum, Vec<(u64, &str)>> = BTreeMap::new();
    for (key, row) in &labels.rows {
        if !row.human.is_empty() {
            continue;
        }
        let (_, source, _) = labels.resolve(row);
        let model = if row.model_category.is_empty() {
            "-".to_string()
        } else {
            row.model_category.clone()
        };
        strata
            .entry((source, row.kind.clone(), model))
            .or_default()
            .push((fnv(key), key.as_str()));
    }
    for v in strata.values_mut() {
        v.sort();
    }
    let mut picked: BTreeMap<Stratum, Vec<&str>> = BTreeMap::new();
    let mut round = 0;
    let mut total = 0;
    while total < n {
        let mut any = false;
        for (k, v) in &strata {
            if total >= n {
                break;
            }
            if let Some((_, key)) = v.get(round) {
                picked.entry(k.clone()).or_default().push(key);
                total += 1;
                any = true;
            }
        }
        if !any {
            break;
        }
        round += 1;
    }

    let mut s = String::new();
    s.push_str("# Conversation labels to check\n\n");
    let _ = writeln!(
        s,
        "Write one category after `human::` on any line you check: {}. Leave it empty to skip. \
         Then run `imessage-md labels eval`.\n",
        CATEGORIES.join(", ")
    );
    let mut lines = 0;
    for ((source, kind, model), keys) in &picked {
        let _ = writeln!(s, "## {source} / {kind} / model {model}\n");
        for key in keys {
            let row = &labels.rows[*key];
            let (cat, _, _) = labels.resolve(row);
            let folder = state
                .get(*key)
                .cloned()
                .unwrap_or_else(|| row.folder.clone());
            let link = match find_dir(vault, &folder)
                .and_then(|d| newest_year(vault, &d).map(|y| (d, y)))
            {
                Some((d, y)) => format!("[[{d}/{y}|{folder}]]"),
                None => format!("{folder} (not in this vault)"),
            };
            let model = match row.model_p {
                Some(p) if !row.model_category.is_empty() => {
                    format!(" [model:: {} {p:.2}]", row.model_category)
                }
                _ => String::new(),
            };
            let _ = writeln!(
                s,
                "- {link} [kind:: {kind}] [label:: {cat}] [source:: {source}]{model} [key:: {key}] human:: "
            );
            lines += 1;
        }
        s.push('\n');
    }
    let path = sheet_path(vault);
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(&path, s)?;
    Ok(Sheet {
        path,
        lines,
        strata: picked.len(),
    })
}

fn ratio(a: usize, b: usize) -> String {
    if b == 0 {
        "-".into()
    } else {
        format!("{:.2}", a as f64 / b as f64)
    }
}

#[derive(Debug, Default)]
pub struct Tier {
    /// (human, predicted) -> count, over human-labelled rows the tier answered.
    pub confusion: BTreeMap<(&'static str, &'static str), usize>,
}

impl Tier {
    fn predicted(&self, c: &str) -> usize {
        self.confusion
            .iter()
            .filter(|((_, p), _)| *p == c)
            .map(|(_, n)| n)
            .sum()
    }
    fn actual(&self, c: &str) -> usize {
        self.confusion
            .iter()
            .filter(|((h, _), _)| *h == c)
            .map(|(_, n)| n)
            .sum()
    }
    fn hit(&self, c: &'static str) -> usize {
        self.confusion.get(&(c, c)).copied().unwrap_or(0)
    }
    pub fn precision(&self, c: &'static str) -> (usize, usize) {
        (self.hit(c), self.predicted(c))
    }

    fn table(&self, s: &mut String, title: &str, columns: &[&'static str]) {
        let _ = writeln!(s, "{title}");
        let _ = writeln!(
            s,
            "  {:<13} {:>9} {:>7} {:>9} {:>6} {:>6}",
            "category", "predicted", "correct", "precision", "human", "recall"
        );
        for c in CATEGORIES {
            let (hit, pred) = self.precision(c);
            let act = self.actual(c);
            let _ = writeln!(
                s,
                "  {c:<13} {pred:>9} {hit:>7} {:>9} {act:>6} {:>6}",
                ratio(hit, pred),
                ratio(hit, act)
            );
        }
        let _ = write!(
            s,
            "  confusion (rows human, columns predicted)\n  {:<13}",
            ""
        );
        for c in columns {
            let _ = write!(s, " {:>9}", abbrev(c));
        }
        s.push('\n');
        for h in CATEGORIES {
            let _ = write!(s, "  {h:<13}");
            for c in columns {
                let _ = write!(
                    s,
                    " {:>9}",
                    self.confusion.get(&(h, *c)).copied().unwrap_or(0)
                );
            }
            s.push('\n');
        }
    }
}

fn abbrev(c: &str) -> &str {
    match c {
        "wrong_number" => "wrong_num",
        other => other,
    }
}

#[derive(Debug, Default)]
pub struct Eval {
    pub human: usize,
    pub rule: Tier,
    pub model: Tier,
}

pub fn eval(labels: &Labels) -> Eval {
    let mut e = Eval::default();
    for row in labels.rows.values() {
        let Some(h) = canon(&row.human).filter(|c| *c != UNDECIDED) else {
            continue;
        };
        e.human += 1;
        let rule = canon(&row.rule_category).unwrap_or(UNDECIDED);
        *e.rule.confusion.entry((h, rule)).or_default() += 1;
        if let Some(m) = canon(&row.model_category).filter(|c| *c != UNDECIDED) {
            *e.model.confusion.entry((h, m)).or_default() += 1;
        }
    }
    e
}

impl std::fmt::Display for Eval {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut s = String::new();
        let _ = writeln!(s, "human labels:   {}", self.human);
        let mut rule_cols: Vec<&'static str> = CATEGORIES.to_vec();
        rule_cols.push(UNDECIDED);
        self.rule.table(
            &mut s,
            "rule tier (undecided counts as no prediction)",
            &rule_cols,
        );
        self.model
            .table(&mut s, "model tier (rows the model answered)", &CATEGORIES);
        f.write_str(s.trim_end())
    }
}

/// Model categories whose precision on human labels is at least `threshold` over at least `min_n` answers.
pub fn clearing(e: &Eval, threshold: f64, min_n: usize) -> BTreeSet<String> {
    CATEGORIES
        .iter()
        .filter(|c| {
            let (hit, pred) = e.model.precision(c);
            pred >= min_n && pred > 0 && hit as f64 / pred as f64 >= threshold
        })
        .map(|c| c.to_string())
        .collect()
}
