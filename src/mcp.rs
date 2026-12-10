//! MCP 服务器：通过 stdio JSON-RPC 暴露 wxkit 命令，供 Claude/Cursor/OpenCode 调用。
//!
//! 协议：Model Context Protocol stdio 传输（换行分隔的 JSON-RPC 2.0）。
//! 每个工具调用都以子进程方式运行本二进制的对应命令（统一 --json 输出），
//! 与 CLI 共享同一套实现；清理类工具只暴露只读预览，不接受 --execute。

use anyhow::{Context as _, Result};
use serde_json::{json, Value};
use std::io::{BufRead, Read, Seek, Write};
use std::path::PathBuf;
use std::process::Command as Process;
use std::time::{Duration, Instant};

const PROTOCOL_VERSION: &str = "2024-11-05";
const DEFAULT_TIMEOUT_SECS: u64 = 900;

pub fn run(extra_globals: &[String]) -> Result<()> {
    spawn_warmup(extra_globals);
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let message: Value = match serde_json::from_str(&line) {
            Ok(value) => value,
            Err(_) => {
                write_message(
                    &mut stdout,
                    error_response(&Value::Null, -32700, "Parse error"),
                )?;
                continue;
            }
        };
        let id = message.get("id").cloned().unwrap_or(Value::Null);
        if id.is_null() {
            // 通知：initialized / cancelled 等无需应答
            continue;
        }
        let method = message.get("method").and_then(Value::as_str).unwrap_or("");
        let params = message.get("params").cloned().unwrap_or(json!({}));
        let response = match method {
            "initialize" => Ok(initialize(&params)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tools() })),
            "tools/call" => call_tool(&params, extra_globals),
            _ => Ok(error_response(&id, -32601, "Method not found")),
        };
        let result = match response {
            Ok(value) => value,
            Err(error) => error_response(&id, -32603, &format!("{error:#}")),
        };
        write_message(
            &mut stdout,
            json!({"jsonrpc":"2.0","id":id,"result":result}),
        )?;
    }
    Ok(())
}

fn write_message(stdout: &mut std::io::Stdout, message: Value) -> Result<()> {
    writeln!(stdout, "{message}")?;
    stdout.flush()?;
    Ok(())
}

/// 后台预热：把账号下 session/message/contact 库的明文快照提前建好。
/// snapshot() 对已有缓存是毫秒级返回，所以与前台查询的锁竞争可以忽略。
/// 只写 stderr 日志（stdout 是 MCP 通道），任何失败都不影响服务器。
fn spawn_warmup(extra_globals: &[String]) {
    if std::env::var("WXKIT_MCP_WARMUP").is_ok_and(|v| v == "0") {
        return;
    }
    let args = extra_globals.to_vec();
    let spawned = std::thread::Builder::new()
        .name("wxkit-warmup".into())
        .spawn(move || match warm_cache(&args) {
            Ok(count) => eprintln!("wxkit mcp: warmup complete ({count} databases ready)"),
            Err(error) => eprintln!("wxkit mcp: warmup skipped: {error:#}"),
        });
    if let Err(error) = spawned {
        eprintln!("wxkit mcp: warmup thread unavailable: {error}");
    }
}

fn warm_cache(extra_globals: &[String]) -> Result<usize> {
    let mut dir: Option<PathBuf> = None;
    let mut wxid: Option<String> = None;
    let mut rest = extra_globals.iter();
    while let Some(flag) = rest.next() {
        match flag.as_str() {
            "--wechat-data-dir" => dir = rest.next().map(PathBuf::from),
            "--wxid" => wxid = rest.next().cloned(),
            _ => {}
        }
    }
    let root = crate::core::paths::data_root(dir.as_deref())?;
    let mut accounts = crate::core::accounts::discover(&root)?;
    if let Some(wxid) = &wxid {
        accounts.retain(|a| &a.wxid == wxid);
    }
    let home = crate::core::paths::home()?;
    let (data, cache_dir) = crate::platform::storage(&home);
    let mut warmed = 0;
    for account in &accounts {
        let store = match crate::core::keystore::Store::load(&data, &account.wxid) {
            Ok(store) => store,
            Err(error) => {
                eprintln!(
                    "wxkit mcp: warmup {}: keys unavailable: {error:#}",
                    account.wxid
                );
                continue;
            }
        };
        let dbs = account.scan()?;
        for db in dbs
            .iter()
            .filter(|d| matches!(d.category, "session" | "message" | "contact"))
        {
            match crate::core::cache::snapshot(
                &root,
                &cache_dir,
                &account.wxid,
                db,
                store.keys.get(&db.rel_path),
            ) {
                Ok(_) => warmed += 1,
                Err(error) => {
                    eprintln!("wxkit mcp: warmup {}: {error:#}", db.rel_path);
                }
            }
        }
    }
    Ok(warmed)
}

