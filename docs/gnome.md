# Wisp on GNOME

Wisp runs on GNOME Shell 48 to 51 on Wayland with **one unrotated monitor**. Testing so far covers GNOME Shell 51.1 on Fedora, in a headless session.

GNOME’s own permission dialog controls screen capture, mouse and keyboard. A small Shell extension lists windows, switches windows and workspaces, and keeps the mascot on top without taking focus. The extension never captures the screen or sends input.

## Set up on Fedora

```sh
sudo dnf install quickshell python3-gobject at-spi2-core pipewire-gstreamer gstreamer1-plugins-base
cargo build --locked --workspace
export PATH="$PWD/target/debug:$PATH"
wisp gnome install
```

Building the app also needs `gtk4-devel` and `libadwaita-devel`. To build only the daemon and CLI, run `cargo build --locked -p wisp -p wispd`.

`wisp gnome install` adds the extension for your user, turns on toolkit accessibility and binds **F8** to `wisp stop`. It leaves your other extensions and shortcuts alone. If F8 already runs a custom shortcut, it tells you how to add another one.

**Log out and back in once.** GNOME on Wayland loads new extensions only at login. Then check the setup and start Wisp.

```sh
wisp doctor
wispd &
qs -p ui/overlay.qml &
wisp "Open Calculator"
```

Toolkit accessibility lets browsers report password fields to Wisp’s safety check. Keep it on.

## Allow screen sharing

The first goal opens GNOME’s **Remote Desktop** dialog.

1. Look behind your windows if you don’t see it. GNOME may only show a “Remote Desktop is ready” notification.
2. Turn on **Allow Remote Interaction**. It starts off, and **Share** works without it, but Wisp then can’t click or type. The mascot reminds you, and Wisp opens the dialog up to three times before it gives up.
3. Keep **Remember This Selection** on to skip the dialog in future.
4. Choose **Share** within 90 seconds.

An orange indicator appears in the top bar while Wisp is using the screen. Click it to stop the current task, the same as `wisp stop`.

To make Wisp ask again, delete `~/.local/state/wisp/gnome-portal-token`.

## Limits

- Use one unrotated monitor.
- Wisp types only plain ASCII on GNOME. It rejects other text, such as `é`, without typing any of it.
- Shortcuts for voice are not added. Add `wisp ptt` or `wisp talk` in **Settings › Keyboard › Custom Shortcuts**.

## Remove

```sh
wisp gnome uninstall
```

This removes the extension and the F8 shortcut. Toolkit accessibility stays on because other tools may use it.
