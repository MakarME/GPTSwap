//! Read-only index of local Codex rollout usage. Only usage metadata is retained.
use crate::{
    crypto,
    subscription::{self, Date},
    token_pricing,
};
use serde::Deserialize;
use serde_json::{Value, value::RawValue};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::SystemTime,
};

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Tokens {
    #[serde(rename = "input_tokens")]
    pub input: u64,
    #[serde(rename = "cached_input_tokens")]
    pub cached: u64,
    #[serde(rename = "cache_write_input_tokens")]
    pub write: u64,
    #[serde(rename = "output_tokens")]
    pub output: u64,
    #[serde(rename = "reasoning_output_tokens")]
    pub reasoning: u64,
}

impl Tokens {
    pub fn total(self) -> u64 {
        self.input.saturating_add(self.output)
    }
    pub fn add(&mut self, other: Self) {
        self.input = self.input.saturating_add(other.input);
        self.cached = self.cached.saturating_add(other.cached);
        self.write = self.write.saturating_add(other.write);
        self.output = self.output.saturating_add(other.output);
        self.reasoning = self.reasoning.saturating_add(other.reasoning);
    }
    fn delta(self, previous: Self) -> Self {
        Self {
            input: self.input.saturating_sub(previous.input),
            cached: self.cached.saturating_sub(previous.cached),
            write: self.write.saturating_sub(previous.write),
            output: self.output.saturating_sub(previous.output),
            reasoning: self.reasoning.saturating_sub(previous.reasoning),
        }
    }
}

pub fn identity(account: &str, user: &str) -> Option<String> {
    if account.is_empty() || user.is_empty() {
        return None;
    }
    crypto::account_id(&format!("codex:{account}:{user}")).ok()
}

#[derive(Clone, Debug)]
pub struct Record {
    pub owner: Option<String>,
    pub at: u64,
    pub model: String,
    pub effort: String,
    pub tokens: Tokens,
    pub cost: Option<f64>,
}

struct Entry {
    id: Option<String>,
    request: bool,
    turn: String,
    own_thread: bool,
    day: Option<Date>,
    record: Record,
}

type Group<'a> = (Option<&'a str>, Option<Date>, &'a str, &'a str, bool);

// Keep the per-response API estimates, while reducing the UI snapshot to the
// daily account/model/effort totals needed for purchase-date comparisons.
fn add_group<'a>(groups: &mut HashMap<Group<'a>, Record>, entry: &'a Entry) {
    let record = &entry.record;
    let owner = if entry.own_thread {
        record.owner.as_deref()
    } else {
        None
    };
    let key = (
        owner,
        entry.day,
        record.model.as_str(),
        record.effort.as_str(),
        record.cost.is_some(),
    );
    groups
        .entry(key)
        .and_modify(|sum| {
            sum.tokens.add(record.tokens);
            if let Some(cost) = record.cost {
                *sum.cost.get_or_insert(0.0) += cost;
            }
        })
        .or_insert_with(|| {
            let mut record = record.clone();
            if !entry.own_thread {
                record.owner = None;
            }
            record
        });
}

#[derive(Default)]
pub struct Snapshot {
    pub rows: Vec<Record>,
    pub files: usize,
    pub unreadable: usize,
}

#[derive(Default)]
struct Cached {
    len: u64,
    modified: Option<SystemTime>,
    created: Option<SystemTime>,
    parser: Rollout,
}

#[derive(Default)]
pub struct Index {
    files: HashMap<PathBuf, Cached>,
    last_counts: Option<(usize, usize)>,
}

impl Index {
    /// Windows may defer change notifications and directory-entry sizes while a
    /// writer keeps a log open. Query the live session files directly between
    /// directory notifications, without reopening or parsing unchanged logs.
    pub fn live_changed(&self, root: &Path, stop: &AtomicBool) -> bool {
        let sessions = root.join("sessions");
        self.files
            .iter()
            .filter(|(path, _)| path.starts_with(&sessions))
            .any(|(path, cached)| {
                !stop.load(Ordering::Relaxed)
                    && fs::metadata(path).map_or(true, |meta| {
                        meta.len() != cached.len
                            || meta.modified().ok() != cached.modified
                            || meta.created().ok() != cached.created
                    })
            })
    }