fn initialize(params: &Value) -> Value {
    let requested = params.get("protocolVersion").and_then(Value::as_str);
    json!({
        "protocolVersion": requested.unwrap_or(PROTOCOL_VERSION),
        "capabilities": { "tools": {} },
        "serverInfo": {
            "name": "wxkit",
            "version": env!("CARGO_PKG_VERSION"),
        },
    })
}

fn error_response(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

fn call_tool(params: &Value, extra_globals: &[String]) -> Result<Value> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .context("缺少工具名")?;
    let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
    let Some(schema) = tools()
        .into_iter()
        .find(|tool| tool.get("name").and_then(Value::as_str) == Some(name))
    else {
        anyhow::bail!("未知工具：{name}");
    };
    if let Err(message) = validate_arguments(
        schema.get("inputSchema").unwrap_or(&Value::Null),
        &arguments,
    ) {
        anyhow::bail!("{message}");
    }
    let argv = build_argv(name, &arguments, extra_globals)?;
    let started = Instant::now();
    // 输出写入临时文件而不是管道：大体积 JSON 会占满管道缓冲区，
    // 导致子进程永远阻塞在 write 上，父进程只能等到超时。
    let mut out_file = tempfile::tempfile().context("无法创建临时文件")?;
    let mut err_file = tempfile::tempfile().context("无法创建临时文件")?;
    let mut child = Process::new(std::env::current_exe()?)
        .args(&argv)
        .stdout(out_file.try_clone().context("无法复制临时文件句柄")?)
        .stderr(err_file.try_clone().context("无法复制临时文件句柄")?)
        .spawn()
        .context("无法启动 wxkit 子进程")?;
    let timeout = Duration::from_secs(
        std::env::var("WXKIT_MCP_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_TIMEOUT_SECS),
    );
    let mut timed_out = false;
    let mut status: Option<std::process::ExitStatus> = None;
    loop {
        match child.try_wait()? {
            Some(s) => {
                status = Some(s);
                break;
            }
            None if started.elapsed() > timeout => {
                timed_out = true;
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    }
    let mut stdout = String::new();
    let mut stderr = String::new();
    out_file.seek(std::io::SeekFrom::Start(0))?;
    out_file.read_to_string(&mut stdout)?;
    err_file.seek(std::io::SeekFrom::Start(0))?;
    err_file.read_to_string(&mut stderr)?;
    if timed_out {
        return Ok(text_result(
            format!("命令超时（超过 {} 秒未完成）。", timeout.as_secs()),
            true,
        ));
    }
    if !status.unwrap_or_default().success() {
        let detail = if stderr.trim().is_empty() {
            stdout.trim().to_string()
        } else {
            stderr.trim().to_string()
        };
        return Ok(text_result(detail, true));
    }
    let mut text = stdout.trim().to_string();
    if text.is_empty() {
        text = "(no output)".to_string();
    }
    Ok(text_result(text, false))
}

fn text_result(text: String, is_error: bool) -> Value {
    json!({ "content": [{ "type": "text", "text": text }], "isError": is_error })
}

/// 简单校验：必填字段存在；未在 schema 中声明的字段报错。
fn validate_arguments(schema: &Value, arguments: &Value) -> std::result::Result<(), String> {
    let Some(object) = arguments.as_object() else {
        return Err("参数必须是对象".to_string());
    };
    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        for field in required {
            if !object.contains_key(field.as_str().unwrap_or_default()) {
                return Err(format!("缺少必填参数：{field}"));
            }
        }
    }
    if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
        for key in object.keys() {
            if !properties.contains_key(key) {
                return Err(format!("未知参数：{key}"));
            }
        }
    }
    Ok(())
}

fn as_str(arguments: &Value, key: &str) -> Option<String> {
    arguments
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn as_usize(arguments: &Value, key: &str) -> Option<usize> {
    arguments
        .get(key)
        .and_then(Value::as_u64)
        .map(|v| v as usize)
}

fn as_str_list(arguments: &Value, key: &str) -> Vec<String> {
    arguments
        .get(key)
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn as_bool(arguments: &Value, key: &str) -> bool {
    arguments.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn push_flag(argv: &mut Vec<String>, flag: &str) {
    argv.push(flag.to_string());
}

fn push_value(argv: &mut Vec<String>, value: &str) {
    argv.push(value.to_string());
}

/// 把工具参数翻译为 CLI 参数。`--json` 由全局参数机制覆盖所有子命令。
fn build_argv(tool: &str, args: &Value, extra_globals: &[String]) -> Result<Vec<String>> {
    let mut argv: Vec<String> = extra_globals.to_vec();
    match tool {
        "accounts" => {
            push_flag(&mut argv, "accounts");
        }
        "sessions_list" => {
            push_flag(&mut argv, "sessions");
            push_flag(&mut argv, "list");
            if let Some(v) = as_usize(args, "limit") {
                push_flag(&mut argv, "--limit");
                push_value(&mut argv, &v.to_string());
            }
            if let Some(v) = as_usize(args, "offset") {
                push_flag(&mut argv, "--offset");
                push_value(&mut argv, &v.to_string());
            }
            if as_bool(args, "include_hidden") {
                push_flag(&mut argv, "--include-hidden");
            }
        }
        "unread" => {
            push_flag(&mut argv, "unread");
            if let Some(v) = as_usize(args, "limit") {
                push_flag(&mut argv, "--limit");
                push_value(&mut argv, &v.to_string());
            }
            if let Some(v) = as_usize(args, "messages_per_chat") {
                push_flag(&mut argv, "--messages-per-chat");
                push_value(&mut argv, &v.to_string());
            }
            if as_bool(args, "include_hidden") {
                push_flag(&mut argv, "--include-hidden");
            }
        }
        "new_messages" => {
            push_flag(&mut argv, "new-messages");
            if let Some(v) = as_str(args, "since") {
                push_flag(&mut argv, "--since");
                push_value(&mut argv, &v);
            }
            if let Some(v) = as_usize(args, "hours") {
                push_flag(&mut argv, "--hours");
                push_value(&mut argv, &v.to_string());
            }
            if let Some(v) = as_usize(args, "limit_chats") {
                push_flag(&mut argv, "--limit-chats");
                push_value(&mut argv, &v.to_string());
            }
            if as_bool(args, "include_hidden") {
                push_flag(&mut argv, "--include-hidden");
            }
        }
        "messages_list" => {
            push_flag(&mut argv, "messages");
            push_flag(&mut argv, "list");
            push_flag(&mut argv, "--chat");
            push_value(&mut argv, &required_str(args, "chat")?);
            range_args(args, &mut argv);
            if let Some(v) = as_usize(args, "limit") {
                push_flag(&mut argv, "--limit");
                push_value(&mut argv, &v.to_string());
            }
            if let Some(v) = as_usize(args, "offset") {
                push_flag(&mut argv, "--offset");
                push_value(&mut argv, &v.to_string());
            }
            if as_bool(args, "desc") {
                push_flag(&mut argv, "--desc");
            }
            for kind in as_str_list(args, "kinds") {
                push_flag(&mut argv, "--type");
                push_value(&mut argv, &kind);
            }
        }
        "messages_search" => {
            push_flag(&mut argv, "messages");
            push_flag(&mut argv, "search");
            if let Some(keyword) = as_str(args, "keyword") {
                push_value(&mut argv, &keyword);
            }
            for chat in as_str_list(args, "chats") {
                push_flag(&mut argv, "--chat");
                push_value(&mut argv, &chat);
            }
            for sender in as_str_list(args, "senders") {
                push_flag(&mut argv, "--sender");
                push_value(&mut argv, &sender);
            }
            range_args(args, &mut argv);
            if let Some(v) = as_usize(args, "limit") {
                push_flag(&mut argv, "--limit");
                push_value(&mut argv, &v.to_string());
            }
            for kind in as_str_list(args, "kinds") {
                push_flag(&mut argv, "--type");
                push_value(&mut argv, &kind);
            }
            if let Some(cursor) = as_str(args, "cursor") {
                push_flag(&mut argv, "--cursor");
                push_value(&mut argv, &cursor);
            }
            if let Some(v) = as_usize(args, "offset") {
                push_flag(&mut argv, "--offset");
                push_value(&mut argv, &v.to_string());
            }
        }
        "messages_context" => {
            push_flag(&mut argv, "messages");
            push_flag(&mut argv, "context");
            push_flag(&mut argv, "--chat");
            push_value(&mut argv, &required_str(args, "chat")?);
            match (as_str(args, "server_id"), as_str(args, "local_id")) {
                (Some(id), None) => {
                    push_flag(&mut argv, "--server-id");
                    push_value(&mut argv, &id);
                }
                (None, Some(id)) => {
                    push_flag(&mut argv, "--local-id");
                    push_value(&mut argv, &id);
                }
                _ => anyhow::bail!("messages_context 需要提供 server_id 或 local_id 之一"),
            }
            if let Some(v) = as_usize(args, "before") {
                push_flag(&mut argv, "--before");
                push_value(&mut argv, &v.to_string());
            }
            if let Some(v) = as_usize(args, "after") {
                push_flag(&mut argv, "--after");
                push_value(&mut argv, &v.to_string());
            }
        }
        "messages_export" => {
            push_flag(&mut argv, "messages");
            push_flag(&mut argv, "export");
            push_flag(&mut argv, "--chat");
            push_value(&mut argv, &required_str(args, "chat")?);
            push_flag(&mut argv, "--format");
            push_value(
                &mut argv,
                &as_str(args, "format").unwrap_or_else(|| "md".to_string()),
            );
            if let Some(out) = as_str(args, "out") {
                push_flag(&mut argv, "--out");
                push_value(&mut argv, &out);
            }
            range_args(args, &mut argv);
            if let Some(v) = as_usize(args, "limit") {
                push_flag(&mut argv, "--limit");
                push_value(&mut argv, &v.to_string());
            }
        }
        "contacts_list" => {
            push_flag(&mut argv, "contacts");
            push_flag(&mut argv, "list");
            if let Some(kind) = as_str(args, "kind") {
                push_flag(&mut argv, "--kind");
                push_value(&mut argv, &kind);
            }
            if let Some(label) = as_str(args, "label") {
                push_flag(&mut argv, "--label");
                push_value(&mut argv, &label);
            }
            if let Some(v) = as_usize(args, "limit") {
                push_flag(&mut argv, "--limit");
                push_value(&mut argv, &v.to_string());
            }
            if let Some(v) = as_usize(args, "offset") {
                push_flag(&mut argv, "--offset");
                push_value(&mut argv, &v.to_string());
            }
        }
        "contacts_search" => {
            push_flag(&mut argv, "contacts");
            push_flag(&mut argv, "search");
            push_value(&mut argv, &required_str(args, "query")?);
            if let Some(v) = as_usize(args, "limit") {
                push_flag(&mut argv, "--limit");
                push_value(&mut argv, &v.to_string());
            }
        }
        "contacts_detail" => {
            push_flag(&mut argv, "contacts");
            push_flag(&mut argv, "detail");
            push_value(&mut argv, &required_str(args, "query")?);
        }
        "stats" => {
            push_flag(&mut argv, "stats");
            if let Some(chat) = as_str(args, "chat") {
                push_flag(&mut argv, "--chat");
                push_value(&mut argv, &chat);
            }
            range_args(args, &mut argv);
            if let Some(v) = as_usize(args, "top") {
                push_flag(&mut argv, "--top");
                push_value(&mut argv, &v.to_string());
            }
        }
        "storage_summary" => {
            push_flag(&mut argv, "storage");
            push_flag(&mut argv, "summary");
            if as_bool(args, "media_only") {
                push_flag(&mut argv, "--media-only");
            }
        }
        "storage_chats" => {
            push_flag(&mut argv, "storage");
            push_flag(&mut argv, "chats");
            if let Some(v) = as_usize(args, "top") {
                push_flag(&mut argv, "--top");
                push_value(&mut argv, &v.to_string());
            }
            if as_bool(args, "media_only") {
                push_flag(&mut argv, "--media-only");
            }
        }
        "storage_plan" => {
            push_flag(&mut argv, "storage");
            push_flag(&mut argv, "plan");
        }
        "clean_plan" => {
            push_flag(&mut argv, "clean");
            push_flag(&mut argv, "plan");
            for kind in as_str_list(args, "kinds") {
                push_flag(&mut argv, "--kind");
                push_value(&mut argv, &kind);
            }
            for chat in as_str_list(args, "chats") {
                push_flag(&mut argv, "--chat");
                push_value(&mut argv, &chat);
            }
            for protect in as_str_list(args, "protect") {
                push_flag(&mut argv, "--protect");
                push_value(&mut argv, &protect);
            }
            if let Some(v) = as_str(args, "since") {
                push_flag(&mut argv, "--since");
                push_value(&mut argv, &v);
            }
            if let Some(v) = as_str(args, "before") {
                push_flag(&mut argv, "--before");
                push_value(&mut argv, &v);
            }
            if let Some(v) = as_str(args, "min_size") {
                push_flag(&mut argv, "--min-size");
                push_value(&mut argv, &v);
            }
            if let Some(v) = as_str(args, "max_size") {
                push_flag(&mut argv, "--max-size");
                push_value(&mut argv, &v);
            }
            for ext in as_str_list(args, "exts") {
                push_flag(&mut argv, "--ext");
                push_value(&mut argv, &ext);
            }
            if as_bool(args, "include_shared") {
                push_flag(&mut argv, "--include-shared");
            }
            if as_bool(args, "details") {
                push_flag(&mut argv, "--details");
            }
        }
        other => anyhow::bail!("未知工具：{other}"),
    }
    argv.push("--json".to_string());
    Ok(argv)
}

fn required_str(args: &Value, key: &str) -> Result<String> {
    as_str(args, key).with_context(|| format!("缺少必填参数：{key}"))
}

fn range_args(args: &Value, argv: &mut Vec<String>) {
    for (key, flag) in [("since", "--since"), ("until", "--until"), ("tz", "--tz")] {
        if let Some(value) = as_str(args, key) {
            argv.push(flag.to_string());
            argv.push(value);
        }
    }
}

fn string_schema(description: &str) -> Value {
    json!({ "type": "string", "description": description })
}

fn integer_schema(description: &str) -> Value {
    json!({ "type": "integer", "description": description })
}

fn boolean_schema(description: &str) -> Value {
    json!({ "type": "boolean", "description": description })
}

fn array_schema(description: &str) -> Value {
    json!({ "type": "array", "items": { "type": "string" }, "description": description })
}

fn tool(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": {
            "type": "object",
            "properties": properties,
            "required": required,
        },
    })
}

/// 工具清单：[{name, description, inputSchema}]
pub fn tools() -> Vec<Value> {
    vec![
        tool(
            "accounts",
            "列出本机所有微信账号及其数据库分类统计（只读）",
            json!({}),
            &[],
        ),
        tool(
            "sessions_list",
            "列出会话列表（按最近消息排序）",
            json!({
                "limit": integer_schema("返回条数，默认 20"),
                "offset": integer_schema("跳过条数"),
                "include_hidden": boolean_schema("包含隐藏会话"),
            }),
            &[],
        ),
        tool(
            "unread",
            "汇总未读会话及每个会话的最近消息",
            json!({
                "limit": integer_schema("会话条数，默认 20"),
                "messages_per_chat": integer_schema("每个会话返回的消息条数，默认 5"),
                "include_hidden": boolean_schema("包含隐藏会话"),
            }),
            &[],
        ),
        tool(
            "new_messages",
            "按时间查询跨会话的新消息",
            json!({
                "since": string_schema("起始时间（UTC 日期或 RFC 3339）"),
                "hours": integer_schema("最近多少小时，默认 24"),
                "limit_chats": integer_schema("最多统计多少个会话，默认 30"),
                "include_hidden": boolean_schema("包含隐藏会话"),
            }),
            &[],
        ),
        tool(
            "messages_list",
            "列出指定会话的聊天记录",
            json!({
                "chat": string_schema("会话 ID（wxid_xxx 或群 ID）"),
                "since": string_schema("起始时间（UTC 日期或 RFC 3339）"),
                "until": string_schema("结束时间"),
                "tz": string_schema("无偏移日期使用的时区偏移，默认 UTC"),
                "limit": integer_schema("返回条数，默认 50"),
                "offset": integer_schema("跳过条数"),
                "desc": boolean_schema("按时间倒序"),
                "kinds": array_schema("消息类型过滤，如 text/image/voice/video/file"),
            }),
            &["chat"],
        ),
        tool(
            "messages_search",
            "全文搜索聊天记录，可限定会话、发言人、类型和时间",
            json!({
                "keyword": string_schema("关键词（指定 chats 或 senders 时可省略）"),
                "chats": array_schema("限定会话，可多个"),
                "senders": array_schema("限定发言人（wxid 或名称，@me 表示当前账号）"),
                "since": string_schema("起始时间"),
                "until": string_schema("结束时间"),
                "tz": string_schema("时区偏移"),
                "limit": integer_schema("返回条数，默认 50"),
                "kinds": array_schema("消息类型过滤"),
                "cursor": string_schema("上一页返回的 next_cursor"),
                "offset": integer_schema("跳过的命中数"),
            }),
            &[],
        ),
        tool(
            "messages_context",
            "查看指定消息的前后文",
            json!({
                "chat": string_schema("会话 ID"),
                "server_id": string_schema("消息 server_id（与 local_id 二选一）"),
                "local_id": string_schema("消息 local_id（与 server_id 二选一）"),
                "before": integer_schema("前文条数，默认 5"),
                "after": integer_schema("后文条数，默认 5"),
            }),
            &["chat"],
        ),
        tool(
            "messages_export",
            "导出指定会话的聊天记录为文件（写入微信数据目录之外）",
            json!({
                "chat": string_schema("会话 ID"),
                "format": string_schema("格式：md / jsonl / txt，默认 md"),
                "out": string_schema("输出文件路径"),
                "since": string_schema("起始时间"),
                "until": string_schema("结束时间"),
                "tz": string_schema("时区偏移"),
                "limit": integer_schema("最多导出条数"),
            }),
            &["chat"],
        ),
        tool(
            "contacts_list",
            "列出联系人",
            json!({
                "kind": string_schema("类型：all / person / group / official，默认 all"),
                "label": string_schema("按标签过滤"),
                "limit": integer_schema("返回条数，默认 50"),
                "offset": integer_schema("跳过条数"),
            }),
            &[],
        ),
        tool(
            "contacts_search",
            "搜索联系人（名称、备注或微信号）",
            json!({
                "query": string_schema("搜索关键词"),
                "limit": integer_schema("返回条数，默认 20"),
            }),
            &["query"],
        ),
        tool(
            "contacts_detail",
            "查看指定联系人的详细资料",
            json!({ "query": string_schema("联系人名称或微信 ID") }),
            &["query"],
        ),
        tool(
            "stats",
            "统计会话、发送者、消息类型和 UTC 小时分布",
            json!({
                "chat": string_schema("只统计指定会话"),
                "since": string_schema("起始时间"),
                "until": string_schema("结束时间"),
                "tz": string_schema("时区偏移"),
                "top": integer_schema("Top N 条数，默认 10"),
            }),
            &[],
        ),
        tool(
            "storage_summary",
            "汇总微信数据目录的磁盘占用（只读）",
            json!({ "media_only": boolean_schema("仅扫描媒体与文件，不读数据库（无需密钥）") }),
            &[],
        ),
        tool(
            "storage_chats",
            "每个会话的媒体与数据库占用排行",
            json!({
                "top": integer_schema("Top N 条数，默认 50"),
                "media_only": boolean_schema("仅统计媒体"),
            }),
            &[],
        ),
        tool(
            "clean_plan",
            "预览清理候选与预计释放空间（只读，不会删除任何文件）",
            json!({
                "kinds": array_schema("清理组：thumb/img-hd/img-orig/rec/video/cache/temp/migrate/business"),
                "chats": array_schema("限定会话"),
                "protect": array_schema("保护的会话"),
                "since": string_schema("起始时间"),
                "before": string_schema("结束时间"),
                "min_size": string_schema("最小文件大小，如 100M"),
                "max_size": string_schema("最大文件大小"),
                "exts": array_schema("按扩展名过滤"),
                "include_shared": boolean_schema("包含硬链接共享文件"),
                "details": boolean_schema("返回全部匹配文件明细"),
            }),
            &[],
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_list_has_expected_names() {
        let tools = tools();
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|t| t.get("name").and_then(Value::as_str))
            .collect();
        assert_eq!(names.len(), 15);
        for expected in [
            "accounts",
            "sessions_list",
            "unread",
            "new_messages",
            "messages_list",
            "messages_search",
            "messages_context",
            "messages_export",
            "contacts_list",
            "contacts_search",
            "contacts_detail",
            "stats",
            "storage_summary",
            "storage_chats",
            "clean_plan",
        ] {
            assert!(names.contains(&expected), "缺少工具 {expected}");
        }
    }

    #[test]
    fn tools_schema_requires_chat_for_messages_list() {
        let tool = tools()
            .into_iter()
            .find(|t| t.get("name").and_then(Value::as_str) == Some("messages_list"))
            .expect("messages_list");
        let expected: Vec<Value> = vec![json!("chat")];
        assert_eq!(
            tool["inputSchema"]["required"]
                .as_array()
                .expect("required"),
            &expected
        );
    }

    #[test]
    fn build_argv_accounts() {
        let argv = build_argv("accounts", &json!({}), &[]).unwrap();
        assert_eq!(argv, vec!["accounts", "--json"]);
    }

    #[test]
    fn build_argv_messages_list() {
        let args = json!({
            "chat": "wxid_demo",
            "since": "2026-01-01",
            "limit": 10,
            "desc": true,
            "kinds": ["text", "image"],
        });
        let argv = build_argv(
            "messages_list",
            &args,
            &["--wxid", "wxid_a"].map(str::to_string),
        )
        .unwrap();
        assert_eq!(
            argv,
            vec![
                "--wxid",
                "wxid_a",
                "messages",
                "list",
                "--chat",
                "wxid_demo",
                "--since",
                "2026-01-01",
                "--limit",
                "10",
                "--desc",
                "--type",
                "text",
                "--type",
                "image",
                "--json",
            ]
        );
    }

    #[test]
    fn build_argv_clean_plan_is_read_only() {
        let args = json!({ "kinds": ["cache"], "details": true });
        let argv = build_argv("clean_plan", &args, &[]).unwrap();
        let joined = argv.join(" ");
        assert!(joined.contains("clean plan"));
        assert!(!joined.contains("--execute"));
        assert!(!joined.contains("run"));
    }

    #[test]
    fn build_argv_rejects_unknown_tool() {
        assert!(build_argv("rm_rf", &json!({}), &[]).is_err());
    }

    #[test]
    fn validate_arguments_checks_required_and_unknown() {
        let schema = json!({
            "properties": { "chat": {} },
            "required": ["chat"],
        });
        assert!(validate_arguments(&schema, &json!({ "chat": "a" })).is_ok());
        assert!(validate_arguments(&schema, &json!({})).is_err());
        assert!(validate_arguments(&schema, &json!({ "chat": "a", "evil": 1 })).is_err());
    }
}
