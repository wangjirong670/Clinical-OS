use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use futures::future::BoxFuture;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStderr, ChildStdin, ChildStdout};
use tokio::sync::{oneshot, Mutex as AsyncMutex};
use tokio_util::sync::CancellationToken;

use super::process::{SpawnedChild, SpawnedStdio, STDIO_CLOSE_GRACE};
use super::transport::{extract_jsonrpc_response, McpError, McpTransport};

/// Hard per-line stdout bound (8 MiB) to prevent OOM from an unterminated frame.
pub const MAX_MCP_STDIO_LINE_BYTES: usize = 8 * 1024 * 1024;
const STDERR_TAIL_BYTES: usize = 4 * 1024;

type PendingMap = Mutex<HashMap<u64, oneshot::Sender<Result<Value, McpError>>>>;

pub struct StdioTransport {
    inner: Arc<StdioInner>,
}

struct StdioInner {
    stdin: AsyncMutex<Option<ChildStdin>>,
    pending: PendingMap,
    closed: AtomicBool,
    process: AsyncMutex<SpawnedChild>,
    stderr_tail: Mutex<Vec<u8>>,
    reader_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    stderr_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl StdioTransport {
    pub fn spawn(
        command: &str,
        args: &[String],
        env: &std::collections::BTreeMap<String, String>,
        cwd: Option<&std::path::PathBuf>,
    ) -> Result<Self, String> {
        let SpawnedStdio {
            process,
            stdin,
            stdout,
            stderr,
        } = SpawnedChild::spawn_stdio(command, args, env, cwd)?;

        let inner = Arc::new(StdioInner {
            stdin: AsyncMutex::new(Some(stdin)),
            pending: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
            process: AsyncMutex::new(process),
            stderr_tail: Mutex::new(Vec::new()),
            reader_task: Mutex::new(None),
            stderr_task: Mutex::new(None),
        });

        let stderr_inner = Arc::clone(&inner);
        let stderr_task = tokio::spawn(async move {
            drain_stderr(stderr_inner, stderr).await;
        });
        *inner.stderr_task.lock().unwrap_or_else(|e| e.into_inner()) = Some(stderr_task);

        let reader_inner = Arc::clone(&inner);
        let reader_task = tokio::spawn(async move {
            read_stdout_loop(reader_inner, stdout).await;
        });
        *inner.reader_task.lock().unwrap_or_else(|e| e.into_inner()) = Some(reader_task);

        Ok(Self { inner })
    }

    fn is_inner_closed(&self) -> bool {
        if self.inner.closed.load(Ordering::SeqCst) {
            return true;
        }
        match self.inner.process.try_lock() {
            Ok(proc) => proc.is_exited(),
            Err(_) => false,
        }
    }

    async fn write_line(&self, payload: &Value) -> Result<(), McpError> {
        let mut bytes = serde_json::to_vec(payload)
            .map_err(|err| McpError::Protocol(format!("序列化 JSON-RPC 消息失败: {err}")))?;
        bytes.push(b'\n');
        let mut guard = self.inner.stdin.lock().await;
        let Some(stdin) = guard.as_mut() else {
            return Err(McpError::Closed("stdin 已关闭".to_string()));
        };
        stdin
            .write_all(&bytes)
            .await
            .map_err(|err| McpError::Transport(format!("写入 MCP stdin 失败: {err}")))?;
        stdin
            .flush()
            .await
            .map_err(|err| McpError::Transport(format!("刷新 MCP stdin 失败: {err}")))?;
        Ok(())
    }
}

impl Drop for StdioTransport {
    fn drop(&mut self) {
        self.inner.closed.store(true, Ordering::SeqCst);
        if let Ok(mut guard) = self.inner.reader_task.lock() {
            if let Some(task) = guard.take() {
                task.abort();
            }
        }
        if let Ok(mut guard) = self.inner.stderr_task.lock() {
            if let Some(task) = guard.take() {
                task.abort();
            }
        }
    }
}

struct PendingGuard {
    inner: Arc<StdioInner>,
    id: u64,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.inner
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
    }
}

