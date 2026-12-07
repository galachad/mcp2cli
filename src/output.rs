//! Human-readable rendering of MCP results.

use crate::coerce::type_label;
use serde_json::Value;
use std::fmt::Write;

fn s<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

fn first_line(text: &str) -> &str {
    text.trim().lines().next().unwrap_or("").trim()
}

/// `name(a: string, b?: integer)`
pub fn signature(tool: &Value) -> String {
    let name = s(tool, "name").unwrap_or("?");
    let schema = tool.get("inputSchema").cloned().unwrap_or(Value::Null);
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let params: Vec<String> = schema
        .get("properties")
        .and_then(Value::as_object)
        .map(|p| {
            p.iter()
                .map(|(k, v)| {
                    let opt = if required.contains(&k.as_str()) {
                        ""
                    } else {
                        "?"
                    };
                    format!("{k}{opt}: {}", type_label(v))
                })
                .collect()
        })
        .unwrap_or_default();
    format!("{name}({})", params.join(", "))
}

pub fn render_tools(tools: &[Value]) -> String {
    if tools.is_empty() {
        return "(no tools)\n".into();
    }
    let mut out = String::new();
    for t in tools {
        let _ = writeln!(out, "{}", signature(t));
        if let Some(d) = s(t, "description")
            .map(first_line)
            .filter(|d| !d.is_empty())
        {
            let _ = writeln!(out, "    {d}");
        }
    }
    out
}

pub fn render_tool_detail(tool: &Value) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "{}", s(tool, "name").unwrap_or("?"));
    if let Some(d) = s(tool, "description") {
        let _ = writeln!(out, "\n{}", d.trim());
    }
    let schema = tool.get("inputSchema").cloned().unwrap_or(Value::Null);
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    match schema.get("properties").and_then(Value::as_object) {
        Some(p) if !p.is_empty() => {
            let _ = writeln!(out, "\nArguments:");
            for (k, v) in p {
                let req = if required.contains(&k.as_str()) {
                    "required"
                } else {
                    "optional"
                };
                let _ = write!(out, "  --arg {k}=<{}>  ({req})", type_label(v));
                if let Some(def) = v.get("default") {
                    let _ = write!(out, " [default: {def}]");
                }
                let _ = writeln!(out);
                if let Some(d) = s(v, "description") {
                    let _ = writeln!(out, "      {}", d.trim());
                }
            }
        }
        _ => {
            let _ = writeln!(out, "\n(no arguments)");
        }
    }
    out
}

pub fn render_resources(items: &[Value], kind: &str) -> String {
    if items.is_empty() {
        return format!("(no {kind})\n");
    }
    let mut out = String::new();
    for r in items {
        let uri = s(r, "uri").or_else(|| s(r, "uriTemplate")).unwrap_or("?");
        let name = s(r, "name").unwrap_or("");
        let mime = s(r, "mimeType")
            .map(|m| format!(" [{m}]"))
            .unwrap_or_default();
        let _ = writeln!(out, "{uri}  {name}{mime}");
        if let Some(d) = s(r, "description")
            .map(first_line)
            .filter(|d| !d.is_empty())
        {
            let _ = writeln!(out, "    {d}");
        }
    }
    out
}

