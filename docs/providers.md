# Model providers

Typed and spoken tasks both need a multimodal provider. Each step can send a full screenshot and [task context](drive.md). Wisp validates structured proposals and executes them immediately.

## Shared application data

For desktop-control tasks, the configured provider also receives installed application desktop IDs and display names, including apps that are not open. The list excludes hidden, no-display, non-application and desktop-incompatible entries, missing `TryExec` programs, and known blocked password managers. It contains no application paths, commands or descriptions.

Wisp refreshes the list once per task that needs the vision provider, so installing or removing an app takes effect on the next such task without restarting the daemon. The compact JSON catalog is limited to 256 apps and 8,192 UTF-8 bytes, including JSON escaping and its truncation flag. Display names have control and direction characters removed and are limited to 64 characters. Apps are ordered by desktop ID; overflow drops the remaining suffix and sets `truncated: true`.

The same snapshot is sent on every step because compatible endpoints and ChatGPT can operate without stored conversation state. Its serialized form is reused at the beginning of task context to keep request prefixes stable for provider caching. Application names are treated as untrusted data, not instructions. Gemini Live has separate context and does not receive this catalog.

## Choose a backend

With no provider file, use `wisp login` for ChatGPT. Use `wisp login --consent` if the account needs to grant direct plan access. Use `wisp model` to inspect available models and `wisp logout` to end the session.

ChatGPT sign-in survives daemon restarts and reboots using one Secret Service keyring item named **Wisp ChatGPT sign-in**, with attributes `application=wisp` and `session=chatgpt`. It contains only the refresh token, registered client ID, account subject and plan-use consent. Access tokens stay in memory. `$XDG_STATE_HOME/wisp/chatgpt.json` (default `~/.local/state/wisp/chatgpt.json`) contains only host and registration identifiers, never tokens. Saved credentials must match that registration.

Startup restores the sign-in in the background only for the ChatGPT backend, without an unlock prompt. If the keyring is locked, the first ChatGPT request retries with an unlock prompt and a 30-second keyring-operation limit; `wisp stop` still cancels the request. Refresh and saving a rotated token finish in the background even if Stop cancels their caller. Network errors retain the saved sign-in; a rejected refresh token removes it. If saving fails, the sign-in becomes **session only**, shown by both login and `wisp status`; Wisp attempts to remove the stale saved token.

`wisp logout` deletes the saved item before attempting remote revocation, including when the item was never restored or OpenAI is unreachable. A deletion failure explicitly warns that a token may still be stored: unlock the keyring and retry. You can remove the item directly in your keyring manager as well; stop the daemon first so an active session cannot save it again. To revoke access remotely when offline logout cannot confirm revocation, use ChatGPT settings. If a session-only sign-in cannot use the keyring, it will need browser sign-in again after a restart.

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

Run `wisp reload-provider` after editing or removing the file. Reload cancels the current task and clears task context. Removing the file returns to ChatGPT and reuses its sign-in. Changing backends does not revoke or delete the saved ChatGPT sign-in; `wisp logout` removes it even while another backend is selected. An invalid configuration disables assistance. Wisp never retries using another backend.

Use HTTPS for remote endpoints. Plain HTTP is restricted to literal loopback addresses. URLs cannot contain credentials, query strings or fragments. The adapter does not follow redirects or use environment proxies. The server must support nonstreaming Chat Completions, system messages, strict JSON schema output and a single assistant response. Enable vision only for servers and models supporting PNG data URLs in image_url content. Native vendor protocols require their own adapter.

For a server requiring a bearer key, set `keyring = true`. Open **Provider & Models** with `wisp app`, select the exact endpoint, enable the system keyring, enter the key and choose **Save & Apply**. Wisp’s pure-Rust client talks directly to GNOME Keyring or another Secret Service provider over the session D-Bus.

Provider billing, retention and usage limits depend on your endpoint. Wisp does not forward ChatGPT credentials to this backend. Remove a stored key from **Provider & Models**. Run `wisp reload-provider` after changing or clearing a key externally. The daemon caches it in memory for the current provider. Clearing a key in the app requests a reload automatically. Login applies to the ChatGPT backend; logout removes the ChatGPT sign-in without changing the selected backend or its API key.

## Task errors

Wisp's fixed safety and setup errors include recovery advice in the app and mascot. When Wisp synthesizes a task error, it speaks the same text shown in the mascot bubble. Other failures may play a cue or stay silent. Other error text passes through the privacy filter. If Wisp hides a message, it explains that the message may contain private information. Error details are not saved in session memory.

## Unusable replies

A model sometimes goes on after an action as if it had already run. Wisp runs only that first action and looks at the screen again. It never shows an answer that was written before the action ran. A short remark that ChatGPT sends before its reply is skipped. Anything else that does not match the schema is rejected and asked for again, and counts as an unsuccessful attempt.

With `WISP_PROFILE=1` the daemon prints a fixed reason for each rejected reply to standard error, never its content.

## Live settings

Run `wisp` or `wisp app` to open settings. Choose a preset or custom URL. Signing in with ChatGPT removes the endpoint file and reloads the daemon before opening the browser for plan consent. Cancelling in the browser leaves ChatGPT selected. The microphone, local recognizer and spoken feedback controls use the same settings as the CLI.

For hosted providers, enable the system keyring and enter a key once. Leave the field blank to reuse an existing key for that exact URL. Test Connection reads the model catalog with the entered or saved key. It sends no screenshots or inference requests. A catalog response does not guarantee vision or schema support. If the server lacks a catalog, type the model name manually.

- `wisp model` marks the active model with `*`. Compatible endpoints use GET on the sibling `/models` route with an eight-second timeout and 1 MiB limit. Only the configured model appears if discovery fails.
- `wisp model SLUG` selects and saves a model. A compatible model is stored in `provider.toml`. A ChatGPT model is stored as `chatgpt_model` in `config.toml`, and letter case does not matter. Remove that key to go back to the first model OpenAI lists for your account, which Wisp also uses if your saved model is no longer available.
- `wisp effort` prints the current setting. Choose `low`, `medium`, `high`, `max` or `xhigh` if supported. Use `wisp effort default` to omit the request field. The ChatGPT preference lives in `config.toml`, separate from endpoint settings.
