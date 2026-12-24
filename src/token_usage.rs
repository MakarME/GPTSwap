//! Read-only index of local Codex rollout usage. Only usage metadata is retained.
use crate::{crypto, subscription, token_pricing};
use serde::Deserialize;
use serde_json::{Value, value::RawValue};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{self, BufRead, BufReader},
    path::{Path, PathBuf},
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
    record: Record,
}

#[derive(Default)]
pub struct Snapshot {
    pub rows: Vec<Record>,
    pub files: usize,
    pub unreadable: usize,
}

struct Cached {
    len: u64,
    modified: Option<SystemTime>,
    entries: Vec<Entry>,
}

#[derive(Default)]
pub struct Index {
    files: HashMap<PathBuf, Cached>,
}

impl Index {
    pub fn scan(&mut self, root: &Path) -> Snapshot {
        let mut paths = Vec::new();
        let mut unreadable = 0;
        for name in ["sessions", "archived_sessions"] {
            collect(&root.join(name), &mut paths, &mut unreadable);
        }
        paths.sort();
        let known: HashSet<_> = paths.iter().collect();
        self.files.retain(|path, _| known.contains(path));
        for path in &paths {
            let Ok(meta) = fs::metadata(path) else {
                unreadable += 1;
                continue;
            };
            let modified = meta.modified().ok();
            if self
                .files
                .get(path)
                .is_some_and(|file| file.len == meta.len() && file.modified == modified)
            {
                continue;
            }
            match File::open(path).and_then(|file| parse(BufReader::new(file))) {
                Ok(entries) => {
                    self.files.insert(
                        path.clone(),
                        Cached {
                            len: meta.len(),
                            modified,
                            entries,
                        },
                    );
                }
                Err(_) => unreadable += 1,
            }
        }
        // Forks and copied/archived rollouts can contain the same response. Prefer
        // its original thread; a copy must never move the charge to another owner.
        let mut unique = HashMap::<&str, &Entry>::new();
        let mut rows = Vec::new();
        for file in paths.iter().filter_map(|path| self.files.get(path)) {
            for entry in &file.entries {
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
                    let mut record = entry.record.clone();
                    if !entry.own_thread {
                        record.owner = None;
                    }
                    rows.push(record);
                }
            }
        }
        rows.extend(unique.into_values().map(|entry| {
            let mut record = entry.record.clone();
            if !entry.own_thread {
                record.owner = None;
            }
            record
        }));
        Snapshot {
            rows,
            files: self.files.len(),
            unreadable,
        }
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

fn parse(mut reader: impl BufRead) -> io::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    let mut owner = None;
    let mut thread = String::new();
    let mut turn = String::new();
    let mut contexts = HashMap::<String, (String, String)>::new();
    let mut modern_turns = HashSet::new();
    let mut total = Tokens::default();
    let mut legacy_allowed = true;
    let mut openai = true;
    let mut line = Vec::new();
    const MAX_LINE: usize = 2 * 1024 * 1024;
    loop {
        line.clear();
        // Bound allocation even for tool results containing huge encoded images.
        let mut complete = false;
        loop {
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
            if end.is_some() {
                complete = true;
                break;
            }
        }
        if !complete {
            break;
        }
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
                if !thread.is_empty() {
                    continue;
                }
                thread = string(&p, "id");
                openai = p["model_provider"]
                    .as_str()
                    .is_none_or(|provider| provider == "openai");
                owner = (p["account_scoped"].as_bool() == Some(true))
                    .then(|| {
                        identity(
                            p["creator_account_id"].as_str()?,
                            p["creator_user_id"].as_str()?,
                        )
                    })
                    .flatten();
                legacy_allowed = p["forked_from_id"].is_null() && p["parent_thread_id"].is_null();
            }
            "turn_context" => {
                turn = string(&p, "turn_id");
                contexts.insert(turn.clone(), (string(&p, "model"), string(&p, "effort")));
            }
            "task_started" => {
                if let Some(id) = p["turn_id"].as_str() {
                    turn = id.to_owned();
                }
            }
            "token_usage_record" | "token_count" if openai => {
                let request = kind == "token_usage_record";
                let current = p["turn_id"].as_str().unwrap_or(&turn).to_owned();
                let (tokens, id) = if request {
                    let Ok(tokens) = serde_json::from_value::<Tokens>(p["usage"].clone()) else {
                        continue;
                    };
                    if let Ok(snapshot) = serde_json::from_value(p["thread_token_usage"].clone()) {
                        total = snapshot;
                    }
                    modern_turns.insert(current.clone());
                    (
                        tokens,
                        p["response_id"]
                            .as_str()
                            .filter(|id| !id.is_empty())
                            .map(str::to_owned),
                    )
                } else {
                    let Ok(snapshot) =
                        serde_json::from_value::<Tokens>(p["info"]["total_token_usage"].clone())
                    else {
                        continue;
                    };
                    let delta = snapshot.delta(total);
                    total = snapshot;
                    if !legacy_allowed {
                        continue;
                    }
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
                let (model, effort) = contexts.get(&current).cloned().unwrap_or_default();
                let actual_model = p["model"]
                    .as_str()
                    .filter(|name| !name.is_empty())
                    .unwrap_or(&model)
                    .to_owned();
                let own_thread =
                    !thread.is_empty() && p["thread_id"].as_str().is_none_or(|id| id == thread);
                entries.push(Entry {
                    id,
                    request,
                    turn: current,
                    own_thread,
                    record: Record {
                        owner: owner.clone(),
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
            }
            _ => {}
        }
    }
    entries.retain(|entry| entry.request || !modern_turns.contains(&entry.turn));
    for entry in &mut entries {
        if let Some((model, effort)) = contexts.get(&entry.turn) {
            if entry.record.model.is_empty() {
                entry.record.model.clone_from(model);
            }
            if entry.record.effort.is_empty() {
                entry.record.effort.clone_from(effort);
            }
        }
        entry.record.cost =
            token_pricing::estimate(&entry.record.model, entry.record.tokens, entry.request);
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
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
}
