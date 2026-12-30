use crate::broker::{ToolBroker, head_tail_clip};
use crate::types::{AgentEvent, ImageAttachment};
use anyhow::{Result, anyhow};
use rquickjs::function::Async;
use rquickjs::{
    AsyncContext, AsyncRuntime, CatchResultExt, Ctx, Function, Object, Promise, Value, async_with,
};
use serde_json::Value as JsonValue;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;
use tokio::sync::{Mutex, mpsc, oneshot};

const REPL_MEMORY_LIMIT: usize = 256 * 1024 * 1024;
const REPL_OUTPUT_CLIP_BYTES: usize = 32 * 1024;
const INTERRUPTED: &str = "__CHICKEN_ERR__:interrupted by user";

#[derive(Debug, Clone)]
pub struct ReplOutcome {
    pub output: String,
    pub images: Vec<ImageAttachment>,
    pub ok: bool,
    pub duration_ms: u64,
}

enum ReplCmd {
    Eval {
        code: String,
        generation: u64,
        /// The `code` tool call, so nested operations' activity events name it.
        call_id: Option<String>,
        reply: oneshot::Sender<Result<ReplOutcome>>,
    },
    Reset {
        reply: oneshot::Sender<()>,
    },
}

/// Persistent QuickJS Code Mode runtime on its own thread. Top-level bindings persist across
/// calls (QuickJS async global eval), top-level `await` works, and the last expression's value
/// is returned. `interrupt()` cancels in-flight tool calls, stops running JS, and as a last
/// resort abandons a stuck script and resets the environment.
pub struct CodeRepl {
    cmd_tx: mpsc::UnboundedSender<ReplCmd>,
    broker: Arc<ToolBroker>,
}

impl CodeRepl {
    pub fn spawn(broker: Arc<ToolBroker>) -> Self {
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<ReplCmd>();
        let broker_t = broker.clone();

        std::thread::Builder::new()
            .name("chicken-quickjs".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("failed creating quickjs tokio runtime");
                let local = tokio::task::LocalSet::new();
                local.block_on(&rt, async move {
                    let broker = broker_t;
                    let mut state = None;

                    while let Some(cmd) = cmd_rx.recv().await {
                        match cmd {
                            ReplCmd::Reset { reply } => {
                                state = None;
                                let _ = reply.send(());
                            }
                            ReplCmd::Eval {
                                code,
                                generation,
                                call_id,
                                reply,
                            } => {
                                if state.is_none() {
                                    match init_js_env(broker.clone()).await {
                                        Ok(env) => state = Some(env),
                                        Err(err) => {
                                            let _ = reply.send(Err(err));
                                            continue;
                                        }
                                    }
                                }
                                let eval = eval_in_env(
                                    state.as_ref().unwrap(),
                                    &broker,
                                    &code,
                                    generation,
                                );
                                let (outcome, forced) = match call_id {
                                    Some(id) => crate::broker::CALL_ID.scope(id, eval).await,
                                    None => eval.await,
                                };
                                if forced {
                                    state = None;
                                }
                                let _ = reply.send(Ok(outcome));
                            }
                        }
                    }
                });
            })
            .expect("failed spawning chicken-quickjs thread");

        Self { cmd_tx, broker }
    }

    /// Stop the running script: cancels foreground tool calls (bash, mcp, agent), makes any
    /// further tool calls from this script fail, and interrupts pure JS execution.
    pub fn interrupt(&self) {
        self.broker.cancel_foreground();
    }

    pub async fn reset(&self) {
        let (tx, rx) = oneshot::channel();
        let _ = self.cmd_tx.send(ReplCmd::Reset { reply: tx });
        let _ = rx.await;
    }

    pub async fn eval(&self, code: String) -> Result<ReplOutcome> {
        self.eval_at(code, self.broker.cancel_gen()).await
    }

    pub(crate) async fn eval_at(&self, code: String, generation: u64) -> Result<ReplOutcome> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(ReplCmd::Eval {
                code,
                generation,
                call_id: crate::broker::current_call_id(),
                reply: tx,
            })
            .map_err(|_| anyhow!("QuickJS worker stopped"))?;
        rx.await.map_err(|_| anyhow!("QuickJS reply dropped"))?
    }
}