    pub fn scan(&mut self, root: &Path, stop: &AtomicBool) -> Option<Snapshot> {
        let mut paths = Vec::new();
        let mut unreadable = 0;
        for name in ["sessions", "archived_sessions"] {
            collect(&root.join(name), &mut paths, &mut unreadable);
        }
        paths.sort();
        let known: HashSet<_> = paths.iter().collect();
        let previous_count = self.files.len();
        self.files.retain(|path, _| known.contains(path));
        let mut changed = previous_count != self.files.len();
        for path in &paths {
            if stop.load(Ordering::Relaxed) {
                return None;
            }
            let Ok(meta) = fs::metadata(path) else {
                unreadable += 1;
                continue;
            };
            let modified = meta.modified().ok();
            let created = meta.created().ok();
            if self.files.get(path).is_some_and(|file| {
                file.len == meta.len() && file.modified == modified && file.created == created
            }) {
                continue;
            }
            let cached = self.files.entry(path.clone()).or_default();
            match cached.update(path, meta.len(), modified, created, stop) {
                Ok(updated) => changed |= updated,
                Err(_) => unreadable += 1,
            }
        }
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        let counts = (self.files.len(), unreadable);
        if !changed && self.last_counts == Some(counts) {
            return None;
        }
        self.last_counts = Some(counts);
        // Forks and copied/archived rollouts can contain the same response. Prefer
        // its original thread; a copy must never move the charge to another owner.
        let mut unique = HashMap::<&str, &Entry>::new();
        let mut groups = HashMap::new();
        for file in paths.iter().filter_map(|path| self.files.get(path)) {
            for entry in &file.parser.entries {
                if let Some(id) = &entry.id {
                    unique
                        .entry(id)
                        .and_modify(|old| {
                            if entry.own_thread && !old.own_thread {
                                *old = entry;
                            }
                        })
                        .or_insert(entry);
                } else {
                    add_group(&mut groups, entry);
                }
            }
        }
        for entry in unique.into_values() {
            add_group(&mut groups, entry);
        }
        Some(Snapshot {
            rows: groups.into_values().collect(),
            files: self.files.len(),
            unreadable,
        })
    }
}

impl Cached {
    fn update(
        &mut self,
        path: &Path,
        len: u64,
        modified: Option<SystemTime>,
        created: Option<SystemTime>,
        stop: &AtomicBool,
    ) -> io::Result<bool> {
        let mut file = File::open(path)?;
        let append = len > self.len
            && created == self.created
            && self.parser.offset <= len
            && self.parser.matches_tail(&mut file)?;
        let (changed, parser) = if append {
            file.seek(SeekFrom::Start(self.parser.offset))?;
            let reader = BufReader::new((&mut file).take(len - self.parser.offset));
            let changed = self.parser.read(reader, stop)?;
            self.parser.save_tail(&mut file)?;
            (changed, None)
        } else {
            file.seek(SeekFrom::Start(0))?;
            let mut parser = Rollout::default();
            parser.read(BufReader::new((&mut file).take(len)), stop)?;
            parser.save_tail(&mut file)?;
            (true, Some(parser))
        };
        if let Some(parser) = parser {
            self.parser = parser;
        }
        self.len = len;
        self.modified = modified;
        self.created = created;
        Ok(changed)
    }
}

fn collect(path: &Path, paths: &mut Vec<PathBuf>, failed: &mut usize) {
    let listing = match fs::read_dir(path) {
        Ok(value) => value,
        Err(error) => {
            if error.kind() != io::ErrorKind::NotFound {
                *failed += 1;
            }
            return;
        }
    };
    for entry in listing {
        let Ok(entry) = entry else {
            *failed += 1;
            continue;
        };
        let Ok(kind) = entry.file_type() else {
            *failed += 1;
            continue;
        };
        let path = entry.path();
        if kind.is_dir() {
            collect(&path, paths, failed);
        } else if kind.is_file()
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("rollout-") && name.ends_with(".jsonl"))
        {
            paths.push(path);
        }
    }
}

#[derive(Deserialize)]
struct Envelope<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(default)]
    timestamp: &'a str,
    #[serde(borrow)]
    payload: &'a RawValue,
}

fn string(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or_default().to_owned()
}

struct Rollout {
    entries: Vec<Entry>,
    owner: Option<String>,
    thread: String,
    turn: String,
    contexts: HashMap<String, (String, String)>,
    modern_turns: HashSet<String>,
    total: Tokens,
    legacy_allowed: bool,
    openai: bool,
    offset: u64,
    tail: u64,
}

