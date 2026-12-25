# Model providers

Typed and spoken tasks both need a multimodal provider. Each step can send a full screenshot and [task context](drive.md). Wisp validates structured proposals and executes them immediately.

## Choose a backend

With no provider file, use `wisp login` for ChatGPT. Use `wisp login --consent` if the account needs to grant direct plan access. Use `wisp model` to inspect available models and `wisp logout` to end the session.

To use a local or hosted Chat Completions server instead, create `$XDG_CONFIG_HOME/wisp/provider.toml` (default `~/.config/wisp/provider.toml`). Replace the example model with the name served by your endpoint.

```toml
endpoint = "http://127.0.0.1:8080/v1/chat/completions"
model = "your-model-name"
vision = true
keyring = false
```

If your endpoint supports these options, add either or both settings to tune interactive turns. Wisp omits unset options from requests.

```toml
reasoning_effort = "low" # Request faster decisions on reasoning models
max_tokens = 512         # Cap completion tokens per step
```

Use an effort name supported by your model (1–32 ASCII letters, digits or underscores, starting with a letter or underscore). The token limit accepts 1 through 1,000,000. Allow enough tokens for a complete structured response.

Restart wispd after editing and check `wisp model`. Remove the file and restart to return to ChatGPT. Changing backends ends in-memory sessions. Sign out first to revoke a renewable ChatGPT session. An invalid configuration disables assistance. Wisp never retries using another backend.

Use HTTPS for remote endpoints. Plain HTTP is restricted to literal loopback addresses. URLs cannot contain credentials, query strings or fragments. The adapter does not follow redirects or use environment proxies. The server must support nonstreaming Chat Completions, system messages, strict JSON schema output and a single assistant response. Enable vision only for servers and models supporting PNG data URLs in image_url content. Native vendor protocols require their own adapter.

For a server requiring a bearer key, set `keyring = true` and save the key using Secret Service. Replace the URL with the exact canonical endpoint displayed by Wisp. Enter the secret at the prompt.

```sh
secret-tool store --label="Wisp model provider" application wisp endpoint https://example.org/v1/chat/completions
```

Provider billing, retention and usage limits depend on your endpoint. Wisp does not forward ChatGPT credentials to this backend. To remove a stored key use `secret-tool clear application wisp endpoint URL`. The login and logout commands apply to the ChatGPT backend.
