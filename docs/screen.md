# Screen questions and automatic browser navigation

For questions about pixels or diagrams, see [window crops and providers](providers.md).

Use Niri and a browser that exposes an active document through AT-SPI. Install at-spi2-core, python-gobject and wtype. The reader uses /usr/bin/python3 in isolated mode. The tested browser is Zen with accessibility enabled in a disposable profile. Sandboxed browsers may hide their process identity or accessibility tree.

## Read locally

From the checkout, put the current binaries on PATH and run the command below. Within three seconds, switch to the article and click a blank part of the page. Keep focus outside the address bar and editable fields. Return to the terminal once the command finishes.

```sh
export PATH="$PWD/target/debug:$PATH"
wisp --delay 3 screen
```

The JSON contains an excerpt of visible paragraphs and an outline that can include off-screen headings. Text may be truncated. Screen mode requires a single focused web document in the active frame of the focused browser process. It skips editable and password subtrees, embedded objects, browser chrome and other tabs. It captures no pixels. Review excerpts carefully since ordinary article text can still contain private information. Terminal scrollback can retain output.

## Visit several sections

Use exact heading names from the excerpt. For example, these names are from the disposable test article.

```sh
wisp --delay 3 find "Jupiter" "Moonrise"
wisp --delay 3 allow TICKET
```

Replace TICKET with the UUID from the prompt. Switch back to the same browser page during **each** delay. One approval authorizes up to eight Page Up or Page Down presses across at most four distinct destinations. Wisp checks the document before starting and re-reads it between actions. It stops if the target changes, a heading is ambiguous, scrolling stalls or repeats a position, or the budget is exhausted. Success means AT-SPI reported the heading showing, which may include partial visibility. The workflow runs locally without an account.

Use `wisp stop` from a compositor shortcut to cancel during navigation. Previously delivered keystrokes cannot be undone. Focus checks and global keyboard dispatch are separate operations. Avoid interacting with the page during execution.

## Ask ChatGPT about the page

After [sign-in](m3.md), use the explicit screen option.

```sh
wisp --delay 3 assist --screen "Summarize the visible paragraphs"
wisp --delay 3 assist --screen "Navigate to Jupiter"
```

Run one request at a time. Inspect the goal and excerpt, then use `wisp --delay 3 allow TICKET` and refocus the article to share exactly that preview plus fixed instructions and schema. To decline, use `wisp deny TICKET`. Tickets expire after 60 seconds. Changes to the observed page invalidate the preview.

ChatGPT can answer, ask for clarification or select heading numbers from the approved excerpt. A route needs a second one-time approval with a fresh ticket. Check all destinations before approving. Subsequent observations stay local. This mode has no typing, clicking, arbitrary URLs, shell commands or cross-app automation. Plain `wisp assist` continues to send only the goal with its fixed instructions and schema.

## Verification

After building, run `WISP_ARTICLE=1 probes/desktop.sh` with the [desktop probe prerequisites](m0.md). This uses an isolated Zen session and no provider. It checks field exclusion, a stale preview, refusal of standing grants, multi-destination navigation and cancellation.

In the live test GPT-6.3-Astra received only the disposable article outline, one visible sentence and a request to navigate to Jupiter, alongside fixed planner instructions and schema. The first proposal included extra waypoints. The test rejected it before dispatch. After tightening the instructions, the model selected Jupiter alone. Wisp verified the heading after two scrolls and signed out of the test session.