impl Default for Rollout {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            owner: None,
            thread: String::new(),
            turn: String::new(),
            contexts: HashMap::new(),
            modern_turns: HashSet::new(),
            total: Tokens::default(),
            legacy_allowed: true,
            openai: true,
            offset: 0,
            tail: 0,
        }
    }
}

impl Rollout {
    fn tail_hash(&self, file: &mut File) -> io::Result<u64> {
        use std::hash::{DefaultHasher, Hasher};
        let len = self.offset.min(128) as usize;
        let mut tail = [0_u8; 128];
        file.seek(SeekFrom::Start(self.offset - len as u64))?;
        file.read_exact(&mut tail[..len])?;
        let mut hash = DefaultHasher::new();
        hash.write(&tail[..len]);
        Ok(hash.finish())
    }

    fn matches_tail(&self, file: &mut File) -> io::Result<bool> {
        Ok(self.offset == 0 || self.tail_hash(file)? == self.tail)
    }

    fn save_tail(&mut self, file: &mut File) -> io::Result<()> {
        self.tail = self.tail_hash(file)?;
        Ok(())
    }

    fn read(&mut self, mut reader: impl BufRead, stop: &AtomicBool) -> io::Result<bool> {
        let mut changed = false;
        let mut line = Vec::new();
        const MAX_LINE: usize = 2 * 1024 * 1024;
        loop {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            line.clear();
            // Bound allocation even for tool results containing huge encoded images.
            let mut complete = false;
            let mut consumed = 0_u64;
            loop {
                if stop.load(Ordering::Relaxed) {
                    return Ok(changed);
                }
                let buffer = reader.fill_buf()?;
                if buffer.is_empty() {
                    break;
                }
                let end = buffer.iter().position(|&b| b == b'\n');
                let used = end.map_or(buffer.len(), |i| i + 1);
                if line.len() <= MAX_LINE {
                    let take = used.min(MAX_LINE + 1 - line.len());
                    line.extend_from_slice(&buffer[..take]);
                }
                reader.consume(used);
                consumed += used as u64;
                if end.is_some() {
                    complete = true;
                    break;
                }
            }
            if !complete {
                break;
            }
            self.offset += consumed;
            if line.len() > MAX_LINE {
                continue;
            }
            let Ok(env) = serde_json::from_slice::<Envelope>(&line) else {
                continue;
            };
            if !matches!(
                env.kind,
                "session_meta" | "turn_context" | "event_msg" | "token_usage_record"
            ) {
                continue;
            }
            // Only parse event payloads that can carry usage or a turn marker.
            if env.kind == "event_msg"
                && !env.payload.get().contains("\"token_count\"")
                && !env.payload.get().contains("\"token_usage_record\"")
                && !env.payload.get().contains("\"task_started\"")
            {
                continue;
            }
            let Ok(p) = serde_json::from_str::<Value>(env.payload.get()) else {
                continue;
            };
            let kind = if env.kind == "event_msg" {
                p["type"].as_str().unwrap_or_default()
            } else {
                env.kind
            };
            match kind {
                "session_meta" => {
                    if !self.thread.is_empty() {
                        continue;
                    }
                    self.thread = string(&p, "id");
                    self.openai = p["model_provider"]
                        .as_str()
                        .is_none_or(|provider| provider == "openai");
                    self.owner = (p["account_scoped"].as_bool() == Some(true))
                        .then(|| {
                            identity(
                                p["creator_account_id"].as_str()?,
                                p["creator_user_id"].as_str()?,
                            )
                        })
                        .flatten();
                    self.legacy_allowed =
                        p["forked_from_id"].is_null() && p["parent_thread_id"].is_null();
                }
                "turn_context" => {
                    self.turn = string(&p, "turn_id");
                    self.contexts.insert(
                        self.turn.clone(),
                        (string(&p, "model"), string(&p, "effort")),
                    );
                    changed = true;
                }
                "task_started" => {
                    if let Some(id) = p["turn_id"].as_str() {
                        self.turn = id.to_owned();
                    }
                }
                "token_usage_record" | "token_count" if self.openai => {
                    let request = kind == "token_usage_record";
                    let current = p["turn_id"].as_str().unwrap_or(&self.turn).to_owned();
                    let (tokens, id) = if request {
                        let Ok(tokens) = serde_json::from_value::<Tokens>(p["usage"].clone())
                        else {
                            continue;
                        };
                        if let Ok(snapshot) =
                            serde_json::from_value(p["thread_token_usage"].clone())
                        {
                            self.total = snapshot;
                        }
                        changed |= self.modern_turns.insert(current.clone());
                        (
                            tokens,
                            p["response_id"]
                                .as_str()
                                .filter(|id| !id.is_empty())
                                .map(str::to_owned),
                        )
                    } else {
                        let Ok(snapshot) = serde_json::from_value::<Tokens>(
                            p["info"]["total_token_usage"].clone(),
                        ) else {
                            continue;
                        };
                        let delta = snapshot.delta(self.total);
                        self.total = snapshot;
                        if !self.legacy_allowed {
                            continue;
                        }
                        let thread = &self.thread;
                        let id = (!thread.is_empty()).then(|| {
                            format!(
                                "legacy:{thread}:{}:{}:{}:{}:{}",
                                env.timestamp,
                                snapshot.input,
                                snapshot.cached,
                                snapshot.output,
                                snapshot.reasoning
                            )
                        });
                        (delta, id)
                    };
                    if tokens.total() == 0 {
                        continue;
                    }
                    let Some(at) = subscription::billing_time(env.timestamp) else {
                        continue;
                    };
                    let (model, effort) = self.contexts.get(&current).cloned().unwrap_or_default();
                    let actual_model = p["model"]
                        .as_str()
                        .filter(|name| !name.is_empty())
                        .unwrap_or(&model)
                        .to_owned();
                    let own_thread = !self.thread.is_empty()
                        && p["thread_id"].as_str().is_none_or(|id| id == self.thread);
                    self.entries.push(Entry {
                        id,
                        request,
                        turn: current,
                        own_thread,
                        day: Date::from_local_unix(at),
                        record: Record {
                            owner: self.owner.clone(),
                            at,
                            model: actual_model,
                            effort: p["effort"]
                                .as_str()
                                .filter(|s| !s.is_empty())
                                .unwrap_or(&effort)
                                .to_owned(),
                            tokens,
                            cost: None,
                        },
                    });
                    changed = true;
                }
                _ => {}
            }
        }
        if changed {
            self.entries
                .retain(|entry| entry.request || !self.modern_turns.contains(&entry.turn));
            for entry in &mut self.entries {
                if let Some((model, effort)) = self.contexts.get(&entry.turn) {
                    if entry.record.model.is_empty() {
                        entry.record.model.clone_from(model);
                    }
                    if entry.record.effort.is_empty() {
                        entry.record.effort.clone_from(effort);
                    }
                }
                entry.record.cost = token_pricing::estimate(
                    &entry.record.model,
                    entry.record.tokens,
                    entry.request,
                );
            }
        }
        Ok(changed)
    }
}