struct Bindings {
    broker: Arc<ToolBroker>,
    eval_gen: Arc<AtomicU64>,
    images: Arc<Mutex<Vec<ImageAttachment>>>,
}

fn parse_json(s: &str) -> JsonValue {
    serde_json::from_str(s).unwrap_or(JsonValue::Null)
}

fn encode(value: impl serde::Serialize, fallback: &str) -> String {
    serde_json::to_string(&value).unwrap_or_else(|_| fallback.into())
}

fn nonempty(s: &str) -> Option<&str> {
    (!s.is_empty()).then_some(s)
}

struct JsEnv {
    _runtime: AsyncRuntime,
    context: AsyncContext,
    logs: Arc<std::sync::Mutex<Vec<String>>>,
    collected_images: Arc<Mutex<Vec<ImageAttachment>>>,
    /// Broker cancel generation when the current eval started.
    eval_gen: Arc<AtomicU64>,
    trapped: Arc<AtomicBool>,
}

async fn init_js_env(broker: Arc<ToolBroker>) -> Result<JsEnv> {
    let runtime = AsyncRuntime::new()?;
    runtime.set_memory_limit(REPL_MEMORY_LIMIT).await;
    let eval_gen = Arc::new(AtomicU64::new(broker.cancel_gen()));
    let context = AsyncContext::full(&runtime).await?;

    let logs = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let collected_images = Arc::new(Mutex::new(Vec::<ImageAttachment>::new()));

    let bindings = Arc::new(Bindings {
        broker: broker.clone(),
        eval_gen: eval_gen.clone(),
        images: collected_images.clone(),
    });

    context
        .with(|ctx| -> rquickjs::Result<()> {
            let globals = ctx.globals();

            // __log(text)
            let l_ref = logs.clone();
            let log_fn = Function::new(ctx.clone(), move |text: String| {
                l_ref.lock().unwrap().push(text);
            })?;
            globals.set("__chicken_log", log_fn)?;

            // All broker bindings take string arguments. Preserve their native arity,
            // reject calls after interruption, and share the JS __unwrap error convention.
            macro_rules! bind {
                ($name:literal, |$env:ident $(, $arg:ident)*| $body:block) => {{
                    let shared = bindings.clone();
                    let call = Async(move |$($arg: String),*| {
                        let $env = shared.clone();
                        async move {
                            if $env.broker.cancel_gen() != $env.eval_gen.load(Ordering::SeqCst) {
                                return Ok::<String, rquickjs::Error>(INTERRUPTED.into());
                            }
                            let result: Result<String> = async $body.await;
                            Ok(result.unwrap_or_else(|e| format!("__CHICKEN_ERR__:{e}")))
                        }
                    });
                    globals.set(concat!("__chicken_", $name), Function::new(ctx.clone(), call)?)?;
                }};
            }

            bind!("read", |env, path, opts| {
                let opts = parse_json(&opts);
                let line = |key, alias| {
                    opts.get(key)
                        .or_else(|| opts.get(alias))
                        .and_then(JsonValue::as_u64)
                        .map(|n| n as usize)
                };
                let raw = opts["raw"].as_bool().unwrap_or(true);
                let force = opts["force"].as_bool().unwrap_or(true);
                let start = line("start", "start_line");
                let end = line("end", "end_line");
                let rr = env
                    .broker
                    .read_file(&path, start, end, raw, force, true)
                    .await?;
                if let Some(img) = rr.image {
                    env.images.lock().await.push(img);
                }
                Ok(rr.text)
            });
            bind!("write", |env, path, content| {
                Ok(env
                    .broker
                    .write_file(&path, &content, true)
                    .await?
                    .to_string())
            });
            bind!("edit", |env, patch| {
                Ok(encode(env.broker.edit_patch(&patch, true).await?, "[]"))
            });
            bind!("glob", |env, pattern, root| {
                let files = env
                    .broker
                    .glob_files(&pattern, nonempty(&root), true)
                    .await?;
                Ok(encode(files, "[]"))
            });
            bind!("grep", |env, pattern, opts| {
                let opts = parse_json(&opts);
                let path = opts["path"].as_str();
                let glob = opts["glob"].as_str();
                let limit = opts["limit"].as_u64().unwrap_or(500) as usize;
                let hits = env
                    .broker
                    .grep_files(&pattern, path, glob, limit, true)
                    .await?;
                Ok(encode(hits, "[]"))
            });
            bind!("bash", |env, cmd, opts| {
                let opts = parse_json(&opts);
                let cwd = opts["cwd"].as_str();
                let timeout = opts["timeout_ms"].as_u64();
                let stdin = opts["stdin"].as_bool().unwrap_or(false);
                let result = env.broker.bash_run(&cmd, cwd, timeout, stdin, true).await?;
                Ok(encode(result, "{}"))
            });
            bind!("jobs", |env, action, id, input| {
                let result = env
                    .broker
                    .jobs_control(&action, nonempty(&id), nonempty(&input), true)
                    .await?;
                Ok(result.to_string())
            });
            bind!("agent", |env, prompt, opts| {
                let opts = parse_json(&opts);
                let fork = opts["fork"].as_bool();
                let effort = opts["effort"].as_str().map(String::from);
                let background = opts["background"].as_bool().unwrap_or(false);
                let r = env
                    .broker
                    .run_subagent(prompt, fork, effort, background, true)
                    .await?;
                Ok(if r.text.is_empty() { r.name } else { r.text })
            });
            bind!("message", |env, to, text| {
                env.broker.send_message(&to, text, true).await
            });
            bind!("wait", |env, opts| {
                let opts = parse_json(&opts);
                let job = opts["job"].as_str().map(String::from);
                let agent = opts["agent"].as_str().map(String::from);
                let timeout = opts["timeout_ms"].as_u64();
                Ok(env
                    .broker
                    .wait_for(job, agent, timeout, true)
                    .await?
                    .to_string())
            });
            bind!("ask", |env, questions| {
                let qs = crate::types::parse_questions_value(&parse_json(&questions))?;
                let id = env.broker.ask_user(qs).await?;
                Ok(serde_json::json!({ "id": id, "status": "asked" }).to_string())
            });
            bind!("loop", |env, req| {
                let val = parse_json(&req);
                let req = crate::broker::LoopRequest {
                    action: val["action"].as_str().unwrap_or("").to_owned(),
                    interval: val["interval"].as_str().map(String::from),
                    prompt: val["prompt"].as_str().map(String::from),
                    max_runs: val["max_runs"].as_u64(),
                    id: val["id"].as_str().map(String::from),
                };
                Ok(env.broker.loop_control(req).await?.to_string())
            });
            bind!("show", |env, path| {
                let image = env.broker.show_image(&path).await?;
                env.images.lock().await.push(image);
                Ok("ok".into())
            });
            bind!("mcp_servers", |env| {
                Ok(env.broker.mcp.servers_json().await.to_string())
            });
            bind!("mcp_diagnostics", |env| {
                Ok(env.broker.mcp.diagnostics_json().await.to_string())
            });
            bind!("mcp_tools", |env, server| {
                Ok(env.broker.mcp.tools_json(&server).await?.to_string())
            });
            bind!("mcp_describe", |env, server, tool, opts| {
                let opts = parse_json(&opts);
                let mcp = &env.broker.mcp;
                let value = if tool.is_empty() {
                    let full = opts["full"].as_bool().unwrap_or(false);
                    mcp.describe_server_json(&server, full).await?
                } else {
                    let schema = opts["schema"].as_bool().unwrap_or(true);
                    let annotations = opts["annotations"].as_bool().unwrap_or(true);
                    let output = opts["outputSchema"].as_bool().unwrap_or(true);
                    mcp.describe_tool_json(&server, &tool, schema, annotations, output)
                        .await?
                };
                Ok(value.to_string())
            });
            // MCP errors use a structured envelope instead of __unwrap's string prefix.
            bind!("mcp_call", |env, server, tool, args| {
                let args = parse_json(&args);
                let envelope = match env.broker.mcp_call(&server, &tool, args, true).await {
                    Ok((out, imgs)) => {
                        if !imgs.is_empty() {
                            env.images.lock().await.extend(imgs);
                        }
                        serde_json::json!({
                            "ok": true,
                            "server": server,
                            "tool": tool,
                            "isError": out.is_error,
                            "content": out.content,
                            "structuredContent": out.structured_content,
                            "text": out.text,
                        })
                    }
                    Err(e) => {
                        let kind = e
                            .downcast_ref::<chicken_mcp::McpError>()
                            .map(|me| me.kind.as_str())
                            .unwrap_or("transport");
                        serde_json::json!({
                            "ok": false,
                            "server": server,
                            "tool": tool,
                            "kind": kind,
                            "message": e.to_string(),
                        })
                    }
                };
                Ok(envelope.to_string())
            });

            // __sleep(ms): timers for sleep()/setTimeout()
            let sleep_fn = Function::new(
                ctx.clone(),
                Async(move |ms: f64| async move {
                    let ms = if ms.is_finite() && ms > 0.0 { ms as u64 } else { 0 };
                    tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                }),
            )?;
            globals.set("__chicken_sleep", sleep_fn)?;

            // Bootstrap ergonomic JS prelude (bash throws on non-zero exit unless {nothrow:true},
            // Proxy-based mcp.<server>.<tool>(args), clean log/console.log).
            ctx.eval::<(), _>(JS_PRELUDE)?;
            Ok(())
        })
        .await?;

    // Only interrupt user code, never the bootstrap of a replacement environment.
    let trapped = Arc::new(AtomicBool::new(false));
    let hit = trapped.clone();
    let generation = eval_gen.clone();
    runtime
        .set_interrupt_handler(Some(Box::new(move || {
            let cancelled = broker.cancel_gen() != generation.load(Ordering::Relaxed);
            if cancelled {
                hit.store(true, Ordering::Relaxed);
            }
            cancelled
        })))
        .await;
    Ok(JsEnv {
        _runtime: runtime,
        context,
        logs,
        collected_images,
        eval_gen,
        trapped,
    })
}

