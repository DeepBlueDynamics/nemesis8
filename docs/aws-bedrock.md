# AWS Bedrock & Amazon Ergo

`nemesis8` runs Amazon Bedrock models — including Amazon `Ergo-1.0` — through the `opencode` (1.x) and `opencode2` (2.x) providers. Ensure your container image is up to date (`n8 build` with either `opencode` or `opencode2` selected), then choose the authentication method your AWS account permits.

## 1. Bedrock API Key (`AWS_BEARER_TOKEN_BEDROCK`)

Generate a key from the [Amazon Bedrock Console (`API keys`)](https://us-west-2.console.aws.amazon.com/bedrock/home?region=us-west-2#/api-keys). Short-term keys inherit your active IAM/SSO session (up to 12 hours) and exceed Windows Credential Manager's `2,560`-byte entry limit, so store the key in `~/.nemesis8/env`, which `n8` loads automatically at startup.

If you previously stored a key in the OS keychain, clear it first (`n8 secrets rm AWS_BEARER_TOKEN_BEDROCK`), as keychain entries override `~/.nemesis8/env`.

**Windows (PowerShell 7, reading from clipboard):**
```powershell
n8 secrets rm AWS_BEARER_TOKEN_BEDROCK
mkdir -Force ~/.nemesis8 >$null
@(Get-Content ~/.nemesis8/env -EA 0 | ? { $_ -notmatch '^AWS_BEARER_TOKEN_BEDROCK=' }) +
  "AWS_BEARER_TOKEN_BEDROCK=$((Get-Clipboard).Trim())" | Set-Content ~/.nemesis8/env
```

**macOS / Linux:**
```bash
n8 secrets rm AWS_BEARER_TOKEN_BEDROCK
mkdir -p ~/.nemesis8
grep -v '^AWS_BEARER_TOKEN_BEDROCK=' ~/.nemesis8/env > ~/.nemesis8/env.tmp 2>/dev/null || true
printf 'AWS_BEARER_TOKEN_BEDROCK=%s\n' "$AWS_BEARER_TOKEN_BEDROCK" >> ~/.nemesis8/env.tmp
mv ~/.nemesis8/env.tmp ~/.nemesis8/env
chmod 600 ~/.nemesis8/env
```

Once `AWS_BEARER_TOKEN_BEDROCK` is set, the `n8` home screen (`+ New session` → Provider: `opencode` or `opencode2`) lists `bedrock-runtime/global.amazon.ergo-1.0` and, in US regions, `bedrock-runtime/us.amazon.ergo-1.0`. You can also launch directly from the CLI:

```bash
n8 --provider opencode --model bedrock-runtime/global.amazon.ergo-1.0 interactive
n8 --provider opencode --model bedrock-runtime/global.amazon.ergo-1.0 run "summarize recent changes"
```

At container start, `nemesis8-entry` passes a per-session `OPENCODE_CONFIG_CONTENT` overlay referencing `{env:AWS_BEARER_TOKEN_BEDROCK}` against `https://bedrock-runtime.<region>.amazonaws.com/openai/v1`; neither the token nor the session model pick is written to `opencode.json`.

## 2. Standard AWS SigV4 Credentials (When SCP Blocks Bearer Tokens)

Enterprise AWS Organizations frequently enforce a Service Control Policy denying `bedrock:CallWithBearerToken` — either for long-term keys (`bedrock:bearerTokenType = LONG_TERM`) or for all bearer tokens. If short-term bearer keys are also denied, use OpenCode's built-in `@ai-sdk/amazon-bedrock` SigV4 client, which authenticates standard `bedrock:InvokeModelWithResponseStream` requests.

Forward your AWS session variables in `~/.nemesis8/config.toml`:

```toml
[env]
env_imports = ["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN", "AWS_REGION"]
```

Export active credentials into your shell before launching, then pass the `amazon-bedrock/` model ID explicitly (host picker auto-discovery applies only to `AWS_BEARER_TOKEN_BEDROCK`; inside OpenCode you can also switch via `Ctrl+P` → `Models`):

```powershell
# PowerShell (AWS SSO / CLI profile)
aws configure export-credentials --format powershell | Invoke-Expression
$env:AWS_REGION = "us-west-2"
n8 --provider opencode --model amazon-bedrock/global.amazon.ergo-1.0 interactive
```

## Configuration Reference

| Variable | Default | Purpose |
|---|---|---|
| `AWS_BEARER_TOKEN_BEDROCK` | — | Enables `bedrock-runtime/*` in the `n8` picker and authenticates Bedrock's OpenAI-compatible endpoint. |
| `AWS_BEDROCK_REGION` / `AWS_REGION` | `us-west-2` | Target Bedrock region (`AWS_BEDROCK_REGION` wins when both are set). |
| `NEMESIS8_BEDROCK_ERGO_MAX_OUTPUT_TOKENS` | `32768` | Output token cap for Bedrock Ergo (`8192`–`131072`; context window is `1,048,568`). |
| `BOUNDLESS_API_KEY` | — | Optional alternative host for Ergo; unlocks `boundless/amazon/ergo` (`https://api.inference.boundless.network/v1`). |
