use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use hyper_util::client::legacy::Client;
use hyper_rustls::HttpsConnectorBuilder;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;

use crate::token_store::TokenStore;

type BoxError = Box<dyn std::error::Error + Send + Sync>;
type BoxBodyType = BoxBody<Bytes, BoxError>;
type HttpsConnector = hyper_rustls::HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>;

/// Throttle of the upstream 429 fix: a token that returns 429 is parked instead
/// of being retried by the next request milliseconds later, so the pool stops
/// turning one rate limit into a storm that re-triggers it.
const COOLDOWN_BASE: Duration = Duration::from_secs(3);
const COOLDOWN_CAP: Duration = Duration::from_secs(90);
/// `Retry-After` is trusted, but a "come back in an hour" answer stays 5 minutes
/// so a quota window that closes early is picked up without a restart.
const RETRY_AFTER_CAP: Duration = Duration::from_secs(300);
const AUTH_COOLDOWN: Duration = Duration::from_secs(60);
const ERROR_COOLDOWN: Duration = Duration::from_secs(2);
/// A client request stops taking new attempts past this. The upstream call
/// already issued keeps its own 30s timeout, so total latency can exceed it.
const MAX_HOLD: Duration = Duration::from_secs(20);
const MAX_ATTEMPTS: usize = 3;
const SLOT_WAIT: Duration = Duration::from_secs(5);
const DRAIN_WAIT: Duration = Duration::from_secs(2);

/// Kept when the upstream answer is discarded during rotation. Some clients
/// only understand a JSON error body, not a bare status line.
const RATE_LIMIT_BODY: &str = concat!(
    r#"{"error":{"message":"all AgnesProxy tokens are rate limited; retry after the cooldown","#,
    r#""type":"rate_limit_error","code":"rate_limit_exceeded"}}"#
);

struct TokenHealth {
    cooled_until: Instant,
    strikes: u32,
}

/// Which tokens are parked and until when. Split from `ProxyState` so the 429
/// rotation can be tested without a store on disk or a live upstream.
#[derive(Default)]
struct PoolHealth {
    entries: Mutex<HashMap<String, TokenHealth>>,
}

impl PoolHealth {
    /// Round-robin across the tokens that are not parked. `Err` carries how long
    /// until the soonest parked token wakes up, which is what the caller either
    /// waits for or reports back as `Retry-After`.
    fn pick(&self, tokens: &[String], start: usize) -> Result<usize, Duration> {
        let now = Instant::now();
        let entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        let mut soonest: Option<Duration> = None;
        for offset in 0..tokens.len() {
            let idx = (start + offset) % tokens.len();
            match entries.get(&tokens[idx]) {
                Some(entry) if entry.cooled_until > now => {
                    let left = entry.cooled_until.duration_since(now);
                    if soonest.is_none_or(|waiting| left < waiting) {
                        soonest = Some(left);
                    }
                }
                _ => return Ok(idx),
            }
        }
        Err(soonest.unwrap_or(Duration::from_millis(100)))
    }

    /// Parks a token after a failure and returns how long it stays parked.
    fn penalize(&self, token: &str, base: Duration, retry_after: Option<Duration>) -> Duration {
        let now = Instant::now();
        let mut entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries
            .entry(token.to_string())
            .or_insert(TokenHealth { cooled_until: now, strikes: 0 });
        entry.strikes = entry.strikes.saturating_add(1);
        let wait = backoff(base, entry.strikes, retry_after);
        entry.cooled_until = now + wait;
        wait
    }

    /// A healthy answer means the token is usable: forget the strikes so the next
    /// throttle starts at the base cooldown instead of the accumulated one.
    fn release(&self, token: &str) {
        self.entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(token);
    }

    fn prune(&self, tokens: &[String]) {
        let mut entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        entries.retain(|token, _| tokens.iter().any(|kept| kept == token));
    }
}

struct ProxyState {
    store: TokenStore,
    tokens: RwLock<Vec<String>>,
    loaded_at: Mutex<Option<SystemTime>>,
    current_key: AtomicUsize,
    client: Client<HttpsConnector, BoxBodyType>,
    upstream: String,
    health: PoolHealth,
    inflight: Semaphore,
}

