# Agnes Token Proxy

Automatic token rotation proxy for AgnesAI. Manages multiple tokens using a round-robin strategy and integrates with Headroom AI for caching and request optimization.

## Requirements

| Requirement | Version |
|------------|---------|
| Headroom AI CLI | `headroom-ai >= 0.39.1` |
| Headroom proxy extra | Required (`fastapi`, `uvicorn`, and proxy dependencies) |
| Rust Toolchain | Stable |
| WiX Toolset v3 | Only when building the MSI (`candle.exe` + `light.exe`) |
| AgnesAI Tokens | Valid |

- Get your tokens here: https://platform.agnes-ai.com/
- Headroom GitHub: https://github.com/headroomlabs-ai/headroom
- Rust: https://rust-lang.org/tools/install/

### Install Headroom correctly

The Headroom CLI is distributed through Python/PyPI. Install the **proxy extra**, not just the base package:

```powershell
py -m pip install --upgrade "headroom-ai[proxy]"
headroom --version
```

On systems where `py` is unavailable, use:

```bash
python -m pip install --upgrade "headroom-ai[proxy]"
headroom --version
```

> The `headroom-ai` npm package is the TypeScript SDK; it does not install the Python CLI or its proxy server. Installing only the base Python package can leave the proxy dependencies (such as FastAPI) missing.

## Architecture

```mermaid
graph LR
    A["OpenAI-Compatible Client"]
    B["Headroom AI<br/>Cache + Rate Limiting<br/>Port 9010"]
    C["Agnes Token Proxy<br/>Token Rotation<br/>Port 9020"]
    D["AgnesAI API"]

    A -->|Requests| B
    B -->|Forward| C
    C -->|Authenticated Request| D

    D -->|Response| C
    C -->|Response| B
    B -->|Cached Response| A
```

### How It Works