pub fn render_prompts(items: &[Value]) -> String {
    if items.is_empty() {
        return "(no prompts)\n".into();
    }
    let mut out = String::new();
    for p in items {
        let args: Vec<String> = p
            .get("arguments")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .map(|x| {
                        let opt = if x.get("required") == Some(&Value::Bool(true)) {
                            ""
                        } else {
                            "?"
                        };
                        format!("{}{opt}", s(x, "name").unwrap_or("?"))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let _ = writeln!(out, "{}({})", s(p, "name").unwrap_or("?"), args.join(", "));
        if let Some(d) = s(p, "description")
            .map(first_line)
            .filter(|d| !d.is_empty())
        {
            let _ = writeln!(out, "    {d}");
        }
    }
    out
}

/// Render one content block (tool result, prompt message or resource contents).
pub fn render_content_block(c: &Value) -> String {
    match s(c, "type") {
        Some("text") => s(c, "text").unwrap_or("").to_string(),
        Some(kind @ ("image" | "audio")) => {
            let mime = s(c, "mimeType").unwrap_or("?");
            if let Some(p) = s(c, "savedTo") {
                let n = c.get("size").and_then(Value::as_u64).unwrap_or(0);
                return format!("[{kind} saved to {p} ({mime}, {n} bytes)]");
            }
            let n = s(c, "data").map(str::len).unwrap_or(0);
            format!(
                "[{kind}: {mime}, {n} base64 chars; use --save-dir DIR to write it to a file, or --json]"
            )
        }
        Some("resource") => c
            .get("resource")
            .map(render_resource_contents)
            .unwrap_or_default(),
        Some("resource_link") => format!("[resource link: {}]", s(c, "uri").unwrap_or("?")),
        _ => serde_json::to_string_pretty(c).unwrap_or_default(),
    }
}

pub fn render_resource_contents(r: &Value) -> String {
    match s(r, "text") {
        Some(t) => t.to_string(),
        None => {
            if let Some(p) = s(r, "savedTo") {
                let n = r.get("size").and_then(Value::as_u64).unwrap_or(0);
                return format!(
                    "[resource {} saved to {p} ({}, {n} bytes)]",
                    s(r, "uri").unwrap_or("?"),
                    s(r, "mimeType").unwrap_or("?")
                );
            }
            let n = s(r, "blob").map(str::len).unwrap_or(0);
            format!(
                "[binary resource: {} {}, {n} base64 chars; use --save-dir DIR to write it to a file, or --json]",
                s(r, "uri").unwrap_or("?"),
                s(r, "mimeType").unwrap_or("")
            )
        }
    }
}

/// Text rendering of a `tools/call` result.
pub fn render_call_result(res: &Value) -> String {
    let mut parts: Vec<String> = res
        .get("content")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(render_content_block).collect())
        .unwrap_or_default();
    if parts.is_empty() {
        if let Some(sc) = res.get("structuredContent") {
            parts.push(serde_json::to_string_pretty(sc).unwrap_or_default());
        }
    }
    parts.join("\n")
}

pub fn render_prompt_result(res: &Value) -> String {
    let mut out = String::new();
    if let Some(d) = s(res, "description") {
        let _ = writeln!(out, "# {d}\n");
    }
    if let Some(msgs) = res.get("messages").and_then(Value::as_array) {
        for m in msgs {
            let role = s(m, "role").unwrap_or("?");
            let body = m
                .get("content")
                .map(render_content_block)
                .unwrap_or_default();
            let _ = writeln!(out, "[{role}] {body}");
        }
    }
    out
}

/// Print a command result: the same rendering for a live command and for `jobs result`.
///
/// `kind` names the command that produced `value` (`tools`, `describe`, `call`, `resources`,
/// `read`, `prompts`, `prompt`, `info`); anything else is printed as JSON in text mode.
pub fn present(
    kind: &str,
    value: &Value,
    format: crate::format::OutputFormat,
    jq: Option<&str>,
) -> anyhow::Result<()> {
    use crate::format::emit;
    let empty = Vec::new();
    let arr = |v: &Value| v.as_array().cloned().unwrap_or_default();
    match kind {
        "tools" => emit(format, jq, value, || render_tools(&arr(value))),
        "describe" => emit(format, jq, value, || render_tool_detail(value)),
        "call" => {
            let filter_input = if jq.is_some() {
                crate::format::call_filter_input(value)
            } else {
                value.clone()
            };
            emit(format, jq, &filter_input, || {
                let text = render_call_result(value);
                if text.is_empty() || text.ends_with('\n') {
                    text
                } else {
                    format!("{text}\n")
                }
            })
        }
        "resources" => emit(format, jq, value, || {
            let resources = value
                .get("resources")
                .and_then(Value::as_array)
                .unwrap_or(&empty);
            let templates = value
                .get("resourceTemplates")
                .and_then(Value::as_array)
                .unwrap_or(&empty);
            let mut s = render_resources(resources, "resources");
            if !templates.is_empty() {
                s.push_str("\nTemplates:\n");
                s.push_str(&render_resources(templates, "templates"));
            }
            s
        }),
        "read" => emit(format, jq, value, || {
            value
                .get("contents")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .map(render_resource_contents)
                        .collect::<Vec<_>>()
                        .join("\n")
                        + "\n"
                })
                .unwrap_or_default()
        }),
        "prompts" => emit(format, jq, value, || render_prompts(&arr(value))),
        "prompt" => emit(format, jq, value, || render_prompt_result(value)),
        _ => emit(format, jq, value, || {
            format!(
                "{}\n",
                serde_json::to_string_pretty(value).unwrap_or_default()
            )
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tool() -> Value {
        json!({
            "name": "add",
            "description": "Add two numbers\nmore text",
            "inputSchema": {"type":"object","properties":{"a":{"type":"number","description":"first"},"b":{"type":"integer"}},"required":["a"]}
        })
    }

    #[test]
    fn signature_marks_optional() {
        assert_eq!(signature(&tool()), "add(a: number, b?: integer)");
    }

    #[test]
    fn tools_list_uses_first_line() {
        let out = render_tools(&[tool()]);
        assert!(out.contains("add(a: number, b?: integer)\n    Add two numbers\n"));
        assert!(!out.contains("more text"));
    }

    #[test]
    fn detail_lists_arguments() {
        let out = render_tool_detail(&tool());
        assert!(out.contains("--arg a=<number>  (required)"));
        assert!(out.contains("--arg b=<integer>  (optional)"));
        assert!(out.contains("first"));
    }

    #[test]
    fn call_result_rendering() {
        let res = json!({"content":[{"type":"text","text":"hello"},{"type":"image","mimeType":"image/png","data":"AAAA"}]});
        let out = render_call_result(&res);
        assert!(out.starts_with("hello\n[image: image/png, 4 base64 chars"));
        let res = json!({"content":[],"structuredContent":{"x":1}});
        assert!(render_call_result(&res).contains("\"x\": 1"));
        let res =
            json!({"content":[{"type":"resource","resource":{"uri":"file:///a","text":"body"}}]});
        assert_eq!(render_call_result(&res), "body");
    }
}
