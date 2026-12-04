use axum::http::{Method, StatusCode};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};
use server_space_tools::ops::{SpaceApi, SpaceRequest};
use server_space_tools::page_text::{line_range, slice_lines};
use server_space_tools::paths::{fs_url, page_to_path, path_to_page, MAX_RESULT_BYTES};

use super::args::{input_schema, Count, SPACE};
use super::reply::{Outcome, Reply, ToolError};
use super::{annotations, Tools};
use crate::tool::{Caller, ToolDef};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct HistoryArgs {
    #[schemars(description = SPACE)]
    space: String,
    /// Visible Markdown page name, with optional .md suffix.
    page: String,
    /// Number of entries (1–50, default 10).
    #[schemars(range(min = 1, max = 50))]
    limit: Option<usize>,
    /// Pass the previous response's next_before to continue.
    before: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ReadRevisionArgs {
    #[schemars(description = SPACE)]
    space: String,
    /// Visible Markdown page name, with optional .md suffix.
    page: String,
    /// Full 40-hex Git commit ID from history.
    revision: String,
    /// First line to return (1-based).
    offset: Option<Count>,
    /// Maximum number of lines.
    limit: Option<Count>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct DiffArgs {
    #[schemars(description = SPACE)]
    space: String,
    /// Visible Markdown page name, with optional .md suffix.
    page: String,
    /// Full 40-hex Git commit ID for the older side.
    from_revision: String,
    /// Full 40-hex Git commit ID for the newer side.
    to_revision: String,
}

pub(super) fn definitions() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "history",
            title: "List page revisions",
            description: "List commits for one Markdown path. Requires Write \
                         access and Git history. Uses the exact path."
                .into(),
            input_schema: input_schema::<HistoryArgs>(),
            annotations: annotations(true, false, true),
        },
        ToolDef {
            name: "read_revision",
            title: "Read a historical page",
            description: "Read Markdown from a Git commit. Offset/limit return numbered lines. \
                         Git IDs differ from write revision tokens."
                .into(),
            input_schema: input_schema::<ReadRevisionArgs>(),
            annotations: annotations(true, false, true),
        },
        ToolDef {
            name: "diff",
            title: "Compare page revisions",
            description: "Return a bounded unified diff for one Markdown path \
                         between two Git commits."
                .into(),
            input_schema: input_schema::<DiffArgs>(),
            annotations: annotations(true, false, true),
        },
    ]
}

fn checked_revision(value: &str) -> Result<&str, ToolError> {
    if value.len() == 40 && value.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(value)
    } else {
        Err("Expected a full 40-hex Git revision ID".into())
    }
}

fn revision_path(page: &str) -> Result<String, ToolError> {
    let path = page_to_path(page).map_err(|_| ToolError::new("Invalid Markdown page path"))?;
    if path.len() > 512 || !path.ends_with(".md") {
        return Err("Expected a visible Markdown page path of at most 512 bytes".into());
    }
    Ok(path)
}

impl Tools {
    async fn revision_query(
        &self,
        caller: &Caller,
        space: &str,
        path: &str,
        query: &str,
    ) -> Result<Value, ToolError> {
        // Use exactly the same host path as the native page tools. Only the
        // host constructs the credential and determines the space router.
        let url = fs_url(path);
        let encoded = url.strip_prefix("/.fs/").expect("fs_url prefix");
        let req = SpaceRequest {
            method: Method::GET,
            path_and_query: format!("/.revisions/{encoded}?exact_page=1{query}"),
            headers: Vec::new(),
            body: Vec::new(),
        };
        let reply = self
            .api(caller, space)
            .send(req)
            .await
            .map_err(|_| ToolError::new("Page revision request could not be completed"))?;
        match reply.status {
            StatusCode::OK => serde_json::from_slice(&reply.body)
                .map_err(|_| ToolError::new("Invalid page revision response")),
            StatusCode::NOT_FOUND => {
                let value = serde_json::from_slice::<Value>(&reply.body).ok();
                if value.as_ref().and_then(|v| v.get("error")).is_some() {
                    Err("Page history is unavailable for this space".into())
                } else {
                    Err("The page or its Git revision could not be found".into())
                }
            }
            StatusCode::PAYLOAD_TOO_LARGE => {
                Err("Historical revision exceeds the read limit".into())
            }
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                Err("Page revision access denied".into())
            }
            _ => Err("Page revision request could not be completed".into()),
        }
    }

    pub(super) async fn history(&self, caller: &Caller, args: HistoryArgs) -> Outcome {
        let path = revision_path(&args.page)?;
        let limit = args.limit.unwrap_or(10);
        if !(1..=50).contains(&limit) {
            return Err("Limit must be from 1 to 50".into());
        }
        let mut query = format!("&limit={limit}");
        if let Some(before) = args.before.as_deref() {
            query.push_str(&format!("&before={}", checked_revision(before)?));
        }
        let mut data = self
            .revision_query(caller, &args.space, &path, &query)
            .await?;
        data["page"] = json!(path_to_page(&path));
        let text = serde_json::to_string_pretty(&data)
            .map_err(|_| ToolError::new("Invalid history result"))?;
        Ok(Reply::text(text).with_structured(data))
    }

    pub(super) async fn read_revision(&self, caller: &Caller, args: ReadRevisionArgs) -> Outcome {
        let path = revision_path(&args.page)?;
        let revision = checked_revision(&args.revision)?;
        let data = self
            .revision_query(caller, &args.space, &path, &format!("&rev={revision}"))
            .await?;
        let text = data["text"].as_str().ok_or("Missing revision text")?;
        let lines: Vec<_> = text.lines().collect();
        let offset = args.offset.map(|n| n.0);
        let limit = args.limit.map(|n| n.0);
        let range = line_range(lines.len(), offset, limit, "revision")?;
        let numbered = offset.is_some() || limit.is_some();
        let (text, next_offset, truncated) = if !numbered && text.len() <= MAX_RESULT_BYTES {
            (text.to_owned(), None, false)
        } else {
            let slice = slice_lines(&lines, range, numbered, MAX_RESULT_BYTES);
            (
                slice.text,
                slice
                    .next_line
                    .or_else(|| (range.1 < lines.len()).then_some(range.1 + 1)),
                slice.next_line.is_some(),
            )
        };
        Ok(
            Reply::text(text).with_meta(json!({"page": path_to_page(&path), "revision": revision,
            "lines": lines.len(), "next_offset": next_offset, "truncated": truncated})),
        )
    }

    pub(super) async fn diff_revision(&self, caller: &Caller, args: DiffArgs) -> Outcome {
        let path = revision_path(&args.page)?;
        let from = checked_revision(&args.from_revision)?;
        let to = checked_revision(&args.to_revision)?;
        let data = self
            .revision_query(caller, &args.space, &path, &format!("&rev={from}&to={to}"))
            .await?;
        let diff = data["diff"].as_str().ok_or("Missing revision diff")?;
        Ok(
            Reply::text(diff).with_meta(json!({"page": path_to_page(&path),
            "from_revision": from, "to_revision": to, "truncated": data["truncated"]})),
        )
    }
}