#[cfg(test)]
fn parse(reader: impl BufRead) -> io::Result<Vec<Entry>> {
    let mut rollout = Rollout::default();
    rollout.read(reader, &AtomicBool::new(false))?;
    Ok(rollout.entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    #[test]
    fn response_records_win_over_cumulative_counts() {
        let rows = [
            r#"{"timestamp":"2026-12-24T10:00:00Z","type":"session_meta","payload":{"id":"a","model_provider":"openai","account_scoped":true,"creator_account_id":"account","creator_user_id":"user"}}"#,
            r#"{"timestamp":"2026-12-24T10:00:01Z","type":"turn_context","payload":{"turn_id":"t","model":"gpt-6.2-sol","effort":"high"}}"#,
            r#"{"timestamp":"2026-12-24T10:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"output_tokens":100}}}}"#,
            r#"{"timestamp":"2026-12-24T10:00:03Z","type":"token_usage_record","payload":{"response_id":"r","thread_id":"a","turn_id":"t","model":"gpt-6.2-sol","usage":{"input_tokens":1000,"output_tokens":100,"cached_input_tokens":700},"thread_token_usage":{"input_tokens":1000,"output_tokens":100}}}"#,
            r#"{"timestamp":"2026-12-24T10:00:04Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"output_tokens":100}}}}"#,
        ].join("\n") + "\n";
        let result = parse(rows.as_bytes()).unwrap();
        assert_eq!(result.len(), 1);
        let row = &result[0].record;
        assert_eq!(row.tokens.total(), 1100);
        assert_eq!(row.effort, "high");
        assert_eq!(row.owner, identity("account", "user"));
    }

    #[test]
    fn legacy_snapshots_count_only_new_tokens_and_keep_unscoped_usage_unassigned() {
        let rows = [
            r#"{"timestamp":"2026-12-24T10:00:00Z","type":"session_meta","payload":{"id":"a","account_scoped":false,"creator_account_id":"account","creator_user_id":"user"}}"#,
            r#"{"timestamp":"2026-12-24T10:00:01Z","type":"turn_context","payload":{"turn_id":"t","model":"gpt-5.3-codex","effort":"medium"}}"#,
            r#"{"timestamp":"2026-12-24T10:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":400,"output_tokens":100}}}}"#,
            r#"{"timestamp":"2026-12-24T10:00:03Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":400,"output_tokens":100}}}}"#,
            r#"{"timestamp":"2026-12-24T10:00:04Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":2000,"cached_input_tokens":1000,"output_tokens":150}}}}"#,
        ].join("\n") + "\n";
        let entries = parse(rows.as_bytes()).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].record.tokens.total(), 1050);
        assert_eq!(entries[1].record.tokens.cached, 600);
        assert!(entries.iter().all(|entry| entry.record.owner.is_none()));
        assert!(entries.iter().all(|entry| entry.id.is_some()));
    }

    #[test]
    fn incremental_index_finishes_partial_records_and_deduplicates_archives() -> io::Result<()> {
        let root =
            std::env::temp_dir().join(format!("gptswap-token-index-{}", crypto::lease_id()?));
        let path = root.join("sessions/rollout-test.jsonl");
        let archive = root.join("archived_sessions/rollout-test.jsonl");
        fs::create_dir_all(path.parent().unwrap())?;
        fs::create_dir_all(archive.parent().unwrap())?;
        let header = concat!(
            r#"{"timestamp":"2026-12-24T10:00:00Z","type":"session_meta","payload":{"id":"a","account_scoped":true,"creator_account_id":"account","creator_user_id":"user"}}"#,
            "\n",
            r#"{"timestamp":"2026-12-24T10:00:01Z","type":"turn_context","payload":{"turn_id":"t","model":"gpt-6.2-sol","effort":"high"}}"#,
            "\n",
            r#"{"timestamp":"2026-12-24T10:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"output_tokens":100}}}}"#,
            "\n"
        );
        fs::write(&path, header)?;
        let mut index = Index::default();
        let stop = AtomicBool::new(false);
        let first = index.scan(&root, &stop).unwrap();
        assert_eq!(first.rows[0].tokens.total(), 1100);
        let offset = index.files[&path].parser.offset;
        let modern = r#"{"timestamp":"2026-12-24T10:00:03Z","type":"token_usage_record","payload":{"response_id":"r","thread_id":"a","turn_id":"t","model":"gpt-6.2-sol","usage":{"input_tokens":1000,"output_tokens":100,"cached_input_tokens":700}}}"#;
        fs::OpenOptions::new()
            .append(true)
            .open(&path)?
            .write_all(modern.as_bytes())?;
        assert!(index.scan(&root, &stop).is_none());
        assert_eq!(index.files[&path].parser.offset, offset);
        fs::OpenOptions::new()
            .append(true)
            .open(&path)?
            .write_all(b"\n")?;
        let updated = index.scan(&root, &stop).unwrap();
        assert_eq!(updated.rows.len(), 1);
        assert_eq!(updated.rows[0].tokens.total(), 1100);
        assert_eq!(updated.rows[0].tokens.cached, 700);
        assert_eq!(updated.rows[0].effort, "high");
        fs::copy(&path, &archive)?;
        let copied = index.scan(&root, &stop).unwrap();
        assert_eq!(copied.rows[0].tokens.total(), 1100);
        fs::remove_file(&path)?;
        let archived = index.scan(&root, &stop).unwrap();
        assert_eq!(archived.rows[0].tokens.total(), 1100);
        fs::write(&archive, header)?;
        let rewritten = index.scan(&root, &stop).unwrap();
        assert_eq!(rewritten.rows[0].tokens.cached, 0);
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
