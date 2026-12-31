# Wisp on GNOME

Wisp runs on GNOME Shell 48 to 51 on Wayland with **one unrotated monitor**. Testing so far covers GNOME Shell 51.1 on Fedora, in a headless session.

GNOME’s own permission dialog controls screen capture, mouse and keyboard. A small Shell extension lists windows, changes focus, moves windows and switches workspaces. The extension never captures the screen or sends input.

The CLI and daemon talk to the extension directly over D-Bus using `zbus`, without launching `busctl` or `gdbus`. The extension authenticates the `dev.wisp.Hud` process using the D-Bus sender’s PID and `/proc`, then checks whether Mutter supports pinning the mascot above other windows without taking focus. Mutter 49+ supports pinning. On Mutter 48 the HUD stays hidden, so use **F8** or `wisp stop`.

## Set up on Fedora

With Rust and Cargo installed, build the single `wisp` executable from the checkout. It includes settings, the daemon, the HUD, the CLI and isolated workers.

```sh
sudo dnf install at-spi2-core pipewire-libs
cargo build --locked --workspace
export PATH="$PWD/target/debug:$PATH"
wisp gnome install
```

Wisp’s built-in Rust AT-SPI worker uses `at-spi2-core` for accessibility checks.

The Rust worker `wisp --internal-capture-worker` uses `zbus 5` to open a combined ScreenCast and RemoteDesktop portal session. It loads `libpipewire-0.3.so.0` on demand to read frames from shared memory (SHM), linear DMA-BUFs or tiled DMA-BUFs imported through EGL.

For keyboard and pointer input, Wisp calls `ConnectToEIS` and uses the pure-Rust `reis` client. If EIS is unavailable, Wisp closes the session and opens a new one for the portal’s `Notify*` methods. It never mixes the two input methods in one session.

`wisp gnome install` adds the extension for your user, turns on toolkit accessibility and binds **F8** to `wisp stop`. It leaves your other extensions and shortcuts alone. If F8 already runs a custom shortcut, it tells you how to add another one.

**Log out and back in once.** GNOME on Wayland loads new extensions only at login. Then open settings with `wisp` or `wisp app`, or start Wisp from the command line as shown below.

```sh
wisp doctor
wisp daemon &
wisp hud &  # Mutter 49+
wisp "Open Calculator"
```

Toolkit accessibility lets browsers report password fields to Wisp’s safety check. Keep it on.

## Allow screen sharing

The first goal opens GNOME’s **Remote Desktop** dialog.

1. Look behind your windows if you don’t see it. GNOME may only show a “Remote Desktop is ready” notification.
2. Turn on **Allow Remote Interaction**. It starts off, and **Share** works without it, but Wisp then can’t click or type. Wisp opens the dialog up to three times before it gives up.
3. Keep **Remember This Selection** on to skip the dialog in future.
4. Choose **Share** within 90 seconds.

An orange indicator appears in the top bar while Wisp is using the screen. Click it to stop the current task, the same as `wisp stop`.

To make Wisp ask again, delete `~/.local/state/wisp/gnome-portal-token`.

## Limits

- Use one unrotated monitor.
- Wisp uses `ei_text` when the EIS server advertises it. Otherwise, Wisp checks the entire string against the keyboard map before typing. If any character is unsupported, Wisp rejects the whole string.
- Shortcuts for voice are not added. Add `wisp ptt` or `wisp talk` in **Settings › Keyboard › Custom Shortcuts**.

## Remove

```sh
wisp gnome uninstall
```

This removes the extension and the F8 shortcut. Toolkit accessibility stays on because other tools may use it.