impl ProxyState {
    fn new(store: TokenStore, tokens: Vec<String>, upstream: String) -> Self {
        let loaded_at = store.modified();
        
        // Instalar CryptoProvider do rustls (necessário para TLS)
        let _ = rustls::crypto::ring::default_provider().install_default();
        
        let https = HttpsConnectorBuilder::new()
            .with_native_roots()
            .expect("failed to load native roots")
            .https_only()
            .enable_http1()
            .build();
        
        let client = Client::builder(hyper_util::rt::TokioExecutor::new())
            .pool_idle_timeout(Duration::from_secs(30))
            .pool_max_idle_per_host(10)
            .build(https);

        Self {
            store,
            tokens: RwLock::new(tokens),
            loaded_at: Mutex::new(loaded_at),
            current_key: AtomicUsize::new(0),
            client,
            upstream,
            health: PoolHealth::default(),
            inflight: Semaphore::new(max_concurrency()),
        }
    }

    /// Índice rotativo por requisição. Antes era `load` + gravação só após o
    /// sucesso, então requisições concorrentes partiam do mesmo token e o pool
    /// não era distribuído.
    fn next_token_index(&self) -> usize {
        self.current_key.fetch_add(1, Ordering::Relaxed)
    }

    /// shortcut: um stat por requisição, sem watch nem debounce; trocar por
    /// notificação de arquivo se o pool crescer ou o disco for lento.
    fn snapshot(&self) -> Vec<String> {
        let mtime = self.store.modified();
        if mtime == *self.loaded_at.lock().unwrap_or_else(|p| p.into_inner()) {
            return self.read_pool();
        }

        match self.store.load() {
            Ok(tokens) => {
                eprintln!("[PROXY] pool recarregado: {} tokens", tokens.len());
                *self.tokens.write().unwrap_or_else(|p| p.into_inner()) = tokens.clone();
                *self.loaded_at.lock().unwrap_or_else(|p| p.into_inner()) = mtime;
                self.health.prune(&tokens);
                tokens
            }
            Err(error) => {
                eprintln!("[PROXY] recarga ignorada: {error:#}");
                self.read_pool()
            }
        }
    }