const JS_PRELUDE: &str = r#"
function __unwrap(s) {
  if (typeof s === "string" && s.startsWith("__CHICKEN_ERR__:")) {
    throw new Error(s.slice("__CHICKEN_ERR__:".length));
  }
  return s;
}
function __fmt(v) {
  if (typeof v === "string") return v;
  try { return JSON.stringify(v, null, 2); } catch { return String(v); }
}
globalThis.log = (...args) => {
  __chicken_log(args.map(__fmt).join(" "));
};
globalThis.console = {
  log: (...args) => globalThis.log(...args),
  warn: (...args) => globalThis.log("[warn]", ...args),
  error: (...args) => globalThis.log("[error]", ...args),
};
globalThis.read = async (path, opts) => __unwrap(await __chicken_read(String(path), JSON.stringify(opts || {})));
globalThis.write = async (path, content) => JSON.parse(__unwrap(await __chicken_write(String(path), String(content))));
globalThis.edit = async (patch) => JSON.parse(__unwrap(await __chicken_edit(String(patch))));
globalThis.glob = async (pattern, root) => JSON.parse(__unwrap(await __chicken_glob(String(pattern), root ? String(root) : "")));
globalThis.grep = async (pattern, opts) => {
  let pat;
  if (pattern instanceof RegExp) {
    pat = pattern.ignoreCase ? `(?i)${pattern.source}` : pattern.source;
  } else {
    pat = String(pattern);
  }
  return JSON.parse(__unwrap(await __chicken_grep(pat, JSON.stringify(opts || {}))));
};
globalThis.bash = async (cmd, opts) => {
  const o = opts || {};
  const res = JSON.parse(__unwrap(await __chicken_bash(String(cmd), JSON.stringify(o))));
  const failed = !res.job_id && res.exit !== 0;
  if (!o.nothrow && failed) {
    const why = res.exit !== null
      ? `bash exited ${res.exit}`
      : (res.signal ? `bash killed by signal ${res.signal}` : `bash killed by a signal`);
    const err = new Error(`${why}: ${(res.stderr || res.stdout || "").slice(0, 600)}`);
    err.result = res;
    throw err;
  }
  return res;
};
globalThis.jobs = async (action, jobId, input) => JSON.parse(__unwrap(await __chicken_jobs(String(action), jobId ? String(jobId) : "", input ? String(input) : "")));
globalThis.agent = async (prompt, opts) => __unwrap(await __chicken_agent(String(prompt), JSON.stringify(opts || {})));
globalThis.message = async (to, text) => __unwrap(await __chicken_message(String(to), String(text)));
globalThis.ask = async (questions) => JSON.parse(__unwrap(await __chicken_ask(JSON.stringify(questions))));
globalThis.loop = async (a, b, c, d) => {
  let req;
  if (a && typeof a === "object") {
    req = a;
  } else if (a === "list" || a === undefined) {
    req = { action: "list" };
  } else if (a === "cancel" || a === "stop" || a === "remove") {
    req = { action: "cancel", id: b ? String(b) : "all" };
  } else if (a === "add") {
    req = { action: "add", interval: String(b || ""), prompt: String(c || ""), ...(d || {}) };
  } else {
    // Shorthand: loop("5m", "check training", { max_runs: 10 })
    req = { action: "add", interval: String(a), prompt: String(b || ""), ...(c || {}) };
  }
  return JSON.parse(__unwrap(await __chicken_loop(JSON.stringify(req))));
};
globalThis.wait = async (opts) => JSON.parse(__unwrap(await __chicken_wait(JSON.stringify(opts || {}))));
globalThis.sleep = (ms) => __chicken_sleep(Number(ms) || 0);
{
  let nextId = 1;
  const cancelled = new Set();
  globalThis.setTimeout = (fn, ms, ...args) => {
    const id = nextId++;
    __chicken_sleep(Number(ms) || 0).then(() => { if (!cancelled.delete(id)) fn(...args); });
    return id;
  };
  globalThis.clearTimeout = (id) => { cancelled.add(id); };
}
globalThis.show = async (path) => __unwrap(await __chicken_show(String(path)));
function __mcpErr(server, tool, kind, message, extra) {
  const err = new Error(message || "MCP call failed");
  err.server = server;
  err.tool = tool;
  err.kind = kind;
  if (extra) {
    if ("isError" in extra) err.isError = extra.isError;
    if ("content" in extra) err.content = extra.content;
    if ("structuredContent" in extra && extra.structuredContent !== null) {
      err.structuredContent = extra.structuredContent;
    }
  }
  return err;
}
async function __mcpCallRaw(server, tool, args) {
  const env = JSON.parse(await __chicken_mcp_call(String(server), String(tool), JSON.stringify(args || {})));
  if (!env.ok) {
    throw __mcpErr(env.server, env.tool, env.kind || "transport", env.message, { isError: false });
  }
  const out = { content: env.content || [], isError: !!env.isError, text: env.text || "" };
  if (env.structuredContent !== null && env.structuredContent !== undefined) {
    out.structuredContent = env.structuredContent;
  }
  return out;
}
globalThis.mcp = new Proxy({
  servers: async () => JSON.parse(await __chicken_mcp_servers()),
  diagnostics: async () => JSON.parse(await __chicken_mcp_diagnostics()),
  tools: async (server) => JSON.parse(__unwrap(await __chicken_mcp_tools(String(server)))),
  describe: async (server, toolOrOpts, maybeOpts) => {
    let tool = "";
    let opts = {};
    if (typeof toolOrOpts === "string") {
      tool = toolOrOpts;
      opts = maybeOpts || {};
    } else if (toolOrOpts && typeof toolOrOpts === "object") {
      opts = toolOrOpts;
    }
    return JSON.parse(__unwrap(await __chicken_mcp_describe(String(server), tool, JSON.stringify(opts))));
  },
  callRaw: __mcpCallRaw,
}, {
  get(target, srv) {
    if (srv in target) return target[srv];
    if (typeof srv !== "string") return undefined;
    return new Proxy({}, {
      get(_t, tool) {
        if (typeof tool !== "string") return undefined;
        return async (args) => {
          const res = await __mcpCallRaw(srv, tool, args);
          if (res.isError) {
            throw __mcpErr(srv, tool, "tool", res.text || "MCP tool returned isError", res);
          }
          if ("structuredContent" in res) {
            return res.structuredContent;
          }
          if (Array.isArray(res.content) && res.content.length === 1 && res.content[0]?.type === "text") {
            const t = res.content[0].text;
            try { return JSON.parse(t); } catch { return t; }
          }
          if (Array.isArray(res.content) && res.content.length > 1) {
            return res;
          }
          try { return JSON.parse(res.text); } catch { return res.text; }
        };
      }
    });
  }
});
"#;

