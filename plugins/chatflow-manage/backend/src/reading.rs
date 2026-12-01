//! The three read-only tools (`read`, `search`, `tree`) DELIVERY's reading loop is offered, each
//! served by the manage plugin's discovery on the repository. Nothing here writes or runs.

use crate::data::Data;
use crate::flow::Flow;
use cc_protocol::contracts::manage::{DiscoverParams, methods as manage_methods};
use cc_protocol::contracts::model::{ToolCall, ToolSpec};
use serde_json::{Value, json};

/// One read the discovery made: how it is named in the question, and what it gave.
pub(crate) struct Found {
    pub call: String,
    pub output: String,
}

pub(crate) fn tools(data: &Data) -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: "read".into(),
            description: data.text("tool_read", &[]),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "The file, from the repository's top folder."},
                    "from": {"type": "integer", "minimum": 1, "description": "The first line to read. Leave out to start at the top."},
                    "lines": {"type": "integer", "minimum": 1, "description": "How many lines to read."}
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        },
        ToolSpec {
            name: "search".into(),
            description: data.text("tool_search", &[]),
            parameters: json!({
                "type": "object",
                "properties": {
                    "text": {"type": "string", "description": "The exact text to find: a word or a name, not a sentence."},
                    "under": {"type": "string", "description": "A folder to search in. Leave out to search everywhere."}
                },
                "required": ["text"],
                "additionalProperties": false
            }),
        },
        ToolSpec {
            name: "tree".into(),
            description: data.text("tool_tree", &[]),
            parameters: json!({
                "type": "object",
                "properties": {"path": {"type": "string", "description": "The folder. Leave out for the top folder."}},
                "additionalProperties": false
            }),
        },
    ]
}

/// `text` when it fits `most` characters; else its head and tail with `cut` between them, both cut
/// at line ends.
pub(crate) fn head_tail(text: &str, most: usize, cut: impl Fn(usize) -> String) -> String {
    if text.len() <= most {
        return text.to_owned();
    }
    let half = most / 2;
    let mut head = half;
    while !text.is_char_boundary(head) {
        head -= 1;
    }
    let head = text[..head].rfind('\n').map_or(head, |at| at + 1);
    let mut tail = text.len() - half;
    while !text.is_char_boundary(tail) {
        tail += 1;
    }
    let tail = text[tail..].find('\n').map_or(tail, |at| tail + at + 1);
    if tail <= head {
        return text.to_owned();
    }
    format!("{}{}{}", &text[..head], cut(text[head..tail].lines().count()), &text[tail..])
}

/// A discovery answer as text. The contract leaves the items' fields open (`{text}`, `{hits}`,
/// `{entries}`), so an item is read by the names such answers use and shown whole otherwise.
pub(crate) fn shown(data: &Data, answer: &Value) -> String {
    fn word<'a>(item: &'a Value, names: &[&str]) -> Option<&'a str> {
        names.iter().find_map(|name| item.get(name).and_then(Value::as_str)).filter(|text| !text.is_empty())
    }
    if let Some(text) = answer.get("text").and_then(Value::as_str) {
        return if text.is_empty() { data.text("tool_empty", &[]) } else { text.to_owned() };
    }
    let items = answer.get("hits").or_else(|| answer.get("entries")).and_then(Value::as_array);
    let Some(items) = items else { return answer.to_string() };
    let lines: Vec<String> = items
        .iter()
        .map(|item| match item {
            Value::String(text) => text.clone(),
            Value::Object(_) => {
                let Some(path) = word(item, &["path", "file", "name"]) else { return item.to_string() };
                let folder = item.get("dir").and_then(Value::as_bool).unwrap_or(false) || matches!(word(item, &["kind", "type"]), Some("dir" | "folder" | "directory"));
                let line = item.get("line").and_then(Value::as_u64).map(|line| format!(":{line}")).unwrap_or_default();
                let text = word(item, &["text", "snippet", "preview"]).map(|text| format!(": {}", text.trim_end())).unwrap_or_default();
                format!("{path}{}{line}{text}", if folder && !path.ends_with('/') { "/" } else { "" })
            }
            other => other.to_string(),
        })
        .collect();
    if lines.is_empty() { data.text("tool_empty", &[]) } else { lines.join("\n") }
}

/// A path as the discovery takes it: from the repository's top folder, without `./` or a leading `/`.
fn repo_path(path: &str) -> String {
    let path = path.trim();
    let path = path.strip_prefix("./").unwrap_or(path);
    path.trim_start_matches('/').to_owned()
}

impl Flow {
    /// One read-only tool call: what it is called in the question, and its answer (Err: the
    /// text the model is shown instead, ending with what to try next).
    pub(crate) async fn discover(&self, data: &Data, repo: &str, via: &str, call: &ToolCall) -> (String, Result<String, String>) {
        let name = call.name.as_str();
        let arguments = if call.arguments.trim().is_empty() { Some(json!({})) } else { serde_json::from_str::<Value>(&call.arguments).ok().filter(Value::is_object) };
        let Some(arguments) = arguments else {
            return (name.to_owned(), Err(data.text("tool_bad_args", &[("name", name)])));
        };
        let text = |field: &str| arguments.get(field).and_then(Value::as_str).unwrap_or("").trim().to_owned();
        // A small model often writes a number as text ("40"): it is the number.
        let number = |field: &str| {
            let value = arguments.get(field)?;
            value.as_u64().or_else(|| value.as_str().and_then(|text| text.trim().parse::<u64>().ok())).map(|value| value.min(u64::from(u32::MAX)) as u32)
        };
        let mut params = DiscoverParams { repo: repo.to_owned(), via: via.to_owned(), ..DiscoverParams::default() };
        let (method, label) = match name {
            "read" => {
                params.path = repo_path(&text("path"));
                params.from = number("from");
                params.lines = Some(number("lines").unwrap_or(data.limits.read_lines));
                let from = params.from.map(|from| format!(" from line {from}")).unwrap_or_default();
                (manage_methods::DISCOVER_READ, format!("read {}{from}", params.path))
            }
            "search" => {
                params.text = text("text");
                params.under = repo_path(&text("under"));
                params.limit = Some(data.limits.search_hits);
                let under = if params.under.is_empty() { String::new() } else { format!(" under {}", params.under) };
                (manage_methods::DISCOVER_SEARCH, format!("search \"{}\"{under}", params.text))
            }
            "tree" => {
                params.path = repo_path(&text("path"));
                (manage_methods::DISCOVER_TREE, format!("tree {}", if params.path.is_empty() { "(top folder)" } else { &params.path }))
            }
            other => return (other.to_owned(), Err(data.text("tool_unknown", &[("name", other)]))),
        };
        let params = match serde_json::to_value(&params) {
            Ok(params) => params,
            Err(error) => return (label, Err(error.to_string())),
        };
        let outcome = match self.ctx() {
            Ok(ctx) => ctx.call(method, params).await,
            Err(error) => Err(error),
        };
        match outcome {
            Ok(answer) => {
                let empty_search = name == "search" && answer.get("hits").and_then(Value::as_array).is_some_and(Vec::is_empty);
                if empty_search {
                    return (label, Err(data.text("tool_no_hits", &[("text", &text("text"))])));
                }
                (label, Ok(shown(data, &answer)))
            }
            Err(error) => (label, Err(data.text("tool_failed", &[("error", &error.message)]))),
        }
    }
}