    fn read_pool(&self) -> Vec<String> {
        self.tokens.read().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

/// shortcut: one process-wide cap read at boot, no per-window token bucket;
/// move to a rate-based governor if the pool grows past a handful of tokens.
fn max_concurrency() -> usize {
    std::env::var("AGNES_CONCURRENCY")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(4)
}

/// Park length for a failing token. An explicit `Retry-After` wins; otherwise the
/// base grows 1x, 2x, 4x ... with consecutive strikes, always capped.
fn backoff(base: Duration, strikes: u32, retry_after: Option<Duration>) -> Duration {
    match retry_after {
        Some(secs) => secs.clamp(Duration::from_secs(1), RETRY_AFTER_CAP),
        None => base
            .saturating_mul(1u32 << strikes.saturating_sub(1).min(4))
            .min(COOLDOWN_CAP),
    }
}

/// Reads both `Retry-After` forms: delta-seconds and HTTP-date. A date already in
/// the past returns `None`, which falls back to the strike-based backoff.
fn parse_retry_after(headers: &hyper::header::HeaderMap, now: chrono::DateTime<chrono::Utc>) -> Option<Duration> {
    let value = headers.get("retry-after")?.to_str().ok()?.trim();
    let seconds = match value.parse::<u64>() {
        Ok(seconds) => Duration::from_secs(seconds),
        Err(_) => {
            let when = chrono::DateTime::parse_from_rfc2822(value).ok()?;
            (when.with_timezone(&chrono::Utc) - now).to_std().ok()?
        }
    };
    Some(seconds)
}

fn box_body(body: Full<Bytes>) -> BoxBodyType {
    BoxBody::new(body.map_err(|e| -> BoxError { e.into() }))
}

pub async fn run_proxy(port: u16, upstream: String) -> Result<()> {
    eprintln!("[PROXY] iniciando TokenStore...");
    let store = TokenStore::new()?;
    eprintln!("[PROXY] carregando tokens...");
    let tokens = store.load()?;

    if tokens.is_empty() {
        anyhow::bail!("Nenhum token cadastrado. Use 'add' primeiro.");
    }

    eprintln!("[PROXY] {} tokens carregados", tokens.len());
    eprintln!("[PROXY] upstream concurrent slots: {}", max_concurrency());

    let state = Arc::new(ProxyState::new(store, tokens, upstream));
    let addr = format!("127.0.0.1:{}", port);

    eprintln!("[PROXY] bindando porta {}...", port);
    let listener = TcpListener::bind(&addr).await?;
    eprintln!("[PROXY] rodando em http://{}", addr);

    loop {
        let (stream, _) = listener.accept().await?;
        let io = TokioIo::new(stream);
        let state = state.clone();

        tokio::spawn(async move {
            let service = service_fn(move |req| {
                let state = state.clone();
                async move {
                    let result: Result<Response<BoxBodyType>, hyper::Error> = handle_request(req, state).await;
                    result
                }
            });

            if let Err(err) = http1::Builder::new()
                .serve_connection(io, service)
                .await
            {
                eprintln!("Erro na conexão: {}", err);
            }
        });
    }
}

async fn handle_request(
    req: Request<Incoming>,
    state: Arc<ProxyState>,
) -> Result<Response<BoxBodyType>, hyper::Error> {
    let request_start = std::time::Instant::now();
    let (parts, body) = req.into_parts();
    let body_bytes = match body.collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(e) => {
            eprintln!("[PROXY] error=body_read_failed error_msg={}", e);
            let body = box_body(Full::new(Bytes::from(format!("Erro ao ler body: {}", e))));
            return Ok(Response::builder()
                .status(StatusCode::BAD_GATEWAY)
                .body(body)
                .unwrap());
        }
    };

    let tokens = state.snapshot();
    if tokens.is_empty() {
        eprintln!("[PROXY] request_rejected reason=no_tokens");
        let body = box_body(Full::new(Bytes::from("Nenhum token cadastrado.")));
        return Ok(Response::builder()
            .status(StatusCode::SERVICE_UNAVAILABLE)
            .body(body)
            .unwrap());
    }

    let start_idx = state.next_token_index();
    let mut attempts = 0usize;
    // Last discarded upstream answer, replayed to the client when the whole pool
    // is parked: better than inventing an error the SDK cannot parse.
    let mut parked_status: Option<StatusCode> = None;
    let mut parked_body = Bytes::new();
    let mut parked_wait = Duration::from_secs(1);
    let mut last_error: Option<String> = None;

    loop {
        // A new attempt needs room for the slot wait too; `forward_request` can
        // still take its own 30s once it is issued, which MAX_HOLD does not cover.
        if attempts >= MAX_ATTEMPTS || request_start.elapsed() + SLOT_WAIT > MAX_HOLD {
            break;
        }

        let idx = match state.health.pick(&tokens, start_idx) {
            Ok(idx) => idx,
            Err(until_usable) => {
                if request_start.elapsed() + until_usable > MAX_HOLD {
                    eprintln!(
                        "[PROXY] pool_parked tokens={} soonest_s={} attempts={}",
                        tokens.len(),
                        until_usable.as_secs(),
                        attempts
                    );
                    break;
                }
                eprintln!("[PROXY] holding for_cooldown_s={}", until_usable.as_secs());
                tokio::time::sleep(until_usable).await;
                continue;
            }
        };

        let _permit = match tokio::time::timeout(SLOT_WAIT, state.inflight.acquire()).await {
            Ok(Ok(permit)) => permit,
            _ => {
                eprintln!("[PROXY] request_rejected reason=over_concurrency limit={}", max_concurrency());
                return Ok(throttle_response(
                    StatusCode::TOO_MANY_REQUESTS,
                    Bytes::from(RATE_LIMIT_BODY),
                    SLOT_WAIT,
                    true,
                ));
            }
        };

        attempts += 1;
        let token = &tokens[idx];
        let attempt_start = std::time::Instant::now();

        match forward_request(&parts, &body_bytes, token, &state).await {
            Ok(resp) => {
                let status = resp.status();
                eprintln!("[PROXY] token={} status={} latency_ms={}",
                    idx + 1,
                    status.as_u16(),
                    attempt_start.elapsed().as_millis()
                );

                if !should_rotate(status) {
                    // Only a healthy answer clears the strikes: a 400/404 from the
                    // client says nothing about this token's quota.
                    if status.is_success() {
                        state.health.release(token);
                    }
                    eprintln!("[PROXY] request_complete total_latency_ms={}", request_start.elapsed().as_millis());
                    return Ok(resp);
                }

                let retry_after = parse_retry_after(resp.headers(), chrono::Utc::now());
                let base = match status.as_u16() {
                    401 | 402 | 403 => AUTH_COOLDOWN,
                    429 => COOLDOWN_BASE,
                    _ => ERROR_COOLDOWN,
                };
                let wait = state.health.penalize(token, base, retry_after);
                parked_wait = wait;
                parked_status = Some(status);
                parked_body = drain_body(resp).await;
                eprintln!("[PROXY] parking reason=status_failed token={} status={} cooldown_s={}",
                    idx + 1,
                    status.as_u16(),
                    wait.as_secs()
                );
            }
            Err(e) => {
                eprintln!("[PROXY] token={} error={} latency_ms={}",
                    idx + 1,
                    e,
                    attempt_start.elapsed().as_millis()
                );
                last_error = Some(e.to_string());
                parked_wait = state.health.penalize(token, ERROR_COOLDOWN, None);
            }
        }
    }

    // The client's Retry-After is when ANY token wakes, not just the one this
    // request parked last: other traffic may have parked the rest for longer.
    if let Err(soonest) = state.health.pick(&tokens, start_idx) {
        parked_wait = parked_wait.max(soonest);
    }

    eprintln!("[PROXY] request_gave_up attempts={} total_latency_ms={}", attempts, request_start.elapsed().as_millis());

    match (parked_status, attempts) {
        (Some(status), _) => {
            let synthesized = parked_body.is_empty();
            let body = if synthesized { Bytes::from(RATE_LIMIT_BODY) } else { parked_body };
            Ok(throttle_response(status, body, parked_wait, synthesized))
        }
        // Never reached an upstream call: the whole pool was already parked by
        // other traffic. A bare 502 here would teach the SDK to retry instantly.
        (None, 0) => Ok(throttle_response(
            StatusCode::TOO_MANY_REQUESTS,
            Bytes::from(RATE_LIMIT_BODY),
            parked_wait,
            true,
        )),
        (None, _) => {
            let detail = last_error.unwrap_or_else(|| "todos os tokens estao em cooldown".to_string());
            eprintln!("[PROXY] all_tokens_failed total_attempts={}", attempts);
            let body = box_body(Full::new(Bytes::from(format!("Todos tokens falharam: {}", detail))));
            Ok(Response::builder()
                .status(StatusCode::BAD_GATEWAY)
                .body(body)
                .unwrap())
        }
    }
}

/// Answers the client with a status plus a `Retry-After` it can act on, so the
/// SDK backs off instead of immediately sending the next request. `synthesized`
/// marks a body this proxy wrote, the only case where the content type is known.
fn throttle_response(
    status: StatusCode,
    body: Bytes,
    wait: Duration,
    synthesized: bool,
) -> Response<BoxBodyType> {
    let mut builder = Response::builder()
        .status(status)
        .header("retry-after", wait.as_secs().max(1).to_string());
    if synthesized {
        builder = builder.header("content-type", "application/json");
    }
    builder.body(box_body(Full::new(body))).unwrap()
}

/// A rotated-away response is read to EOF so its connection returns to the pool;
/// an unread body would leave the socket hanging.
async fn drain_body(resp: Response<BoxBodyType>) -> Bytes {
    let (_parts, body) = resp.into_parts();
    match tokio::time::timeout(DRAIN_WAIT, BodyExt::collect(body)).await {
        Ok(Ok(collected)) => collected.to_bytes(),
        _ => Bytes::new(),
    }
}

async fn forward_request(
    parts: &hyper::http::request::Parts,
    body_bytes: &Bytes,
    token: &str,
    state: &ProxyState,
) -> Result<Response<BoxBodyType>> {
    let path = parts.uri.path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");
    
    let uri = format!("{}{}", state.upstream, path);

    let mut builder = Request::builder()
        .method(parts.method.clone())
        .uri(&uri);

    for (key, value) in &parts.headers {
        if should_skip_header(key.as_str()) {
            continue;
        }
        builder = builder.header(key, value.clone());
    }

    builder = builder.header("Authorization", format!("Bearer {}", token));

    let body = box_body(Full::new(body_bytes.clone()));
    
    let new_req = builder.body(body)?;
    let resp = tokio::time::timeout(Duration::from_secs(30), state.client.request(new_req))
        .await
        .map_err(|_| anyhow::anyhow!("request timed out after 30s"))??;

    let status = resp.status();
    let mut builder = Response::builder().status(status);

    for (key, value) in resp.headers() {
        if should_skip_response_header(key.as_str()) {
            continue;
        }
        builder = builder.header(key, value);
    }

    let body = BoxBody::new(resp.into_body().map_err(|e| -> BoxError { e.into() }));

    Ok(builder.body(body)?)
}

fn should_rotate(status: StatusCode) -> bool {
    matches!(
        status.as_u16(),
        // 402 = quota/crédito esgotado: outro token pode ter saldo.
        401 | 402 | 403 | 429 | 500..=599
    )
}

fn should_skip_header(name: &str) -> bool {
    matches!(
        name.to_lowercase().as_str(),
        "host" | "content-length" | "authorization" | 
        "connection" | "transfer-encoding" | "proxy-connection"
    )
}

fn should_skip_response_header(name: &str) -> bool {
    matches!(
        name.to_lowercase().as_str(),
        "content-length" | "transfer-encoding" | "connection" | "keep-alive" | "trailer"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyper::header::{HeaderMap, HeaderValue};

    #[test]
    fn parked_tokens_rotate_instead_of_beating_on_the_same_one() {
        let tokens: Vec<String> = ["a", "b", "c"].iter().map(|t| t.to_string()).collect();
        let health = PoolHealth::default();

        health.penalize("a", COOLDOWN_BASE, None);
        health.penalize("b", COOLDOWN_BASE, Some(Duration::from_secs(30)));
        // "a" was parked but rotation starts at the first usable token.
        assert_eq!(health.pick(&tokens, 0), Ok(2));
        // The round-robin start is honored, not just scanned from index 0.
        assert_eq!(health.pick(&tokens, 5), Ok(2));
        assert_eq!(PoolHealth::default().pick(&tokens, 7), Ok(1));

        health.penalize("c", COOLDOWN_BASE, Some(Duration::from_secs(12)));
        let soonest = health.pick(&tokens, 0).unwrap_err();
        assert!(soonest > Duration::ZERO && soonest <= Duration::from_secs(3));
    }

    #[test]
    fn token_wakes_up_when_cooldown_ends() {
        let tokens = vec!["only".to_string()];
        let health = PoolHealth::default();
        // Long enough that a loaded machine cannot beat the cooldown between the
        // penalize and the first pick, short enough to keep the test cheap.
        let base = Duration::from_millis(300);
        assert_eq!(health.penalize("only", base, None), base);
        assert!(health.pick(&tokens, 0).is_err());
        std::thread::sleep(Duration::from_millis(450));
        assert_eq!(health.pick(&tokens, 0), Ok(0));
    }

    #[test]
    fn release_and_prune_reset_the_accumulated_strikes() {
        let tokens = vec!["keep".to_string(), "gone".to_string()];
        let health = PoolHealth::default();
        assert_eq!(health.penalize("keep", COOLDOWN_BASE, None), COOLDOWN_BASE);
        assert_eq!(health.penalize("keep", COOLDOWN_BASE, None), Duration::from_secs(6));
        health.release("keep");
        assert_eq!(health.penalize("keep", COOLDOWN_BASE, None), COOLDOWN_BASE);

        health.penalize("gone", COOLDOWN_BASE, None);
        health.prune(&["keep".to_string()]);
        // The removed token carries no cooldown into the next reload.
        assert_eq!(health.pick(&tokens, 0), Ok(1));
    }

    #[test]
    fn cooldown_grows_with_strikes_and_stays_capped() {
        assert_eq!(backoff(COOLDOWN_BASE, 1, None), Duration::from_secs(3));
        assert_eq!(backoff(COOLDOWN_BASE, 2, None), Duration::from_secs(6));
        assert_eq!(backoff(COOLDOWN_BASE, 3, None), Duration::from_secs(12));
        // strikes 5+ stop doubling: 3s x 16, and never past the cap.
        assert_eq!(backoff(COOLDOWN_BASE, 5, None), Duration::from_secs(48));
        assert_eq!(backoff(AUTH_COOLDOWN, 9, None), COOLDOWN_CAP);
        assert_eq!(backoff(COOLDOWN_BASE, 0, None), COOLDOWN_BASE);
    }

    #[test]
    fn upstream_retry_after_wins_within_bounds() {
        assert_eq!(backoff(COOLDOWN_BASE, 1, Some(Duration::from_secs(20))), Duration::from_secs(20));
        assert_eq!(backoff(COOLDOWN_BASE, 1, Some(Duration::from_secs(3600))), RETRY_AFTER_CAP);
        assert_eq!(backoff(COOLDOWN_BASE, 1, Some(Duration::ZERO)), Duration::from_secs(1));
    }

    #[test]
    fn retry_after_header_accepts_seconds_and_http_date() {
        let now = chrono::DateTime::parse_from_rfc2822("Wed, 21 Oct 2015 07:28:00 GMT")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let mut headers = HeaderMap::new();

        headers.insert("retry-after", HeaderValue::from_static("17"));
        assert_eq!(parse_retry_after(&headers, now), Some(Duration::from_secs(17)));

        headers.insert("retry-after", HeaderValue::from_static("Wed, 21 Oct 2015 07:29:00 GMT"));
        assert_eq!(parse_retry_after(&headers, now), Some(Duration::from_secs(60)));

        // Date already past: no hint, the caller falls back to strike growth.
        headers.insert("retry-after", HeaderValue::from_static("Wed, 21 Oct 2015 07:27:00 GMT"));
        assert_eq!(parse_retry_after(&headers, now), None);

        headers.insert("retry-after", HeaderValue::from_static("not-a-date"));
        assert_eq!(parse_retry_after(&headers, now), None);

        assert_eq!(parse_retry_after(&HeaderMap::new(), now), None);
    }
}