/// Rewrite top-level `const`/`let` to `var` and `class X` to `var X = class X`, so re-running
/// a cell that redeclares a name works like a REPL instead of throwing "redeclaration of 'x'".
/// QuickJS's async global eval already persists every top-level binding across calls; this only
/// removes the redeclaration trap. Scans strings, template literals, comments and regex literals
/// so keywords inside them are left alone.
pub fn rewrite_top_level_decls(code: &str) -> String {
    let b = code.as_bytes();
    let n = b.len();
    let mut out = String::with_capacity(n + 16);
    let mut i = 0;
    let mut depth: i32 = 0; // combined (), [], {} depth
    // template literal stack: each entry = depth at which a `${` opened inside a template
    let mut tmpl_stack: Vec<i32> = Vec::new();
    let mut last_sig: u8 = b';'; // last significant (non-space, non-comment) byte
    let mut copy_from = 0;

    let is_ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c == b'$';

    fn skip_template(b: &[u8], mut i: usize) -> (usize, bool) {
        // starts after the opening backtick or a closing `}` of a `${}`; returns index after
        // the closing backtick (false) or after `${` (true)
        while i < b.len() {
            match b[i] {
                b'\\' => i += 2,
                b'`' => return (i + 1, false),
                b'$' if i + 1 < b.len() && b[i + 1] == b'{' => return (i + 2, true),
                _ => i += 1,
            }
        }
        (i, false)
    }

    while i < n {
        let c = b[i];
        match c {
            b'/' if i + 1 < n && b[i + 1] == b'/' => {
                while i < n && b[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'/' if i + 1 < n && b[i + 1] == b'*' => {
                i += 2;
                while i + 1 < n && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(n);
                continue;
            }
            b'/' if matches!(
                last_sig,
                b'(' | b','
                    | b'='
                    | b':'
                    | b'['
                    | b'!'
                    | b'&'
                    | b'|'
                    | b'?'
                    | b'{'
                    | b'}'
                    | b';'
                    | b'+'
                    | b'-'
                    | b'*'
                    | b'%'
                    | b'<'
                    | b'>'
                    | b'~'
                    | b'^'
            ) =>
            {
                // regex literal
                i += 1;
                let mut in_class = false;
                while i < n && b[i] != b'\n' {
                    match b[i] {
                        b'\\' => i += 1,
                        b'[' => in_class = true,
                        b']' => in_class = false,
                        b'/' if !in_class => break,
                        _ => {}
                    }
                    i += 1;
                }
                i += 1;
                last_sig = b'a';
                continue;
            }
            b'"' | b'\'' => {
                i += 1;
                while i < n && b[i] != c && b[i] != b'\n' {
                    if b[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
                i += 1;
                last_sig = b'a';
                continue;
            }
            b'`' => {
                let (j, opened) = skip_template(b, i + 1);
                i = j;
                if opened {
                    tmpl_stack.push(depth);
                    depth += 1;
                    last_sig = b'{';
                } else {
                    last_sig = b'a';
                }
                continue;
            }
            b'(' | b'[' | b'{' => {
                depth += 1;
            }
            b')' | b']' | b'}' => {
                depth -= 1;
                if c == b'}' && tmpl_stack.last() == Some(&depth) {
                    tmpl_stack.pop();
                    let (j, opened) = skip_template(b, i + 1);
                    i = j;
                    if opened {
                        tmpl_stack.push(depth);
                        depth += 1;
                        last_sig = b'{';
                    } else {
                        last_sig = b'a';
                    }
                    continue;
                }
            }
            _ => {}
        }

        if depth == 0
            && is_ident(c)
            && (i == 0 || !is_ident(b[i - 1]))
            && matches!(last_sig, b';' | b'}' | b'{') | (i > 0 && preceded_by_newline(b, i))
        {
            let word_end = {
                let mut j = i;
                while j < n && is_ident(b[j]) {
                    j += 1;
                }
                j
            };
            let word = &code[i..word_end];
            let next_non_ws = b[word_end..]
                .iter()
                .position(|ch| !ch.is_ascii_whitespace())
                .map(|p| word_end + p);
            let followed_ok = next_non_ws
                .map(|p| is_ident(b[p]) || b[p] == b'{' || b[p] == b'[')
                .unwrap_or(false)
                && word_end < n
                && b[word_end].is_ascii_whitespace();
            if followed_ok && (word == "const" || word == "let") {
                out.push_str(&code[copy_from..i]);
                out.push_str("var");
                copy_from = word_end;
                i = word_end;
                last_sig = b'a';
                continue;
            }
            if followed_ok && word == "class" {
                let p = next_non_ws.unwrap();
                let mut q = p;
                while q < n && is_ident(b[q]) {
                    q += 1;
                }
                if q > p {
                    let name = &code[p..q];
                    out.push_str(&code[copy_from..i]);
                    out.push_str(&format!("var {name} = class"));
                    copy_from = word_end;
                    i = word_end;
                    last_sig = b'a';
                    continue;
                }
            }
            i = word_end;
            last_sig = b'a';
            continue;
        }

        if !c.is_ascii_whitespace() {
            last_sig = c;
        }
        i += 1;
    }
    out.push_str(&code[copy_from..]);
    out
}

fn preceded_by_newline(b: &[u8], i: usize) -> bool {
    let mut j = i;
    while j > 0 {
        j -= 1;
        match b[j] {
            b'\n' => return true,
            b' ' | b'\t' | b'\r' => continue,
            _ => return false,
        }
    }
    true
}

async fn eval_in_env(
    env: &JsEnv,
    broker: &Arc<ToolBroker>,
    code: &str,
    generation: u64,
) -> (ReplOutcome, bool) {
    let started = Instant::now();
    env.logs.lock().unwrap().clear();
    env.collected_images.lock().await.clear();
    env.eval_gen.store(generation, Ordering::SeqCst);
    env.trapped.store(false, Ordering::Relaxed);

    let src = rewrite_top_level_decls(code);
    let eval_fut = async_with!(env.context => |ctx| {
        let promise: Promise = match ctx.eval_promise(src).catch(&ctx) {
            Ok(p) => p,
            Err(e) => return Err(format!("{e}")),
        };
        match promise.into_future::<Value>().await.catch(&ctx) {
            Ok(val) => {
                // async global eval resolves to `{ value: <completion value> }`
                let inner = val
                    .as_object()
                    .and_then(|o| o.get::<_, Value>("value").ok())
                    .unwrap_or(val);
                Ok(format_js_value(&ctx, inner))
            }
            Err(e) => Err(format!("{e}")),
        }
    });

    // If the user interrupts, broker calls are cancelled and pure JS is stopped by the
    // interrupt handler, so the script normally unwinds on its own. If it is stuck on a promise
    // that never settles, give it a moment, then abandon it and reset the JS environment.
    let mut forced = false;
    let eval_res: std::result::Result<Option<String>, String> = tokio::select! {
        r = eval_fut => r,
        _ = async {
            broker.cancelled_since(generation).await;
            // A VM interrupt after an await can stop the job without settling its promise.
            if !env.trapped.load(Ordering::Relaxed) {
                tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
            }
        } => {
            forced = !env.trapped.load(Ordering::Relaxed);
            Err("interrupted by user".into())
        }
    };

    let logs = std::mem::take(&mut *env.logs.lock().unwrap());
    let images = std::mem::take(&mut *env.collected_images.lock().await);
    let duration_ms = started.elapsed().as_millis() as u64;

    let interrupted = broker.cancel_gen() != generation;
    let (ok, raw_output) = match eval_res {
        Ok(val) => {
            let mut parts = Vec::new();
            if !logs.is_empty() {
                parts.push(logs.join("\n"));
            }
            if let Some(v) = val {
                parts.push(v);
            }
            let out = if parts.is_empty() {
                "(no output: the last expression was undefined and nothing was logged)".to_string()
            } else {
                parts.join("\n")
            };
            (true, out)
        }
        Err(err) => {
            let mut parts = Vec::new();
            if !logs.is_empty() {
                parts.push(logs.join("\n"));
            }
            if interrupted {
                parts.push("Interrupted by the user.".to_string());
            } else {
                parts.push(format!("Error: {}", err.trim_end()));
            }
            if forced {
                parts.push(
                    "The JS environment was reset; earlier variables and functions are gone."
                        .to_string(),
                );
            }
            (false, parts.join("\n"))
        }
    };

    let output = if raw_output.len() > REPL_OUTPUT_CLIP_BYTES {
        let log_path = broker.session.lock().await.save_log("code", &raw_output);
        format!(
            "{}\n[full output ({} bytes) saved to {}]",
            head_tail_clip(&raw_output, REPL_OUTPUT_CLIP_BYTES),
            raw_output.len(),
            log_path.display()
        )
    } else {
        raw_output
    };

    let _ = broker.events_tx.send(AgentEvent::CodeBlockExecuted {
        call_id: crate::broker::current_call_id(),
        code: code.to_string(),
        output_preview: head_tail_clip(&output, 1200),
        duration_ms,
        ok,
    });

    (
        ReplOutcome {
            output,
            images,
            ok,
            duration_ms,
        },
        forced,
    )
}

/// `None` for `undefined` (nothing to report); strings unquoted; everything else as JSON.
fn format_js_value<'js>(ctx: &Ctx<'js>, val: Value<'js>) -> Option<String> {
    if val.is_undefined() {
        return None;
    }
    if val.is_null() {
        return Some("null".into());
    }
    if let Some(s) = val.as_string() {
        return Some(s.to_string().unwrap_or_default());
    }
    if val.is_function() {
        return Some("[function]".into());
    }
    if let Ok(json) = ctx.globals().get::<_, Object>("JSON")
        && let Ok(stringify) = json.get::<_, Function>("stringify")
        && let Ok(res) = stringify.call::<_, Value>((val.clone(), Value::new_null(ctx.clone()), 2))
        && let Some(s) = res.as_string()
        && let Ok(out) = s.to_string()
    {
        return Some(out);
    }
    Some(format!("{val:?}"))
}