1. **Headroom AI** (port 9010): receives client requests, applies caching and rate limiting.
2. **Agnes Proxy** (port 9020): receives requests from Headroom, selects a token using round-robin, and forwards the request to AgnesAI.
3. **Token Rotation**: spreads requests across the registered tokens and parks any token the upstream throttles, so one 429 does not repeat (see [Rate Limit Handling](#rate-limit-handling-429)).
4. **HTTPS**: uses rustls with native system certificates for secure connections.

## `agnes-2.5-flash` Model

| Specification | Value |
|--------------|-------|
| Input Tokens | Up to **512K** context |
| Output Tokens | Up to **65.5K** |
| Context Window | **512K tokens** |
| API | **OpenAI-compatible** |
| Endpoint | `/v1/chat/completions` |
| Reasoning | **Yes** |
| Tool Calling | **Yes** |
| Vision | **Yes**, via image input |
| Streaming | **Yes** |
| Speed | High, Flash model |
| Cost | **Currently free during promotion**; reference pricing: $0.03/M input and $0.15/M output |

## Installation

```bash
# Build
cargo build --release

# Binary:
# target/release/agnesproxy.exe (~3.5 MB)

# Add tokens
./target/release/agnesproxy add <token1>
./target/release/agnesproxy add <token2>

# Start (interactive menu)
./target/release/agnesproxy
```

### Windows installer (MSI)

A bare `.exe` gets flagged by SmartScreen and by endpoint AV often enough that the MSI is the artifact to hand out. It needs WiX v3 (`candle.exe` + `light.exe`); set `WIX_DIR` if they are not in `C:\Users\<you>\.tools\wix314`:

```bash
bash packaging/build-msi.sh
# dist/agnesproxy-<version>-x64.msi
```

The installer is per-machine (needs admin), drops `agnesproxy.exe` in `C:\Program Files\AgnesProxy\` and adds a "Agnes Token Proxy" Start Menu shortcut. It does not touch `PATH` and does not replace tokens you already saved: the pool lives in `%LOCALAPPDATA%\AgnesProvider\tokens.txt`, outside the install folder, so upgrading over an older MSI keeps it.

### Or download a release

https://github.com/tlipe/agnesproxy/releases

`v1.2.0` carries both assets: `agnesproxy-1.2.0-x64.msi` and the bare `agnesproxy.exe`. Neither is code-signed, so the MSI is the one that gets through SmartScreen and endpoint AV. SHA-256 for each file is listed in the release notes.

## Usage

Works with any OpenAI-compatible client.

Set `BASE_URL` to:

```text
http://127.0.0.1:9010/v1
```

### OpenCode

```bash
OPENAI_BASE_URL=http://127.0.0.1:9010/v1 open-code
```

### Claude Code

```bash
ANTHROPIC_BASE_URL=http://127.0.0.1:9010 claude
```

### Codex / OpenAI CLI

```bash
OPENAI_BASE_URL=http://127.0.0.1:9010/v1 codex
```

### Cursor / IDEs

Add the following environment variables:

```env
OPENAI_BASE_URL=http://127.0.0.1:9010/v1
OPENAI_API_KEY=key123
```

### Direct Endpoint

```bash
curl http://127.0.0.1:9020/v1/chat/completions \
  -H "Content-Type: application/json" \
  -H "Authorization: Bearer key123" \
  -d '{
    "model": "agnes-3.0-flash",
    "messages": [
      {
        "role": "user",
        "content": "Hello"
      }
    ]
  }'
```

## Templates

### OpenCode

```json
{
  "agnes-ai": {
    "name": "Agnes AI",
    "npm": "@ai-sdk/openai-compatible",
    "options": {
      "baseURL": "http://127.0.0.1:9010/v1",
      "apiKey": "key123"
    },
    "models": {
      "agnes-3.0-flash": {
        "name": "Agnes 3 Flash",
        "limit": {
          "context": 524288,
          "output": 65536
        },
        "modalities": {
          "input": ["text", "image"],
          "output": ["text"]
        },
        "reasoning": true,
        "variants": {
          "low": {
            "effort": "low"
          },
          "medium": {
            "effort": "medium"
          },
          "high": {
            "effort": "high"
          }
        }
      }
    }
  }
}
```

## Commands

| Command | Description |
|----------|-------------|
| *(no arguments)* | Opens the interactive menu |
| `init` | Starts Proxy (9020) and Headroom (9010) directly |
| `add <token>` | Adds a token to the pool |
| `list` | Lists all registered tokens (masked) |
| `list --show` | Prints the saved tokens in full |
| `remove` | Removes a token (pick by list position or unique token suffix) |

## Available models

- `agnes-2.5-flash`
- `agnes-3.0-flash`

The list above reflects the models currently documented by this project; it is not a guarantee that every token currently has access to both models. To inspect the live model list exposed through Headroom, run:

```bash
curl http://127.0.0.1:9010/v1/models \
  -H "Authorization: Bearer key123"
```

The request must include the configured proxy credential. A `401` can also come from the upstream provider: if Headroom was started without `--openai-api-url http://127.0.0.1:9020/v1`, it defaults to OpenAI, and an Agnes token will be rejected there. Start the integrated stack with `agnesproxy init` so Headroom is pointed at the local Agnes proxy.

## Implementation

- **Language:** Rust
- **HTTP/HTTPS:** hyper + hyper-rustls + rustls
- **Async Runtime:** tokio
- **CLI:** clap
- **Token Storage:** `%LOCALAPPDATA%/AgnesProvider/tokens.txt` on Windows
- **Rotation Strategy:** Round-robin using an atomic counter
- **Token Reload:** the running proxy re-reads `tokens.txt` whenever its timestamp changes, so adding or removing a token takes effect without a restart
- **Integration:** Headroom AI for caching and optimization

## Rate Limit Handling (429)

Agnes limits are per token (RPM and TPM), so a 429 is treated as a token-level event rather than a reason to beat on the rest of the pool.

| Upstream answer | Behaviour |
|---|---|
| `429` | token is parked for `Retry-After` when the header is sent, otherwise 3s doubled per strike, capped at 90s |
| `401` / `402` / `403` | token is parked 60s, so a revoked or out-of-credit key stops absorbing attempts |
| connection error or 30s timeout | token is parked 2s, then rotation continues |
| pool parked before the first call | answered `429` + `Retry-After` matching the soonest token, not a bare 502 the client would retry at once |
| pool parks mid-request | the request waits up to ~20s for the soonest token to wake; past that the last upstream error body is replayed with `Retry-After` |
| more than `AGNES_CONCURRENCY` requests in flight | answered `429` + `Retry-After: 5` without reaching the upstream |
| `2xx` | strikes are cleared, so the next throttle starts from the base cooldown again |
| `400` / `404` | passed through untouched; a client-side error says nothing about the token's quota, so strikes stay |

Both `Retry-After` forms are read: delta-seconds and HTTP-date. A value is trusted up to 300s; longer than that the token is retried sooner, because a quota window that closes early should not cost a restart.

Before this, a single client request could fire one upstream call per token, immediately, and a 429 token became eligible again on the very next request. That is how one rate limit turned into a repeating one: the burst rate was `pool_size x client_concurrency`. A request now costs at most 3 upstream calls and stops taking new attempts after ~20s (an upstream call already issued keeps its own 30s timeout), and concurrent upstream call setups are capped so parallel agents queue instead of stacking.

The in-flight ceiling is tunable without a rebuild:

```powershell
$env:AGNES_CONCURRENCY = "8"
```

Raise it for a large pool with per-token limits; lower it when the whole account shares one TPM window.

## Version history

| Version | Highlights |
|---------|------------|
| `1.2.0` | Per-token cooldown on `429`, `Retry-After` support, attempt and concurrency caps, MSI installer |
| `1.1.0` | Saved-token display, pool reload without a restart, safer token removal |
| `1.0.0` | Round-robin proxy with Headroom integration, bare `.exe` asset |

## License

Apache 2.0

---

<p align="center">
  If this project is useful to you, consider giving it a star.
  <br />
  <a href="https://github.com/tlipe/agnesproxy/stargazers">
    <img src="https://img.shields.io/badge/Star_this_Project-★-yellow?style=for-the-badge&logo=github" alt="Star this project" />
  </a>
</p>