impl McpTransport for StdioTransport {
    fn request<'a>(
        &'a self,
        id: u64,
        method: &'a str,
        params: Value,
        cancel: &'a CancellationToken,
        _handshake_deadline: Option<Instant>,
    ) -> BoxFuture<'a, Result<Value, McpError>> {
        Box::pin(async move {
            if self.is_inner_closed() {
                return Err(McpError::Closed("MCP stdio 通道已关闭".to_string()));
            }
            let (tx, rx) = oneshot::channel();
            self.inner
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id, tx);
            let _pending_guard = PendingGuard {
                inner: Arc::clone(&self.inner),
                id,
            };
            let payload = json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params,
            });
            let write_res = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(McpError::Cancelled),
                res = self.write_line(&payload) => res,
            };
            write_res?;
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(McpError::Cancelled),
                res = rx => match res {
                    Ok(Ok(v)) => Ok(v),
                    Ok(Err(err)) => Err(err),
                    Err(_) => Err(McpError::Closed("MCP stdio 请求通道被丢弃".to_string())),
                },
            }
        })
    }

    fn notify<'a>(
        &'a self,
        method: &'a str,
        params: Value,
    ) -> BoxFuture<'a, Result<(), McpError>> {
        Box::pin(async move {
            if self.is_inner_closed() {
                return Err(McpError::Closed("MCP stdio 通道已关闭".to_string()));
            }
            let payload = json!({
                "jsonrpc": "2.0",
                "method": method,
                "params": params,
            });
            self.write_line(&payload).await
        })
    }

    fn is_closed(&self) -> bool {
        self.is_inner_closed()
    }

    fn close<'a>(&'a self) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.inner.closed.store(true, Ordering::SeqCst);
            // 1) Close stdin so a well-behaved server can exit on EOF.
            {
                let mut guard = self.inner.stdin.lock().await;
                guard.take();
            }
            fail_all_pending(&self.inner, "MCP stdio 连接已关闭".to_string());
            // 2) Grace wait, then terminate the whole process tree (Job Object / process group).
            {
                let mut proc = self.inner.process.lock().await;
                proc.shutdown(STDIO_CLOSE_GRACE).await;
            }
            if let Ok(mut guard) = self.inner.reader_task.lock() {
                if let Some(task) = guard.take() {
                    task.abort();
                }
            }
            if let Ok(mut guard) = self.inner.stderr_task.lock() {
                if let Some(task) = guard.take() {
                    task.abort();
                }
            }
        })
    }

    fn diagnostic_tail(&self) -> String {
        let guard = self
            .inner
            .stderr_tail
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        String::from_utf8_lossy(&guard).trim().to_string()
    }
}

fn fail_all_pending(inner: &StdioInner, reason: String) {
    let drained: Vec<_> = inner
        .pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .drain()
        .map(|(_, tx)| tx)
        .collect();
    for tx in drained {
        let _ = tx.send(Err(McpError::Closed(reason.clone())));
    }
}

fn mark_closed(inner: &StdioInner) {
    inner.closed.store(true, Ordering::SeqCst);
    fail_all_pending(inner, "MCP stdio 子进程已退出或连接中断".to_string());
}

fn handle_outbound_line(inner: &StdioInner, line: &[u8]) {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    if line.iter().all(|b| b.is_ascii_whitespace()) {
        return;
    }
    let parsed: Value = match serde_json::from_slice(line) {
        Ok(v) => v,
        Err(err) => {
            tracing::debug!(error = %err, "跳过 MCP stdio 非 JSON-RPC 污染行");
            return;
        }
    };
    // Route responses by numeric/string id; ignore server notifications/requests.
    let id_num = parsed.get("id").and_then(Value::as_u64);
    let Some(id) = id_num else {
        return;
    };
    if parsed.get("method").is_some() {
        return;
    }
    if let Some(result) = extract_jsonrpc_response(&parsed, Some(id)) {
        let sender = inner
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        if let Some(tx) = sender {
            let _ = tx.send(result);
        }
    }
}

async fn read_stdout_loop(inner: Arc<StdioInner>, stdout: ChildStdout) {
    let mut reader = BufReader::new(stdout);
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let available = match reader.fill_buf().await {
            Ok(bytes) => bytes,
            Err(err) => {
                tracing::warn!(error = %err, "读取 MCP stdio stdout 失败");
                break;
            }
        };
        if available.is_empty() {
            // EOF: rescue a pending unterminated final frame if small enough.
            if !buf.is_empty() && buf.len() <= MAX_MCP_STDIO_LINE_BYTES {
                handle_outbound_line(&inner, &buf);
            }
            break;
        }
        let newline_pos = available.iter().position(|&b| b == b'\n');
        let piece_len = newline_pos.unwrap_or(available.len());
        if buf.len().saturating_add(piece_len) > MAX_MCP_STDIO_LINE_BYTES {
            tracing::warn!(
                limit_bytes = MAX_MCP_STDIO_LINE_BYTES,
                "MCP stdio 单行超过上限，关闭通道以防 OOM"
            );
            buf.clear();
            mark_closed(&inner);
            return;
        }
        buf.extend_from_slice(&available[..piece_len]);
        let consumed = piece_len + usize::from(newline_pos.is_some());
        reader.consume(consumed);
        if newline_pos.is_some() {
            let line = std::mem::take(&mut buf);
            handle_outbound_line(&inner, &line);
        }
    }
    mark_closed(&inner);
}

async fn drain_stderr(inner: Arc<StdioInner>, mut stderr: ChildStderr) {
    let mut chunk = [0u8; 2048];
    loop {
        match stderr.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let mut tail = inner.stderr_tail.lock().unwrap_or_else(|e| e.into_inner());
                tail.extend_from_slice(&chunk[..n]);
                if tail.len() > STDERR_TAIL_BYTES {
                    let spill = tail.len() - STDERR_TAIL_BYTES;
                    tail.drain(..spill);
                }
            }
        }
    }
}
